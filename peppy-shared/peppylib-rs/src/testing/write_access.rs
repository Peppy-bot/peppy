//! The links of a harness: the daemon of the devices, the devices, the mocked
//! writers and the mocked readers. The turns come from the [`WriteAuthority`]
//! that a daemon runs, so a node meets the same answers here as in a stack.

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
    ConsumerStanding, DeviceEndpoint, DeviceEndpoints, EndpointGroupOffer, EndpointWriter, Freed,
    ProcessCounter, RefusedLink, StateNews, Turn, WriteAuthority, WriteEpoch, WriteGate,
    WriteGrant, WriteHub, WritePorts, WriterWatch, endpoint_of,
};
use config::node::{QoSProfile, WriteAccess};
use config::runtime::{EndpointRef, ProducerRef};
use config::write_access::{
    ConsumerRef, ContractEndpoint, ContractKey, EndpointState, LinkAccess, ProcessId, Standing,
    TurnId, WriteTurn, WriterRef,
};
use core_node_api::encoding::{
    EndpointOfferRequest, EndpointStateRequest, EndpointStateResponse, EndpointWithdrawRequest,
    LinkAck, WriteAcquireRequest, WriteReleaseRequest,
};
use core_node_api::{ServiceId, names};
use pmi::MessengerPublisher;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use tokio::sync::watch;

/// The core node of the mocked consumers.
const MOCK_CONSUMER_CORE_NODE: &str = "mock-core";

/// The processes of the mocked consumers. A mock that takes the instance id of
/// one that ended is a new consumer, as the next start of a node is.
static MOCK_PROCESSES: ProcessCounter = ProcessCounter::new(WriteEpoch(0));
static MOCK_EPOCH: AtomicU32 = AtomicU32::new(0);

/// The daemons of the harnesses of this process, by router and core node. Two
/// mocks on one core node have one daemon, as two instances of one machine do.
static DAEMONS: LazyLock<tokio::sync::Mutex<HashMap<DaemonKey, Weak<Daemon>>>> =
    LazyLock::new(tokio::sync::Mutex::default);

type DaemonKey = (String, u16, String);

/// The daemon of the devices on one core node, as far as the links to their
/// endpoints go. Clones share one daemon, which ends with the last of them.
#[derive(Debug, Clone)]
struct WriteDaemon {
    daemon: Arc<Daemon>,
}

#[derive(Debug)]
struct Daemon {
    core_node: String,
    authority: Arc<WriteAuthority<HarnessPorts>>,
    /// The groups that the mocks of the daemon offered. Its lock orders the
    /// starts of the mocks.
    mock_groups: tokio::sync::Mutex<u64>,
    serving: Vec<TaskHandle<()>>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        for serving in &self.serving {
            serving.abort();
        }
    }
}

/// Every device runs in this process, and every consumer is linked until a test
/// says otherwise.
#[derive(Debug)]
struct HarnessPorts {
    /// The devices, by their instance id.
    devices: Mutex<HashMap<String, Device>>,
    standings: Mutex<HashMap<ConsumerRef, ConsumerStanding>>,
    news: StateNews,
}

/// A device of the harness, with its endpoints.
#[derive(Debug)]
enum Device {
    /// The endpoints that the mocks of one instance stand for.
    Mocks(Vec<DeviceEndpoint>),
    Node(DeviceEndpoints),
}

impl HarnessPorts {
    fn device(&self, endpoint: &ContractEndpoint) -> std::result::Result<DeviceEndpoint, String> {
        let devices = self.devices.lock().unwrap_or_else(PoisonError::into_inner);
        match devices.get(&endpoint.device().instance_id) {
            Some(Device::Mocks(mocks)) => mocks
                .iter()
                .find(|mock| mock.name() == endpoint.name())
                .cloned(),
            Some(Device::Node(endpoints)) => endpoints.find(endpoint.name()),
            None => None,
        }
        .ok_or_else(|| format!("the harness runs no {endpoint}"))
    }

    fn add_node(&self, instance_id: &str, endpoints: DeviceEndpoints) {
        self.devices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(instance_id.to_owned(), Device::Node(endpoints));
    }

