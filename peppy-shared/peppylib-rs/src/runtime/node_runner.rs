use super::CancellationToken;

use crate::clock::ClockCell;
use crate::error::Result;
use crate::messaging::ProducerRef;
use crate::write_access::{
    DeviceEndpoint, DeviceEndpoints, EndpointGroup, EndpointWriter, OwnDaemon, WriteHub,
    WriterWatch, endpoint_of,
};
use crate::{MessengerHandle, SessionScope};
use config::runtime::Name;
use config::write_access::ContractEndpoint;
use pmi::ClientCredential;

use futures::FutureExt;
use std::collections::BTreeMap;
use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tracing::{error, info, warn};

use super::endpoints::{AnnouncedEndpoint, AnnouncedEndpoints, EndpointBinding};
use super::processor::Processor;

/// A registered shutdown hook: an async cleanup unit run by the runtime after
/// the cancellation token fires, before the process exits.
type ShutdownHook = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// The main runtime handle for a Peppy node.
///
/// Provides access to:
/// - Messaging system via `messenger()`
/// - Runtime configuration via `processor()`
/// - Cancellation token for graceful shutdown via `cancellation_token()`
/// - Shutdown cleanup registration via `on_shutdown()`
/// - Endpoint announcement via `announce_endpoint()`
pub struct NodeRunner {
    messenger: MessengerHandle,
    processor: Processor,
    cancellation_token: CancellationToken,
    shutdown_hooks: Mutex<Vec<ShutdownHook>>,
    endpoints: Mutex<AnnouncedEndpoints>,
    /// The instance's clock, read by every handle `clock::for_node` builds.
    clock: ClockCell,
    /// The failure a task of the runtime ends the node with.
    failure: NodeFailure,
    /// The write access of this node to the devices it depends on.
    write_hub: WriteHub,
    /// What this node implements.
    device_endpoints: DeviceEndpoints,
}

/// Who tells a node which of its endpoints are linked, and is told which it
/// offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndpointAuthority {
    /// The daemon that started the node, or the harness in its place.
    Daemon,
    /// Nobody: each endpoint counts as linked.
    Nobody,
}

/// The failure a task of the runtime ends its node with, which
/// `NodeBuilder::run` returns. Clones share one record.
#[derive(Clone, Debug)]
pub(crate) struct NodeFailure {
    raised: Arc<Mutex<Option<crate::error::Error>>>,
    stopping: CancellationToken,
}

impl NodeFailure {
    /// No failure yet, for the node that `stopping` shuts down.
    pub(crate) fn new(stopping: CancellationToken) -> Self {
        Self {
            raised: Arc::default(),
            stopping,
        }
    }

    /// Whether the node is shutting down: its cancellation token has fired.
    pub(crate) fn is_shutting_down(&self) -> bool {
        self.stopping.is_cancelled()
    }

    /// Ends the node with `failure`: logs it at error level, keeps it unless
    /// a failure came first, and cancels the node's token.
    pub(crate) fn raise(&self, failure: crate::error::Error) {
        error!("{failure}");
        self.raised
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(failure);
        self.stopping.cancel();
    }

    /// The failure raised first, taken: `None` when none was raised.
    pub(crate) fn take(&self) -> Option<crate::error::Error> {
        self.raised
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

impl fmt::Debug for NodeRunner {
    /// Leaves out the shutdown hooks: a hook is a future, which has no text.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeRunner")
            .field("messenger", &self.messenger)
            .field("processor", &self.processor)
            .field("cancellation_token", &self.cancellation_token)
            .field("endpoints", &self.endpoints)
            .field("clock", &self.clock)
            .finish_non_exhaustive()
    }
}

impl NodeRunner {
    /// Create a new `NodeRunner`, connecting to the messaging system.
    pub async fn new(processor: Processor) -> Result<Self> {
        Self::with_cancellation_token(processor, CancellationToken::new()).await
    }

