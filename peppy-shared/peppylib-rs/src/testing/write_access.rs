//! Write access in a harness: the daemon of the devices, the devices and the
//! mocked writers. The turns come from the [`WriteAuthority`] that a daemon
//! runs, so a node meets the same answers here as in a stack.

use super::{READINESS_TIMEOUT, connect_messenger};
use crate::ServiceMessenger;
use crate::error::{Error, Result};
use crate::messaging::{
    MessengerHandle, SenderTarget, ServiceAnswer, Subscription, TopicBuffer, TopicMessenger,
};
use crate::runtime::{CancellationToken, NodeRunner, TaskHandle, spawn};
use crate::services::refusal;
use crate::types::{Message, Payload};
use crate::write_access::{
    DeviceEndpoint, EndpointWriter, Freed, ProcessCounter, Turn, TurnNews, WriteAuthority,
    WriteGate, WriteGrant, WriteHub, WritePorts, WriterStanding, WriterWatch,
};
use config::node::{QoSProfile, WriteAccess};
use config::runtime::ProducerRef;
use config::write_access::{
    ContractKey, ProcessId, TurnId, WriteEndpoint, WriteState, WriteTurn, WriterRef,
};
use core_node_api::encoding::{
    WriteAck, WriteAcquireRequest, WriteReleaseRequest, WriteStateRequest, WriteStateResponse,
};
use core_node_api::{ServiceId, names};
use pmi::MessengerPublisher;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use tokio::sync::watch;

/// The core node of the mocked writers.
const MOCK_WRITER_CORE_NODE: &str = "mock-core";

/// The processes of the mocked writers. A mock that takes the instance id of one
/// that ended is a new writer, as the next start of a node is.
static MOCK_PROCESSES: ProcessCounter = ProcessCounter::starting_at(0);

/// The daemons of the harnesses of this process, by router and core node. Two
/// mocks on one core node have one daemon, as two instances of one machine do.
static DAEMONS: LazyLock<tokio::sync::Mutex<HashMap<DaemonKey, Weak<Daemon>>>> =
    LazyLock::new(tokio::sync::Mutex::default);

type DaemonKey = (String, u16, String);

/// The daemon of the devices on one core node, as far as write access goes.
/// Clones share one daemon, which ends with the last of them.
#[derive(Debug, Clone)]
struct WriteDaemon {
    daemon: Arc<Daemon>,
}

#[derive(Debug)]
struct Daemon {
    core_node: String,
    authority: Arc<WriteAuthority<HarnessPorts>>,
    serving: Vec<TaskHandle<()>>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        for serving in &self.serving {
            serving.abort();
        }
    }
}

/// Every device runs in this process, and every writer is linked until a test
/// says otherwise.
#[derive(Debug)]
struct HarnessPorts {
    devices: Mutex<HashMap<WriteEndpoint, DeviceEndpoint>>,
    standings: Mutex<HashMap<WriterRef, WriterStanding>>,
    news: TurnNews,
}

impl HarnessPorts {
    fn device(&self, endpoint: &WriteEndpoint) -> std::result::Result<DeviceEndpoint, String> {
        self.devices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(endpoint)
            .cloned()
            .ok_or_else(|| format!("the harness runs no {endpoint}"))
    }
}

impl WritePorts for HarnessPorts {
    async fn install(
        &self,
        endpoint: &WriteEndpoint,
        state: &WriteState,
    ) -> std::result::Result<(), String> {
        if self.device(endpoint)?.gate().install(state.clone()).await {
            Ok(())
        } else {
            Err("a newer state replaced this one".to_owned())
        }
    }

    async fn admit(
        &self,
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
        access: WriteAccess,
    ) -> std::result::Result<(), String> {
        self.device(endpoint)?.admits(writer, access)
    }

    async fn standing(&self, _endpoint: &WriteEndpoint, writer: &WriterRef) -> WriterStanding {
        self.standings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(writer)
            .cloned()
            .unwrap_or(WriterStanding::Linked)
    }

    async fn announce(&self, endpoint: &WriteEndpoint, state: &WriteState) {
        if let Err(error) = self.news.tell(endpoint, state).await {
            tracing::warn!("the harness did not tell who writes to {endpoint}: {error}");
        }
    }
}

