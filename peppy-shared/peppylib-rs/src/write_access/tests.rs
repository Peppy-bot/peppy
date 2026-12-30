//! The authority, the gates of the devices, the followers and the writers
//! together, over ports that lose replies, cut daemons off and pause.

use super::daemon::{DeviceDaemon, EndpointNews, News};
use super::*;
use crate::PeppyResult;
use crate::error::Error;
use crate::runtime::CancellationToken;
use LinkAccess::Read;
use config::runtime::{EndpointRef, Name};
use config::write_access::{EndpointState, ProcessId, WriteTurn};
use core_node_api::encoding::WriteAcquireResponse;
use futures::FutureExt;
use futures::future::BoxFuture;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use tokio::sync::{mpsc, watch};

const EPOCH: WriteEpoch = WriteEpoch(1_000);
const WHILE_LINKED: LinkAccess = LinkAccess::Write(WriteAccess::WhileLinked);
const ON_DEMAND: LinkAccess = LinkAccess::Write(WriteAccess::OnDemand);

fn endpoint_of(device: &str) -> ContractEndpoint {
    ContractEndpoint::new(
        ProducerRef::new("cn-robot", device),
        "drive".parse().unwrap(),
        ContractKey::new("drive_link", "v1"),
    )
}

fn base() -> ContractEndpoint {
    endpoint_of("backbone")
}

fn process_of(name: &str, process: u64) -> WriterRef {
    WriterRef {
        instance: ProducerRef::new(format!("cn-{name}"), name),
        link_id: "base".to_owned(),
        process: ProcessId(process),
    }
}

fn writer(name: &str) -> WriterRef {
    process_of(name, 1)
}

/// The devices and the daemons of the writers around one authority.
#[derive(Default)]
struct World {
    gates: Mutex<HashMap<ContractEndpoint, WriteGate>>,
    standings: Mutex<HashMap<WriterRef, ConsumerStanding>>,
    /// The reason that each device refuses the writers with.
    refusals: Mutex<HashMap<String, String>>,
    /// Every device answers about a writer once it can read this.
    admission: tokio::sync::RwLock<()>,
    /// Every device takes a state once it can read this.
    installation: tokio::sync::RwLock<()>,
    /// The devices that do not answer an install.
    deaf: Mutex<HashSet<String>>,
    told: Mutex<Vec<(ContractEndpoint, EndpointState)>>,
    followers: Mutex<Vec<(ContractEndpoint, mpsc::UnboundedSender<News>)>>,
    asked_standing: AtomicUsize,
}

impl World {
    fn gate(&self, endpoint: &ContractEndpoint) -> WriteGate {
        self.gates
            .lock()
            .unwrap()
            .entry(endpoint.clone())
            .or_default()
            .clone()
    }

    fn stand(&self, writer: &WriterRef, standing: ConsumerStanding) {
        self.standings
            .lock()
            .unwrap()
            .insert(writer.clone(), standing);
    }

    fn cut_off(&self, writer: &WriterRef) {
        self.stand(writer, ConsumerStanding::Unknown("no route".to_owned()));
    }

    fn set_deaf(&self, device: &str, deaf: bool) {
        let mut held = self.deaf.lock().unwrap();
        if deaf {
            held.insert(device.to_owned());
        } else {
            held.remove(device);
        }
    }

    fn told_writers(&self) -> Vec<Option<String>> {
        self.told
            .lock()
            .unwrap()
            .iter()
            .map(|(_, state)| {
                state
                    .turn
                    .as_ref()
                    .map(|turn| turn.writer.instance.instance_id.clone())
            })
            .collect()
    }
}

struct Ports(Arc<World>);

impl WritePorts for Ports {
    async fn install(
        &self,
        endpoint: &ContractEndpoint,
        state: &EndpointState,
    ) -> std::result::Result<(), String> {
        let _takes = self.0.installation.read().await;
        if self
            .0
            .deaf
            .lock()
            .unwrap()
            .contains(&endpoint.device().instance_id)
        {
            return Err("no answer".to_owned());
        }
        if self.0.gate(endpoint).install(state.clone()).await {
            Ok(())
        } else {
            Err("overtaken".to_owned())
        }
    }

    async fn admit(
        &self,
        endpoint: &ContractEndpoint,
        _writer: &WriterRef,
        _access: WriteAccess,
    ) -> std::result::Result<(), String> {
        let _answers = self.0.admission.read().await;
        match self
            .0
            .refusals
            .lock()
            .unwrap()
            .get(&endpoint.device().instance_id)
        {
            Some(reason) => Err(reason.clone()),
            None => Ok(()),
        }
    }

    async fn standing(&self, _endpoint: &ContractEndpoint, writer: &WriterRef) -> ConsumerStanding {
        self.0.asked_standing.fetch_add(1, Ordering::Relaxed);
        self.0
            .standings
            .lock()
            .unwrap()
            .get(writer)
            .cloned()
            .unwrap_or(ConsumerStanding::Linked)
    }

    async fn announce(&self, endpoint: &ContractEndpoint, state: &EndpointState) {
        self.0
            .told
            .lock()
            .unwrap()
            .push((endpoint.clone(), state.clone()));
        for (followed, follower) in self.0.followers.lock().unwrap().iter() {
            if followed == endpoint {
                let _ = follower.send(News::Changed(Box::new(state.clone())));
            }
        }
    }
}

type Authority = Arc<WriteAuthority<Ports>>;

fn robot() -> (Arc<World>, Authority) {
    let world = Arc::new(World::default());
    let authority = Arc::new(WriteAuthority::new(EPOCH, Ports(Arc::clone(&world))));
    (world, authority)
}

async fn running_robot() -> (Arc<World>, Authority) {
    let (world, authority) = robot();
    assert_eq!(authority.device_up("backbone", &[base()]).await, []);
    (world, authority)
}

fn granted(answer: &WriteAcquireResponse) -> TurnId {
    match answer {
        WriteAcquireResponse::Granted(state) => state.turn_id().expect("a turn"),
        other => panic!("not granted: {other:?}"),
    }
}

fn refusal(answer: WriteAcquireResponse) -> String {
    match answer {
        WriteAcquireResponse::Refused(reason) => reason,
        other => panic!("not refused: {other:?}"),
    }
}

async fn holder(authority: &Authority) -> Option<String> {
    authority
        .state(&base())
        .await
        .turn
        .map(|turn| turn.writer.instance.instance_id)
}

// ─── links ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_while_linked_writer_has_the_turn_from_its_link_to_its_unlink() {
    let (world, authority) = running_robot().await;
    let navigator = writer("navigator");
    authority
        .link(&base(), &navigator, WHILE_LINKED)
        .await
        .unwrap();
    let turn = authority.state(&base()).await.turn_id().expect("a turn");
    assert!(world.gate(&base()).take(Some(turn)).is_some());

    authority.unlink(&base(), &navigator).await.unwrap();
    assert_eq!(holder(&authority).await, None);
    assert!(world.gate(&base()).take(Some(turn)).is_none());
}

#[tokio::test]
async fn a_second_while_linked_writer_is_refused_with_the_name_of_the_first() {
    let (_world, authority) = running_robot().await;
    authority
        .link(&base(), &writer("first"), WHILE_LINKED)
        .await
        .unwrap();
    let refused = authority
        .link(&base(), &writer("second"), WHILE_LINKED)
        .await
        .unwrap_err();
    assert_eq!(
        refused,
        "`first/base` on core node `cn-first` is linked to `backbone/drive` (`drive_link:v1`) with \
         `write_access: \"while_linked\"`, which excludes a writer with `write_access: \
         \"while_linked\"`"
    );
    assert_eq!(holder(&authority).await.as_deref(), Some("first"));

    authority.unlink(&base(), &writer("first")).await.unwrap();
    authority
        .link(&base(), &writer("second"), WHILE_LINKED)
        .await
        .unwrap();
    assert_eq!(holder(&authority).await.as_deref(), Some("second"));
}

