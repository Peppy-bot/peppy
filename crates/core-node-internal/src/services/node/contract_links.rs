//! The contract links of the instances that this daemon runs.
//!
//! The daemon has two parts in them:
//!
//! - It is the authority on the endpoints of its devices, the instances that
//!   implement a contract: it knows which endpoints they offer, holds the links
//!   of the consumers, on this machine and on the others, and gives one writer
//!   at a time the turn to write.
//! - It knows the processes of its consumers and the endpoints each of them is
//!   bound to. It links a reader as soon as its process runs, because the setup
//!   of a consumer may wait for a device that works only while something is
//!   linked to it, and a writer after its ready signal, because the device may
//!   refuse one. Both follow each live change, and lose their links once the
//!   process ended. It alone can say whether a process of its own still runs, so
//!   the daemon of a device takes a consumer on another machine for gone only
//!   when this daemon says so.
//!
//! Each part watches the daemons that it deals with on other machines. One that
//! is reachable again says which of its consumers are gone, and is asked for the
//! links that it did not answer about; one that started again is asked for every
//! link to its devices. A consumer whose daemon cannot be reached counts for no
//! device.

mod epoch;
mod listen;
mod processes;

pub use epoch::check_write_epoch;
pub(crate) use listen::{
    ContractLinkListener, answer_acquire, answer_consumer_linked, answer_free, answer_link,
    answer_offer, answer_release, answer_state, answer_unlink, answer_withdraw,
};

use config::node::{ImplementsEntry, NodeConfig, WriteAccess, device_slots};
use config::runtime::{BoundProducers, EndpointRef, Name, ProducerRef, SlotBindings};
use config::write_access::{
    ConsumerRef, ContractEndpoint, ContractKey, EndpointState, LinkAccess, ProcessId, Standing,
    WriterRef,
};
use core_node_api::UnreadyLink;
use core_node_api::encoding::{
    ConsumerLinkedRequest, ContractLinkRequest, ContractUnlinkRequest, EndpointStateRequest,
};
use futures::future::join_all;
use node_stack::NodeStack;
use parking_lot::Mutex;
use peppylib::core_node::transport::poll;
use peppylib::messaging::SenderTarget;
use peppylib::write_access::{
    ConsumerStanding, DeviceCalls, EndpointGroupOffer, Freed, ProcessCounter, RefusedLink,
    StateNews, WriteAuthority, WritePorts,
};
use peppylib::{
    CoreNodePresence, CoreNodePresenceMessenger, LivelinessEvent, MessengerHandle, PeppyError,
};
use processes::{LocalProcesses, slots_of};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, OnceCell};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// How long the daemon of a consumer may take to say whether its process runs,
/// and the daemon of a device to say whether an endpoint is offered. Short: the
/// writer that waits for the first answer gives up on its own daemon call after a
/// few seconds.
const STANDING_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the daemon of a device may take to link a consumer: for a writer, it
/// asks the device, installs the turn, and first asks after each writer in the
/// way.
const LINK_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the daemon of a device may take to end the link of a consumer.
const UNLINK_TIMEOUT: Duration = Duration::from_secs(3);

/// The wait before a daemon that is reachable again and did not answer is asked
/// again: it is reachable before it answers.
const ASK_AGAIN: Duration = Duration::from_secs(1);

/// One link of a contract slot of an instance of this daemon.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ContractLink {
    endpoint: ContractEndpoint,
    consumer: ConsumerRef,
}

/// Why a link was not made.
enum LinkFailure {
    /// The device does not take the writer, or the consumer does not have the
    /// link any more.
    Refused(String),
    /// The daemon of the device did not answer, so the link may exist.
    Unanswered(String),
}

/// What a watched daemon has to be asked, and whether it can be asked now.
#[derive(Debug, Default)]
struct Questions {
    /// The starts of the daemon that are reachable: a new one can appear before
    /// the one that it replaces is gone.
    present: BTreeSet<String>,
    /// The start that appeared last.
    last: Option<String>,
    /// Whether an answer is missing.
    open: bool,
}