    /// Create a new `NodeRunner` with a provided cancellation token.
    pub async fn with_cancellation_token(
        processor: Processor,
        cancellation_token: CancellationToken,
    ) -> Result<Self> {
        Self::connect(processor, cancellation_token, pmi::DropWait::Deployed).await
    }

    /// A `NodeRunner` for a node that a test harness boots:
    /// [`with_cancellation_token`](Self::with_cancellation_token) over a
    /// session that gives each message of a QoS profile that drops up to 1 s
    /// to find room on its link ([`pmi::DropWait::Harness`]), as each other
    /// session of the harness does. The node declares each topic with the
    /// QoS of its manifest, as a deployed node does.
    #[cfg(feature = "testing")]
    pub async fn in_harness(
        processor: Processor,
        cancellation_token: CancellationToken,
    ) -> Result<Self> {
        Self::connect(processor, cancellation_token, pmi::DropWait::Harness).await
    }

    /// Opens the node's session, whose links hold a message that may drop
    /// for `drop_wait`, and builds the runner over it.
    pub(crate) async fn connect(
        processor: Processor,
        cancellation_token: CancellationToken,
        drop_wait: pmi::DropWait,
    ) -> Result<Self> {
        // Nodes are long-lived: use a reconnecting session so a router restart
        // (e.g. the daemon's watchdog respawning honezd) is recovered
        // transparently instead of leaving the node off the bus. The session is
        // a peer that forms direct links per the node's discovery settings.
        let messenger =
            MessengerHandle::connect(processor.messaging_host(), processor.messaging_port())
                .reconnecting()
                .scope(SessionScope::Discovery(processor.discovery()))
                .drop_wait(drop_wait)
                .await?;
        // The daemon refuses an unsigned call, so an instance that a daemon
        // started signs each of its calls to a daemon with the key that the
        // daemon wrote for it.
        let messenger = match processor.credential() {
            Some(path) => messenger.signing_calls_with(ClientCredential::read(path)?.into_signer()),
            None => messenger,
        };
        let authority = if processor.has_daemon() || drop_wait == pmi::DropWait::Harness {
            EndpointAuthority::Daemon
        } else {
            EndpointAuthority::Nobody
        };
        Ok(Self::over_messenger(
            messenger,
            processor,
            cancellation_token,
            authority,
        ))
    }

    /// A runner over `messenger`, a session already open.
    pub(crate) fn over_messenger(
        messenger: MessengerHandle,
        processor: Processor,
        cancellation_token: CancellationToken,
        authority: EndpointAuthority,
    ) -> Self {
        let endpoints = AnnouncedEndpoints::new(processor.declared_endpoints().clone());
        let failure = NodeFailure::new(cancellation_token.clone());
        let instance = ProducerRef::new(processor.bound_core_node(), processor.bound_instance_id());
        let write_hub = WriteHub::new(
            messenger.clone(),
            instance.clone(),
            processor.process(),
            cancellation_token.clone(),
        );
        let daemon = (authority == EndpointAuthority::Daemon).then(|| {
            OwnDaemon::of(
                messenger.clone(),
                instance.clone(),
                cancellation_token.clone(),
            )
        });
        let device_endpoints = DeviceEndpoints::of(processor.implements(), instance, daemon);
        Self {
            messenger,
            processor,
            cancellation_token,
            shutdown_hooks: Mutex::new(Vec::new()),
            endpoints: Mutex::new(endpoints),
            clock: ClockCell::new(),
            failure,
            write_hub,
            device_endpoints,
        }
    }

    /// Announces the socket the node bound for the endpoint the manifest
    /// declares as `label` under `execution.endpoints`. Called inside
    /// `setup_fn`, after the bind, with the address the listener reports:
    /// the daemon turns it into the URLs an operator opens.
    ///
    /// Refused for a label the manifest does not declare, for a second
    /// announcement of one label, once setup has returned, and for a scheme
    /// or path that breaks [`EndpointBinding`]'s rules.
    pub fn announce_endpoint(&self, label: &str, binding: EndpointBinding) -> Result<()> {
        self.lock_endpoints().announce(label, binding)
    }