#[tokio::test]
async fn the_two_modes_exclude_each_other_both_ways() {
    for (existing, added) in [(WHILE_LINKED, ON_DEMAND), (ON_DEMAND, WHILE_LINKED)] {
        let (_world, authority) = running_robot().await;
        authority
            .link(&base(), &writer("first"), existing)
            .await
            .unwrap();
        let refused = authority
            .link(&base(), &writer("second"), added)
            .await
            .unwrap_err();
        assert!(
            refused.contains("`first/base` on core node `cn-first`"),
            "{refused}"
        );
        authority
            .link(&endpoint_of("other"), &writer("second"), added)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_writer_that_its_daemon_calls_gone_makes_room_for_the_other_mode() {
    let (world, authority) = running_robot().await;
    let crashed = writer("crashed");
    authority.link(&base(), &crashed, ON_DEMAND).await.unwrap();
    authority.acquire(&base(), &crashed, 1).await;
    world.stand(&crashed, ConsumerStanding::Gone);
    authority
        .link(&base(), &writer("navigator"), WHILE_LINKED)
        .await
        .unwrap();
    assert_eq!(holder(&authority).await.as_deref(), Some("navigator"));
}

#[tokio::test]
async fn an_unreachable_writer_keeps_its_link_and_the_refusal_names_the_way_out() {
    let (world, authority) = running_robot().await;
    let remote = writer("remote");
    authority
        .link(&base(), &remote, WHILE_LINKED)
        .await
        .unwrap();
    world.cut_off(&remote);
    let refused = authority
        .link(&base(), &writer("navigator"), WHILE_LINKED)
        .await
        .unwrap_err();
    assert!(refused.contains("`remote/base`"), "{refused}");
    assert!(refused.contains("no route"), "{refused}");
    assert!(
        refused.contains("peppy node free backbone/drive"),
        "{refused}"
    );
    assert_eq!(holder(&authority).await.as_deref(), Some("remote"));
}

#[tokio::test]
async fn a_restarted_writer_takes_the_place_of_its_earlier_process() {
    let (world, authority) = running_robot().await;
    let first = process_of("navigator", 1);
    authority.link(&base(), &first, WHILE_LINKED).await.unwrap();
    let old = authority.state(&base()).await.turn_id();
    let second = process_of("navigator", 2);
    authority
        .link(&base(), &second, WHILE_LINKED)
        .await
        .unwrap();
    assert!(world.gate(&base()).take(old).is_none());

    authority.unlink(&base(), &first).await.unwrap();
    let state = authority.state(&base()).await;
    assert_eq!(state.turn.expect("a turn").writer, second);
}

/// The daemon of a writer asks again for a link whose answer was lost.
#[tokio::test]
async fn a_link_that_is_asked_for_twice_keeps_its_turn() {
    let base = base();
    for access in [WHILE_LINKED, ON_DEMAND] {
        let (world, authority) = running_robot().await;
        let navigator = writer("navigator");
        authority.link(&base, &navigator, access).await.unwrap();
        if access == ON_DEMAND {
            granted(&authority.acquire(&base, &navigator, 1).await);
        }
        let state = authority.state(&base).await;
        assert!(state.turn.is_some());

        authority.link(&base, &navigator, access).await.unwrap();
        assert_eq!(authority.state(&base).await, state);
        assert!(world.gate(&base).take(state.turn_id()).is_some());
    }
}

#[tokio::test]
async fn a_writer_that_ends_while_the_device_is_asked_about_it_keeps_no_link() {
    for access in [WHILE_LINKED, ON_DEMAND] {
        let base = base();
        let (world, authority) = running_robot().await;
        let navigator = writer("navigator");
        let asked = world.admission.write().await;
        let mut link = authority.link(&base, &navigator, access).boxed();
        assert!(link.as_mut().now_or_never().is_none());
        let mut unlink = authority.unlink(&base, &navigator).boxed();
        assert!(unlink.as_mut().now_or_never().is_none());
        drop(asked);
        link.await.unwrap();
        unlink.await.unwrap();

        assert_eq!(holder(&authority).await, None);
        assert_eq!(world.gate(&base).writer(), None);
        authority
            .link(&base, &writer("second"), WHILE_LINKED)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_waiting_writer_that_ends_while_the_started_device_is_asked_gets_no_turn() {
    let base = base();
    let (world, authority) = robot();
    let navigator = writer("navigator");
    authority
        .link(&base, &navigator, WHILE_LINKED)
        .await
        .unwrap();
    let asked = world.admission.write().await;
    let endpoints = [base.clone()];
    let mut start = authority.device_up("backbone", &endpoints).boxed();
    assert!(start.as_mut().now_or_never().is_none());
    let mut unlink = authority.unlink(&base, &navigator).boxed();
    assert!(unlink.as_mut().now_or_never().is_none());
    drop(asked);
    assert_eq!(start.await, []);
    unlink.await.unwrap();

    assert!(world.told_writers().iter().all(Option::is_none));
    assert_eq!(world.gate(&base).writer(), None);
    authority
        .link(&base, &writer("second"), WHILE_LINKED)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_device_can_refuse_a_writer_although_it_is_free() {
    let (world, authority) = running_robot().await;
    world
        .refusals
        .lock()
        .unwrap()
        .insert("backbone".to_owned(), "the base charges".to_owned());
    for access in [WHILE_LINKED, ON_DEMAND] {
        let refused = authority.link(&base(), &writer("navigator"), access).await;
        assert_eq!(refused, Err("the base charges".to_owned()));
    }
    world.refusals.lock().unwrap().clear();
    authority
        .link(&base(), &writer("navigator"), WHILE_LINKED)
        .await
        .unwrap();
}

#[tokio::test]
async fn links_made_before_the_device_runs_wait_for_it() {
    let (world, authority) = robot();
    let navigator = writer("navigator");
    authority
        .link(&base(), &navigator, WHILE_LINKED)
        .await
        .unwrap();
    assert_eq!(holder(&authority).await, None);
    assert_eq!(authority.device_up("backbone", &[base()]).await, []);
    assert_eq!(holder(&authority).await.as_deref(), Some("navigator"));

    let before = authority.state(&base()).await.turn_id();
    authority.device_down("backbone").await;
    assert_eq!(holder(&authority).await, None);
    world.gates.lock().unwrap().clear();
    assert_eq!(authority.device_up("backbone", &[base()]).await, []);
    let after = authority.state(&base()).await.turn_id();
    assert!(
        after > before,
        "a new process of the device gives new turns"
    );
    assert!(world.gate(&base()).take(after).is_some());
}

#[tokio::test]
async fn a_device_that_refuses_a_waiting_writer_reports_it_and_drops_the_link() {
    let (world, authority) = robot();
    let navigator = writer("navigator");
    authority
        .link(&base(), &navigator, WHILE_LINKED)
        .await
        .unwrap();
    world
        .refusals
        .lock()
        .unwrap()
        .insert("backbone".to_owned(), "the base charges".to_owned());
    assert_eq!(
        authority.device_up("backbone", &[base()]).await,
        [RefusedLink {
            endpoint: base(),
            writer: navigator,
            reason: "the base charges".to_owned(),
        }]
    );
    world.refusals.lock().unwrap().clear();
    authority
        .link(&base(), &writer("other"), WHILE_LINKED)
        .await
        .unwrap();
}

// ─── readers ────────────────────────────────────────────────────────────

/// Runs the loop that tells the devices of `authority` what a reader changed.
fn keep_settled(authority: &Authority) {
    let authority = Arc::clone(authority);
    tokio::spawn(async move { authority.keep_settled().await });
}

#[tokio::test(start_paused = true)]
async fn a_reader_keeps_no_writer_out_and_waits_for_no_device() {
    let (world, authority) = running_robot().await;
    world.set_deaf("backbone", true);
    for name in ["monitor", "recorder"] {
        authority.link(&base(), &writer(name), Read).await.unwrap();
    }
    world.set_deaf("backbone", false);
    authority
        .link(&base(), &writer("navigator"), WHILE_LINKED)
        .await
        .unwrap();
    authority
        .link(&base(), &writer("late"), Read)
        .await
        .unwrap();
    assert_eq!(holder(&authority).await.as_deref(), Some("navigator"));

    let freed = authority.free(&[base()]).await;
    let freed: Vec<_> = freed.into_iter().map(|freed| freed.writer).collect();
    assert_eq!(freed, [writer("navigator")], "a reader stays");
    assert!(authority.state(&base()).await.linked);
}

#[tokio::test(start_paused = true)]
async fn a_device_hears_of_its_first_consumer_and_of_the_loss_of_the_last_one() {
    for access in [Read, ON_DEMAND] {
        let (world, authority) = running_robot().await;
        keep_settled(&authority);
        let mut linked = world.gate(&base()).linked();
        assert!(!*linked.borrow_and_update());

        world.set_deaf("backbone", true);
        authority
            .link(&base(), &writer("first"), access)
            .await
            .unwrap();
        world.set_deaf("backbone", false);
        linked.wait_for(|linked| *linked).await.unwrap();

        authority
            .link(&base(), &writer("second"), access)
            .await
            .unwrap();
        authority.unlink(&base(), &writer("first")).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert!(!linked.has_changed().unwrap(), "one consumer is left");
        authority.unlink(&base(), &writer("second")).await.unwrap();
        linked.wait_for(|linked| !*linked).await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_reader_behind_a_cut_does_not_count() {
    let (world, authority) = running_robot().await;
    keep_settled(&authority);
    let mut linked = world.gate(&base()).linked();
    let remote = writer("remote");
    authority.link(&base(), &remote, Read).await.unwrap();
    linked.wait_for(|linked| *linked).await.unwrap();

    world.cut_off(&remote);
    authority.consumers_lost("cn-remote");
    linked.wait_for(|linked| !*linked).await.unwrap();

    world.stand(&remote, ConsumerStanding::Linked);
    assert!(authority.consumers_returned("cn-remote").await);
    linked.wait_for(|linked| *linked).await.unwrap();

    authority.consumers_lost("cn-remote");
    linked.wait_for(|linked| !*linked).await.unwrap();
    world.stand(&remote, ConsumerStanding::Gone);
    assert!(authority.consumers_returned("cn-remote").await);
    assert!(!authority.state(&base()).await.linked);
}

// ─── groups of endpoints ────────────────────────────────────────────────

fn name(raw: &str) -> Name {
    Name::new(raw).unwrap()
}

/// The endpoint `name` that a simulator offers at its slot `arms`.
fn arm(member: &str) -> ContractEndpoint {
    let endpoint: EndpointRef = format!("arms/{member}").parse().unwrap();
    ContractEndpoint::new(
        ProducerRef::new("cn-robot", "simulation"),
        endpoint,
        ContractKey::new("arm_link", "v1"),
    )
}

/// The group `id`, in which the simulator offers the arms `parts` of `copy`.
fn arms_of(id: u64, copy: Option<&str>, parts: &[&str]) -> EndpointGroupOffer {
    EndpointGroupOffer {
        id,
        copy: copy.map(name),
        slots: BTreeMap::from([(name("arms"), parts.iter().copied().map(name).collect())]),
    }
}

#[tokio::test]
async fn a_link_to_a_part_waits_until_the_robot_of_the_part_is_offered() {
    let (world, authority) = robot();
    let navigator = writer("navigator");
    let alpha_left = arm("alpha.left");
    authority
        .link(&alpha_left, &navigator, WHILE_LINKED)
        .await
        .unwrap();
    assert_eq!(authority.device_up("simulation", &[]).await, []);
    authority
        .offer("simulation", arms_of(1, Some("beta"), &["left"]))
        .await;
    assert_eq!(authority.standing(&alpha_left), Standing::Waiting);
    assert_eq!(authority.state(&alpha_left).await.turn, None);

    let alpha = arms_of(2, Some("alpha"), &["left"]);
    assert_eq!(authority.offer("simulation", alpha.clone()).await, []);
    assert_eq!(authority.standing(&alpha_left), Standing::Offered);
    let turn = authority.state(&alpha_left).await.turn_id();
    assert!(world.gate(&alpha_left).take(turn).is_some());

    assert_eq!(authority.offer("simulation", alpha).await, []);
    assert_eq!(
        authority.state(&alpha_left).await.turn_id(),
        turn,
        "an offer that is repeated changes nothing"
    );
}

#[tokio::test]
async fn a_part_that_an_offered_robot_lacks_is_missing() {
    let (_world, authority) = robot();
    authority
        .offer("simulation", arms_of(1, Some("alpha"), &["left", "right"]))
        .await;
    authority
        .offer("simulation", arms_of(2, None, &["left"]))
        .await;
    let missing = arm("alpha.middle");
    let standing = authority.standing(&missing);
    assert_eq!(
        standing,
        Standing::Missing {
            offered: vec![name("left"), name("right")]
        }
    );
    assert_eq!(authority.standing(&arm("left")), Standing::Offered);
    assert_eq!(
        authority.standing(&arm("right")),
        Standing::Missing {
            offered: vec![name("left")]
        }
    );

    authority
        .link(&missing, &writer("headset"), ON_DEMAND)
        .await
        .unwrap();
    let refused = refusal(authority.acquire(&missing, &writer("headset"), 1).await);
    assert_eq!(Some(refused), standing.why_not_ready(&missing));
}

#[tokio::test]
async fn a_robot_that_leaves_ends_its_own_turns_and_gets_its_links_again() {
    let (_world, authority) = robot();
    let (of_alpha, of_beta) = (arm("alpha.left"), arm("beta.left"));
    for (endpoint, name) in [(&of_alpha, "for_alpha"), (&of_beta, "for_beta")] {
        authority
            .link(endpoint, &writer(name), WHILE_LINKED)
            .await
            .unwrap();
    }
    let alpha = |id| arms_of(id, Some("alpha"), &["left"]);
    authority.offer("simulation", alpha(1)).await;
    authority
        .offer("simulation", arms_of(2, Some("beta"), &["left"]))
        .await;
    let before = authority.state(&of_alpha).await;
    let other = authority.state(&of_beta).await;
    assert_eq!((before.group, other.group), (1, 2));

    authority
        .withdraw("simulation", Some(&name("alpha")), 1)
        .await;
    let withdrawn = authority.state(&of_alpha).await;
    assert_eq!(withdrawn.standing, Standing::Waiting);
    assert_eq!(withdrawn.turn, None);
    assert_eq!(authority.state(&of_beta).await, other);

    authority.offer("simulation", alpha(3)).await;
    let after = authority.state(&of_alpha).await;
    assert_eq!(after.group, 3);
    assert!(after.turn_id() > before.turn_id());

    authority
        .withdraw("simulation", Some(&name("alpha")), 1)
        .await;
    assert_eq!(
        authority.state(&of_alpha).await,
        after,
        "a late withdrawal of an earlier group changes nothing"
    );
    assert_eq!(authority.state(&of_beta).await, other);
}

#[tokio::test]
async fn a_robot_that_leaves_while_it_is_asked_about_a_writer_gives_no_turn() {
    let (world, authority) = robot();
    let left = arm("alpha.left");
    let navigator = writer("navigator");
    let alpha = |id| arms_of(id, Some("alpha"), &["left"]);
    authority.offer("simulation", alpha(1)).await;

    let asked = world.admission.write().await;
    let mut link = authority.link(&left, &navigator, WHILE_LINKED).boxed();
    assert!(link.as_mut().now_or_never().is_none());
    let copy = name("alpha");
    let mut leave = authority.withdraw("simulation", Some(&copy), 1).boxed();
    assert!(leave.as_mut().now_or_never().is_none());
    drop(asked);
    link.await.unwrap();
    leave.await;
    let left_alone = authority.state(&left).await;
    assert_eq!(left_alone.standing, Standing::Waiting);
    assert_eq!(left_alone.turn, None);

    assert_eq!(authority.offer("simulation", alpha(2)).await, []);
    let turn = authority.state(&left).await.turn;
    assert_eq!(turn.map(|turn| turn.writer), Some(navigator));
}

#[tokio::test]
async fn a_robot_that_comes_back_while_it_is_asked_about_a_writer_is_asked_again() {
    let (world, authority) = robot();
    let left = arm("alpha.left");
    let navigator = writer("navigator");
    let alpha = |id| arms_of(id, Some("alpha"), &["left"]);
    authority.offer("simulation", alpha(1)).await;

    let asked = world.admission.write().await;
    let mut link = authority.link(&left, &navigator, WHILE_LINKED).boxed();
    assert!(link.as_mut().now_or_never().is_none());
    assert_eq!(authority.offer("simulation", alpha(2)).await, []);
    let mut asked_again = world.admission.write().boxed();
    assert!(asked_again.as_mut().now_or_never().is_none());
    drop(asked);
    assert!(
        link.as_mut().now_or_never().is_none(),
        "the first robot takes the writer, and the second one has not answered"
    );
    world
        .refusals
        .lock()
        .unwrap()
        .insert("simulation".to_owned(), "another robot".to_owned());
    drop(asked_again.await);
    assert_eq!(link.await, Err("another robot".to_owned()));
    assert_eq!(authority.state(&left).await.turn, None);
}

#[tokio::test]
async fn a_waiting_writer_gets_no_turn_from_the_answer_of_an_earlier_robot() {
    let (world, authority) = robot();
    let left = arm("alpha.left");
    let navigator = writer("navigator");
    let alpha = |id| arms_of(id, Some("alpha"), &["left"]);
    authority
        .link(&left, &navigator, WHILE_LINKED)
        .await
        .unwrap();

    let asked = world.admission.write().await;
    let mut first = authority.offer("simulation", alpha(1)).boxed();
    assert!(first.as_mut().now_or_never().is_none());
    let mut second = authority.offer("simulation", alpha(2)).boxed();
    assert!(second.as_mut().now_or_never().is_none());
    let mut asked_again = world.admission.write().boxed();
    assert!(asked_again.as_mut().now_or_never().is_none());
    drop(asked);
    assert_eq!(first.await, [], "the first robot takes the writer");
    assert!(second.as_mut().now_or_never().is_none());
    assert_eq!(world.told_writers().into_iter().flatten().next(), None);

    world
        .refusals
        .lock()
        .unwrap()
        .insert("simulation".to_owned(), "another robot".to_owned());
    drop(asked_again.await);
    let refused = second.await;
    assert_eq!(
        refused
            .iter()
            .map(|link| link.reason.as_str())
            .collect::<Vec<_>>(),
        ["another robot"]
    );
    assert_eq!(world.told_writers().into_iter().flatten().next(), None);
}

#[tokio::test]
async fn the_end_of_a_process_withdraws_what_it_offered() {
    let (_world, authority) = robot();
    let left = arm("alpha.left");
    authority
        .link(&left, &writer("navigator"), WHILE_LINKED)
        .await
        .unwrap();
    let alpha = || arms_of(1, Some("alpha"), &["left"]);
    authority.offer("simulation", alpha()).await;
    let before = authority.state(&left).await.turn_id();
    authority.device_down("simulation").await;
    assert_eq!(authority.standing(&left), Standing::Waiting);
    assert_eq!(authority.state(&left).await.turn, None);

    assert_eq!(authority.offer("simulation", alpha()).await, []);
    assert!(
        authority.state(&left).await.turn_id() > before,
        "the next process counts its groups from 1 again"
    );
}

// ─── turns on demand ────────────────────────────────────────────────────

#[tokio::test]
async fn on_demand_writers_take_turns_and_the_second_is_refused_at_once() {
    let (world, authority) = running_robot().await;
    let (headset, console) = (writer("headset"), writer("console"));
    for name in [&headset, &console] {
        authority.link(&base(), name, ON_DEMAND).await.unwrap();
    }
    let mut last = None;
    for attempt in (1..=9).step_by(2) {
        for (mine, other) in [(&headset, &console), (&console, &headset)] {
            let attempt = if mine == &headset {
                attempt
            } else {
                attempt + 1
            };
            let turn = granted(&authority.acquire(&base(), mine, attempt).await);
            assert!(Some(turn) > last);
            assert!(world.gate(&base()).take(Some(turn)).is_some());
            assert_eq!(
                authority.acquire(&base(), other, attempt).await,
                WriteAcquireResponse::Held(mine.clone())
            );
            authority.release(&base(), mine, attempt).await.unwrap();
            assert!(world.gate(&base()).take(Some(turn)).is_none());
            last = Some(turn);
        }
    }
}

#[tokio::test]
async fn a_repeated_attempt_gets_its_answer_again() {
    let (_world, authority) = running_robot().await;
    let headset = writer("headset");
    authority.link(&base(), &headset, ON_DEMAND).await.unwrap();
    let first = authority.acquire(&base(), &headset, 1).await;
    assert_eq!(authority.acquire(&base(), &headset, 1).await, first);

    let console = writer("console");
    authority.link(&base(), &console, ON_DEMAND).await.unwrap();
    let held = authority.acquire(&base(), &console, 1).await;
    authority.release(&base(), &headset, 1).await.unwrap();
    assert_eq!(authority.acquire(&base(), &console, 1).await, held);
    granted(&authority.acquire(&base(), &console, 2).await);
}

#[tokio::test]
async fn an_attempt_whose_turn_ended_is_refused_when_it_is_repeated() {
    let (_world, authority) = running_robot().await;
    let headset = writer("headset");
    authority.link(&base(), &headset, ON_DEMAND).await.unwrap();
    granted(&authority.acquire(&base(), &headset, 1).await);
    authority.free(&[base()]).await;
    authority.link(&base(), &headset, ON_DEMAND).await.unwrap();
    refusal(authority.acquire(&base(), &headset, 1).await);
    granted(&authority.acquire(&base(), &headset, 2).await);
}

#[tokio::test]
async fn an_attempt_whose_link_goes_while_the_device_takes_its_turn_is_refused() {
    let base = base();
    let (world, authority) = running_robot().await;
    let headset = writer("headset");
    authority.link(&base, &headset, ON_DEMAND).await.unwrap();
    let old = granted(&authority.acquire(&base, &headset, 1).await);
    let applying = world
        .gate(&base)
        .take(Some(old))
        .and_then(|turn| turn.try_apply())
        .expect("active");

    let mut acquire = authority.acquire(&base, &headset, 2).boxed();
    assert!(acquire.as_mut().now_or_never().is_none());
    let mut unlink = authority.unlink(&base, &headset).boxed();
    assert!(unlink.as_mut().now_or_never().is_none());
    drop(applying);
    refusal(acquire.await);
    unlink.await.unwrap();
    assert_eq!(holder(&authority).await, None);
    assert_eq!(world.gate(&base).writer(), None);
}

#[tokio::test]
async fn a_release_that_overtakes_its_acquire_leaves_nothing_behind() {
    let (_world, authority) = running_robot().await;
    let headset = writer("headset");
    authority.link(&base(), &headset, ON_DEMAND).await.unwrap();
    authority.release(&base(), &headset, 3).await.unwrap();
    for late in [1, 2, 3] {
        refusal(authority.acquire(&base(), &headset, late).await);
    }
    assert_eq!(holder(&authority).await, None);
    granted(&authority.acquire(&base(), &headset, 4).await);
}

#[tokio::test]
async fn a_delayed_release_ends_only_the_turn_it_names() {
    let (_world, authority) = running_robot().await;
    let headset = writer("headset");
    authority.link(&base(), &headset, ON_DEMAND).await.unwrap();
    granted(&authority.acquire(&base(), &headset, 1).await);
    let second = granted(&authority.acquire(&base(), &headset, 2).await);
    authority.release(&base(), &headset, 1).await.unwrap();
    assert_eq!(authority.state(&base()).await.turn_id(), Some(second));

    let console = writer("console");
    authority.link(&base(), &console, ON_DEMAND).await.unwrap();
    authority.release(&base(), &headset, 2).await.unwrap();
    granted(&authority.acquire(&base(), &console, 1).await);
    authority.release(&base(), &headset, 2).await.unwrap();
    assert_eq!(holder(&authority).await.as_deref(), Some("console"));
}

#[tokio::test]
async fn an_attempt_released_while_the_device_takes_its_turn_is_refused() {
    let base = base();
    let (world, authority) = running_robot().await;
    let (headset, console) = (writer("headset"), writer("console"));
    authority.link(&base, &headset, ON_DEMAND).await.unwrap();
    authority.link(&base, &console, ON_DEMAND).await.unwrap();
    let old = granted(&authority.acquire(&base, &headset, 1).await);
    let applying = world
        .gate(&base)
        .take(Some(old))
        .and_then(|turn| turn.try_apply())
        .expect("active");

    // The next attempt of the same process waits for the device to finish the
    // command of the turn before it.
    let mut acquire = authority.acquire(&base, &headset, 2).boxed();
    assert!(acquire.as_mut().now_or_never().is_none());
    let mut release = authority.release(&base, &headset, 2).boxed();
    assert!(release.as_mut().now_or_never().is_none());
    drop(applying);
    refusal(acquire.await);
    release.await.unwrap();
    assert_eq!(holder(&authority).await, None);
    assert_eq!(world.gate(&base).writer(), None);
}

#[tokio::test]
async fn a_release_and_the_next_turn_wait_for_the_command_that_is_being_applied() {
    let base = base();
    let (world, authority) = running_robot().await;
    let (headset, console) = (writer("headset"), writer("console"));
    authority.link(&base, &headset, ON_DEMAND).await.unwrap();
    authority.link(&base, &console, ON_DEMAND).await.unwrap();
    let old = granted(&authority.acquire(&base, &headset, 1).await);
    let command = world.gate(&base).take(Some(old)).expect("active");
    let applying = command.try_apply().expect("active");

    let mut release = authority.release(&base, &headset, 1).boxed();
    assert!(release.as_mut().now_or_never().is_none());
    let mut acquire = authority.acquire(&base, &console, 1).boxed();
    assert!(acquire.as_mut().now_or_never().is_none());
    assert!(command.try_apply().is_none());

    drop(applying);
    release.await.unwrap();
    let next = granted(&acquire.await);
    assert!(next > old);
    assert!(!command.is_active());
}

#[tokio::test]
async fn an_end_that_the_device_does_not_confirm_blocks_the_next_turn() {
    let (world, authority) = running_robot().await;
    let (headset, console) = (writer("headset"), writer("console"));
    authority.link(&base(), &headset, ON_DEMAND).await.unwrap();
    authority.link(&base(), &console, ON_DEMAND).await.unwrap();
    granted(&authority.acquire(&base(), &headset, 1).await);

    world.set_deaf("backbone", true);
    authority.release(&base(), &headset, 1).await.unwrap_err();
    let reason = refusal(authority.acquire(&base(), &console, 1).await);
    assert!(
        reason.contains("`backbone` did not confirm that the turn before this one ended"),
        "{reason}"
    );
    assert_eq!(holder(&authority).await, None);

    world.set_deaf("backbone", false);
    authority.release(&base(), &headset, 1).await.unwrap();
    let turn = granted(&authority.acquire(&base(), &console, 2).await);
    assert!(world.gate(&base()).take(Some(turn)).is_some());
}

#[tokio::test]
async fn an_end_during_an_install_is_told_to_the_device_before_a_query_hears_of_it() {
    let base = base();
    let (world, authority) = running_robot().await;
    let navigator = writer("navigator");
    authority
        .link(&base, &navigator, WHILE_LINKED)
        .await
        .unwrap();

    // The device hears that no consumer is reachable; the writer keeps its turn.
    authority.consumers_lost("cn-navigator");
    let held_back = world.installation.write().await;
    let mut settling = authority.keep_settled().boxed();
    assert!(settling.as_mut().now_or_never().is_none());
    let mut asked = authority.state(&base).boxed();
    assert!(asked.as_mut().now_or_never().is_none());
    let mut unlink = authority.unlink(&base, &navigator).boxed();
    assert!(unlink.as_mut().now_or_never().is_none());

    drop(held_back);
    assert!(settling.as_mut().now_or_never().is_none());
    let told = asked.await.turn.map(|turn| turn.writer);
    assert_eq!(told.as_ref(), Some(&navigator));
    assert_eq!(world.gate(&base).writer(), told);
    unlink.await.unwrap();
    assert_eq!(holder(&authority).await, None);
    assert_eq!(world.gate(&base).writer(), None);
}

#[tokio::test]
async fn a_writer_without_a_link_gets_none_unless_its_daemon_has_it() {
    let (world, authority) = running_robot().await;
    let headset = writer("headset");
    world.stand(&headset, ConsumerStanding::Gone);
    let reason = refusal(authority.acquire(&base(), &headset, 1).await);
    assert!(reason.contains("is not linked to"), "{reason}");
    world.stand(&headset, ConsumerStanding::Linked);
    granted(&authority.acquire(&base(), &headset, 2).await);
}

#[tokio::test]
async fn a_device_that_does_not_run_gives_no_turn() {
    let (_world, authority) = running_robot().await;
    let headset = writer("headset");
    authority.link(&base(), &headset, ON_DEMAND).await.unwrap();
    granted(&authority.acquire(&base(), &headset, 1).await);
    authority.device_down("backbone").await;
    assert_eq!(holder(&authority).await, None);
    let reason = refusal(authority.acquire(&base(), &headset, 2).await);
    assert_eq!(reason, "`backbone` does not run yet");
    authority.release(&base(), &headset, 1).await.unwrap();
}

// ─── the loss of a writer ───────────────────────────────────────────────

#[tokio::test]
async fn a_partition_keeps_the_turn_until_the_daemon_of_the_writer_answers() {
    let (world, authority) = running_robot().await;
    let (remote, console) = (writer("remote"), writer("console"));
    authority.link(&base(), &remote, ON_DEMAND).await.unwrap();
    authority.link(&base(), &console, ON_DEMAND).await.unwrap();
    granted(&authority.acquire(&base(), &remote, 1).await);

    world.cut_off(&remote);
    let reason = refusal(authority.acquire(&base(), &console, 1).await);
    assert!(reason.contains("`remote/base`"), "{reason}");
    assert!(
        reason.contains("peppy node free backbone/drive"),
        "{reason}"
    );
    authority.consumers_returned("cn-remote").await;
    assert_eq!(holder(&authority).await.as_deref(), Some("remote"));

    // The cut ends and the process runs: nothing changed.
    world.stand(&remote, ConsumerStanding::Linked);
    authority.consumers_returned("cn-remote").await;
    assert_eq!(holder(&authority).await.as_deref(), Some("remote"));

    // It ended behind a second cut.
    world.stand(&remote, ConsumerStanding::Gone);
    authority.consumers_returned("cn-remote").await;
    assert_eq!(holder(&authority).await, None);
    granted(&authority.acquire(&base(), &console, 2).await);
}

#[tokio::test]
async fn a_competing_acquire_finds_out_that_the_holder_is_gone() {
    let (world, authority) = running_robot().await;
    let (crashed, console) = (writer("crashed"), writer("console"));
    authority.link(&base(), &crashed, ON_DEMAND).await.unwrap();
    authority.link(&base(), &console, ON_DEMAND).await.unwrap();
    granted(&authority.acquire(&base(), &crashed, 1).await);
    world.stand(&crashed, ConsumerStanding::Gone);
    granted(&authority.acquire(&base(), &console, 1).await);
}

#[tokio::test]
async fn an_operator_frees_the_endpoint_of_a_writer_behind_a_cut() {
    let (world, authority) = running_robot().await;
    let (remote, console, idle) = (writer("remote"), writer("console"), writer("idle"));
    for name in [&remote, &console, &idle] {
        authority.link(&base(), name, ON_DEMAND).await.unwrap();
    }
    let old = granted(&authority.acquire(&base(), &remote, 7).await);
    world.cut_off(&remote);
    world.cut_off(&idle);

    let freed = authority.free(&[base()]).await;
    let freed: Vec<_> = freed
        .into_iter()
        .map(|freed| (freed.writer, freed.held))
        .collect();
    assert_eq!(freed, [(remote.clone(), true), (idle, false)]);
    assert!(world.gate(&base()).take(Some(old)).is_none());
    let turn = granted(&authority.acquire(&base(), &console, 1).await);

    // The old writer still runs. What it sends moves nothing, its late
    // release ends nothing, and after the cut it can ask again.
    assert!(world.gate(&base()).take(Some(old)).is_none());
    authority.release(&base(), &remote, 7).await.unwrap();
    assert_eq!(authority.state(&base()).await.turn_id(), Some(turn));
    refusal(authority.acquire(&base(), &remote, 7).await);
    world.stand(&remote, ConsumerStanding::Linked);
    assert_eq!(
        authority.acquire(&base(), &remote, 8).await,
        WriteAcquireResponse::Held(console)
    );
}

#[tokio::test]
async fn the_followers_hear_of_each_change_with_no_writer_between_two() {
    let (world, authority) = running_robot().await;
    let (headset, console) = (writer("headset"), writer("console"));
    authority.link(&base(), &headset, ON_DEMAND).await.unwrap();
    authority.link(&base(), &console, ON_DEMAND).await.unwrap();
    authority.acquire(&base(), &headset, 1).await;
    authority.release(&base(), &headset, 1).await.unwrap();
    authority.acquire(&base(), &console, 1).await;
    authority.unlink(&base(), &console).await.unwrap();
    let name = |name: &str| Some(name.to_owned());
    assert_eq!(
        world.told_writers(),
        [None, name("headset"), None, name("console"), None],
        "the first change is the first link"
    );
    let sequences: Vec<_> = world
        .told
        .lock()
        .unwrap()
        .iter()
        .map(|(_, state)| state.sequence)
        .collect();
    assert!(sequences.is_sorted_by(|a, b| a < b), "{sequences:?}");
}

#[tokio::test(start_paused = true)]
async fn a_restart_invalidates_delayed_commands_and_a_reader_follows_the_new_turn() {
    let (world, old) = running_robot().await;
    let writer = writer("headset");
    old.link(&base(), &writer, ON_DEMAND).await.unwrap();
    let first = granted(&old.acquire(&base(), &writer, 1).await);
    old.release(&base(), &writer, 1).await.unwrap();
    let second = granted(&old.acquire(&base(), &writer, 2).await);
    let delayed = old.state(&base()).await;
    let gate = world.gate(&base());
    let buffered = gate.take(Some(second)).unwrap();
    let line = Line::new(&world, &old);
    let (news, _tell) = line.news(&base());
    let reader = WriteFollow::start(base(), Arc::new(Daemon(Arc::clone(&line))), news);
    assert!(reader.wait_asked().await);
    assert!(reader.takes(second).await);

    let new = Arc::new(WriteAuthority::new(
        WriteEpoch(EPOCH.0 + 1),
        Ports(Arc::clone(&world)),
    ));
    *line.authority.lock().unwrap() = Arc::clone(&new);
    new.device_up("backbone", &[base()]).await;
    new.link(&base(), &writer, ON_DEMAND).await.unwrap();
    let current = granted(&new.acquire(&base(), &writer, 1).await);

    assert!(first < second && second < current);
    assert!(gate.take(Some(second)).is_none());
    assert!(buffered.try_apply().is_none());
    assert!(gate.take(Some(current)).unwrap().try_apply().is_some());
    assert!(reader.takes(current).await);
    assert!(!gate.install(delayed.clone()).await);
    reader.learn(delayed);
    assert!(!reader.takes(second).await);
    assert!(reader.takes(current).await);
}

#[tokio::test(start_paused = true)]
async fn a_live_daemon_with_a_lower_range_replaces_the_readers_and_writers_state() {
    let (world, old) = running_robot().await;
    let headset = Commander::linked(&world, &old, "headset").await;
    let previous = headset.acquire().await;
    let line = Line::new(&world, &old);
    let (news, tell) = line.news(&base());
    let reader = WriteFollow::start(base(), Arc::new(Daemon(Arc::clone(&line))), news);
    assert!(reader.wait_asked().await);
    assert!(reader.is_active(previous.turn()));

    let replacement = Arc::new(WriteAuthority::new(
        WriteEpoch(EPOCH.0 - 1),
        Ports(Arc::default()),
    ));
    replacement.device_up("backbone", &[base()]).await;
    replacement
        .link(&base(), &writer("headset"), ON_DEMAND)
        .await
        .unwrap();
    *headset.line.authority.lock().unwrap() = Arc::clone(&replacement);
    *line.authority.lock().unwrap() = replacement;
    let first = headset.acquire().await;
    assert!(first.turn() < previous.turn());
    assert!(first.is_active());
    assert!(!previous.is_active());

    let mut turn = reader.turn();
    tell.send(News::DaemonPresent).unwrap();
    turn.changed().await.unwrap();
    assert!(reader.is_active(first.turn()));
    let asked = line.states_asked.load(Ordering::Relaxed);
    assert!(!reader.takes(previous.turn()).await);
    assert!(!reader.takes(previous.turn()).await);
    assert_eq!(line.states_asked.load(Ordering::Relaxed), asked + 1);
    first.release().await;
    let next = headset.acquire().await;
    assert!(reader.takes(next.turn()).await);
}

// ─── writers and readers ────────────────────────────────────────────────

/// The daemon of the device as a writer or a reader reaches it.
struct Line {
    world: Arc<World>,
    authority: Mutex<Authority>,
    /// Whether the calls reach the daemon.
    connected: watch::Sender<bool>,
    /// How many of the next replies are lost after the daemon ran the call.
    lost_replies: AtomicUsize,
    states_asked: AtomicUsize,
}

impl Line {
    fn new(world: &Arc<World>, authority: &Authority) -> Arc<Self> {
        Arc::new(Self {
            world: Arc::clone(world),
            authority: Mutex::new(Arc::clone(authority)),
            connected: watch::Sender::new(true),
            lost_replies: AtomicUsize::new(0),
            states_asked: AtomicUsize::new(0),
        })
    }

    fn call<T: Send + 'static>(
        self: &Arc<Self>,
        run: impl FnOnce(Authority) -> BoxFuture<'static, T> + Send + 'static,
    ) -> BoxFuture<'static, PeppyResult<T>> {
        let line = Arc::clone(self);
        Box::pin(async move {
            let no_reply = || Error::ServiceTimeout {
                instance_id: None,
                service_name: "write".to_owned(),
            };
            if !*line.connected.borrow() {
                return Err(no_reply());
            }
            let authority = Arc::clone(&line.authority.lock().unwrap());
            let answer = run(authority).await;
            let lost = line
                .lost_replies
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                    left.checked_sub(1)
                });
            if lost.is_ok() {
                return Err(no_reply());
            }
            Ok(answer)
        })
    }

    /// The news about `endpoint` that this line hears, and the sender that
    /// tells it that the daemon came back.
    fn news(&self, endpoint: &ContractEndpoint) -> (LineNews, mpsc::UnboundedSender<News>) {
        let (tell, heard) = mpsc::unbounded_channel();
        self.world
            .followers
            .lock()
            .unwrap()
            .push((endpoint.clone(), tell.clone()));
        let news = LineNews {
            heard,
            connected: self.connected.subscribe(),
        };
        (news, tell)
    }
}

struct Daemon(Arc<Line>);

impl DeviceDaemon for Daemon {
    fn acquire(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        attempt: u64,
    ) -> BoxFuture<'static, PeppyResult<WriteAcquireResponse>> {
        let (endpoint, writer) = (endpoint.clone(), writer.clone());
        self.0.call(move |authority| {
            Box::pin(async move { authority.acquire(&endpoint, &writer, attempt).await })
        })
    }

    fn release(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        attempt: u64,
    ) -> BoxFuture<'static, PeppyResult<()>> {
        let (endpoint, writer) = (endpoint.clone(), writer.clone());
        let released = self.0.call(move |authority| {
            Box::pin(async move { authority.release(&endpoint, &writer, attempt).await })
        });
        Box::pin(async move {
            released.await?.map_err(|reason| Error::WriteAccessRefused {
                endpoint: String::new(),
                reason,
            })
        })
    }

    fn state(&self, endpoint: &ContractEndpoint) -> BoxFuture<'static, PeppyResult<EndpointState>> {
        let endpoint = endpoint.clone();
        self.0.states_asked.fetch_add(1, Ordering::Relaxed);
        self.0
            .call(move |authority| Box::pin(async move { authority.state(&endpoint).await }))
    }
}