/// What a change of the presence of a daemon says about it.
#[derive(Debug, PartialEq, Eq)]
enum Heard {
    /// The daemon started since it was heard last, and holds no link that was
    /// made at an earlier start.
    NewStart,
    /// None of its starts is reachable any more.
    Lost,
    Nothing,
}

impl Questions {
    fn hear(&mut self, event: LivelinessEvent<CoreNodePresence>) -> Heard {
        match event {
            LivelinessEvent::Alive(daemon) => {
                self.open = true;
                self.present.insert(daemon.instance_id.clone());
                if self.last.replace(daemon.instance_id.clone()) == Some(daemon.instance_id) {
                    Heard::Nothing
                } else {
                    Heard::NewStart
                }
            }
            LivelinessEvent::Gone(daemon) => {
                let was_present = self.present.remove(&daemon.instance_id);
                if was_present && self.present.is_empty() {
                    Heard::Lost
                } else {
                    Heard::Nothing
                }
            }
        }
    }

    fn are_due(&self) -> bool {
        self.open && !self.present.is_empty()
    }
}

/// The daemon of another machine whose presence is watched.
#[derive(Debug, Default)]
struct WatchedDaemon {
    /// Makes the watch ask the daemon again.
    ask: Notify,
    /// Whether the daemon left and did not come back.
    is_lost: AtomicBool,
}

/// See the module documentation.
#[derive(Debug)]
pub(crate) struct ContractLinkCoordinator {
    messenger: MessengerHandle,
    node_stack: Arc<NodeStack>,
    /// This boot of the daemon, the sender of its calls.
    daemon: ProducerRef,
    authority: WriteAuthority<DaemonPorts>,
    processes: Arc<LocalProcesses>,
    process_counter: ProcessCounter,
    /// The machines whose daemons are watched, because a consumer of theirs is
    /// linked to a device of this one, or a consumer of this one to a device of
    /// theirs.
    watched: Mutex<BTreeMap<String, Arc<WatchedDaemon>>>,
    shutdown_token: CancellationToken,
}

impl ContractLinkCoordinator {
    pub(crate) fn new(
        node_stack: Arc<NodeStack>,
        messenger: MessengerHandle,
        daemon: ProducerRef,
        shutdown_token: CancellationToken,
        peppy_dirs: &daemon_config::consts::PeppyDirs,
    ) -> std::io::Result<Self> {
        let epoch = epoch::reserve(peppy_dirs)?;
        let processes = Arc::<LocalProcesses>::default();
        let ports = DaemonPorts {
            node_stack: Arc::clone(&node_stack),
            messenger: messenger.clone(),
            daemon: daemon.clone(),
            calls: DeviceCalls::new(messenger.clone(), daemon.clone()),
            processes: Arc::clone(&processes),
            news: OnceCell::new(),
        };
        Ok(Self {
            messenger,
            node_stack,
            daemon,
            authority: WriteAuthority::new(epoch, ports),
            processes,
            process_counter: ProcessCounter::new(epoch),
            watched: Mutex::default(),
            shutdown_token,
        })
    }

    /// Declares the publisher of the changes of this daemon's endpoints.
    pub(crate) async fn declare_news(&self) -> peppylib::PeppyResult<()> {
        self.authority.ports().news().await.map(|_| ())
    }

    /// Tells the devices of this daemon whether something is linked to them,
    /// until the daemon shuts down.
    pub(crate) async fn keep_devices_told(&self) {
        tokio::select! {
            () = self.shutdown_token.cancelled() => {}
            () = self.authority.keep_settled() => {}
        }
    }

    /// The number of the next process of an instance of `node`, which its boot
    /// config carries: uncounted for a node without a contract slot.
    pub(crate) fn count_process(&self, node: &NodeConfig) -> Option<ProcessId> {
        if slots_of(node).is_empty() {
            Some(ProcessId::default())
        } else {
            self.process_counter.next()
        }
    }

    /// Records the process `process` of `instance_id`, which was just spawned
    /// with `bindings`, and links its readers. The process may acquire a device
    /// before [`Self::link_writers`] linked it there: the daemon of the device
    /// asks this one, which answers from this record.
    pub(crate) fn process_started(
        self: &Arc<Self>,
        instance_id: &str,
        process: ProcessId,
        node: &NodeConfig,
        bindings: &SlotBindings,
    ) {
        self.processes.start(instance_id, process, slots_of(node));
        for (link, access) in self.links_to_make(instance_id, bindings) {
            self.processes.link(&link);
            if access == LinkAccess::Read {
                self.make_reader_link(&link);
            }
        }
    }