impl WriteDaemon {
    /// The daemon of `core_node` on the router at `host:port`, started when no
    /// other mock of this process started it.
    async fn on(host: &str, port: u16, core_node: &str) -> Result<Self> {
        let key = (host.to_owned(), port, core_node.to_owned());
        let mut daemons = DAEMONS.lock().await;
        if let Some(daemon) = daemons.get(&key).and_then(Weak::upgrade) {
            return Ok(Self { daemon });
        }
        daemons.retain(|_, daemon| daemon.strong_count() > 0);
        let messenger = connect_messenger(host, port).await?;
        let identity = ProducerRef::new(core_node, "harness-daemon");
        let authority = Arc::new(WriteAuthority::new(
            epoch_ms()?,
            HarnessPorts {
                devices: Mutex::default(),
                standings: Mutex::default(),
                news: TurnNews::declare(&messenger, &identity).await?,
            },
        ));
        let mut serving = Vec::new();
        for service in [
            ServiceId::WriteAcquire,
            ServiceId::WriteRelease,
            ServiceId::WriteState,
        ] {
            serving.push(serve(&messenger, &identity, service, Arc::clone(&authority)).await?);
        }
        let daemon = Arc::new(Daemon {
            core_node: core_node.to_owned(),
            authority,
            serving,
        });
        daemons.insert(key, Arc::downgrade(&daemon));
        Ok(Self { daemon })
    }

    /// The endpoint of `device` in the instance `instance_id` of this daemon.
    fn endpoint_of(&self, instance_id: &str, device: &DeviceEndpoint) -> WriteEndpoint {
        WriteEndpoint {
            device: ProducerRef::new(&self.daemon.core_node, instance_id),
            contract: device.contract().clone(),
        }
    }

    /// Runs `device`, which is in this process, as `endpoint`.
    async fn run_device(&self, endpoint: &WriteEndpoint, device: DeviceEndpoint) {
        self.daemon
            .authority
            .ports()
            .devices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(endpoint.clone(), device);
        for refused in self
            .daemon
            .authority
            .device_up(std::slice::from_ref(endpoint))
            .await
        {
            tracing::warn!("{} was refused: {}", refused.writer, refused.reason);
        }
    }

    /// Links `writer` to `endpoint`, as the daemon of the writer does at its
    /// start. The error is the reason of the refusal.
    async fn link(
        &self,
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
        access: WriteAccess,
    ) -> std::result::Result<(), String> {
        self.daemon.authority.link(endpoint, writer, access).await
    }

    /// Removes the link of `writer`, as its daemon does at its end.
    async fn unlink(
        &self,
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
    ) -> std::result::Result<(), String> {
        self.daemon.authority.unlink(endpoint, writer).await
    }

    /// Frees `endpoint`, as an operator does with `peppy node free`.
    async fn free(&self, endpoint: &WriteEndpoint) -> Vec<Freed> {
        self.daemon
            .authority
            .free(std::slice::from_ref(endpoint))
            .await
    }

    /// Answers `standing` for `writer` from now on, in the place of its
    /// daemon.
    fn set_standing(&self, writer: &WriterRef, standing: WriterStanding) {
        self.daemon
            .authority
            .ports()
            .standings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(writer.clone(), standing);
    }
}

fn epoch_ms() -> Result<u64> {
    Ok(crate::clock::wall_now_ns()? / 1_000_000)
}

async fn serve(
    messenger: &MessengerHandle,
    identity: &ProducerRef,
    service: ServiceId,
    authority: Arc<WriteAuthority<HarnessPorts>>,
) -> Result<TaskHandle<()>> {
    let mut requests = ServiceMessenger::listen(
        messenger,
        &identity.core_node,
        &identity.instance_id,
        SenderTarget::node(&identity.core_node, names::CORE_NODE_TAG)?,
        service.name(),
    )
    .await?;
    Ok(spawn(async move {
        loop {
            let authority = Arc::clone(&authority);
            let answering = requests
                .spawn_next_request_handler(async move |context| {
                    answer(service, &authority, &context.message().payload_bytes()).await
                })
                .await;
            if !matches!(answering, Ok(Some(_))) {
                return;
            }
        }
    }))
}

async fn answer(
    service: ServiceId,
    authority: &WriteAuthority<HarnessPorts>,
    request: &[u8],
) -> ServiceAnswer {
    let answer = match service {
        ServiceId::WriteAcquire => {
            let request = WriteAcquireRequest::decode(request).map_err(refusal)?;
            authority
                .acquire(&request.endpoint, &request.writer, request.attempt)
                .await
                .encode()
        }
        ServiceId::WriteRelease => {
            let request = WriteReleaseRequest::decode(request).map_err(refusal)?;
            authority
                .release(&request.endpoint, &request.writer, request.attempt)
                .await
                .map_err(refusal)?;
            WriteAck.encode()
        }
        ServiceId::WriteState => {
            let request = WriteStateRequest::decode(request).map_err(refusal)?;
            WriteStateResponse(authority.state(&request.endpoint).await).encode()
        }
        other => {
            return Err(refusal(format!(
                "the harness does not serve {}",
                other.name()
            )));
        }
    };
    answer.map_err(refusal)
}