    /// Ends the announcement window and checks the set against the
    /// manifest: every declared label must have been announced. The runtime
    /// calls this when `setup_fn` returns; a caller that owns the runner's
    /// lifecycle without going through `NodeBuilder::run` (the test harness
    /// core) does the same once its setup returns. Answers the sealed set, in
    /// label order.
    pub fn seal_endpoints(&self) -> Result<Vec<AnnouncedEndpoint>> {
        self.lock_endpoints().seal()
    }

    /// The endpoints announced so far, in label order, sealed or not.
    pub fn announced_endpoints(&self) -> Vec<AnnouncedEndpoint> {
        self.lock_endpoints().snapshot()
    }

    /// Whether the manifest declares any endpoint, which is what decides
    /// whether the runtime offers the `node_endpoints` service.
    pub(crate) fn declares_endpoints(&self) -> bool {
        self.lock_endpoints().declares_any()
    }

    /// Locks the announced endpoints. A caller that panicked while it held
    /// the lock does not stop later calls from announcing or reading the set.
    fn lock_endpoints(&self) -> MutexGuard<'_, AnnouncedEndpoints> {
        self.endpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Get reference to the messenger handle
    pub fn messenger(&self) -> &MessengerHandle {
        &self.messenger
    }

    /// Get reference to the runtime processor
    pub fn processor(&self) -> &Processor {
        &self.processor
    }

    /// The instance's clock, which `clock::for_node` and
    /// `clock::ClockPublisher::for_node` hand out.
    pub(crate) fn clock_cell(&self) -> &ClockCell {
        &self.clock
    }

    /// The failure a task of the runtime ends this node with.
    pub(crate) fn failure(&self) -> &NodeFailure {
        &self.failure
    }

    /// Takes the failure a task of the runtime ended this node with, such as
    /// the end of its clock's ticks: what `NodeBuilder::run` returns when the
    /// run itself gave no error. `None` when no task ended the node.
    pub fn take_failure(&self) -> Option<crate::error::Error> {
        self.failure.take()
    }

    /// The setup budget of this instance: how long the daemon waits for
    /// `setup_fn` to return once the node answers ready, before it stops the
    /// instance. A setup that waits for something outside the node can give
    /// up with its own reason before this budget runs out. See
    /// [`Processor::setup_timeout`].
    pub fn setup_timeout(&self) -> Duration {
        self.processor.setup_timeout()
    }

    /// Handle onto the scalar pairing slot declared at `link_id` in
    /// `depends_on.pairings` (a `one` or `zero_or_one` slot). Exposes the
    /// slot's live pair: `peer(link_id)?.paired()` returns the current peer
    /// (if any) and `wait_paired()` awaits one. Errors if the manifest
    /// declares no such slot, and panics if it declares one with a
    /// multi-peer cardinality, which is read through [`Self::peer_set`].
    pub fn peer(&self, link_id: &str) -> Result<super::PeerSlot> {
        let cardinality = self.pairing_slot_cardinality(link_id)?;
        if !cardinality.is_scalar() {
            super::pairing::pairing_shape_panic(link_id, "peer()", cardinality.as_str());
        }
        Ok(super::PeerSlot::new(
            link_id,
            cardinality,
            self.peer_set_watch(link_id)?,
        ))
    }

    /// Handle onto the multi-peer pairing slot declared at `link_id` in
    /// `depends_on.pairings` (a `one_or_more` or `zero_or_more` slot).
    /// Exposes every pair the slot holds, in establishment order, through
    /// `members()` or `peers()`. Errors if the manifest declares no such
    /// slot, and panics if it declares one with a scalar cardinality, which
    /// is read through [`Self::peer`].
    pub fn peer_set(&self, link_id: &str) -> Result<super::PeerSlotSet> {
        let cardinality = self.pairing_slot_cardinality(link_id)?;
        if cardinality.is_scalar() {
            super::pairing::pairing_shape_panic(link_id, "peer_set()", cardinality.as_str());
        }
        Ok(super::PeerSlotSet::new(self.peer_set_watch(link_id)?))
    }