    /// Links each writer slot of the process of `instance_id` to each endpoint
    /// that `bindings` gives it. Answers one line per link that was not made. A
    /// process that does not `need_all` its links runs on without them, so a link
    /// that the daemon of the device left unanswered is asked for again.
    pub(crate) async fn link_writers(
        self: &Arc<Self>,
        instance_id: &str,
        bindings: &SlotBindings,
        needs_all: bool,
    ) -> Vec<String> {
        let writers = self
            .links_to_make(instance_id, bindings)
            .filter_map(|(link, access)| Some((link, access.write()?)));
        join_all(writers.map(async |(link, access)| {
            let reason = match self.link_writer(&link, access).await.err()? {
                LinkFailure::Unanswered(reason) if !needs_all => {
                    self.ask_again_for(&link);
                    format!("{reason}. The link is made once the daemon of the device answers")
                }
                failure => self.give_up(&link, failure).await,
            };
            Some(refused_line(&link.consumer, &link.endpoint, &reason))
        }))
        .await
        .into_iter()
        .flatten()
        .collect()
    }

    /// Keeps `link` until the daemon of its device, which is asked for it in the
    /// background, answers.
    fn ask_again_for(self: &Arc<Self>, link: &ContractLink) {
        self.processes.keep_unanswered(link);
        self.watch_daemon_of(&link.endpoint.device().core_node)
            .ask
            .notify_one();
    }

    /// The process of `instance_id`, an instance of `node`, finished its setup
    /// and offers its slots of one endpoint: each link that waited for one of
    /// them is made. Answers one line per writer that it does not take, whose
    /// link is removed.
    pub(crate) async fn device_running(&self, instance_id: &str, node: &NodeConfig) -> Vec<String> {
        let endpoints: Vec<ContractEndpoint> = node
            .manifest
            .implements
            .iter()
            .filter(|slot| !slot.has_members())
            .map(|slot| {
                self.endpoint_of(
                    instance_id,
                    slot,
                    EndpointRef::of_slot(slot.link_id.clone()),
                )
            })
            .collect();
        refused_lines(&self.authority.device_up(instance_id, &endpoints).await)
    }

    /// The process of `instance_id` offers a group of endpoints. A writer that
    /// it does not take loses its link.
    async fn offer(&self, instance_id: &str, offer: EndpointGroupOffer) -> Result<(), String> {
        for refused in refused_lines(&self.authority.offer(instance_id, offer).await) {
            warn!("{refused}");
        }
        if self.processes.is_running(instance_id) {
            return Ok(());
        }
        // The process ended while its last call was on its way.
        self.authority.device_down(instance_id).await;
        Err(format!("this daemon runs no process of `{instance_id}`"))
    }

    /// The process of `instance_id` is gone: what it offered as a device is over,
    /// and so are its links as a consumer.
    pub(crate) async fn process_ended(&self, instance_id: &str) {
        let links = self.processes.end(instance_id);
        self.authority.device_down(instance_id).await;
        self.unlink_each(links).await;
    }

    /// Links the slot `link_id` of `instance_id` to each endpoint that
    /// `producers` adds to it, before the instance learns of the set. Answers
    /// the new links. The error names the first writer link that was refused, and
    /// leaves none of the new ones.
    pub(crate) async fn link_gained(
        self: &Arc<Self>,
        instance_id: &Name,
        link_id: &str,
        producers: &BoundProducers,
    ) -> Result<Vec<ContractLink>, String> {
        let gained: Vec<_> = self
            .links_to(instance_id.as_str(), link_id, producers)
            .into_iter()
            .filter(|(link, _)| !self.processes.is_linked(link))
            .collect();
        let mut made = Vec::new();
        for (link, access) in gained {
            let linked = match access {
                LinkAccess::Read => self.link_reader(&link),
                LinkAccess::Write(access) => self.link_writer(&link, access).await,
            };
            if let Err(failure) = linked {
                let reason = self.give_up(&link, failure).await;
                self.unlink_each(made).await;
                return Err(refused_line(&link.consumer, &link.endpoint, &reason));
            }
            made.push(link);
        }
        Ok(made)
    }