    /// Adds `mock` to the ones of `instance_id`, in the place of an earlier one
    /// with its name. Answers the names of all of them.
    fn add_mock(&self, instance_id: &str, mock: DeviceEndpoint) -> Vec<EndpointRef> {
        let mut devices = self.devices.lock().unwrap_or_else(PoisonError::into_inner);
        let mut mocks = match devices.remove(instance_id) {
            Some(Device::Mocks(mocks)) => mocks,
            Some(Device::Node(_)) | None => Vec::new(),
        };
        mocks.retain(|other| other.name() != mock.name());
        mocks.push(mock);
        let names = mocks.iter().map(|mock| mock.name().clone()).collect();
        devices.insert(instance_id.to_owned(), Device::Mocks(mocks));
        names
    }
}

impl WritePorts for HarnessPorts {
    async fn install(
        &self,
        endpoint: &ContractEndpoint,
        state: &EndpointState,
    ) -> std::result::Result<(), String> {
        if self.device(endpoint)?.gate().install(state.clone()).await {
            Ok(())
        } else {
            Err("a newer state replaced this one".to_owned())
        }
    }

    async fn admit(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        access: WriteAccess,
    ) -> std::result::Result<(), String> {
        self.device(endpoint)?.admits(writer, access)
    }

    async fn standing(
        &self,
        _endpoint: &ContractEndpoint,
        consumer: &ConsumerRef,
    ) -> ConsumerStanding {
        self.standings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(consumer)
            .cloned()
            .unwrap_or(ConsumerStanding::Linked)
    }

    async fn announce(&self, endpoint: &ContractEndpoint, state: &EndpointState) {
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
        let previous = MOCK_EPOCH
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |epoch| {
                epoch.checked_add(1)
            })
            .map_err(|_| other("the harness exhausted its daemon starts".to_owned()))?;
        let authority = Arc::new(WriteAuthority::new(
            WriteEpoch(previous + 1),
            HarnessPorts {
                devices: Mutex::default(),
                standings: Mutex::default(),
                news: StateNews::declare(&messenger, &identity).await?,
            },
        ));
        let mut serving = Vec::new();
        serving.push(spawn({
            let authority = Arc::clone(&authority);
            async move { authority.keep_settled().await }
        }));
        for service in [
            ServiceId::WriteAcquire,
            ServiceId::WriteRelease,
            ServiceId::EndpointState,
            ServiceId::EndpointOffer,
            ServiceId::EndpointWithdraw,
        ] {
            serving.push(serve(&messenger, &identity, service, Arc::clone(&authority)).await?);
        }
        let daemon = Arc::new(Daemon {
            core_node: core_node.to_owned(),
            authority,
            mock_groups: tokio::sync::Mutex::default(),
            serving,
        });
        daemons.insert(key, Arc::downgrade(&daemon));
        Ok(Self { daemon })
    }

    /// The endpoint `device` of the instance `instance_id` of this daemon.
    fn endpoint_of(&self, instance_id: &str, device: &DeviceEndpoint) -> ContractEndpoint {
        ContractEndpoint::new(
            ProducerRef::new(&self.daemon.core_node, instance_id),
            device.name().clone(),
            device.contract().clone(),
        )
    }

    /// Runs `mock`, one endpoint of the instance `instance_id`. A mock that
    /// joins others of one robot copy offers all of them again, which ends the
    /// turns of their writers.
    async fn run_mock(&self, instance_id: &str, mock: DeviceEndpoint) {
        let mut last_group = self.daemon.mock_groups.lock().await;
        let authority = &self.daemon.authority;
        let endpoint = self.endpoint_of(instance_id, &mock);
        let mocks = authority.ports().add_mock(instance_id, mock);
        let refused = match endpoint.name().member() {
            None => authority.device_up(instance_id, &[endpoint]).await,
            Some(joined) => {
                *last_group += 1;
                let mut slots = BTreeMap::<_, BTreeSet<_>>::new();
                for name in &mocks {
                    if let Some(member) = name.member()
                        && member.copy() == joined.copy()
                    {
                        let parts = slots.entry(name.slot().clone()).or_default();
                        parts.insert(member.part().clone());
                    }
                }
                let offer = EndpointGroupOffer {
                    id: *last_group,
                    copy: joined.copy().cloned(),
                    slots,
                };
                authority.offer(instance_id, offer).await
            }
        };
        warn_refused(&refused);
    }

    /// Runs the node `instance_id` with `endpoints`, once its setup returned.
    async fn node_is_set_up(&self, instance_id: &str, endpoints: &DeviceEndpoints) {
        let scalar: Vec<ContractEndpoint> = endpoints
            .of_scalar_slots()
            .iter()
            .map(|endpoint| self.endpoint_of(instance_id, endpoint))
            .collect();
        warn_refused(&self.daemon.authority.device_up(instance_id, &scalar).await);
    }

    /// Links `consumer` to `endpoint`, as the daemon of the consumer does at its
    /// start. The error is the reason of the refusal.
    async fn link(
        &self,
        endpoint: &ContractEndpoint,
        consumer: &ConsumerRef,
        access: LinkAccess,
    ) -> std::result::Result<(), String> {
        self.daemon.authority.link(endpoint, consumer, access).await
    }

    /// Removes the link of `consumer`, as its daemon does at its end.
    async fn unlink(
        &self,
        endpoint: &ContractEndpoint,
        consumer: &ConsumerRef,
    ) -> std::result::Result<(), String> {
        self.daemon.authority.unlink(endpoint, consumer).await
    }

    /// Frees `endpoint`, as an operator does with `peppy node free`.
    async fn free(&self, endpoint: &ContractEndpoint) -> Vec<Freed> {
        self.daemon
            .authority
            .free(std::slice::from_ref(endpoint))
            .await
    }

    /// Answers `standing` for `writer` from now on, in the place of its
    /// daemon.
    fn set_standing(&self, writer: &WriterRef, standing: ConsumerStanding) {
        self.daemon
            .authority
            .ports()
            .standings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(writer.clone(), standing);
    }
}

