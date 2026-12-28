//! Write access to the consumer-emitted topics of contracts, for the instances
//! that this daemon runs.
//!
//! The daemon has two parts in it:
//!
//! - It is the authority on who writes to its devices, the instances that
//!   implement such a contract: it holds the links of the writers, on this
//!   machine and on the others, and gives one turn at a time.
//! - It knows the processes of its writers, the instances that emit such a
//!   topic, and the devices each of them is bound to: it links each of them
//!   to its devices after its ready signal and at each live change, and
//!   removes the links once the process ended. It alone can say whether a
//!   process of its own still runs, so the daemon of a device takes a writer on
//!   another machine for gone only when this daemon says so.
//!
//! Each part watches the daemons that it deals with on other machines: one that
//! is reachable again says which of its writers are gone, and is asked for the
//! links that it did not answer about.

mod listen;
mod local_writers;

pub(crate) use listen::{
    WriteAccessListener, answer_acquire, answer_free, answer_link, answer_release, answer_state,
    answer_unlink, answer_writer_linked,
};

use config::node::{NodeConfig, WriteAccess, device_slots};
use config::runtime::{BoundProducers, Name, ProducerRef, SlotBindings};
use config::write_access::{ContractKey, ProcessId, ContractEndpoint, EndpointState, WriterRef};
use core_node_api::encoding::{ContractLinkRequest, ContractUnlinkRequest, ConsumerLinkedRequest};
use futures::future::join_all;
use local_writers::LocalWriters;
use node_stack::NodeStack;
use parking_lot::Mutex;
use peppylib::core_node::transport::poll;
use peppylib::messaging::SenderTarget;
use peppylib::write_access::{
    DeviceCalls, Freed, ProcessCounter, RefusedLink, TurnNews, WriteAuthority, WritePorts,
    WriterStanding,
};
use peppylib::{
    CoreNodePresence, CoreNodePresenceMessenger, LivelinessEvent, MessengerHandle, PeppyError,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Notify, OnceCell};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// How long the daemon of a writer may take to say whether its process runs.
/// Short: the writer that waits for the answer gives up on its own daemon call
/// after a few seconds.
const STANDING_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the daemon of a device may take to link a writer: it asks the
/// device, installs the turn, and first asks after each writer in the way.
const LINK_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the daemon of a device may take to end the turn of a writer.
const UNLINK_TIMEOUT: Duration = Duration::from_secs(3);

/// The wait before a daemon that is reachable again and did not answer is asked
/// again: it is reachable before it answers.
const ASK_AGAIN: Duration = Duration::from_secs(1);

/// One link of a writer slot of an instance of this daemon.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct WriterLink {
    endpoint: ContractEndpoint,
    writer: WriterRef,
}

/// Why a link was not made.
enum LinkFailure {
    /// The device does not take the writer, or the writer does not have the link
    /// any more.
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
    /// Whether an answer is missing.
    open: bool,
}

impl Questions {
    fn hear(&mut self, event: LivelinessEvent<CoreNodePresence>) {
        match event {
            LivelinessEvent::Alive(daemon) => {
                self.present.insert(daemon.instance_id);
                self.open = true;
            }
            LivelinessEvent::Gone(daemon) => {
                self.present.remove(&daemon.instance_id);
            }
        }
    }

    fn are_due(&self) -> bool {
        self.open && !self.present.is_empty()
    }
}

/// See the module documentation.
#[derive(Debug)]
pub(crate) struct WriteAccessCoordinator {
    messenger: MessengerHandle,
    node_stack: Arc<NodeStack>,
    /// This boot of the daemon, the sender of its calls.
    daemon: ProducerRef,
    authority: WriteAuthority<DaemonPorts>,
    writers: Arc<LocalWriters>,
    processes: ProcessCounter,
    /// The machines whose daemons are watched, because a writer of theirs is
    /// linked to a device of this one, or because they left a link of a writer of
    /// this one unanswered. The watch is told to ask again through the value.
    watched: Mutex<BTreeMap<String, Arc<Notify>>>,
    shutdown_token: CancellationToken,
}