    /// Removes the links of the slot `link_id` of `instance_id` to the endpoints
    /// that are not in `producers`, the set the instance holds now.
    pub(crate) async fn unlink_lost(
        &self,
        instance_id: &Name,
        link_id: &str,
        producers: &BoundProducers,
    ) {
        let lost = self
            .processes
            .links_of(instance_id.as_str())
            .into_iter()
            .filter(|link| {
                link.consumer.link_id == link_id && !producers.contains(link.endpoint.device())
            })
            .collect();
        self.unlink_each(lost).await;
    }

    pub(crate) async fn unlink_each(&self, links: Vec<ContractLink>) {
        join_all(links.iter().map(|link| self.unlink(link))).await;
    }

    /// Every instance of this daemon ended: the links of its consumers are
    /// removed, and nothing is linked to one of its devices any more.
    pub(crate) async fn clear(&self) {
        let elsewhere = self
            .processes
            .end_all()
            .into_iter()
            .filter(|link| !self.runs_here(link.endpoint.device()))
            .collect();
        futures::join!(self.unlink_each(elsewhere), self.authority.clear());
    }

    /// Removes the writer that holds `endpoint` of `instance_id`, and each linked
    /// writer whose process nobody can confirm. A slot that offers several
    /// endpoints stands for all of them, and `None` for every endpoint of the
    /// instance. The error says that there is no such endpoint.
    pub(crate) async fn free(
        &self,
        instance_id: &Name,
        endpoint: Option<&EndpointRef>,
    ) -> Result<Vec<Freed>, String> {
        let Some((_, entity)) = self
            .node_stack
            .find_instance_and_entity_any_state(instance_id)
        else {
            return Err(format!("this daemon runs no instance `{instance_id}`"));
        };
        let node = entity.read().config().clone();
        let slots: Vec<&ImplementsEntry> =
            device_slots(&node.manifest.implements, node.interfaces.consumed_topics())
                .filter(|slot| endpoint.is_none_or(|wanted| *wanted.slot() == slot.link_id))
                .collect();
        if slots.is_empty() {
            return Err(match endpoint {
                None => format!("`{instance_id}` implements no contract whose commands it takes"),
                Some(wanted) => format!(
                    "`{instance_id}` has no implementation slot `{}` that takes the commands of a \
                     contract",
                    wanted.slot()
                ),
            });
        }
        let mut endpoints = self.authority.endpoints_of(instance_id.as_str());
        endpoints.retain(|known| {
            slots
                .iter()
                .any(|slot| slot.link_id == *known.name().slot())
        });
        if let (Some(wanted), [slot]) = (endpoint, slots.as_slice())
            && wanted.member().is_some()
        {
            endpoints.retain(|known| known.name() == wanted);
            let named = self.endpoint_of(instance_id.as_str(), slot, wanted.clone());
            if endpoints.is_empty()
                && let Some(reason) = self.authority.standing(&named).why_not_ready(&named)
            {
                return Err(reason);
            }
        }
        Ok(self.authority.free(&endpoints).await)
    }

    /// The links of the process of `instance_id` that are not ready, in the
    /// order of their slots: the device does not offer the endpoint, or its
    /// daemon does not answer.
    pub(crate) async fn unready_links(&self, instance_id: &str) -> Vec<UnreadyLink> {
        let links = self.processes.links_of(instance_id);
        let unready = join_all(links.into_iter().map(async |link| {
            let device = link.endpoint.device();
            let reason = if self.is_out_of_reach(&device.core_node) {
                format!("the daemon of `{device}` is out of reach")
            } else {
                match self.standing_of(&link.endpoint, STANDING_TIMEOUT).await {
                    Ok(standing) => standing.why_not_ready(&link.endpoint)?,
                    Err(reason) => reason,
                }
            };
            Some(UnreadyLink {
                link_id: link.consumer.link_id,
                reason,
            })
        }))
        .await;
        let mut unready: Vec<_> = unready.into_iter().flatten().collect();
        unready.sort_by(|a, b| (&a.link_id, &a.reason).cmp(&(&b.link_id, &b.reason)));
        unready
    }