fn warn_refused(refused: &[RefusedLink]) {
    for link in refused {
        tracing::warn!("{} was refused: {}", link.writer, link.reason);
    }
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
                    answer(service, &authority, context.message()).await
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
    message: &Message,
) -> ServiceAnswer {
    let request = &message.payload_bytes();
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
            LinkAck.encode()
        }
        ServiceId::EndpointState => {
            let request = EndpointStateRequest::decode(request).map_err(refusal)?;
            EndpointStateResponse(authority.state(&request.endpoint).await).encode()
        }
        ServiceId::EndpointOffer => {
            let offer = EndpointOfferRequest::decode(request).map_err(refusal)?;
            warn_refused(&authority.offer(message.instance_id(), offer.into()).await);
            LinkAck.encode()
        }
        ServiceId::EndpointWithdraw => {
            let EndpointWithdrawRequest { group, copy } =
                EndpointWithdrawRequest::decode(request).map_err(refusal)?;
            authority
                .withdraw(message.instance_id(), copy.as_ref(), group)
                .await;
            LinkAck.encode()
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

/// How far the setup of a node under test is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Setup {
    Running,
    Returned,
    /// It failed or was stopped, so the node takes no writer any more.
    Ended,
}

/// The node under test as a device, with the daemon that its endpoints are
/// offered to and that links their consumers. A harness core holds one and
/// tells it how the setup of its node ends. Clones share it.
#[derive(Debug, Clone)]
pub struct HarnessNode {
    /// `None` for a node that implements no contract.
    daemon: Option<WriteDaemon>,
    instance_id: String,
    endpoints: DeviceEndpoints,
    setup: watch::Sender<Setup>,
}

impl HarnessNode {
    pub async fn of(node: &NodeRunner) -> Result<Self> {
        let endpoints = node.device_endpoints().clone();
        let instance_id = node.processor().bound_instance_id().to_owned();
        let daemon = if endpoints.is_empty() {
            None
        } else {
            let core_node = node.processor().bound_core_node();
            let daemon = daemon_beside(node.messenger(), core_node).await?;
            let ports = daemon.daemon.authority.ports();
            ports.add_node(&instance_id, endpoints.clone());
            Some(daemon)
        };
        Ok(Self {
            daemon,
            instance_id,
            endpoints,
            setup: watch::Sender::new(Setup::Running),
        })
    }

    /// The setup of the node returned well: each link that waited for it is
    /// made.
    pub async fn setup_returned(&self) {
        if let Some(daemon) = &self.daemon {
            daemon
                .node_is_set_up(&self.instance_id, &self.endpoints)
                .await;
        }
        self.setup.send_replace(Setup::Returned);
    }