    /// The endpoint of the implementation slot `link_id`, which offers one:
    /// whether it is linked, who writes to it, and which writers it takes.
    /// Errors for a slot that offers named endpoints, which
    /// [`Self::open_endpoints`] opens, and when the manifest declares no such
    /// slot.
    pub fn device_endpoint(&self, link_id: &str) -> Result<DeviceEndpoint> {
        self.device_endpoints.at_slot(link_id)
    }

    /// Opens the endpoints `parts` of one robot copy at the implementation
    /// slots that offer named ones: for each slot, the names without the one of
    /// the copy. A slot that `parts` leaves out offers none for the copy.
    ///
    /// `copy` is the name of the robot copy whose parts the endpoints are, or
    /// `None` for a robot outside any copy. In a node that belongs to a copy
    /// itself, `None` stands for that copy.
    ///
    /// Declare what the node serves at the endpoints, then offer them with
    /// [`EndpointGroup::offer`]. The endpoints of one copy are open once: they
    /// are opened again after [`EndpointGroup::withdraw`] returned.
    pub fn open_endpoints(
        &self,
        copy: Option<&str>,
        parts: &BTreeMap<String, Vec<String>>,
    ) -> Result<EndpointGroup> {
        let copy = copy
            .or_else(|| self.copy())
            .map(|copy| {
                Name::new(copy).map_err(|error| crate::error::Error::EndpointsRefused {
                    copy: Some(copy.to_owned()),
                    reason: format!("the copy has no valid name: {error}"),
                })
            })
            .transpose()?;
        self.device_endpoints.open_group(copy, parts)
    }

    /// Checks at the end of setup that each slot that offers one endpoint at
    /// least offers one. The runtime calls this when `setup_fn` returns, beside
    /// [`Self::seal_endpoints`].
    pub fn check_offered_endpoints(&self) -> Result<()> {
        self.device_endpoints.check_offered()
    }

    pub(crate) fn device_endpoints(&self) -> &DeviceEndpoints {
        &self.device_endpoints
    }

    /// This node, as the producer of what it serves.
    pub(crate) fn producer(&self) -> ProducerRef {
        ProducerRef::new(
            self.processor.bound_core_node(),
            self.processor.bound_instance_id(),
        )
    }

    /// The writer slot at `link_id` of this node, on `device`, one of the
    /// devices the slot is bound to.
    pub async fn endpoint_writer(
        &self,
        link_id: &str,
        device: &ProducerRef,
    ) -> Result<EndpointWriter> {
        let endpoint = self.bound_endpoint(link_id, device)?;
        self.write_hub.writer(link_id, &endpoint).await
    }

    /// Who writes to `device`, one of the devices that the contract slot at
    /// `link_id` is bound to, and every change of it. Asks the daemon that runs
    /// the device first, and errors when it does not answer.
    pub async fn watch_writer(&self, link_id: &str, device: &ProducerRef) -> Result<WriterWatch> {
        let endpoint = self.bound_endpoint(link_id, device)?;
        self.write_hub.follow(&endpoint).await?.watch_writer().await
    }

    pub(crate) fn write_hub(&self) -> &WriteHub {
        &self.write_hub
    }

    fn bound_endpoint(&self, link_id: &str, device: &ProducerRef) -> Result<ContractEndpoint> {
        let contract = self.processor.contract_at(link_id)?;
        self.processor.ensure_target_bound(link_id, device)?;
        endpoint_of(device, contract)
    }

    /// The copy this instance belongs to, as the launch composed it; `None`
    /// for an instance run outside a copy.
    pub fn copy(&self) -> Option<&str> {
        self.processor.copy()
    }