/// A device of a harness, with the daemon that gives its writers their turns:
/// the mock that the node under test sends commands to, or the node under test
/// itself. Clones share one device.
#[derive(Debug, Clone)]
pub struct HarnessDevice {
    messenger: MessengerHandle,
    daemon: WriteDaemon,
    device: DeviceEndpoint,
    endpoint: WriteEndpoint,
    /// Whether the daemon runs the device, so that it takes writers.
    runs: watch::Receiver<bool>,
}

impl HarnessDevice {
    /// Runs the mock `instance_id`, which implements `contract`, on the router
    /// that `messenger` is connected to.
    pub async fn mock(
        messenger: &MessengerHandle,
        core_node: &str,
        instance_id: &str,
        contract: ContractKey,
    ) -> Result<Self> {
        let daemon = daemon_beside(messenger, core_node).await?;
        let device = DeviceEndpoint::new(contract);
        let endpoint = daemon.endpoint_of(instance_id, &device);
        daemon.run_device(&endpoint, device.clone()).await;
        Ok(Self {
            messenger: messenger.clone(),
            daemon,
            device,
            endpoint,
            runs: watch::channel(true).1,
        })
    }

    /// The contract that `node` implements at `link_id`. The node takes its
    /// first writer once `set_up` says that its setup returned, as in a stack.
    pub async fn of_node(
        messenger: &MessengerHandle,
        node: &NodeRunner,
        link_id: &str,
        mut set_up: watch::Receiver<bool>,
    ) -> Result<Self> {
        let daemon = daemon_beside(messenger, node.processor().bound_core_node()).await?;
        let device = node.device_endpoint(link_id)?;
        let endpoint = daemon.endpoint_of(node.processor().bound_instance_id(), &device);
        let (running, runs) = watch::channel(false);
        spawn({
            let (daemon, device, endpoint) = (daemon.clone(), device.clone(), endpoint.clone());
            async move {
                if set_up.wait_for(|set_up| *set_up).await.is_err() {
                    return;
                }
                daemon.run_device(&endpoint, device).await;
                running.send_replace(true);
            }
        });
        Ok(Self {
            messenger: messenger.clone(),
            daemon,
            device,
            endpoint,
            runs,
        })
    }

    /// Links the writer slot `link_id` of `node` to the device, as the daemon
    /// of the node does at its start.
    pub async fn link(&self, node: &ProducerRef, link_id: &str, access: WriteAccess) -> Result<()> {
        let writer = writer_slot(node, link_id);
        self.daemon
            .link(&self.endpoint, &writer, access)
            .await
            .map_err(|reason| refused(&self.endpoint, reason))
    }

    /// Links the mocked writer `instance_id` to the device, once the device
    /// runs. The error names the writer that excludes it, or gives the reason
    /// of the device.
    pub async fn writer_as(&self, instance_id: &str, access: WriteAccess) -> Result<MockWriter> {
        if self.runs.clone().wait_for(|runs| *runs).await.is_err() {
            return Err(Error::Io(std::io::Error::other(format!(
                "{} takes no writer: the setup of its node did not return",
                self.endpoint
            ))));
        }
        let identity = ProducerRef::new(MOCK_WRITER_CORE_NODE, instance_id);
        MockWriter::link(self, &identity, access).await
    }

    /// Subscribes to every command that writers send to the device on one
    /// topic.
    pub async fn commands(&self, topic: &str, qos: QoSProfile) -> Result<HarnessCommands> {
        let WriteEndpoint { device, contract } = &self.endpoint;
        let subscription = TopicMessenger::subscribe_written_to(
            &self.messenger,
            &device.core_node,
            &device.instance_id,
            SenderTarget::contract(&contract.name, &contract.tag)?,
            device,
            topic,
            qos,
            TopicBuffer::KeepLatest,
        )
        .await?;
        Ok(HarnessCommands { subscription })
    }

    pub fn endpoint(&self) -> &WriteEndpoint {
        &self.endpoint
    }

    /// The writer whose commands the device takes now.
    pub fn writer(&self) -> Option<WriterRef> {
        self.device.writer()
    }

    /// The turn whose commands the device takes now.
    pub fn turn(&self) -> Option<TurnId> {
        self.device
            .gate()
            .watch()
            .borrow()
            .as_ref()
            .map(|turn| turn.id)
    }

    /// The writer of the device and every change of it.
    pub fn watch_writer(&self) -> WriterWatch {
        self.device.watch_writer()
    }