impl WriteAccessCoordinator {
    pub(crate) fn new(
        node_stack: Arc<NodeStack>,
        messenger: MessengerHandle,
        daemon: ProducerRef,
        shutdown_token: CancellationToken,
    ) -> Self {
        let epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, config::duration::saturating_millis);
        let writers = Arc::<LocalWriters>::default();
        let ports = DaemonPorts {
            node_stack: Arc::clone(&node_stack),
            messenger: messenger.clone(),
            daemon: daemon.clone(),
            calls: DeviceCalls::new(messenger.clone(), daemon.clone()),
            writers: Arc::clone(&writers),
            news: OnceCell::new(),
        };
        Self {
            messenger,
            node_stack,
            daemon,
            authority: WriteAuthority::new(epoch, ports),
            writers,
            processes: ProcessCounter::starting_at(epoch),
            watched: Mutex::default(),
            shutdown_token,
        }
    }

    /// Declares the publisher of the changes of this daemon's endpoints.
    pub(crate) async fn declare_news(&self) -> peppylib::PeppyResult<()> {
        self.authority.ports().news().await.map(|_| ())
    }

    /// The number of the next process of an instance of `node`, which its boot
    /// config carries: uncounted for a node without a writer slot.
    pub(crate) fn count_process(&self, node: &NodeConfig) -> ProcessId {
        if local_writers::slots_of(node).is_empty() {
            ProcessId::default()
        } else {
            self.processes.next()
        }
    }

    /// Records the process `process` of `instance_id`, which was just spawned
    /// with `bindings`. The process may acquire a device before
    /// [`Self::link_process`] linked it there: the daemon of the device asks
    /// this one, which answers from this record.
    pub(crate) fn process_started(
        &self,
        instance_id: &str,
        process: ProcessId,
        node: &NodeConfig,
        bindings: &SlotBindings,
    ) {
        self.writers
            .start(instance_id, process, local_writers::slots_of(node));
        for (link, _) in self.links_of(instance_id, bindings) {
            self.writers.link(&link.writer, &link.endpoint);
        }
    }

    /// Links each writer slot of the process of `instance_id` to each device
    /// that `bindings` gives it. Answers one line per link that was not made. A
    /// process that does not `need_all` its links runs on without them, so a link
    /// that the daemon of the device left unanswered is asked for again.
    pub(crate) async fn link_process(
        self: &Arc<Self>,
        instance_id: &str,
        bindings: &SlotBindings,
        needs_all: bool,
    ) -> Vec<String> {
        let links = self.links_of(instance_id, bindings);
        join_all(links.map(async |(link, access)| {
            let reason = match self.link(&link, access).await.err()? {
                LinkFailure::Unanswered(reason) if !needs_all => {
                    self.ask_again_for(&link);
                    format!("{reason}. The link is made once the daemon of the device answers")
                }
                failure => self.give_up(&link, failure).await,
            };
            Some(refused_line(&link.writer, &link.endpoint, &reason))
        }))
        .await
        .into_iter()
        .flatten()
        .collect()
    }

    /// Keeps `link`, which the daemon of its device left unanswered, until that
    /// daemon answers.
    fn ask_again_for(self: &Arc<Self>, link: &WriterLink) {
        self.writers.keep_unanswered(link);
        self.watch_daemon_of(&link.endpoint.device.core_node)
            .notify_one();
    }

    /// The process of `instance_id`, an instance of `node`, finished its setup:
    /// each link that waited for it is made. Answers one line per writer that
    /// it does not take, whose link is removed.
    pub(crate) async fn device_running(&self, instance_id: &str, node: &NodeConfig) -> Vec<String> {
        let endpoints: Vec<ContractEndpoint> = self
            .device_endpoints(instance_id, node)
            .map(|(_, endpoint)| endpoint)
            .collect();
        self.authority
            .device_up(&endpoints)
            .await
            .iter()
            .map(
                |RefusedLink {
                     endpoint,
                     writer,
                     reason,
                 }| refused_line(writer, endpoint, reason),
            )
            .collect()
    }

    /// The process of `instance_id` is gone: its turns as a device ended, and
    /// so do its links as a writer.
    pub(crate) async fn process_ended(&self, instance_id: &str) {
        self.authority.device_down(instance_id).await;
        self.unlink_each(self.writers.end(instance_id)).await;
    }

    /// Links the writer slot `link_id` of `instance_id` to each device that
    /// `producers` adds to it, before the instance learns of the set. Answers
    /// the new links. The error names the first link that was refused, and
    /// leaves none of the new ones.
    pub(crate) async fn link_gained(
        &self,
        instance_id: &Name,
        link_id: &str,
        producers: &BoundProducers,
    ) -> Result<Vec<WriterLink>, String> {
        let gained: Vec<_> = self
            .links_to(instance_id.as_str(), link_id, producers)
            .into_iter()
            .filter(|(link, _)| !self.writers.is_linked(&link.writer, &link.endpoint))
            .collect();
        let mut made = Vec::new();
        for (link, access) in gained {
            if let Err(failure) = self.link(&link, access).await {
                let reason = self.give_up(&link, failure).await;
                self.unlink_each(made).await;
                return Err(refused_line(&link.writer, &link.endpoint, &reason));
            }
            made.push(link);
        }
        Ok(made)
    }

    /// Removes the links of the writer slot `link_id` of `instance_id` to the
    /// devices that are not in `producers`, the set the instance holds now.
    pub(crate) async fn unlink_lost(
        &self,
        instance_id: &Name,
        link_id: &str,
        producers: &BoundProducers,
    ) {
        let lost = self
            .writers
            .links_of(instance_id.as_str(), link_id)
            .into_iter()
            .filter(|link| !producers.contains(&link.endpoint.device))
            .collect();
        self.unlink_each(lost).await;
    }

    pub(crate) async fn unlink_each(&self, links: Vec<WriterLink>) {
        join_all(links.iter().map(|link| self.unlink(link))).await;
    }

    /// Every instance of this daemon ended: the links of its writers are
    /// removed, and no writer is linked to one of its devices any more.
    pub(crate) async fn clear(&self) {
        let elsewhere = self
            .writers
            .end_all()
            .into_iter()
            .filter(|link| !self.runs_here(&link.endpoint.device))
            .collect();
        futures::join!(self.unlink_each(elsewhere), self.authority.clear());
    }

    /// Removes the writer that holds an endpoint of `instance_id`, and each
    /// linked writer whose process nobody can confirm: at the slot `link_id`,
    /// or at every slot. The error says that there is no such endpoint.
    pub(crate) async fn free(
        &self,
        instance_id: &Name,
        link_id: Option<&str>,
    ) -> Result<Vec<Freed>, String> {
        let node = self
            .node_stack
            .find_instance_and_entity_any_state(instance_id)
            .map(|(_, entity)| entity.read().config().clone());
        let slots: Vec<(String, ContractEndpoint)> = node
            .iter()
            .flat_map(|node| self.device_endpoints(instance_id.as_str(), node))
            .collect();
        let endpoints = match link_id {
            None => slots
                .into_iter()
                .map(|(_, endpoint)| endpoint)
                .chain(self.authority.endpoints_of(instance_id.as_str()))
                .collect::<BTreeSet<_>>(),
            Some(link_id) => slots
                .into_iter()
                .filter(|(slot, _)| slot == link_id)
                .map(|(_, endpoint)| endpoint)
                .collect(),
        };
        if endpoints.is_empty() {
            return Err(match (node, link_id) {
                (None, _) => format!("this daemon runs no instance `{instance_id}`"),
                (Some(_), None) => {
                    format!("`{instance_id}` implements no contract whose commands it takes")
                }
                (Some(_), Some(link_id)) => format!(
                    "`{instance_id}` has no implementation slot `{link_id}` that takes the \
                     commands of a contract"
                ),
            });
        }
        let endpoints: Vec<ContractEndpoint> = endpoints.into_iter().collect();
        Ok(self.authority.free(&endpoints).await)
    }

    pub(super) fn authority(&self) -> &WriteAuthority<DaemonPorts> {
        &self.authority
    }

    pub(super) fn is_linked(&self, writer: &WriterRef, endpoint: &ContractEndpoint) -> bool {
        self.writers.is_linked(writer, endpoint)
    }

    /// Watches the daemon of `core_node`, a writer of which is linked to a device
    /// of this one.
    pub(super) fn watch_writers_of(self: &Arc<Self>, core_node: &str) {
        if core_node != self.daemon.core_node {
            self.watch_daemon_of(core_node);
        }
    }

    /// Watches the daemon of `core_node`, another machine, and asks it what this
    /// one waits for each time that it is reachable again: which of its writers
    /// are gone, and the links that it left unanswered. Answers what makes the
    /// watch ask a daemon that is reachable already.
    fn watch_daemon_of(self: &Arc<Self>, core_node: &str) -> Arc<Notify> {
        let mut watched = self.watched.lock();
        if let Some(ask) = watched.get(core_node) {
            return Arc::clone(ask);
        }
        let ask = Arc::<Notify>::default();
        watched.insert(core_node.to_owned(), Arc::clone(&ask));
        let this = Arc::clone(self);
        let (core_node, asked) = (core_node.to_owned(), Arc::clone(&ask));
        tokio::spawn(async move {
            let shutdown_token = this.shutdown_token.clone();
            tokio::select! {
                () = shutdown_token.cancelled() => {}
                () = this.ask_daemon_of(&core_node, &asked) => {
                    this.watched.lock().remove(&core_node);
                }
            }
        });
        ask
    }

    /// Runs until the presence of `core_node` cannot be watched any more.
    async fn ask_daemon_of(&self, core_node: &str, asked: &Notify) {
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
                event = watch.rx.recv_async() => match event {
                    Ok(event) => questions.hear(event),
                    Err(_) => return,
                },
                () = asked.notified() => questions.open = true,
                () = tokio::time::sleep(ASK_AGAIN), if questions.are_due() => {}
            }
            if questions.are_due() {
                let (all_known, all_linked) = futures::join!(
                    self.authority.writers_returned(core_node),
                    self.link_unanswered(core_node),
                );
                questions.open = !(all_known && all_linked);
            }
        }
    }

    /// Asks the daemon of `core_node` again for each link that it left
    /// unanswered. Answers whether it answered all of them.
    async fn link_unanswered(&self, core_node: &str) -> bool {
        let links = self.writers.take_unanswered(core_node);
        let answered = join_all(links.iter().map(async |(link, access)| {
            match self.make(link, *access).await {
                Ok(()) => debug!("{} is linked to {}", link.writer, link.endpoint),
                Err(LinkFailure::Refused(reason)) => {
                    warn!("{}", refused_line(&link.writer, &link.endpoint, &reason));
                }
                Err(LinkFailure::Unanswered(_)) => {
                    self.writers.keep_unanswered(link);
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

    fn device_endpoints<'a>(
        &'a self,
        instance_id: &'a str,
        node: &'a NodeConfig,
    ) -> impl Iterator<Item = (String, ContractEndpoint)> + 'a {
        device_slots(&node.manifest.implements, node.interfaces.consumed_topics()).map(
            move |slot| {
                let endpoint = ContractEndpoint {
                    device: ProducerRef::new(&self.daemon.core_node, instance_id),
                    contract: ContractKey::new(slot.name.as_str(), slot.tag.as_str()),
                };
                (slot.link_id.clone(), endpoint)
            },
        )
    }

    /// The links of every writer slot of `instance_id` that `bindings` binds.
    fn links_of(
        &self,
        instance_id: &str,
        bindings: &SlotBindings,
    ) -> impl Iterator<Item = (WriterLink, WriteAccess)> {
        bindings
            .iter()
            .flat_map(move |(link_id, producers)| self.links_to(instance_id, link_id, producers))
    }

    /// The links of the slot `link_id` of `instance_id` to `producers`: none
    /// when it is not a writer slot.
    fn links_to(
        &self,
        instance_id: &str,
        link_id: &str,
        producers: &BoundProducers,
    ) -> Vec<(WriterLink, WriteAccess)> {
        let Some((process, slot)) = self.writers.slot(instance_id, link_id) else {
            return Vec::new();
        };
        producers
            .producers()
            .map(|device| {
                let link = WriterLink {
                    endpoint: ContractEndpoint {
                        device: device.clone(),
                        contract: slot.contract.clone(),
                    },
                    writer: WriterRef {
                        instance: ProducerRef::new(&self.daemon.core_node, instance_id),
                        link_id: link_id.to_owned(),
                        process,
                    },
                };
                (link, slot.access)
            })
            .collect()
    }

    /// Records `link` and makes it at the daemon of its device. It is recorded
    /// first, so that the daemon of the device can ask about it while it makes it.
    async fn link(&self, link: &WriterLink, access: WriteAccess) -> Result<(), LinkFailure> {
        if !self.writers.link(&link.writer, &link.endpoint) {
            let ended = format!("`{}` ended", link.writer.instance.instance_id);
            return Err(LinkFailure::Refused(ended));
        }
        self.make(link, access).await
    }

    /// Makes the recorded `link` at the daemon of its device. A link that is
    /// refused is recorded no more.
    async fn make(&self, link: &WriterLink, access: WriteAccess) -> Result<(), LinkFailure> {
        let WriterLink { endpoint, writer } = link;
        let made = if self.runs_here(&endpoint.device) {
            let linked = self.authority.link(endpoint, writer, access).await;
            linked.map_err(LinkFailure::Refused)
        } else {
            let request = ContractLinkRequest {
                endpoint: endpoint.clone(),
                writer: writer.clone(),
                access,
            };
            self.call(&request, &endpoint.device.core_node, LINK_TIMEOUT)
                .await
                .map(|_| ())
                .map_err(|error| match error.failure() {
                    Some(_) => LinkFailure::Refused(reason_of(&error)),
                    None => LinkFailure::Unanswered(reason_of(&error)),
                })
        };
        if let Err(failure) = made {
            if matches!(failure, LinkFailure::Refused(_)) {
                self.writers.unlink(writer, endpoint);
            }
            return Err(failure);
        }
        if self.writers.is_linked(writer, endpoint) {
            return Ok(());
        }
        // The end of the link can have reached the device before the link did.
        self.unlink(link).await;
        let removed = "the link was removed while it was made".to_owned();
        Err(LinkFailure::Refused(removed))
    }

    /// Answers the reason of `failure`, after which nothing is left of `link`.
    async fn give_up(&self, link: &WriterLink, failure: LinkFailure) -> String {
        match failure {
            LinkFailure::Refused(reason) => reason,
            LinkFailure::Unanswered(reason) => {
                self.unlink(link).await;
                reason
            }
        }
    }

    async fn unlink(&self, WriterLink { endpoint, writer }: &WriterLink) {
        self.writers.unlink(writer, endpoint);
        let unlinked = if self.runs_here(&endpoint.device) {
            self.authority.unlink(endpoint, writer).await
        } else {
            let request = ContractUnlinkRequest {
                endpoint: endpoint.clone(),
                writer: writer.clone(),
            };
            self.call(&request, &endpoint.device.core_node, UNLINK_TIMEOUT)
                .await
                .map(|_| ())
                .map_err(|error| reason_of(&error))
        };
        if let Err(reason) = unlinked {
            warn!("the link of {writer} to {endpoint} ended: {reason}");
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
/// writers and the followers.
#[derive(Debug)]
pub(crate) struct DaemonPorts {
    node_stack: Arc<NodeStack>,
    messenger: MessengerHandle,
    daemon: ProducerRef,
    calls: DeviceCalls,
    writers: Arc<LocalWriters>,
    news: OnceCell<TurnNews>,
}

impl DaemonPorts {
    async fn news(&self) -> peppylib::PeppyResult<&TurnNews> {
        self.news
            .get_or_try_init(|| TurnNews::declare(&self.messenger, &self.daemon))
            .await
    }

    /// The node that the device of `endpoint` runs, which its services are
    /// addressed by.
    fn node_of(&self, endpoint: &ContractEndpoint) -> Result<SenderTarget, String> {
        let instance_id = Name::new(&endpoint.device.instance_id)
            .map_err(|error| format!("invalid instance id: {error}"))?;
        let (name, tag) = self
            .node_stack
            .find_entity_label_for_instance_id_any_state(&instance_id)
            .ok_or_else(|| format!("this daemon runs no instance `{instance_id}`"))?;
        SenderTarget::node(&name, &tag).map_err(|error| error.to_string())
    }
}

impl WritePorts for DaemonPorts {
    async fn install(&self, endpoint: &ContractEndpoint, state: &EndpointState) -> Result<(), String> {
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

    async fn standing(&self, endpoint: &ContractEndpoint, writer: &WriterRef) -> WriterStanding {
        if writer.instance.core_node == self.daemon.core_node {
            return standing_of(self.writers.is_linked(writer, endpoint));
        }
        let request = ConsumerLinkedRequest {
            endpoint: endpoint.clone(),
            writer: writer.clone(),
        };
        let answer = poll(
            &request,
            &self.messenger,
            &self.daemon.core_node,
            &self.daemon.instance_id,
            &writer.instance.core_node,
            STANDING_TIMEOUT,
        )
        .await;
        match answer {
            Ok(answer) => standing_of(answer.linked),
            Err(error) => WriterStanding::Unknown(reason_of(&error)),
        }
    }

    async fn announce(&self, endpoint: &ContractEndpoint, state: &EndpointState) {
        let told = async { self.news().await?.tell(endpoint, state).await };
        if let Err(error) = told.await {
            debug!("the followers of {endpoint} were not told who writes to it: {error}");
        }
    }
}

fn standing_of(linked: bool) -> WriterStanding {
    if linked {
        WriterStanding::Linked
    } else {
        WriterStanding::Gone
    }
}

/// The reason that a refusal gives, or what went wrong with the call.
fn reason_of(error: &PeppyError) -> String {
    match error.failure() {
        Some(failure) if !failure.message().is_empty() => failure.message().to_owned(),
        _ => error.to_string(),
    }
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

        questions.hear(LivelinessEvent::Alive(boot("first")));
        assert!(questions.are_due());
        questions.open = false;
        assert!(!questions.are_due(), "it answered everything");

        questions.hear(LivelinessEvent::Alive(boot("second")));
        questions.hear(LivelinessEvent::Gone(boot("first")));
        assert!(questions.are_due(), "the start that replaced it is asked");
        questions.hear(LivelinessEvent::Gone(boot("second")));
        assert!(!questions.are_due());
    }
}