    /// The scope of each daemon target this instance serves, keyed by
    /// target name, as the launch gave it: a value of the scope type of the
    /// target's daemon interface. Only an instance of the built-in MCP
    /// server whose exposures name a daemon target has any; every other
    /// instance, and one run standalone, has none.
    pub fn daemon_scopes(&self) -> &BTreeMap<String, serde_json::Value> {
        self.processor.daemon_scopes()
    }

    fn pairing_slot_cardinality(&self, link_id: &str) -> Result<config::node::Cardinality> {
        self.processor
            .pairing_slot_cardinality(link_id)
            .ok_or_else(|| crate::error::Error::UnknownPairingSlot {
                link_id: link_id.to_string(),
            })
    }

    pub(crate) fn peer_set_watch(
        &self,
        link_id: &str,
    ) -> Result<tokio::sync::watch::Receiver<crate::messaging::PeerSetState>> {
        self.processor.peer_set_watch(link_id).ok_or_else(|| {
            crate::error::Error::UnknownPairingSlot {
                link_id: link_id.to_string(),
            }
        })
    }

    /// Handle onto the scalar observer slot declared at `link_id` in
    /// `depends_on.pairing_observers` (a `one` or `zero_or_one` slot). Exposes
    /// the slot's observed source, through the accessor its cardinality declares:
    /// `observation_slot(link_id)?.sole_source()` for a `one` slot, which always
    /// observes a pairing, and `observation_slot(link_id)?.source()` for a
    /// `zero_or_one` slot, which answers `None` where the deployment wrote it
    /// vacant. Errors if the manifest declares no such observer slot, and panics
    /// if it declares one with a multi-member cardinality, which is read through
    /// [`Self::observation_slot_set`] instead.
    pub fn observation_slot(&self, link_id: &str) -> Result<super::ObservationSlot> {
        let cardinality = self.observation_slot_cardinality(link_id)?;
        if !cardinality.is_scalar() {
            super::observation::observer_shape_panic(
                link_id,
                "observation_slot()",
                cardinality.as_str(),
            );
        }
        Ok(super::ObservationSlot::new(
            link_id,
            cardinality,
            self.observation_slot_watch(link_id)?,
        ))
    }

    /// Handle onto the multi-member observer slot declared at `link_id` in
    /// `depends_on.pairing_observers` (a `one_or_more` or `zero_or_more` slot).
    /// Exposes every pairing the slot observes, in plan order, through the
    /// accessor its cardinality declares:
    /// `observation_slot_set(link_id)?.non_empty_sources()` for a `one_or_more`
    /// slot, whose set is never empty, and
    /// `observation_slot_set(link_id)?.sources()` for a `zero_or_more` slot,
    /// whose set is empty where the plan bound no pairing. Errors if the
    /// manifest declares no such observer slot, and panics if it declares one
    /// with a scalar cardinality, which is read through
    /// [`Self::observation_slot`] instead.
    pub fn observation_slot_set(&self, link_id: &str) -> Result<super::ObservationSlotSet> {
        let cardinality = self.observation_slot_cardinality(link_id)?;
        if cardinality.is_scalar() {
            super::observation::observer_shape_panic(
                link_id,
                "observation_slot_set()",
                cardinality.as_str(),
            );
        }
        Ok(super::ObservationSlotSet::new(
            link_id,
            cardinality,
            self.observation_slot_watch(link_id)?,
        ))
    }

    fn observation_slot_cardinality(&self, link_id: &str) -> Result<config::node::Cardinality> {
        self.processor
            .observation_slot_cardinality(link_id)
            .ok_or_else(|| crate::error::Error::UnknownObservationSlot {
                link_id: link_id.to_string(),
            })
    }

    pub(crate) fn observation_slot_watch(
        &self,
        link_id: &str,
    ) -> Result<tokio::sync::watch::Receiver<crate::messaging::ObservationState>> {
        self.processor
            .observation_slot_watch(link_id)
            .ok_or_else(|| crate::error::Error::UnknownObservationSlot {
                link_id: link_id.to_string(),
            })
    }