struct LineNews {
    heard: mpsc::UnboundedReceiver<News>,
    connected: watch::Receiver<bool>,
}

impl EndpointNews for LineNews {
    /// A change that is told behind a cut is lost.
    async fn next(&mut self) -> Option<News> {
        loop {
            let news = self.heard.recv().await?;
            if *self.connected.borrow() {
                return Some(news);
            }
        }
    }
}

struct Commander {
    line: Arc<Line>,
    endpoint: EndpointWriter,
    tell: mpsc::UnboundedSender<News>,
}

impl Commander {
    async fn linked(world: &Arc<World>, authority: &Authority, name: &str) -> Self {
        authority
            .link(&base(), &writer(name), ON_DEMAND)
            .await
            .unwrap();
        let line = Line::new(world, authority);
        let (news, tell) = line.news(&base());
        let daemon: Arc<dyn DeviceDaemon> = Arc::new(Daemon(Arc::clone(&line)));
        let follow = WriteFollow::start(base(), Arc::clone(&daemon), news);
        assert!(follow.wait_asked().await);
        Self {
            line,
            endpoint: EndpointWriter::new(
                writer(name),
                follow,
                daemon,
                Arc::default(),
                CancellationToken::new(),
            ),
            tell,
        }
    }

    async fn acquire(&self) -> WriteGrant {
        self.endpoint.acquire().await.expect("granted")
    }
}