    /// Ends the turn of the writer, as an operator does with
    /// `peppy node free`.
    pub async fn free(&self) {
        self.daemon.free(&self.endpoint).await;
    }

    /// Ends the turns of the device as the end of its process does, once its
    /// daemon noticed that.
    pub fn stop(&self) {
        let (daemon, instance_id) = (
            self.daemon.clone(),
            self.endpoint.device.instance_id.clone(),
        );
        spawn(async move { daemon.daemon.authority.device_down(&instance_id).await });
    }
}

/// Every command that writers send to a device on one topic, in order. Unlike
/// the device it also yields the command of a turn that ended, so a test that
/// reads late misses nothing. It keeps the newest unread commands, up to the
/// queue size of the topic's QoS tier.
#[derive(Debug)]
pub struct HarnessCommands {
    subscription: Subscription,
}

impl HarnessCommands {
    /// The next command, with the turn that it was sent under. A message that
    /// names no turn is no command and never surfaces. `None` once the session
    /// closes.
    pub async fn on_next_message(&mut self) -> Option<(TurnId, Message)> {
        loop {
            let message = self.subscription.on_next_message().await?;
            if let Some(turn) = message.turn() {
                return Some((turn, message));
            }
        }
    }
}

/// A mocked writer of a [`HarnessDevice`].
#[derive(Debug)]
pub struct MockWriter {
    messenger: MessengerHandle,
    daemon: WriteDaemon,
    writer: WriterRef,
    access: WriteAccess,
    endpoint: EndpointWriter,
    shutdown: CancellationToken,
}

impl MockWriter {
    async fn link(
        device: &HarnessDevice,
        identity: &ProducerRef,
        access: WriteAccess,
    ) -> Result<Self> {
        let HarnessDevice {
            messenger,
            daemon,
            endpoint,
            ..
        } = device;
        let writer = WriterRef {
            process: MOCK_PROCESSES.next(),
            ..writer_slot(identity, "mock_writer")
        };
        daemon
            .link(endpoint, &writer, access)
            .await
            .map_err(|reason| refused(endpoint, reason))?;
        let shutdown = CancellationToken::new();
        let hub = WriteHub::new(
            messenger.clone(),
            identity.clone(),
            writer.process,
            shutdown.clone(),
        );
        let endpoint = hub.writer(&writer.link_id, endpoint).await?;
        if access == WriteAccess::WhileLinked {
            endpoint.wait_linked().await;
        }
        Ok(Self {
            messenger: messenger.clone(),
            daemon: daemon.clone(),
            writer,
            access,
            endpoint,
            shutdown,
        })
    }

    /// Asks for the turn of an `on_demand` mock.
    pub async fn acquire(&self) -> Result<WriteGrant> {
        self.endpoint.acquire().await
    }

    /// Declares the publisher of one topic to the device.
    pub async fn publisher(&self, topic: &str, qos: QoSProfile) -> Result<MockCommandPublisher> {
        let endpoint = self.endpoint.endpoint();
        let publisher = TopicMessenger::declare_device_publisher(
            &self.messenger,
            &self.writer.instance.core_node,
            &self.writer.instance.instance_id,
            SenderTarget::contract(&endpoint.contract.name, &endpoint.contract.tag)?,
            topic,
            &endpoint.device,
            qos,
        )
        .await?;
        Ok(MockCommandPublisher {
            messenger: self.messenger.clone(),
            publisher: Arc::new(publisher),
            endpoint: self.endpoint.clone(),
            identity: self.writer.instance.clone(),
            topic: topic.to_owned(),
            matched: Arc::default(),
        })
    }

    /// The writer slot of the mock on the device.
    pub fn endpoint(&self) -> &EndpointWriter {
        &self.endpoint
    }

    pub fn identity(&self) -> &WriterRef {
        &self.writer
    }

    pub fn access(&self) -> WriteAccess {
        self.access
    }

    /// Ends the mock as the end of its process does: its daemon removes the
    /// link, and the turn ends with it.
    pub async fn stop(self) -> Result<()> {
        let endpoint = self.endpoint.endpoint();
        self.daemon
            .unlink(endpoint, &self.writer)
            .await
            .map_err(|reason| refused(endpoint, reason))
    }

    /// Ends the mock without a word of it: the daemon of the device finds out
    /// when it asks.
    pub fn crash(self) {
        self.daemon.set_standing(&self.writer, WriterStanding::Gone);
    }

    /// Cuts the daemon of the mock off, so that nobody can tell whether the
    /// mock still runs.
    pub fn cut_off(&self) {
        let reason = "the mock is cut off".to_owned();
        self.daemon
            .set_standing(&self.writer, WriterStanding::Unknown(reason));
    }
}