    /// The setup of the node ended. One that did not return well before never
    /// does.
    pub fn setup_ended(&self) {
        self.setup.send_if_modified(|setup| {
            let failed = *setup == Setup::Running;
            if failed {
                *setup = Setup::Ended;
            }
            failed
        });
    }

    /// The endpoint `name` of the node, as the device of the writers that a test
    /// links to it: `<slot>`, or `<slot>/<endpoint>` for one that the node has
    /// open. `session` is one of the harness.
    pub fn device(&self, session: &MessengerHandle, name: &str) -> Result<HarnessDevice> {
        let (daemon, name) = self.daemon_and_name(name)?;
        let device = self
            .endpoints
            .find(&name)
            .ok_or_else(|| other(format!("the node under test has no endpoint `{name}` open")))?;
        Ok(HarnessDevice {
            messenger: session.clone(),
            endpoint: daemon.endpoint_of(&self.instance_id, &device),
            daemon: daemon.clone(),
            device,
            setup: self.setup.subscribe(),
        })
    }

    /// Links a mocked reader to the endpoint `name` of the node, also before the
    /// node offers it, for as long as the answer is kept.
    pub async fn reader_as(&self, instance_id: &str, name: &str) -> Result<HarnessReader> {
        let (daemon, name) = self.daemon_and_name(name)?;
        let contract = self
            .endpoints
            .contract_of(&name)
            .ok_or_else(|| other(format!("the node under test implements no `{name}`")))?;
        let device = ProducerRef::new(&daemon.daemon.core_node, &self.instance_id);
        let endpoint = ContractEndpoint::new(device, name, contract);
        let consumer = ConsumerRef {
            process: MOCK_PROCESSES.next().expect("the harness has process IDs"),
            ..consumer_slot(
                &ProducerRef::new(MOCK_CONSUMER_CORE_NODE, instance_id),
                "mock_reader",
            )
        };
        daemon
            .link(&endpoint, &consumer, LinkAccess::Read)
            .await
            .map_err(|reason| refused(&endpoint, reason))?;
        Ok(HarnessReader {
            daemon: daemon.clone(),
            endpoint,
            consumer,
            runtime: tokio::runtime::Handle::current(),
        })
    }

    fn daemon_and_name(&self, name: &str) -> Result<(&WriteDaemon, EndpointRef)> {
        let daemon = self
            .daemon
            .as_ref()
            .ok_or_else(|| other("the node under test implements no contract".to_owned()))?;
        let name = name
            .parse()
            .map_err(|error| other(format!("`{name}` names no endpoint: {error}")))?;
        Ok((daemon, name))
    }
}

/// A mocked reader that is linked to an endpoint of the node under test. The
/// link lasts until it is dropped.
#[derive(Debug)]
pub struct HarnessReader {
    daemon: WriteDaemon,
    endpoint: ContractEndpoint,
    consumer: ConsumerRef,
    runtime: tokio::runtime::Handle,
}

impl HarnessReader {
    pub fn endpoint(&self) -> &ContractEndpoint {
        &self.endpoint
    }
}

impl Drop for HarnessReader {
    fn drop(&mut self) {
        let daemon = self.daemon.clone();
        let (endpoint, consumer) = (self.endpoint.clone(), self.consumer.clone());
        self.runtime.spawn(async move {
            if let Err(reason) = daemon.unlink(&endpoint, &consumer).await {
                tracing::debug!("{endpoint} did not confirm that {consumer} is gone: {reason}");
            }
        });
    }
}

/// An endpoint of a device of a harness, with the daemon that gives its writers
/// their turns: the mock that the node under test sends commands to, or the node
/// under test itself. Clones share one endpoint.
#[derive(Debug, Clone)]
pub struct HarnessDevice {
    messenger: MessengerHandle,
    daemon: WriteDaemon,
    device: DeviceEndpoint,
    endpoint: ContractEndpoint,
    /// The setup of the device, which takes writers once it returned.
    setup: watch::Receiver<Setup>,
}

impl HarnessDevice {
    /// Runs `mock`, an instance that implements `contract` at the endpoint of
    /// its address, on the router that `messenger` is connected to.
    pub async fn mock(
        messenger: &MessengerHandle,
        mock: &ProducerRef,
        contract: ContractKey,
    ) -> Result<Self> {
        let endpoint = endpoint_of(mock, &contract)?;
        let daemon = daemon_beside(messenger, &mock.core_node).await?;
        let device = DeviceEndpoint::of_mock(endpoint.name().clone(), contract);
        daemon.run_mock(&mock.instance_id, device.clone()).await;
        Ok(Self {
            messenger: messenger.clone(),
            daemon,
            device,
            endpoint,
            setup: watch::channel(Setup::Returned).1,
        })
    }