    /// Whether the daemon of `core_node`, another machine, left and did not come
    /// back.
    fn is_out_of_reach(&self, core_node: &str) -> bool {
        let watched = self.watched.lock();
        watched
            .get(core_node)
            .is_some_and(|daemon| daemon.is_lost.load(Ordering::Relaxed))
    }

    /// The named endpoints that `instance_id` offers, sorted.
    pub(crate) fn offered_members_of(&self, instance_id: &str) -> Vec<EndpointRef> {
        self.authority.offered_members_of(instance_id)
    }

    /// The named endpoints of `instance_id` that something is linked to.
    pub(crate) fn linked_members_of(&self, instance_id: &str) -> Vec<EndpointRef> {
        self.authority.linked_members_of(instance_id)
    }

    /// Whether the device of `endpoint`, on this machine or on another one,
    /// offers it, asked within `timeout`. The error says why its daemon cannot
    /// be asked.
    pub(crate) async fn standing_of(
        &self,
        endpoint: &ContractEndpoint,
        timeout: Duration,
    ) -> Result<Standing, String> {
        if self.runs_here(endpoint.device()) {
            return Ok(self.authority.standing(endpoint));
        }
        let core_node = &endpoint.device().core_node;
        let request = EndpointStateRequest {
            endpoint: endpoint.clone(),
        };
        self.call(&request, core_node, timeout)
            .await
            .map(|answer| answer.0.standing)
            .map_err(|error| {
                format!(
                    "the daemon of `{core_node}` does not say whether {endpoint} is offered: {}",
                    reason_of(&error)
                )
            })
    }

    pub(super) fn authority(&self) -> &WriteAuthority<DaemonPorts> {
        &self.authority
    }

    pub(super) fn is_linked(&self, link: &ContractLink) -> bool {
        self.processes.is_linked(link)
    }

    /// Watches the daemon of `core_node`, a consumer of which is linked to a
    /// device of this one.
    pub(super) fn watch_consumers_of(self: &Arc<Self>, core_node: &str) {
        if core_node != self.daemon.core_node {
            self.watch_daemon_of(core_node);
        }
    }

    /// Watches the daemon of `core_node`, another machine, and asks it what this
    /// one waits for each time that it is reachable again: which of its consumers
    /// are gone, and the links that it has to make.
    fn watch_daemon_of(self: &Arc<Self>, core_node: &str) -> Arc<WatchedDaemon> {
        let mut watched = self.watched.lock();
        if let Some(daemon) = watched.get(core_node) {
            return Arc::clone(daemon);
        }
        let daemon = Arc::<WatchedDaemon>::default();
        watched.insert(core_node.to_owned(), Arc::clone(&daemon));
        let this = Arc::clone(self);
        let (core_node, asked) = (core_node.to_owned(), Arc::clone(&daemon));
        tokio::spawn(async move {
            let shutdown_token = this.shutdown_token.clone();
            tokio::select! {
                () = shutdown_token.cancelled() => {}
                () = this.ask_daemon_of(&core_node, &asked) => {
                    this.watched.lock().remove(&core_node);
                }
            }
        });
        daemon
    }

    /// Runs until the presence of `core_node` cannot be watched any more.
    async fn ask_daemon_of(&self, core_node: &str, daemon: &WatchedDaemon) {
        let watch = match CoreNodePresenceMessenger::watch(&self.messenger, core_node).await {
            Ok(watch) => watch,
            Err(error) => {
                warn!("the presence of `{core_node}` is not watched: {error}");
                return;
            }
        };
        let mut questions = Questions::default();
        loop {
            tokio::select! {
                event = watch.rx.recv_async() => {
                    let Ok(event) = event else {
                        return;
                    };
                    match questions.hear(event) {
                        Heard::NewStart => self.processes.keep_all_unanswered(core_node),
                        Heard::Lost => self.authority.consumers_lost(core_node),
                        Heard::Nothing => {}
                    }
                    let is_lost = questions.present.is_empty();
                    daemon.is_lost.store(is_lost, Ordering::Relaxed);
                }
                () = daemon.ask.notified() => questions.open = true,
                () = tokio::time::sleep(ASK_AGAIN), if questions.are_due() => {}
            }
            if questions.are_due() {
                let (all_known, all_linked) = futures::join!(
                    self.authority.consumers_returned(core_node),
                    self.link_unanswered(core_node),
                );
                questions.open = !(all_known && all_linked);
            }
        }
    }