impl Drop for MockWriter {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// The turns of one device, for a unit test of device code with no harness, no
/// daemon and no messages.
#[derive(Debug, Default)]
pub struct MockTurns {
    gate: WriteGate,
    installed: AtomicU64,
}

impl MockTurns {
    /// Ends the turn that runs, if any, and starts one of the writer
    /// `instance_id`. Waits until the permits of the turn before it are
    /// dropped, as a daemon does.
    pub async fn start(&self, instance_id: &str) -> Turn {
        let turn = TurnId::new(self.next()).expect("the count starts at 1");
        let writer = writer_slot(
            &ProducerRef::new(MOCK_WRITER_CORE_NODE, instance_id),
            "mock_writer",
        );
        self.install(turn.get(), Some((turn, writer))).await;
        self.gate
            .take(Some(turn))
            .expect("the turn was installed last")
    }

    /// Ends the turn that runs, if any, and waits until its permits are
    /// dropped.
    pub async fn end(&self) {
        self.install(self.next(), None).await;
    }

    fn next(&self) -> u64 {
        self.installed.fetch_add(1, Ordering::Relaxed) + 1
    }

    async fn install(&self, sequence: u64, turn: Option<(TurnId, WriterRef)>) {
        self.gate
            .install(WriteState {
                epoch: 1,
                sequence,
                turn: turn.map(|(id, writer)| WriteTurn {
                    id,
                    writer,
                    access: WriteAccess::OnDemand,
                }),
            })
            .await;
    }
}

/// Publishes one topic of a [`MockWriter`]. The first publish waits until the
/// subscription of the device is visible, as the one of a
/// [`TestTopicPublisher`](super::TestTopicPublisher) does.
#[derive(Debug, Clone)]
pub struct MockCommandPublisher {
    messenger: MessengerHandle,
    publisher: Arc<MessengerPublisher>,
    endpoint: EndpointWriter,
    identity: ProducerRef,
    topic: String,
    /// Whether the device's subscription was seen.
    matched: Arc<AtomicBool>,
}

impl MockCommandPublisher {
    /// Publishes as a command of `turn`, the one of a grant, also after it
    /// ended: a device drops a late command, and a test can send one.
    pub async fn publish_in_turn(&self, turn: TurnId, payload: Payload) -> Result<()> {
        self.send(Some(turn), payload).await
    }

    /// Publishes under the turn that the mock has, or with no turn when it has
    /// none.
    pub async fn publish(&self, payload: Payload) -> Result<()> {
        self.send(self.endpoint.linked_turn(), payload).await
    }

    async fn send(&self, turn: Option<TurnId>, payload: Payload) -> Result<()> {
        self.wait_for_device().await?;
        self.publisher
            .publish_in_turn(payload.into_inner(), turn)
            .await
            .map_err(Error::PeppyMessagingInterface)
    }
}

impl MockCommandPublisher {
    async fn wait_for_device(&self) -> Result<()> {
        if self.matched.load(Ordering::Relaxed) {
            return Ok(());
        }
        let endpoint = self.endpoint.endpoint();
        let visible = TopicMessenger::wait_for_device_subscriber(
            &self.messenger,
            &self.identity.core_node,
            &self.identity.instance_id,
            SenderTarget::contract(&endpoint.contract.name, &endpoint.contract.tag)?,
            &self.topic,
            &endpoint.device,
            READINESS_TIMEOUT,
        )
        .await?;
        if !visible {
            return Err(Error::Io(std::io::Error::other(format!(
                "{endpoint} did not subscribe to `{}` within {READINESS_TIMEOUT:?}",
                self.topic
            ))));
        }
        self.matched.store(true, Ordering::Relaxed);
        Ok(())
    }
}

fn writer_slot(instance: &ProducerRef, link_id: &str) -> WriterRef {
    WriterRef {
        instance: instance.clone(),
        link_id: link_id.to_owned(),
        process: ProcessId::default(),
    }
}

fn refused(endpoint: &WriteEndpoint, reason: String) -> Error {
    Error::WriteAccessRefused {
        endpoint: endpoint.to_string(),
        reason,
    }
}

/// The daemon of `core_node` on the router that `messenger` is connected to.
async fn daemon_beside(messenger: &MessengerHandle, core_node: &str) -> Result<WriteDaemon> {
    let (host, port) = messenger.messaging_endpoint().await.ok_or_else(|| {
        Error::Io(std::io::Error::other(
            "a device of a harness needs a session on a router",
        ))
    })?;
    WriteDaemon::on(&host, port, core_node).await
}