#[tokio::test(start_paused = true)]
async fn a_grant_works_from_its_answer_to_its_release() {
    let (world, authority) = running_robot().await;
    let headset = Commander::linked(&world, &authority, "headset").await;
    let console = Commander::linked(&world, &authority, "console").await;
    let grant = headset.acquire().await;
    assert!(grant.is_active());
    assert!(world.gate(&base()).take(Some(grant.turn())).is_some());
    match console.endpoint.acquire().await {
        Err(Error::WriteAccessHeld { holder, .. }) => assert_eq!(*holder, writer("headset")),
        other => panic!("not held: {other:?}"),
    }
    grant.release().await;
    assert!(console.acquire().await.is_active());
}

#[tokio::test(start_paused = true)]
async fn a_lost_acquire_reply_is_asked_for_again_under_the_same_attempt() {
    let (world, authority) = running_robot().await;
    let headset = Commander::linked(&world, &authority, "headset").await;
    headset.line.lost_replies.store(1, Ordering::Relaxed);
    let grant = headset.acquire().await;
    assert!(world.gate(&base()).take(Some(grant.turn())).is_some());
}

#[tokio::test(start_paused = true)]
async fn an_acquire_whose_replies_are_all_lost_is_released_in_the_background() {
    let (world, authority) = running_robot().await;
    let headset = Commander::linked(&world, &authority, "headset").await;
    headset
        .line
        .lost_replies
        .store(ACQUIRES_AND_ONE_RELEASE, Ordering::Relaxed);
    headset.endpoint.acquire().await.unwrap_err();
    let mut writers = world.gate(&base()).watch();
    writers.wait_for(Option::is_none).await.unwrap();
    assert!(headset.acquire().await.is_active());
}