    /// Asks the daemon of `core_node` for each link that it has to make. Answers
    /// whether it answered all of them.
    async fn link_unanswered(&self, core_node: &str) -> bool {
        let links = self.processes.take_unanswered(core_node);
        let answered = join_all(links.iter().map(async |(link, access)| {
            match self.make(link, *access).await {
                Ok(()) => debug!("{} is linked to {}", link.consumer, link.endpoint),
                Err(LinkFailure::Refused(reason)) => {
                    warn!("{}", refused_line(&link.consumer, &link.endpoint, &reason));
                }
                Err(LinkFailure::Unanswered(_)) => {
                    self.processes.keep_unanswered(link);
                    return false;
                }
            }
            true
        }))
        .await;
        answered.into_iter().all(|answered| answered)
    }

    fn runs_here(&self, device: &ProducerRef) -> bool {
        device.core_node == self.daemon.core_node
    }

    /// The endpoint `name` at `slot` of an instance of this daemon.
    fn endpoint_of(
        &self,
        instance_id: &str,
        slot: &ImplementsEntry,
        name: EndpointRef,
    ) -> ContractEndpoint {
        ContractEndpoint::new(
            ProducerRef::new(&self.daemon.core_node, instance_id),
            name,
            ContractKey::new(slot.name.as_str(), &slot.tag),
        )
    }

    /// The links of every contract slot of `instance_id` that `bindings` binds.
    fn links_to_make(
        &self,
        instance_id: &str,
        bindings: &SlotBindings,
    ) -> impl Iterator<Item = (ContractLink, LinkAccess)> {
        bindings
            .iter()
            .flat_map(move |(link_id, producers)| self.links_to(instance_id, link_id, producers))
    }

    /// The links of the slot `link_id` of `instance_id` to `producers`: none
    /// when it is not a contract slot.
    fn links_to(
        &self,
        instance_id: &str,
        link_id: &str,
        producers: &BoundProducers,
    ) -> Vec<(ContractLink, LinkAccess)> {
        let Some((process, slot)) = self.processes.slot(instance_id, link_id) else {
            return Vec::new();
        };
        let consumer = ConsumerRef {
            instance: ProducerRef::new(&self.daemon.core_node, instance_id),
            link_id: link_id.to_owned(),
            process,
        };
        producers
            .producers()
            .filter_map(|device| {
                match ContractEndpoint::at(device.clone(), slot.contract.clone()) {
                    Ok(endpoint) => {
                        let consumer = consumer.clone();
                        Some((ContractLink { endpoint, consumer }, slot.access))
                    }
                    Err(error) => {
                        warn!("{consumer} is not linked: {error}");
                        None
                    }
                }
            })
            .collect()
    }

    /// Records the link of a reader and makes it.
    fn link_reader(self: &Arc<Self>, link: &ContractLink) -> Result<(), LinkFailure> {
        self.record(link)?;
        self.make_reader_link(link);
        Ok(())
    }

    /// Makes the recorded `link` of a reader, which waits for nobody: a daemon on
    /// another machine is asked in the background.
    fn make_reader_link(self: &Arc<Self>, link: &ContractLink) {
        if !self.runs_here(link.endpoint.device()) {
            return self.ask_again_for(link);
        }
        self.authority.link_reader(&link.endpoint, &link.consumer);
        if !self.processes.is_linked(link) {
            self.authority.unlink_reader(&link.endpoint, &link.consumer);
        }
    }