    /// Get the cancellation token for coordinating graceful shutdown.
    ///
    /// The token fires on every stop path: `peppy node stop`, the daemon
    /// tearing the stack down, SIGINT/SIGTERM, and daemon-liveness loss. Use it
    /// to stop in-flight work in long-running tasks:
    /// ```ignore
    /// let token = node_runner.cancellation_token().clone();
    /// tokio::spawn(async move {
    ///     loop {
    ///         tokio::select! {
    ///             _ = token.cancelled() => break,
    ///             _ = do_work() => {}
    ///         }
    ///     }
    /// });
    /// ```
    ///
    /// Do NOT run cleanup (hardware teardown, lock release) from a spawned task
    /// observing this token: once the token fires, `NodeBuilder::run` returns
    /// and the runtime is torn down, so a detached task is not guaranteed to be
    /// polled again. Register cleanup with [`Self::on_shutdown`] instead; the
    /// runtime awaits those hooks before it returns.
    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    /// Register an async cleanup hook to run when the node shuts down.
    ///
    /// Hooks run on every shutdown path (`peppy node stop`, daemon teardown,
    /// SIGINT/SIGTERM, daemon-liveness loss, Ctrl+C in standalone mode, and a
    /// `setup_fn` error) after the cancellation token has been cancelled and
    /// before `NodeBuilder::run` returns. This is the place for hardware
    /// teardown, lock release, and state flushing; unlike a spawned task
    /// observing the cancellation token, a hook is guaranteed to be awaited
    /// before the runtime is torn down. The messenger is still connected while
    /// hooks run, so they can use messaging (e.g. `datastore::remove`).
    ///
    /// Hooks run sequentially in reverse registration order (last registered,
    /// first run), mirroring how resources acquired early in setup are released
    /// last. All hooks share one grace window
    /// (`peppy_config.lifecycle.shutdown_grace_secs`, shipped to the node by
    /// the daemon): cleanup that exceeds it is abandoned mid-await, and on stop
    /// paths the daemon force-kills the process at the same deadline. A hook
    /// that panics is logged and skipped; the remaining hooks still run.
    ///
    /// Register hooks during setup. A hook registered after shutdown has begun
    /// (i.e. after the cancellation token fired) may never run.
    pub fn on_shutdown<F>(&self, hook: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.shutdown_hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Box::pin(hook));
    }

    /// Run the registered shutdown hooks, bounded collectively by `grace`.
    ///
    /// Called by `NodeBuilder::run` after the cancellation token has been
    /// cancelled, on every exit path. Takes the hooks out of the registry, so
    /// a second call (and any `Arc<NodeRunner>` reference cycle through a hook
    /// closure) is harmless.
    ///
    /// Public because a caller that owns the runner's lifecycle without going
    /// through `NodeBuilder::run` (the test harness core here and its Python
    /// twin over `NodeRunner.new_standalone`) is responsible for this exact
    /// convergence step itself; the sensible grace to pass is
    /// [`Processor::shutdown_grace`](crate::runtime::Processor::shutdown_grace).
    pub async fn run_shutdown_hooks(&self, grace: Duration) {
        let hooks: Vec<ShutdownHook> = std::mem::take(
            &mut *self
                .shutdown_hooks
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        if hooks.is_empty() {
            return;
        }
        let count = hooks.len();
        info!("Running {count} shutdown hook(s) within a {grace:?} grace window");
        let run_all = async {
            // Reverse registration order: tear down in the opposite order of
            // setup, like destructors.
            for (idx, hook) in hooks.into_iter().rev().enumerate() {
                if std::panic::AssertUnwindSafe(hook)
                    .catch_unwind()
                    .await
                    .is_err()
                {
                    error!(
                        "Shutdown hook {}/{count} panicked; continuing with remaining hooks",
                        idx + 1
                    );
                }
            }
        };
        if tokio::time::timeout(grace, run_all).await.is_err() {
            warn!(
                "Shutdown hooks did not finish within the {grace:?} grace window; \
                 exiting with cleanup incomplete"
            );
        }
    }
}