    /// Links the writer slot `link_id` of `node` to the device, as the daemon
    /// of the node does at its start.
    pub async fn link(&self, node: &ProducerRef, link_id: &str, access: WriteAccess) -> Result<()> {
        let writer = consumer_slot(node, link_id);
        self.daemon
            .link(&self.endpoint, &writer, LinkAccess::Write(access))
            .await
            .map_err(|reason| refused(&self.endpoint, reason))
    }

    /// Links the mocked writer `instance_id` to the device, once the device
    /// runs. The error names the writer that excludes it, or gives the reason
    /// of the device.
    pub async fn writer_as(&self, instance_id: &str, access: WriteAccess) -> Result<MockWriter> {
        let mut setup = self.setup.clone();
        let ended = setup.wait_for(|setup| *setup != Setup::Running).await;
        if !ended.is_ok_and(|setup| *setup == Setup::Returned) {
            return Err(other(format!(
                "{} takes no writer: the setup of its node did not return",
                self.endpoint
            )));
        }
        let identity = ProducerRef::new(MOCK_CONSUMER_CORE_NODE, instance_id);
        MockWriter::link(self, &identity, access).await
    }

    /// Subscribes to every command that writers send to the device on one
    /// topic.
    pub async fn commands(&self, topic: &str, qos: QoSProfile) -> Result<HarnessCommands> {
        let (device, contract) = (self.endpoint.device(), self.endpoint.contract());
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

    pub fn endpoint(&self) -> &ContractEndpoint {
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
            self.endpoint.device().instance_id.clone(),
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
            process: MOCK_PROCESSES.next().expect("the harness has process IDs"),
            ..consumer_slot(identity, "mock_writer")
        };
        daemon
            .link(endpoint, &writer, LinkAccess::Write(access))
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
            SenderTarget::contract(&endpoint.contract().name, &endpoint.contract().tag)?,
            topic,
            endpoint.device(),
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
        self.daemon
            .set_standing(&self.writer, ConsumerStanding::Gone);
    }

    /// Cuts the daemon of the mock off, so that nobody can tell whether the
    /// mock still runs.
    pub fn cut_off(&self) {
        let reason = "the mock is cut off".to_owned();
        self.daemon
            .set_standing(&self.writer, ConsumerStanding::Unknown(reason));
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
        let writer = consumer_slot(
            &ProducerRef::new(MOCK_CONSUMER_CORE_NODE, instance_id),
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
            .install(EndpointState {
                epoch: 1,
                sequence,
                group: 0,
                standing: Standing::Offered,
                linked: true,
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
            SenderTarget::contract(&endpoint.contract().name, &endpoint.contract().tag)?,
            &self.topic,
            endpoint.device(),
            READINESS_TIMEOUT,
        )
        .await?;
        if !visible {
            return Err(other(format!(
                "{endpoint} did not subscribe to `{}` within {READINESS_TIMEOUT:?}",
                self.topic
            )));
        }
        self.matched.store(true, Ordering::Relaxed);
        Ok(())
    }
}

fn consumer_slot(instance: &ProducerRef, link_id: &str) -> ConsumerRef {
    ConsumerRef {
        instance: instance.clone(),
        link_id: link_id.to_owned(),
        process: ProcessId::default(),
    }
}

fn other(reason: String) -> Error {
    Error::Io(std::io::Error::other(reason))
}

fn refused(endpoint: &ContractEndpoint, reason: String) -> Error {
    Error::WriteAccessRefused {
        endpoint: endpoint.to_string(),
        reason,
    }
}

/// The daemon of `core_node` on the router that `messenger` is connected to.
async fn daemon_beside(messenger: &MessengerHandle, core_node: &str) -> Result<WriteDaemon> {
    let (host, port) = messenger
        .messaging_endpoint()
        .await
        .ok_or_else(|| other("a device of a harness needs a session on a router".to_owned()))?;
    WriteDaemon::on(&host, port, core_node).await
}