    /// Records the link of a writer and makes it at the daemon of its device. It
    /// is recorded first, so that the daemon of the device can ask about it while
    /// it makes it.
    async fn link_writer(
        self: &Arc<Self>,
        link: &ContractLink,
        access: WriteAccess,
    ) -> Result<(), LinkFailure> {
        self.record(link)?;
        if !self.runs_here(link.endpoint.device()) {
            self.watch_daemon_of(&link.endpoint.device().core_node);
        }
        self.make(link, LinkAccess::Write(access)).await
    }

    fn record(&self, link: &ContractLink) -> Result<(), LinkFailure> {
        if self.processes.link(link) {
            return Ok(());
        }
        let ended = format!("`{}` ended", link.consumer.instance.instance_id);
        Err(LinkFailure::Refused(ended))
    }

    /// Makes the recorded `link` at the daemon of its device. A link that is
    /// refused is recorded no more.
    async fn make(&self, link: &ContractLink, access: LinkAccess) -> Result<(), LinkFailure> {
        let ContractLink { endpoint, consumer } = link;
        let made = if self.runs_here(endpoint.device()) {
            let linked = self.authority.link(endpoint, consumer, access).await;
            linked.map_err(LinkFailure::Refused)
        } else {
            let request = ContractLinkRequest {
                endpoint: endpoint.clone(),
                consumer: consumer.clone(),
                access,
            };
            self.call(&request, &endpoint.device().core_node, LINK_TIMEOUT)
                .await
                .map(|_| ())
                .map_err(|error| match error.failure() {
                    Some(_) => LinkFailure::Refused(reason_of(&error)),
                    None => LinkFailure::Unanswered(reason_of(&error)),
                })
        };
        if let Err(failure) = made {
            if matches!(failure, LinkFailure::Refused(_)) {
                self.processes.unlink(link);
            }
            return Err(failure);
        }
        if self.processes.is_linked(link) {
            return Ok(());
        }
        // The end of the link can have reached the device before the link did.
        self.unlink(link).await;
        let removed = "the link was removed while it was made".to_owned();
        Err(LinkFailure::Refused(removed))
    }

    /// Answers the reason of `failure`, after which nothing is left of `link`.
    async fn give_up(&self, link: &ContractLink, failure: LinkFailure) -> String {
        match failure {
            LinkFailure::Refused(reason) => reason,
            LinkFailure::Unanswered(reason) => {
                self.unlink(link).await;
                reason
            }
        }
    }

    async fn unlink(&self, link: &ContractLink) {
        let ContractLink { endpoint, consumer } = link;
        self.processes.unlink(link);
        let unlinked = if self.runs_here(endpoint.device()) {
            self.authority.unlink(endpoint, consumer).await
        } else {
            let request = ContractUnlinkRequest {
                endpoint: endpoint.clone(),
                consumer: consumer.clone(),
            };
            self.call(&request, &endpoint.device().core_node, UNLINK_TIMEOUT)
                .await
                .map(|_| ())
                .map_err(|error| reason_of(&error))
        };
        if let Err(reason) = unlinked {
            warn!("the link of {consumer} to {endpoint} ended: {reason}");
        }
    }

    async fn call<R: core_node_api::ServiceRequest>(
        &self,
        request: &R,
        core_node: &str,
        timeout: Duration,
    ) -> peppylib::PeppyResult<R::Response> {
        poll(
            request,
            &self.messenger,
            &self.daemon.core_node,
            &self.daemon.instance_id,
            core_node,
            timeout,
        )
        .await
    }
}

/// How the authority of this daemon reaches its devices, the daemons of the
/// consumers and the followers.
#[derive(Debug)]
pub(crate) struct DaemonPorts {
    node_stack: Arc<NodeStack>,
    messenger: MessengerHandle,
    daemon: ProducerRef,
    calls: DeviceCalls,
    processes: Arc<LocalProcesses>,
    news: OnceCell<StateNews>,
}

impl DaemonPorts {
    async fn news(&self) -> peppylib::PeppyResult<&StateNews> {
        self.news
            .get_or_try_init(|| StateNews::declare(&self.messenger, &self.daemon))
            .await
    }