/// Two tries of an acquire, and the first release that follows.
const ACQUIRES_AND_ONE_RELEASE: usize = 3;

#[tokio::test(start_paused = true)]
async fn an_acquire_that_is_dropped_before_its_answer_lets_go() {
    let (world, authority) = running_robot().await;
    let headset = Commander::linked(&world, &authority, "headset").await;
    let console = Commander::linked(&world, &authority, "console").await;
    let first = console.acquire().await;
    let applying = world
        .gate(&base())
        .take(Some(first.turn()))
        .and_then(|turn| turn.try_apply())
        .expect("active");
    // The answer waits for the command that the device still applies.
    drop(first);
    let mut acquire = headset.endpoint.acquire().boxed();
    let mut writers = world.gate(&base()).watch();
    writers.wait_for(Option::is_none).await.unwrap();
    assert!(acquire.as_mut().now_or_never().is_none());
    drop(acquire);
    drop(applying);
    let grant = loop {
        match console.endpoint.acquire().await {
            Ok(grant) => break grant,
            Err(Error::WriteAccessHeld { .. }) => tokio::task::yield_now().await,
            Err(other) => panic!("{other}"),
        }
    };
    assert_eq!(holder(&authority).await.as_deref(), Some("console"));
    assert!(grant.is_active());
}