    /// The node that the device of `endpoint` runs, which its services are
    /// addressed by.
    fn node_of(&self, endpoint: &ContractEndpoint) -> Result<SenderTarget, String> {
        let instance_id = Name::new(&endpoint.device().instance_id)
            .map_err(|error| format!("invalid instance id: {error}"))?;
        let (name, tag) = self
            .node_stack
            .find_entity_label_for_instance_id_any_state(&instance_id)
            .ok_or_else(|| format!("this daemon runs no instance `{instance_id}`"))?;
        SenderTarget::node(&name, &tag).map_err(|error| error.to_string())
    }
}

impl WritePorts for DaemonPorts {
    async fn install(
        &self,
        endpoint: &ContractEndpoint,
        state: &EndpointState,
    ) -> Result<(), String> {
        self.calls
            .install(self.node_of(endpoint)?, endpoint, state)
            .await
            .map_err(|error| reason_of(&error))
    }

    async fn admit(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        access: WriteAccess,
    ) -> Result<(), String> {
        self.calls
            .admit(self.node_of(endpoint)?, endpoint, writer, access)
            .await
    }

    async fn standing(
        &self,
        endpoint: &ContractEndpoint,
        consumer: &ConsumerRef,
    ) -> ConsumerStanding {
        let link = ContractLink {
            endpoint: endpoint.clone(),
            consumer: consumer.clone(),
        };
        if consumer.instance.core_node == self.daemon.core_node {
            return standing_of(self.processes.is_linked(&link));
        }
        let request = ConsumerLinkedRequest {
            endpoint: link.endpoint,
            consumer: link.consumer,
        };
        let answer = poll(
            &request,
            &self.messenger,
            &self.daemon.core_node,
            &self.daemon.instance_id,
            &consumer.instance.core_node,
            STANDING_TIMEOUT,
        )
        .await;
        match answer {
            Ok(answer) => standing_of(answer.linked),
            Err(error) => ConsumerStanding::Unknown(reason_of(&error)),
        }
    }

    async fn announce(&self, endpoint: &ContractEndpoint, state: &EndpointState) {
        let told = async { self.news().await?.tell(endpoint, state).await };
        if let Err(error) = told.await {
            debug!("the followers of {endpoint} were not told its state: {error}");
        }
    }
}

fn standing_of(linked: bool) -> ConsumerStanding {
    if linked {
        ConsumerStanding::Linked
    } else {
        ConsumerStanding::Gone
    }
}

/// The reason that a refusal gives, or what went wrong with the call.
fn reason_of(error: &PeppyError) -> String {
    match error.failure() {
        Some(failure) if !failure.message().is_empty() => failure.message().to_owned(),
        _ => error.to_string(),
    }
}

fn refused_lines(refused: &[RefusedLink]) -> Vec<String> {
    refused
        .iter()
        .map(|link| refused_line(&link.writer, &link.endpoint, &link.reason))
        .collect()
}

fn refused_line(writer: &WriterRef, endpoint: &ContractEndpoint, reason: &str) -> String {
    format!("{writer} cannot write to {endpoint}: {reason}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boot(instance_id: &str) -> CoreNodePresence {
        CoreNodePresence::new("cloud", instance_id)
    }

    #[test]
    fn a_daemon_is_asked_while_one_of_its_starts_is_reachable() {
        let mut questions = Questions {
            open: true,
            ..Questions::default()
        };
        assert!(!questions.are_due(), "nobody is reachable");

        let heard = questions.hear(LivelinessEvent::Alive(boot("first")));
        assert_eq!(heard, Heard::NewStart);
        assert!(questions.are_due());
        questions.open = false;
        assert!(!questions.are_due(), "it answered everything");

        let heard = questions.hear(LivelinessEvent::Alive(boot("second")));
        assert_eq!(heard, Heard::NewStart);
        let heard = questions.hear(LivelinessEvent::Gone(boot("first")));
        assert_eq!(heard, Heard::Nothing, "the second start is reachable");
        assert!(questions.are_due(), "the start that replaced it is asked");
        let heard = questions.hear(LivelinessEvent::Gone(boot("second")));
        assert_eq!(heard, Heard::Lost);
        assert!(!questions.are_due());

        let heard = questions.hear(LivelinessEvent::Alive(boot("second")));
        assert_eq!(heard, Heard::Nothing, "it was only out of reach");
        assert!(questions.are_due());
    }
}