#[tokio::test(start_paused = true)]
async fn a_lost_release_is_sent_until_it_is_confirmed() {
    let (world, authority) = running_robot().await;
    let headset = Commander::linked(&world, &authority, "headset").await;
    let grant = headset.acquire().await;
    headset.line.connected.send_replace(false);
    let mut release = grant.release().boxed();
    assert!(release.as_mut().now_or_never().is_none());
    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    assert_eq!(holder(&authority).await.as_deref(), Some("headset"));
    headset.line.connected.send_replace(true);
    release.await;
    assert_eq!(holder(&authority).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_writer_learns_that_an_operator_ended_its_grant() {
    let (world, authority) = running_robot().await;
    let headset = Commander::linked(&world, &authority, "headset").await;
    let grant = headset.acquire().await;
    let mut ended = grant.ended().boxed();
    assert!(ended.as_mut().now_or_never().is_none());
    authority.free(&[base()]).await;
    ended.await;
    assert!(!grant.is_active());
}

#[tokio::test(start_paused = true)]
async fn a_writer_behind_a_cut_learns_of_the_end_when_the_cut_ends() {
    let (world, authority) = running_robot().await;
    let headset = Commander::linked(&world, &authority, "headset").await;
    let grant = headset.acquire().await;
    headset.line.connected.send_replace(false);
    world.cut_off(&writer("headset"));
    authority.free(&[base()]).await;
    assert!(world.gate(&base()).take(Some(grant.turn())).is_none());
    assert!(grant.is_active(), "it cannot know behind the cut");

    headset.line.connected.send_replace(true);
    headset.tell.send(News::DaemonPresent).unwrap();
    grant.ended().await;
    assert!(!grant.is_active());
}

#[tokio::test(start_paused = true)]
async fn a_reader_takes_the_commands_of_the_active_turn_alone() {
    let (world, authority) = running_robot().await;
    let headset = Commander::linked(&world, &authority, "headset").await;
    let console = Commander::linked(&world, &authority, "console").await;
    let line = Line::new(&world, &authority);
    let (news, _tell) = line.news(&base());
    let reader = WriteFollow::start(base(), Arc::new(Daemon(Arc::clone(&line))), news);
    assert!(reader.wait_asked().await);

    // A reader can join after a restart, before the first grant.
    let delayed = TurnId::new(EPOCH.base() - 1).unwrap();
    let asked = line.states_asked.load(Ordering::Relaxed);
    assert!(!reader.takes(delayed).await);
    assert!(!reader.takes(delayed).await);
    assert_eq!(line.states_asked.load(Ordering::Relaxed), asked + 1);

    // Every notice is lost, so each new turn is asked for.
    line.connected.send_replace(false);
    let first = headset.acquire().await;
    let old = first.turn();
    line.connected.send_replace(true);
    assert!(reader.takes(old).await);
    let asked = line.states_asked.load(Ordering::Relaxed);
    assert!(reader.takes(old).await);
    assert_eq!(line.states_asked.load(Ordering::Relaxed), asked);

    first.release().await;
    let second = console.acquire().await;
    assert!(reader.takes(second.turn()).await);
    assert!(!reader.takes(old).await);

    // A turn that the daemon never gave is asked for once.
    let unknown = TurnId::new(second.turn().get() + 50).unwrap();
    let asked = line.states_asked.load(Ordering::Relaxed);
    assert!(!reader.takes(unknown).await);
    assert!(!reader.takes(unknown).await);
    assert_eq!(line.states_asked.load(Ordering::Relaxed), asked + 1);
    assert!(reader.takes(second.turn()).await);
}

#[tokio::test(start_paused = true)]
async fn a_reader_drops_an_unknown_turn_while_the_daemon_does_not_answer() {
    let (world, authority) = running_robot().await;
    let headset = Commander::linked(&world, &authority, "headset").await;
    let line = Line::new(&world, &authority);
    let (news, tell) = line.news(&base());
    let reader = WriteFollow::start(base(), Arc::new(Daemon(Arc::clone(&line))), news);
    assert!(reader.wait_asked().await);
    line.connected.send_replace(false);
    let grant = headset.acquire().await;
    assert!(!reader.takes(grant.turn()).await);

    line.connected.send_replace(true);
    let mut turn = reader.turn();
    tell.send(News::DaemonPresent).unwrap();
    turn.wait_for(Option::is_some).await.unwrap();
    assert!(reader.takes(grant.turn()).await);
}

#[tokio::test(start_paused = true)]
async fn a_late_notice_of_an_earlier_daemon_does_not_replace_the_state() {
    let (world, authority) = running_robot().await;
    let headset = Commander::linked(&world, &authority, "headset").await;
    let grant = headset.acquire().await;
    let stale = EndpointState {
        epoch: EPOCH.base() - 500,
        sequence: 900,
        group: 0,
        standing: Standing::Offered,
        linked: true,
        turn: None,
    };
    let asked = headset.line.states_asked.load(Ordering::Relaxed);
    headset.tell.send(News::Changed(Box::new(stale))).unwrap();
    while headset.line.states_asked.load(Ordering::Relaxed) == asked {
        tokio::task::yield_now().await;
    }
    assert!(grant.is_active());
}

/// The answer to a call and a notice of the daemon come on two threads.
#[tokio::test(start_paused = true)]
async fn of_two_states_that_come_at_once_the_later_one_gives_the_turn() {
    const ROUNDS: u64 = 30_000;
    let (world, authority) = running_robot().await;
    let line = Line::new(&world, &authority);
    let (news, _tell) = line.news(&base());
    let follow = WriteFollow::start(base(), Arc::new(Daemon(line)), news);
    assert!(follow.wait_asked().await);
    let state = |sequence, turn| EndpointState {
        epoch: EPOCH.base() + 1,
        sequence,
        group: 0,
        standing: Standing::Offered,
        linked: true,
        turn,
    };
    let turn_of = |round| WriteTurn {
        id: TurnId::new(round + 1).unwrap(),
        writer: writer("headset"),
        access: WriteAccess::OnDemand,
    };
    let together = Barrier::new(2);
    std::thread::scope(|threads| {
        threads.spawn(|| {
            for round in 0..ROUNDS {
                together.wait();
                follow.learn(state(2 * round, None));
                together.wait();
            }
        });
        let turn = follow.turn();
        let mut lost = 0;
        for round in 0..ROUNDS {
            together.wait();
            follow.learn(state(2 * round + 1, Some(turn_of(round))));
            together.wait();
            lost += usize::from(*turn.borrow() != Some(turn_of(round)));
        }
        assert_eq!(lost, 0, "turns replaced by the state before them");
    });
}

#[tokio::test(start_paused = true)]
async fn a_follower_makes_up_for_a_lost_notice_without_a_command() {
    let (world, authority) = running_robot().await;
    let line = Line::new(&world, &authority);
    let (news, _tell) = line.news(&base());
    let reader = WriteFollow::start(base(), Arc::new(Daemon(Arc::clone(&line))), news);
    assert!(reader.wait_asked().await);
    line.connected.send_replace(false);
    authority
        .link(&base(), &writer("navigator"), WHILE_LINKED)
        .await
        .unwrap();
    tokio::task::yield_now().await;
    line.connected.send_replace(true);
    let mut turn = reader.turn();
    let turn = turn.wait_for(Option::is_some).await.unwrap();
    assert_eq!(
        turn.as_ref().map(|turn| turn.writer.clone()),
        Some(writer("navigator"))
    );
}
