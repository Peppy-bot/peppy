use super::super::declared::DeclaredTopics;
use super::super::error::{Error, Result};
use super::super::subscription_buffer::{
    Buffering, SubscriptionSink, queue_capacity, subscription_channel,
};
use super::super::topic_stats::{Intake, Measured, PublishStream, TopicMeters};
use super::super::types::{
    AbortOnDrop, ClientPresence, CoreNodePresence, CoreNodePresenceList, FeedbackBuffer,
    IncomingRequest, LivelinessEvent, LivelinessProbe, LivelinessToken, LivelinessWatch, Messenger,
    MessengerAdapter, MessengerBackend, MockResponseToken, Payload, PresenceScope, PublisherQoS,
    ReplyStream, ResponseToken, ServiceQueryable, ServiceReply, SubscriberBufferSizes,
    SubscriberQoS, Subscription, TopicBuffer, TopicMessage, service_query_lifetime,
};
use super::super::wire::honez_format::{HonezWireFormat, TopicAttachment};
use super::super::wire::{
    ActionWireReceiver, ActionWireSender, Segment, ServiceQueryKind, ServiceWireReceiver,
    ServiceWireSender, TopicWireReceiver, TopicWireSender,
};
use config::node::{RetentionDepth, TopicRetention};
use config::write_access::TurnId;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// A mock messenger with its router started, as [`MockAdapter::start_router`]
/// returns it.
#[derive(Debug)]
pub struct MockInstance {
    messenger: Option<Messenger>,
    pub host: String,
    pub port: u16,
}

impl MockInstance {
    /// Returns a mutable reference to the messenger.
    pub fn messenger(&mut self) -> &mut Messenger {
        self.messenger
            .as_mut()
            .expect("messenger was already taken")
    }

    /// Takes ownership of the messenger.
    pub fn take_messenger(&mut self) -> Messenger {
        self.messenger.take().expect("messenger was already taken")
    }
}

/// One active subscription entry. Its `intake` drops non-primary fan-out
/// when the subscriber wildcards the `link_id` slot at the keyexpr level (the
/// topic `from_link_id: None` case), so a multi-link `emit` yields one
/// delivery, and it measures what a topic subscription receives.
#[derive(Debug)]
pub struct MockSubscription {
    sink: SubscriptionSink,
    intake: Intake,
    /// Cleared when the subscription's handle drops, the mock's undeclare: a
    /// clone of its receiver stops receiving at once, as it does when a Honez
    /// subscriber is undeclared.
    declared: Arc<AtomicBool>,
}

impl MockSubscription {
    fn receives(&self) -> bool {
        self.declared.load(Ordering::Acquire) && !self.sink.reader_gone()
    }
}

/// Undeclares a mock subscription when its [`Subscription`] handle drops: the
/// subscription stops receiving and leaves the map, which drops its intake
/// and with it what the session measured of the subscription.
struct MockUndeclare {
    subscriptions: SubscriptionMap,
    /// The pattern the subscription is declared on, its key in the map.
    pattern: String,
    /// The flag of the subscription, which tells its entry from the others
    /// of the pattern.
    declared: Arc<AtomicBool>,
}

impl Drop for MockUndeclare {
    fn drop(&mut self) {
        self.declared.store(false, Ordering::Release);
        let mut subscriptions = self
            .subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entries) = subscriptions.get_mut(&self.pattern) else {
            return;
        };
        entries.retain(|entry| !Arc::ptr_eq(&entry.declared, &self.declared));
        if entries.is_empty() {
            subscriptions.remove(&self.pattern);
        }
    }
}

/// Shared map of active subscriptions, keyed by pattern. Each pattern maps to
/// the sinks that should receive a fanout when an intersecting topic is
/// published.
pub(crate) type SubscriptionMap = Arc<Mutex<HashMap<String, Vec<MockSubscription>>>>;

/// A message as the mock routes it: with the attachment its publisher sent.
type Published = (TopicMessage, TopicAttachment);

/// The messages one retaining mock topic keeps: its newest `depth`, oldest
/// first.
#[derive(Debug, Clone)]
struct RetainedMessages {
    depth: RetentionDepth,
    messages: Arc<Mutex<VecDeque<Published>>>,
}

impl RetainedMessages {
    fn new(depth: RetentionDepth) -> Self {
        Self {
            depth,
            messages: Arc::new(Mutex::new(VecDeque::with_capacity(depth.get()))),
        }
    }

    /// Keeps `message` as the newest, dropping the oldest past the depth.
    fn keep(&self, message: Published) {
        let mut messages = self.messages.lock().unwrap();
        if messages.len() == self.depth.get() {
            messages.pop_front();
        }
        messages.push_back(message);
    }

    /// The newest `depth` kept messages, oldest first.
    fn newest(&self, depth: RetentionDepth) -> Vec<Published> {
        let messages = self.messages.lock().unwrap();
        let skipped = messages.len().saturating_sub(depth.get());
        messages.iter().skip(skipped).cloned().collect()
    }
}

/// The publish keys the mock session declared, and each retaining one's
/// messages, shared with its publishers.
type MockDeclaredTopics = Arc<Mutex<DeclaredTopics<RetainedMessages>>>;

/// One in-flight query routed from a `call_service` caller to a queryable
/// whose declared keyexpr intersects the caller's selector. `attachment`
/// mirrors the Honez query attachment, which carries the request kind, so
/// the in-process matcher follows the same protocol as the live transport.
/// The namespace that the proof of a signed call covers on the mock, which
/// has no session namespace.
const MOCK_NAMESPACE: &str = "";

pub(crate) struct MockQuery {
    selector_keyexpr: String,
    payload: Payload,
    attachment: bytes::Bytes,
    reply_tx: mpsc::Sender<ServiceReply>,
}

/// Shared map of declared queryables, keyed by the producer's declared
/// keyexpr. Each entry holds the channels feeding the forwarder tasks
/// behind a [`ServiceQueryable`]: `call_service` finds matching entries
/// via [`MockAdapter::key_exprs_intersect`] and pushes a [`MockQuery`]
/// onto each.
type QueryableMap = Arc<Mutex<HashMap<String, Vec<mpsc::Sender<MockQuery>>>>>;

/// In-process stand-in for Honez's liveliness space. `tokens` counts the
/// live tokens per declared keyexpr (a count, not a set, so two declares
/// on the same keyexpr need two drops to go Gone, mirroring Honez, where
/// each token is independent). `watchers` holds the fan-out callbacks of
/// active [`LivelinessWatch`]es keyed by their watch pattern; a
/// declare/drop notifies every watcher whose pattern intersects the
/// token's keyexpr.
#[derive(Default)]
struct MockLivelinessState {
    tokens: HashMap<String, usize>,
    watchers: HashMap<String, Vec<MockLivelinessWatcher>>,
}

impl fmt::Debug for MockLivelinessState {
    /// Shows the watch patterns: a watcher is a callback, which has no text.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MockLivelinessState")
            .field("tokens", &self.tokens)
            .field("watch_patterns", &self.watchers.keys())
            .finish()
    }
}

/// Registration-time callback that types and forwards one liveliness
/// transition to its watch channel. Each watch domain owns its event
/// mapping (action watches forward the `()` event as-is, presence watches
/// parse the token keyexpr), mirroring how the honez adapter's subscriber
/// callbacks own theirs, so the shared notifier stays domain-blind.
type MockLivelinessWatcher = Box<dyn Fn(&str, LivelinessEvent) + Send>;

type LivelinessState = Arc<Mutex<MockLivelinessState>>;

#[derive(Debug, Default)]
pub struct MockAdapter {
    is_session_connected: bool,
    subscriptions: SubscriptionMap,
    declared: MockDeclaredTopics,
    queryables: QueryableMap,
    /// The keyexpr of each queryable the session declared, in the order it
    /// declared them, which `queryables` does not keep.
    queryable_declarations: Arc<Mutex<Vec<String>>>,
    liveliness: LivelinessState,
    /// What the session measures of its topics. Emptied whenever the session
    /// starts or stops.
    meters: TopicMeters,
}

impl MockAdapter {
    /// The keyexpr of each queryable the session declared, in the order it
    /// declared them: a test reads the order in which a node starts to serve
    /// its services.
    pub fn queryable_declarations(&self) -> Vec<String> {
        self.queryable_declarations.lock().unwrap().clone()
    }

    /// What the session measures of its topics. The handle reads the
    /// measurements of the open session at any time, with no call to the
    /// adapter.
    pub fn topic_meters(&self) -> TopicMeters {
        self.meters.clone()
    }

    /// An adapter whose meters read `now_ns` for the wall time, for a test
    /// that sets the time of each message.
    #[cfg(test)]
    fn on_test_clock(now_ns: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        Self {
            meters: TopicMeters::on_test_clock(now_ns),
            ..Self::default()
        }
    }

    /// Clone of the shared subscription map. Exposed so matching-status
    /// waits (peppylib's `wait_for_matching_subscriber`) can poll for a
    /// subscriber WITHOUT holding the owning messenger's lock: in-process
    /// mock tests share one messenger between publisher and subscriber, so
    /// polling under that lock would starve the subscribe it waits for.
    pub fn subscription_map(&self) -> SubscriptionMap {
        Arc::clone(&self.subscriptions)
    }

    /// Mock counterpart of Honez's publisher matching status: does any LIVE
    /// subscription intersect `sender`'s publish keyexpr? A subscription
    /// whose reader is gone stays in the map until its handle drops; it is
    /// excluded here so a wait cannot match a subscription that no longer
    /// receives.
    pub fn topic_has_matching_subscriber(map: &SubscriptionMap, sender: &TopicWireSender) -> bool {
        let publish_keyexpr = HonezWireFormat::topic_publish(sender);
        let subscriptions = map.lock().unwrap();
        subscriptions.iter().any(|(declared, entries)| {
            Self::key_exprs_intersect(declared, &publish_keyexpr)
                && entries.iter().any(MockSubscription::receives)
        })
    }
}

impl MessengerBackend for MockAdapter {
    async fn start_session(&mut self) -> Result<()> {
        self.is_session_connected = true;
        self.declared.lock().unwrap().clear();
        self.meters.clear();
        Ok(())
    }

    async fn stop_session(&mut self) -> Result<()> {
        if !self.is_session_connected {
            return Err(Error::ShutdownError);
        }

        self.is_session_connected = false;

        self.subscriptions.lock().unwrap().clear();
        self.declared.lock().unwrap().clear();
        self.meters.clear();
        self.queryables.lock().unwrap().clear();
        self.queryable_declarations.lock().unwrap().clear();

        // Mirror Honez: closing the session removes every liveliness token
        // it declared, and watchers observe the removals as Gone events. A
        // fresh state isolates the next session from guards created by this
        // one.
        let previous_liveliness = std::mem::replace(
            &mut self.liveliness,
            Arc::new(Mutex::new(MockLivelinessState::default())),
        );
        {
            let mut liveliness = previous_liveliness.lock().unwrap();
            let keyexprs: Vec<String> = liveliness.tokens.keys().cloned().collect();
            liveliness.tokens.clear();
            for keyexpr in keyexprs {
                Self::notify_liveliness_watchers(&liveliness, &keyexpr, LivelinessEvent::Gone(()));
            }
            liveliness.watchers.clear();
        }

        Ok(())
    }

    async fn subscribe_topic(
        &self,
        recv: &TopicWireReceiver,
        qos: SubscriberQoS,
        retention: TopicRetention,
        buffer: TopicBuffer,
    ) -> Result<Subscription> {
        self.subscribe_keyexpr(
            &HonezWireFormat::topic_subscribe(recv),
            qos,
            Buffering::Topic(buffer),
            Measured::Topic {
                drops_secondary: recv.drops_secondary_publishes(),
            },
            retention,
        )
    }

    async fn publish_topic(
        &mut self,
        sender: &TopicWireSender,
        payload: Payload,
        qos: PublisherQoS,
        is_primary: bool,
    ) -> Result<()> {
        let topic = HonezWireFormat::topic_publish(sender);
        self.declared
            .lock()
            .unwrap()
            .refuse_live_only(&topic, qos)?;
        self.publish_keyexpr(topic, payload, is_primary).await
    }

    async fn listen_service(&self, recv: &ServiceWireReceiver) -> Result<ServiceQueryable> {
        if !self.is_session_connected {
            return Err(Error::SubscribeError {
                topic: recv.as_service_name.as_str().to_string(),
            });
        }

        let (tx, rx) = flume::bounded::<IncomingRequest>(
            SubscriberBufferSizes::default().size_for(SubscriberQoS::Standard),
        );

        // One queryable per listen call (see `HonezAdapter::listen_service`
        // for the rationale; the same shape applies here so peppylib tests
        // exercise the same dispatch logic against the mock).
        let declare_keyexpr = HonezWireFormat::service_queryable_declare(recv);
        let query_rx = self.declare_queryable_keyexpr(declare_keyexpr);
        let recv_clone = recv.clone();
        let join_handle = tokio::spawn(async move {
            handle_mock_queryable(query_rx, recv_clone, tx).await;
        });

        Ok(ServiceQueryable::new(
            rx,
            Box::new(AbortOnDrop::new(join_handle.abort_handle())),
        ))
    }

    async fn call_service(
        &self,
        sender: &ServiceWireSender,
        payload: Payload,
        kind: ServiceQueryKind,
        timeout: Option<std::time::Duration>,
    ) -> Result<ReplyStream> {
        if !self.is_session_connected {
            return Err(Error::PublishError {
                topic: sender.to_service_name().to_string(),
            });
        }

        let selector = HonezWireFormat::service_get_selector(sender);
        let attachment = HonezWireFormat::service_get_selector_attachment(
            sender,
            MOCK_NAMESPACE,
            &selector,
            kind,
            &payload,
        );
        let timeout = service_query_lifetime(timeout);

        let (reply_tx, mut reply_rx) = mpsc::channel::<ServiceReply>(
            SubscriberBufferSizes::default().size_for(SubscriberQoS::Standard),
        );

        // Snapshot matching queryable channels under the map lock, then dispatch
        // outside the lock so async send doesn't hold a sync mutex across await.
        let matching: Vec<mpsc::Sender<MockQuery>> = {
            let queryables = self.queryables.lock().unwrap();
            queryables
                .iter()
                .filter(|(declared, _)| Self::key_exprs_intersect(declared, &selector))
                .flat_map(|(_, senders)| senders.iter().cloned())
                .collect()
        };

        for tx in matching {
            let q = MockQuery {
                selector_keyexpr: selector.clone(),
                payload: payload.clone(),
                attachment: attachment.clone(),
                reply_tx: reply_tx.clone(),
            };
            let _ = tx.send(q).await;
        }

        // Drop the local clone so the reply channel closes once every queryable
        // forwarder's `MockResponseToken` (each holding a `reply_tx` clone) is
        // dropped, typically after the user handler's final `respond` call.
        drop(reply_tx);

        let (output_tx, output_rx) = mpsc::channel::<ServiceReply>(
            SubscriberBufferSizes::default().size_for(SubscriberQoS::Standard),
        );
        let pump_task = tokio::spawn(async move {
            let _ = tokio::time::timeout(timeout, async move {
                while let Some(msg) = reply_rx.recv().await {
                    if output_tx.send(msg).await.is_err() {
                        break;
                    }
                }
            })
            .await;
        });

        Ok(ReplyStream::new(
            output_rx,
            Some(Box::new(AbortOnDrop::new(pump_task.abort_handle()))),
        ))
    }

    async fn subscribe_action_feedback(
        &self,
        sender: &ActionWireSender,
        goal_id: &str,
        buffer: FeedbackBuffer,
    ) -> Result<Subscription> {
        // Action feedback publishes exactly once per goal (see the wire
        // comment on `action_feedback_publish`), so there are no secondaries
        // to drop even though the subscribe keyexpr wildcards the link_id
        // slot, and a goal's feedback is not a topic the session measures.
        // See the matching note in `HonezAdapter::subscribe_action_feedback`.
        self.subscribe_keyexpr(
            &HonezWireFormat::action_feedback_subscribe(sender, goal_id),
            // A feedback buffer takes its own bound, so the QoS tier, which
            // only sizes a topic's queue, plays no part.
            SubscriberQoS::Standard,
            Buffering::Feedback(buffer),
            Measured::Feedback,
            TopicRetention::LiveOnly,
        )
    }

    async fn declare_action_liveliness(
        &self,
        recv: &ActionWireReceiver,
    ) -> Result<LivelinessToken> {
        self.declare_liveliness(HonezWireFormat::action_liveliness_token(recv))
    }

    async fn watch_action_producer(&self, sender: &ActionWireSender) -> Result<LivelinessWatch> {
        self.watch_liveliness(HonezWireFormat::action_liveliness_watch(sender))
    }

    async fn probe_action_producer(
        &self,
        sender: &ActionWireSender,
        _timeout: std::time::Duration,
    ) -> Result<LivelinessProbe> {
        self.probe_liveliness(&HonezWireFormat::action_liveliness_watch(sender))
    }

    async fn declare_client_presence(&self, client: &ClientPresence) -> Result<LivelinessToken> {
        self.declare_liveliness(HonezWireFormat::client_presence_token(client))
    }

    async fn watch_client_presence(&self, client: &ClientPresence) -> Result<LivelinessWatch> {
        self.watch_liveliness(HonezWireFormat::client_presence_token(client))
    }

    async fn probe_client_presence(
        &self,
        client: &ClientPresence,
        _timeout: std::time::Duration,
    ) -> Result<LivelinessProbe> {
        self.probe_liveliness(&HonezWireFormat::client_presence_token(client))
    }

    async fn declare_core_node_presence(
        &self,
        core_node: &Segment,
        instance_id: &Segment,
    ) -> Result<LivelinessToken> {
        self.declare_liveliness(HonezWireFormat::core_node_presence_token(
            core_node,
            instance_id,
        ))
    }

    async fn watch_core_node_presence(
        &self,
        core_node: Option<&Segment>,
    ) -> Result<LivelinessWatch<CoreNodePresence>> {
        self.require_session()?;
        let pattern = HonezWireFormat::core_node_presence_filter(PresenceScope::Session, core_node);
        let (tx, rx) = flume::unbounded::<LivelinessEvent<CoreNodePresence>>();
        {
            let mut liveliness = self.liveliness.lock().unwrap();
            // History must replay every concrete token, not merely one event
            // per name: duplicate instance ids are the collision signal.
            for keyexpr in Self::live_keys_matching(&liveliness, &pattern) {
                if let Ok(presence) =
                    HonezWireFormat::parse_core_node_presence(PresenceScope::Session, keyexpr)
                {
                    let _ = tx.send(LivelinessEvent::Alive(presence));
                }
            }
            liveliness
                .watchers
                .entry(pattern)
                .or_default()
                .push(Box::new(move |keyexpr, event| {
                    let Ok(presence) =
                        HonezWireFormat::parse_core_node_presence(PresenceScope::Session, keyexpr)
                    else {
                        return;
                    };
                    let _ = tx.send(match event {
                        LivelinessEvent::Alive(()) => LivelinessEvent::Alive(presence),
                        LivelinessEvent::Gone(()) => LivelinessEvent::Gone(presence),
                    });
                }));
        }
        Ok(LivelinessWatch::new(rx, Box::new(())))
    }

    /// The mock has no session namespace, so it declares presence tokens with
    /// the bare grammar and a [`PresenceScope::Namespace`] query matches
    /// nothing here. That is deliberate rather than an omission: emulating
    /// honez's egress prefixing for presence alone (and not for pub/sub,
    /// services, or action liveliness) would make the mock look like it proves
    /// workspace isolation when it proves only that two strings differ. The
    /// selector and parser are pinned directly in `honez_format`'s unit tests,
    /// and isolation over a real transport is proven against a live router in
    /// `tests/honez.rs`.
    async fn list_core_node_presence(
        &self,
        scope: PresenceScope<'_>,
        core_node: Option<&Segment>,
        _timeout: std::time::Duration,
    ) -> Result<CoreNodePresenceList> {
        self.require_session()?;
        let pattern = HonezWireFormat::core_node_presence_filter(scope, core_node);
        // The mock answers instantly: pre-fill the reply channel and drop
        // the sender so `collect` returns without waiting.
        let (tx, rx) = flume::unbounded::<Result<CoreNodePresence>>();
        {
            let liveliness = self.liveliness.lock().unwrap();
            for keyexpr in Self::live_keys_matching(&liveliness, &pattern) {
                let _ = tx.send(
                    HonezWireFormat::parse_core_node_presence(scope, keyexpr).map_err(Into::into),
                );
            }
        }
        drop(tx);
        Ok(CoreNodePresenceList::new(rx))
    }

    async fn start_router(&mut self) -> Result<()> {
        Ok(())
    }

    async fn stop_router(&mut self) -> Result<()> {
        Ok(())
    }

    fn get_host(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], config::consts::DEFAULT_MESSAGING_PORT))
    }
}

/// Drop-guard backing the mock's [`LivelinessToken`]. Removing the
/// last token on a keyexpr notifies intersecting watchers with a Gone
/// event, mirroring Honez's token undeclaration.
struct MockLivelinessGuard {
    keyexpr: String,
    state: LivelinessState,
}

impl Drop for MockLivelinessGuard {
    fn drop(&mut self) {
        let Ok(mut liveliness) = self.state.lock() else {
            return;
        };
        let remaining = match liveliness.tokens.get_mut(&self.keyexpr) {
            Some(count) => {
                *count = count.saturating_sub(1);
                *count
            }
            // Already cleared by `stop_session` (which notified watchers).
            None => return,
        };
        if remaining == 0 {
            liveliness.tokens.remove(&self.keyexpr);
            MockAdapter::notify_liveliness_watchers(
                &liveliness,
                &self.keyexpr,
                LivelinessEvent::Gone(()),
            );
        }
    }
}

impl MockAdapter {
    /// Refuses an operation that needs a started session.
    fn require_session(&self) -> Result<()> {
        if !self.is_session_connected {
            return Err(Error::session_not_initialized());
        }
        Ok(())
    }

    /// Fan a liveliness transition out to every watcher whose pattern
    /// intersects `keyexpr`. Each watcher callback attaches its own domain's
    /// event value; send errors (dropped watches) are ignored, mirroring the
    /// topic `SubscriptionMap` convention.
    fn notify_liveliness_watchers(
        liveliness: &MockLivelinessState,
        keyexpr: &str,
        event: LivelinessEvent,
    ) {
        for (pattern, watchers) in &liveliness.watchers {
            if !Self::key_exprs_intersect(pattern, keyexpr) {
                continue;
            }
            for watcher in watchers {
                watcher(keyexpr, event);
            }
        }
    }

    /// Shared body of the liveliness watches that carry no value: a token
    /// that already exists is replayed as an initial Alive, matching the
    /// Honez watch's `history(true)`, then each transition of a token that
    /// intersects `pattern` is streamed.
    fn watch_liveliness(&self, pattern: String) -> Result<LivelinessWatch> {
        self.require_session()?;
        let (tx, rx) = flume::unbounded::<LivelinessEvent>();
        {
            let mut liveliness = self.liveliness.lock().unwrap();
            if Self::live_keys_matching(&liveliness, &pattern)
                .next()
                .is_some()
            {
                let _ = tx.send(LivelinessEvent::Alive(()));
            }
            liveliness
                .watchers
                .entry(pattern)
                .or_default()
                .push(Box::new(move |_keyexpr, event| {
                    let _ = tx.send(event);
                }));
        }
        // Stale watcher callbacks in the map are benign (they ignore send
        // errors), mirroring the topic SubscriptionMap convention.
        Ok(LivelinessWatch::new(rx, Box::new(())))
    }

    /// Shared body of the liveliness probes. The mock answers at once: it
    /// sends the alive marker (or does not) and drops the sender, so
    /// `resolve` returns without waiting.
    fn probe_liveliness(&self, pattern: &str) -> Result<LivelinessProbe> {
        self.require_session()?;
        let alive = {
            let liveliness = self.liveliness.lock().unwrap();
            Self::live_keys_matching(&liveliness, pattern)
                .next()
                .is_some()
        };
        let (tx, rx) = flume::bounded::<()>(1);
        if alive {
            let _ = tx.try_send(());
        }
        drop(tx);
        Ok(LivelinessProbe::new(rx))
    }

    /// Shared body of the liveliness declaration methods: bumps the live
    /// count for `keyexpr`, notifies intersecting watchers, and returns a
    /// token whose drop reverses both.
    fn declare_liveliness(&self, keyexpr: String) -> Result<LivelinessToken> {
        self.require_session()?;
        {
            let mut liveliness = self.liveliness.lock().unwrap();
            *liveliness.tokens.entry(keyexpr.clone()).or_insert(0) += 1;
            Self::notify_liveliness_watchers(&liveliness, &keyexpr, LivelinessEvent::Alive(()));
        }
        Ok(LivelinessToken::new(Box::new(MockLivelinessGuard {
            keyexpr,
            state: Arc::clone(&self.liveliness),
        })))
    }

    /// Keyexprs of the currently live tokens intersecting `pattern`: the
    /// mock-side equivalent of a liveliness query.
    fn live_keys_matching<'a>(
        liveliness: &'a MockLivelinessState,
        pattern: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        liveliness
            .tokens
            .iter()
            .filter(move |(keyexpr, count)| {
                **count > 0 && Self::key_exprs_intersect(keyexpr, pattern)
            })
            .map(|(keyexpr, _)| keyexpr.as_str())
    }

    /// Creates a new `MockAdapter`, wraps it in a Messenger, starts its router (the
    /// mock has none, so this does nothing), and returns the messenger in a
    /// [`MockInstance`].
    ///
    /// This mirrors the interface of `HonezAdapter::start_router_ephemeral`.
    pub async fn start_router() -> Result<MockInstance> {
        let adapter = Self::default();
        let mut messenger = Messenger::new(MessengerAdapter::Mock(adapter));
        messenger.start_router().await?;

        Ok(MockInstance {
            messenger: Some(messenger),
            host: config::consts::DEFAULT_MESSAGING_HOST.to_string(),
            port: config::consts::DEFAULT_MESSAGING_PORT,
        })
    }

    /// Returns `true` when two key expressions intersect, that is, when there
    /// exists at least one concrete key matched by both. Wildcards on either
    /// side are honored, mirroring Honez's bidirectional `keyexpr` matching:
    ///
    /// - `*` matches exactly one non-empty chunk.
    /// - `**` matches zero or more non-empty chunks.
    ///
    /// Symmetric in its arguments.
    pub(crate) fn key_exprs_intersect(a: &str, b: &str) -> bool {
        let a_chunks: Vec<&str> = a.split('/').collect();
        let b_chunks: Vec<&str> = b.split('/').collect();
        Self::intersect_chunks(&a_chunks, &b_chunks)
    }

    fn intersect_chunks(a: &[&str], b: &[&str]) -> bool {
        match (a.first().copied(), b.first().copied()) {
            (None, None) => true,
            // The non-empty side can still intersect if every remaining chunk
            // is `**` (each can collapse to zero chunks).
            (None, Some(_)) => b.iter().all(|c| *c == "**"),
            (Some(_), None) => a.iter().all(|c| *c == "**"),
            // `**` either consumes zero chunks (skip it) or one chunk from the
            // other side (stay put). Standard regex-style branching.
            (Some("**"), _) => {
                Self::intersect_chunks(&a[1..], b) || Self::intersect_chunks(a, &b[1..])
            }
            (_, Some("**")) => {
                Self::intersect_chunks(a, &b[1..]) || Self::intersect_chunks(&a[1..], b)
            }
            (Some(a0), Some(b0)) => {
                Self::single_chunk_intersect(a0, b0) && Self::intersect_chunks(&a[1..], &b[1..])
            }
        }
    }

    fn single_chunk_intersect(a: &str, b: &str) -> bool {
        match (a, b) {
            ("*", x) | (x, "*") => !x.is_empty(),
            (x, y) => x == y,
        }
    }

    /// Pre-bind a per-topic publisher for `sender`. The returned publisher
    /// clones the adapter's `Arc`s, bypassing the central `Messenger` mutex.
    pub fn declare_topic_publisher(
        &self,
        sender: &TopicWireSender,
        qos: PublisherQoS,
        retention: TopicRetention,
    ) -> Result<MockPublisher> {
        self.declare_publisher_keyexpr(HonezWireFormat::topic_publish(sender), qos, retention)
    }

    /// Pre-bind a per-goal action-feedback publisher.
    pub fn declare_action_feedback_publisher(
        &self,
        recv: &ActionWireReceiver,
        link_id: &str,
        goal_id: &str,
        _qos: PublisherQoS,
    ) -> Result<MockPublisher> {
        Ok(self.publisher(
            HonezWireFormat::action_feedback_publish(recv, link_id, goal_id),
            None,
            // A goal's feedback is not a topic: no snapshot lists its stream.
            self.meters.unlisted_stream(),
        ))
    }

    fn declare_publisher_keyexpr(
        &self,
        topic: String,
        qos: PublisherQoS,
        retention: TopicRetention,
    ) -> Result<MockPublisher> {
        let retained = self
            .declared
            .lock()
            .unwrap()
            .declare(&topic, retention, qos, |depth| {
                Ok(RetainedMessages::new(depth))
            })?;
        let stream = self.meters.declared_stream(&topic);
        Ok(self.publisher(topic, retained, stream))
    }

    /// A publisher of `topic` that numbers its messages through `stream` and
    /// keeps `retained`, when the topic retains.
    fn publisher(
        &self,
        topic: String,
        retained: Option<RetainedMessages>,
        stream: Arc<PublishStream>,
    ) -> MockPublisher {
        MockPublisher {
            topic,
            subscriptions: Arc::clone(&self.subscriptions),
            retained,
            stream,
        }
    }

    /// The messages a subscription of `pattern` replays at its declaration:
    /// the newest `depth` of every retaining topic the pattern intersects.
    fn retained_messages(&self, pattern: &str, retention: TopicRetention) -> Vec<Published> {
        let TopicRetention::Latest { depth } = retention else {
            return Vec::new();
        };
        self.declared
            .lock()
            .unwrap()
            .iter()
            .filter(|(keyexpr, _)| Self::key_exprs_intersect(pattern, keyexpr))
            .flat_map(|(_, topic)| topic.newest(depth))
            .collect()
    }

    async fn publish_keyexpr(
        &self,
        topic: String,
        payload: Payload,
        is_primary: bool,
    ) -> Result<()> {
        if !self.is_session_connected {
            return Err(Error::PublishError { topic });
        }

        let stream = self.meters.kept_stream(&topic);
        stream
            .publish(is_primary, None, async |attachment| {
                Self::route_publish(
                    &topic,
                    payload.into_bytes(),
                    attachment,
                    &self.subscriptions,
                    None,
                )
                .await
            })
            .await
    }

    /// Fans the message published on `topic` out to every subscription
    /// whose pattern intersects `topic`. Shared by
    /// [`MockAdapter::publish_keyexpr`] (which holds the adapter directly)
    /// and [`MockPublisher::publish`] (which clones the same `Arc`s for
    /// lock-free per-topic publishing). `attachment` rides with the message
    /// as it does on the wire: its marker makes the subscribers that
    /// wildcarded the `link_id` slot drop non-primary fan-out, and each topic
    /// subscription measures the message from it. A retaining topic keeps
    /// the message in `retained`.
    async fn route_publish(
        topic: &str,
        payload: bytes::Bytes,
        attachment: TopicAttachment,
        subscriptions: &SubscriptionMap,
        retained: Option<&RetainedMessages>,
    ) -> Result<()> {
        let message = TopicMessage::new(topic, payload)?.in_turn(attachment.turn);

        let sinks: Vec<SubscriptionSink> = {
            let subscriptions = subscriptions.lock().unwrap();
            // Kept under the subscriptions lock, which a new subscription
            // holds while it replays: it replays this message or receives it
            // live, never both.
            if let Some(retained) = retained {
                retained.keep((message.clone(), attachment));
            }
            let mut matched = Vec::new();
            for (pattern, subs) in subscriptions.iter() {
                if !Self::key_exprs_intersect(pattern, topic) {
                    continue;
                }
                for sub in subs {
                    if !sub.receives() || !sub.intake.takes(topic, attachment.into()) {
                        continue;
                    }
                    matched.push(sub.sink.clone());
                }
            }
            matched
        };

        for sink in sinks {
            sink.deliver_async(message.clone()).await;
        }
        Ok(())
    }

    /// Register a queryable under `declared_keyexpr` and return the channel
    /// the per-queryable forwarder task reads inbound queries from. Senders
    /// stored in the map outlive the forwarder task: `call_service` ignores
    /// closed senders rather than garbage-collecting them, mirroring the
    /// topic [`SubscriptionMap`] convention.
    fn declare_queryable_keyexpr(&self, declared_keyexpr: String) -> mpsc::Receiver<MockQuery> {
        let (tx, rx) =
            mpsc::channel(SubscriberBufferSizes::default().size_for(SubscriberQoS::Standard));
        self.queryable_declarations
            .lock()
            .unwrap()
            .push(declared_keyexpr.clone());
        let mut queryables = self.queryables.lock().unwrap();
        queryables.entry(declared_keyexpr).or_default().push(tx);
        rx
    }

    fn subscribe_keyexpr(
        &self,
        topic: &str,
        qos: SubscriberQoS,
        buffering: Buffering,
        measured: Measured,
        retention: TopicRetention,
    ) -> Result<Subscription> {
        if !self.is_session_connected {
            return Err(Error::SubscribeError {
                topic: topic.to_string(),
            });
        }

        let tier_size = SubscriberBufferSizes::default().size_for(qos);
        let declared = Arc::new(AtomicBool::new(true));

        let rx = {
            let mut subscriptions = self.subscriptions.lock().unwrap();
            let replay = self.retained_messages(topic, retention);
            // The queue fits the whole replay, so no delivery below waits.
            let (sink, rx) = subscription_channel(
                topic,
                queue_capacity(tier_size, retention).max(replay.len()),
                buffering,
            );
            let intake = self.meters.intake(topic, measured, retention, &sink);
            for (message, attachment) in replay {
                if intake.takes(message.key_expr(), attachment.into()) {
                    sink.deliver(message);
                }
            }
            subscriptions
                .entry(topic.to_string())
                .or_default()
                .push(MockSubscription {
                    sink,
                    intake,
                    declared: Arc::clone(&declared),
                });
            rx
        };

        // The mock writes directly into the sink from `publish_keyexpr`, and
        // the guard undeclares the subscription when its handle drops.
        Ok(Subscription::new(
            rx,
            Box::new(MockUndeclare {
                subscriptions: Arc::clone(&self.subscriptions),
                pattern: topic.to_string(),
                declared,
            }),
        ))
    }
}

/// Per-queryable forwarder for the mock adapter. Mirrors the honez
/// adapter's `process_inbound_query`: drains inbound `MockQuery`s, parses
/// the caller identity and `link_id` slot, claims the producer's default `_`
/// segment via `ParsedInboundQuery::claim`, builds an [`IncomingRequest`]
/// with a [`ResponseToken::Mock`] carrying the per-query reply channel, and
/// pushes it to peppylib. Queries whose `link_id` slot is neither `*` nor `_`
/// are dropped (the `mock_query`'s `reply_tx` clone falls out of scope at end
/// of iteration so the caller's reply stream finalizes once every `reply_tx`
/// is dropped).
async fn handle_mock_queryable(
    mut query_rx: mpsc::Receiver<MockQuery>,
    recv: ServiceWireReceiver,
    tx: flume::Sender<IncomingRequest>,
) {
    while let Some(mock_query) = query_rx.recv().await {
        let parsed = match HonezWireFormat::parse_inbound_query(
            &recv,
            &mock_query.selector_keyexpr,
            mock_query.attachment.as_ref(),
        ) {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!(
                    selector = %mock_query.selector_keyexpr,
                    %err,
                    "mock queryable: failed to parse selector",
                );
                continue;
            }
        };

        let Some(chosen_link_id) = parsed.claim() else {
            tracing::trace!(
                selector = %mock_query.selector_keyexpr,
                parsed_link_id = %parsed.link_id,
                "mock queryable: dropping query with link_id slot neither '*' nor '_'",
            );
            continue;
        };

        let reply_keyexpr = HonezWireFormat::service_reply_keyexpr(
            &recv,
            chosen_link_id,
            &parsed.caller_core,
            &parsed.caller_inst,
        );

        let token = ResponseToken::Mock(MockResponseToken::new(mock_query.reply_tx, reply_keyexpr));

        // Mirrors the honez adapter: probes (liveness, discovery, benchmark
        // sized-probes) are answered in the dispatch path (Response-kind,
        // never Ack) and never reach the endpoint channel, so a producer
        // busy in user code still answers them.
        if parsed.kind == ServiceQueryKind::Probe {
            let response =
                crate::probe::probe_response_body(mock_query.payload.as_bytes().as_ref());
            if let Err(err) = token.respond_response(Payload::from_bytes(response)).await {
                tracing::warn!(%err, "mock queryable: failed to publish probe response");
            }
            continue;
        }

        let request = IncomingRequest {
            payload: mock_query.payload,
            kind: parsed.kind,
            link_id: chosen_link_id.to_string(),
            caller_core: parsed.caller_core,
            caller_inst: parsed.caller_inst,
            key_expr: mock_query.selector_keyexpr,
            namespace: MOCK_NAMESPACE.to_owned(),
            proof: parsed.proof,
            token,
        };

        if tx.send_async(request).await.is_err() {
            break;
        }
    }
}

/// Mock-side per-topic publisher returned by
/// [`MockAdapter::declare_topic_publisher`] and
/// [`MockAdapter::declare_action_feedback_publisher`].
/// Holds `Arc`s into the adapter's in-process matcher state, so `publish` is
/// independent of the `Arc<Mutex<Messenger>>` global lock that everyone shares.
#[derive(Debug)]
pub struct MockPublisher {
    topic: String,
    subscriptions: SubscriptionMap,
    /// The topic's retained messages, when it retains.
    retained: Option<RetainedMessages>,
    /// Numbers and counts the messages of the publish key, in the order they
    /// are routed.
    stream: Arc<PublishStream>,
}

impl MockPublisher {
    pub(crate) async fn publish(&self, payload: bytes::Bytes, turn: Option<TurnId>) -> Result<()> {
        // Pre-bound publishers are single-link, so each publish is its own
        // emit's only sample, always primary, mirroring the Honez side.
        self.stream
            .publish(true, turn, async |attachment| {
                MockAdapter::route_publish(
                    &self.topic,
                    payload,
                    attachment,
                    &self.subscriptions,
                    self.retained.as_ref(),
                )
                .await
            })
            .await
    }
}

// End-to-end behavior of the mock against real messaging is covered by the
// typed roundtrip tests in `tests/wire.rs`. These local tests pin the
// in-process routing: key matching, queryables, liveliness and retention.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::test_support::seg;
    use std::assert_matches;

    #[test]
    fn test_key_exprs_intersect_exact() {
        assert!(MockAdapter::key_exprs_intersect("a/b/c", "a/b/c"));
        assert!(!MockAdapter::key_exprs_intersect("a/b/c", "a/b/d"));
        assert!(!MockAdapter::key_exprs_intersect("a/b/c", "a/b"));
        assert!(!MockAdapter::key_exprs_intersect("a/b", "a/b/c"));
    }

    #[test]
    fn test_key_exprs_intersect_single_wildcard() {
        // * matches exactly one chunk
        assert!(MockAdapter::key_exprs_intersect("a/*/c", "a/b/c"));
        assert!(MockAdapter::key_exprs_intersect("a/*/c", "a/xyz/c"));
        assert!(!MockAdapter::key_exprs_intersect("a/*/c", "a/b/d"));
        assert!(!MockAdapter::key_exprs_intersect("a/*/c", "a/b/c/d"));
        assert!(MockAdapter::key_exprs_intersect("*/b/c", "a/b/c"));
        assert!(MockAdapter::key_exprs_intersect("a/b/*", "a/b/c"));
        assert!(MockAdapter::key_exprs_intersect("*/*/*/*", "a/b/c/d"));
    }

    #[test]
    fn test_key_exprs_intersect_double_wildcard() {
        // ** matches zero or more chunks
        assert!(MockAdapter::key_exprs_intersect("a/**", "a"));
        assert!(MockAdapter::key_exprs_intersect("a/**", "a/b"));
        assert!(MockAdapter::key_exprs_intersect("a/**", "a/b/c"));
        assert!(MockAdapter::key_exprs_intersect("a/**", "a/b/c/d"));
        assert!(!MockAdapter::key_exprs_intersect("a/**", "b"));
        assert!(!MockAdapter::key_exprs_intersect("a/**", "b/a"));
        assert!(MockAdapter::key_exprs_intersect("**", "a"));
        assert!(MockAdapter::key_exprs_intersect("**", "a/b/c"));
    }

    #[test]
    fn test_key_exprs_intersect_mixed_wildcards() {
        // Combination of * and **
        assert!(MockAdapter::key_exprs_intersect("a/*/c/**", "a/b/c"));
        assert!(MockAdapter::key_exprs_intersect("a/*/c/**", "a/b/c/d"));
        assert!(MockAdapter::key_exprs_intersect("a/*/c/**", "a/b/c/d/e"));
        assert!(!MockAdapter::key_exprs_intersect("a/*/c/**", "a/b/d"));
        assert!(MockAdapter::key_exprs_intersect(
            "*/*/service/**",
            "core_node/caller/service/ping/request/123"
        ));
    }

    #[test]
    fn test_key_exprs_intersect_service_patterns() {
        // Service-shaped patterns that end in a `**` tail. The `*` caller
        // slots of each pattern take the concrete caller segments of the key,
        // its literal slots must equal the key's, and the `**` tail takes the
        // rest of the key, whatever literals fill the leading slots.
        let pattern = "listener_core_node/*/listener_instance/*/service/node/ping/request/**";
        let topic = "listener_core_node/caller_core_node/listener_instance/caller_instance/service/node/ping/request/12345";
        assert!(MockAdapter::key_exprs_intersect(pattern, topic));

        let pattern = "_any_/*/listener_instance/*/service/node/ping/request/**";
        let topic = "_any_/caller_core_node/listener_instance/caller_instance/service/node/ping/request/12345";
        assert!(MockAdapter::key_exprs_intersect(pattern, topic));

        let pattern = "_any_/*/_any_/*/service/node/ping/request/**";
        let topic = "_any_/caller_core_node/_any_/caller_instance/service/node/ping/request/12345";
        assert!(MockAdapter::key_exprs_intersect(pattern, topic));

        let pattern = "core_node/*/listener_instance/*/service/node/ping/request/**";
        let topic = "core_node/caller_core_node/listener_instance/caller_instance/service/node/ping/request/12345";
        assert!(MockAdapter::key_exprs_intersect(pattern, topic));
    }

    #[test]
    fn service_queryable_intersects_every_caller_selector_shape() {
        // The keys the wire builds for one service: the producer's queryable
        // intersects a selector pinned to it, the wildcard probe selector and
        // a selector scoped to its core node, and not a selector pinned to
        // another core node.
        use crate::wire::test_support::node;
        use crate::wire::{ServiceKind, ServiceWireReceiver, ServiceWireSender};
        use config::runtime::ProducerRef;

        let receiver = ServiceWireReceiver::new(
            "server_core",
            "server_inst",
            node("robot_arm", "v1"),
            "ping",
            ServiceKind::Service,
        )
        .expect("valid receiver");
        let queryable = HonezWireFormat::service_queryable_declare(&receiver);
        let sender_to = |producer: Option<&ProducerRef>| {
            ServiceWireSender::new(
                "caller_core",
                "caller_inst",
                producer,
                node("robot_arm", "v1"),
                "ping",
                ServiceKind::Service,
            )
            .expect("valid sender")
        };

        let pinned = sender_to(Some(&ProducerRef::new("server_core", "server_inst")));
        let probe = sender_to(None);
        let core_scoped = sender_to(None)
            .scoped_to_core_node("server_core")
            .expect("valid core node");
        for (shape, sender) in [
            ("pinned", &pinned),
            ("probe", &probe),
            ("core-scoped", &core_scoped),
        ] {
            let selector = HonezWireFormat::service_get_selector(sender);
            assert!(
                MockAdapter::key_exprs_intersect(&queryable, &selector),
                "{shape}: {selector}"
            );
        }

        let other_core = sender_to(Some(&ProducerRef::new("other_core", "server_inst")));
        let selector = HonezWireFormat::service_get_selector(&other_core);
        assert!(
            !MockAdapter::key_exprs_intersect(&queryable, &selector),
            "{selector}"
        );
    }

    #[test]
    fn test_key_exprs_intersect_is_symmetric() {
        // Wildcards on either side intersect; order of arguments must not matter.
        assert!(MockAdapter::key_exprs_intersect("a/*/c", "*/b/c"));
        assert!(MockAdapter::key_exprs_intersect("*/b/c", "a/*/c"));
        assert!(MockAdapter::key_exprs_intersect("a/**", "**/c"));
        assert!(MockAdapter::key_exprs_intersect("**/c", "a/**"));
        // Two `**` on the same side never share a key when their literal anchors differ.
        assert!(!MockAdapter::key_exprs_intersect("**/a", "**/b"));
    }

    #[test]
    fn test_key_exprs_intersect_topic_publisher_vs_subscriber() {
        // The exact wire shape that motivated bidirectional matching: the topic
        // publish path hard-codes `*` into caller-identity slots, while a
        // subscriber identifies itself with concrete core/instance values. Both
        // sides must intersect or topic delivery against the mock breaks.
        let publisher = "*/core_node/*/responder_inst/topic/clock/clock";
        let subscriber = "caller_core/core_node/caller_inst/responder_inst/topic/clock/clock";
        assert!(MockAdapter::key_exprs_intersect(subscriber, publisher));
        assert!(MockAdapter::key_exprs_intersect(publisher, subscriber));
    }

    #[tokio::test]
    async fn mock_queryable_roundtrip_wildcard_selector() {
        // Direct exercise of the mock's queryable plumbing: a producer declares
        // a queryable on a concrete keyexpr; a `get` selector with a Honez
        // wildcard at one slot must still match and deliver the query, and the
        // responder must be able to push a reply that the caller observes,
        // without going through a real honezd.
        use crate::wire::{
            SenderTarget, ServiceKind, ServiceQueryKind, ServiceReplyKind, ServiceWireReceiver,
            ServiceWireSender,
        };

        let mut adapter = MockAdapter::default();
        adapter.start_session().await.expect("session should start");

        let receiver = ServiceWireReceiver::new(
            "server_core",
            "server_inst",
            SenderTarget::contract("depth_camera", "v1").expect("contract target"),
            "ping",
            ServiceKind::Service,
        )
        .expect("valid receiver");

        // The link_id wire slot is unconditionally `*`; the producer accepts
        // it via `ParsedInboundQuery::claim` and dispatches under `_`.
        let sender = ServiceWireSender::new(
            "caller_core",
            "caller_inst",
            Some(&config::runtime::ProducerRef::new(
                "server_core",
                "server_inst",
            )),
            SenderTarget::contract("depth_camera", "v1").expect("contract target"),
            "ping",
            ServiceKind::Service,
        )
        .expect("valid sender");

        let queryable = adapter
            .listen_service(&receiver)
            .await
            .expect("queryable declare should succeed");

        let mut reply_stream = adapter
            .call_service(
                &sender,
                Payload::from_bytes(bytes::Bytes::from_static(b"ping?")),
                ServiceQueryKind::UserRequest,
                Some(std::time::Duration::from_millis(500)),
            )
            .await
            .expect("call_service should succeed");

        let incoming = queryable
            .rx
            .recv_async()
            .await
            .expect("producer should receive the query");
        assert_eq!(incoming.payload.to_bytes().as_ref(), b"ping?");
        assert_eq!(incoming.kind, ServiceQueryKind::UserRequest);
        assert_eq!(incoming.link_id, "_");
        assert_eq!(incoming.caller_core, "caller_core");
        assert_eq!(incoming.caller_inst, "caller_inst");

        incoming
            .token
            .respond_response(Payload::from_bytes(bytes::Bytes::from_static(b"pong")))
            .await
            .expect("respond should succeed");

        let reply = reply_stream
            .rx
            .recv()
            .await
            .expect("caller should receive the reply");
        assert_eq!(reply.kind(), ServiceReplyKind::Response);
        assert_eq!(reply.message().payload().to_bytes().as_ref(), b"pong");
    }

    /// A producer acks a request, then fails it: the caller reads an empty
    /// Ack reply, then a Failure reply that carries the failure, and the
    /// reply stream ends once the consumed token is gone.
    #[tokio::test]
    async fn mock_service_reply_stream_carries_an_ack_then_a_failure() {
        use crate::wire::{
            SenderTarget, ServiceKind, ServiceQueryKind, ServiceReplyKind, ServiceWireReceiver,
            ServiceWireSender,
        };

        let mut adapter = MockAdapter::default();
        adapter.start_session().await.expect("session should start");
        let target = SenderTarget::contract("depth_camera", "v1").expect("contract target");
        let receiver = ServiceWireReceiver::new(
            "server_core",
            "server_inst",
            target.clone(),
            "ping",
            ServiceKind::Service,
        )
        .expect("valid receiver");
        let sender = ServiceWireSender::new(
            "caller_core",
            "caller_inst",
            None,
            target,
            "ping",
            ServiceKind::Service,
        )
        .expect("valid sender");
        let queryable = adapter
            .listen_service(&receiver)
            .await
            .expect("queryable declare should succeed");
        let mut reply_stream = adapter
            .call_service(
                &sender,
                Payload::from_bytes(bytes::Bytes::from_static(b"ping?")),
                ServiceQueryKind::UserRequest,
                None,
            )
            .await
            .expect("call_service should succeed");

        let incoming = queryable
            .rx
            .recv_async()
            .await
            .expect("producer should receive the query");
        incoming.token.respond_ack().await.expect("ack should send");
        let sent = crate::Failure::new(
            config::failure_kind::PeppyFailureKind::AttemptFailed,
            "handler failed",
        );
        incoming
            .token
            .respond_failure(&sent)
            .await
            .expect("failure should send");

        let ack = reply_stream
            .rx
            .recv()
            .await
            .expect("caller should read the ack");
        assert_eq!(ack.kind(), ServiceReplyKind::Ack);
        assert!(ack.message().payload().is_empty());
        let failure = reply_stream
            .rx
            .recv()
            .await
            .expect("caller should read the failure");
        assert_eq!(failure.kind(), ServiceReplyKind::Failure);
        assert_eq!(
            crate::Failure::decode(failure.message().payload().to_bytes().as_ref()),
            Ok(sent)
        );
        assert!(reply_stream.rx.recv().await.is_none());
    }

    /// Probes are answered by the adapter's dispatch path (one
    /// Response-kind reply) and never reach the producer's endpoint
    /// channel, so a producer busy in user code (not parked in its recv
    /// loop) still answers liveness/discovery/benchmark probes. Sized
    /// probes get a response of the requested size; plain probes get an
    /// empty one.
    #[tokio::test]
    async fn mock_queryable_answers_probes_in_dispatch_without_enqueueing() {
        use crate::wire::{
            SenderTarget, ServiceKind, ServiceQueryKind, ServiceReplyKind, ServiceWireReceiver,
            ServiceWireSender,
        };

        let mut adapter = MockAdapter::default();
        adapter.start_session().await.expect("session should start");

        let receiver = ServiceWireReceiver::new(
            "server_core",
            "server_inst",
            SenderTarget::node("camera", "v1").expect("node target"),
            "ping",
            ServiceKind::Service,
        )
        .expect("valid receiver");
        let sender = ServiceWireSender::new(
            "caller_core",
            "caller_inst",
            None, // wildcard target: the discovery probe shape
            SenderTarget::node("camera", "v1").expect("node target"),
            "ping",
            ServiceKind::Service,
        )
        .expect("valid sender");

        let queryable = adapter
            .listen_service(&receiver)
            .await
            .expect("queryable declare should succeed");
        // Nobody drains `queryable.rx`: the producer is "busy".

        // Plain (empty-body) probe: empty Response-kind reply.
        let mut reply_stream = adapter
            .call_service(
                &sender,
                Payload::from_bytes(bytes::Bytes::new()),
                ServiceQueryKind::Probe,
                Some(std::time::Duration::from_millis(500)),
            )
            .await
            .expect("probe call should succeed");
        let reply = reply_stream
            .rx
            .recv()
            .await
            .expect("probe must be answered without the endpoint loop");
        assert_eq!(reply.kind(), ServiceReplyKind::Response);
        assert!(reply.message().payload().is_empty());

        // Benchmark sized probe: response carries the requested size.
        let mut reply_stream = adapter
            .call_service(
                &sender,
                Payload::from_bytes(crate::probe::build_sized_probe_request(64, 4096)),
                ServiceQueryKind::Probe,
                Some(std::time::Duration::from_millis(500)),
            )
            .await
            .expect("sized probe call should succeed");
        let reply = reply_stream
            .rx
            .recv()
            .await
            .expect("sized probe must be answered without the endpoint loop");
        assert_eq!(reply.kind(), ServiceReplyKind::Response);
        assert_eq!(reply.message().payload().len(), 4096);

        // Neither probe leaked into the endpoint channel.
        assert!(
            queryable.rx.try_recv().is_err(),
            "probes must never reach the endpoint channel"
        );
    }

    #[tokio::test]
    async fn mock_liveliness_token_lifecycle_drives_watch_and_probe() {
        // The mock must mirror Honez's liveliness semantics: a watch created
        // after the token exists replays an initial Alive (history), dropping
        // the token emits Gone, and the one-shot probe answers presence.
        use crate::wire::{ActionWireReceiver, ActionWireSender, SenderTarget};

        let mut adapter = MockAdapter::default();
        adapter.start_session().await.expect("session should start");

        let target = SenderTarget::node("arm", "v1").expect("node target");
        let receiver =
            ActionWireReceiver::new("server_core", "server_inst", target.clone(), "move")
                .expect("valid receiver");
        let sender = ActionWireSender::new(
            "caller_core",
            "caller_inst",
            Some(&config::runtime::ProducerRef::new(
                "server_core",
                "server_inst",
            )),
            target.clone(),
            "move",
        )
        .expect("valid sender");

        // Probe before any token: absent.
        let probe = adapter
            .probe_action_producer(&sender, std::time::Duration::from_secs(1))
            .await
            .expect("probe should issue");
        assert!(!probe.resolve().await, "no token declared yet");

        let token = adapter
            .declare_action_liveliness(&receiver)
            .await
            .expect("token should declare");

        // History: a watch declared after the token sees an initial Alive.
        let watch = adapter
            .watch_action_producer(&sender)
            .await
            .expect("watch should declare");
        assert_eq!(
            watch.rx.recv_async().await.expect("initial event"),
            LivelinessEvent::Alive(())
        );

        let probe = adapter
            .probe_action_producer(&sender, std::time::Duration::from_secs(1))
            .await
            .expect("probe should issue");
        assert!(probe.resolve().await, "token is alive");

        // Dropping the token is the producer-death signal.
        drop(token);
        assert_eq!(
            watch.rx.recv_async().await.expect("gone event"),
            LivelinessEvent::Gone(())
        );
        let probe = adapter
            .probe_action_producer(&sender, std::time::Duration::from_secs(1))
            .await
            .expect("probe should issue");
        assert!(!probe.resolve().await, "token is gone");
    }

    /// A provider watches one process that sends goals: the generation in
    /// the key keeps a process that starts again under the same identity
    /// apart from the one that ended.
    #[tokio::test]
    async fn mock_client_presence_tells_one_process_from_the_next() {
        use crate::wire::Segment;

        let mut adapter = MockAdapter::default();
        adapter.start_session().await.expect("session should start");
        let process = |generation: &str| ClientPresence {
            core_node: Segment::try_from("robot_a").unwrap(),
            instance_id: Segment::try_from("brain").unwrap(),
            generation: Segment::try_from(generation).unwrap(),
        };
        let (first, second) = (process("gen1"), process("gen2"));
        let probe = |client: ClientPresence| {
            let adapter = &adapter;
            async move {
                adapter
                    .probe_client_presence(&client, std::time::Duration::from_secs(1))
                    .await
                    .expect("probe should issue")
                    .resolve()
                    .await
            }
        };

        let first_token = adapter
            .declare_client_presence(&first)
            .await
            .expect("token should declare");
        let watch = adapter
            .watch_client_presence(&first)
            .await
            .expect("watch should declare");
        assert_eq!(
            watch.rx.recv_async().await.expect("initial event"),
            LivelinessEvent::Alive(())
        );

        let _second_token = adapter
            .declare_client_presence(&second)
            .await
            .expect("token should declare");
        drop(first_token);
        assert_eq!(
            watch.rx.recv_async().await.expect("gone event"),
            LivelinessEvent::Gone(()),
            "the next process does not hide the end of the first one"
        );
        assert!(!probe(first).await);
        assert!(probe(second).await);
    }

    #[tokio::test]
    async fn mock_stop_start_session_isolates_liveliness_generations() {
        // Closing the session removes its tokens, reports Gone, and retires
        // the old watches and token guards before a new session starts.
        use crate::wire::{ActionWireReceiver, ActionWireSender, SenderTarget};

        let mut adapter = MockAdapter::default();
        adapter.start_session().await.expect("session should start");

        let target = SenderTarget::node("arm", "v1").expect("node target");
        let receiver =
            ActionWireReceiver::new("server_core", "server_inst", target.clone(), "move")
                .expect("valid receiver");
        let sender = ActionWireSender::new(
            "caller_core",
            "caller_inst",
            Some(&config::runtime::ProducerRef::new(
                "server_core",
                "server_inst",
            )),
            target,
            "move",
        )
        .expect("valid sender");

        let old_token = adapter
            .declare_action_liveliness(&receiver)
            .await
            .expect("token should declare");
        let old_watch = adapter
            .watch_action_producer(&sender)
            .await
            .expect("watch should declare");
        assert_eq!(
            old_watch.rx.recv_async().await.expect("initial event"),
            LivelinessEvent::Alive(())
        );

        adapter.stop_session().await.expect("session should stop");
        assert_eq!(
            old_watch.rx.recv_async().await.expect("gone event"),
            LivelinessEvent::Gone(())
        );
        assert_matches!(
            old_watch.rx.try_recv(),
            Err(flume::TryRecvError::Disconnected),
            "the stopped session's watch should be retired"
        );

        adapter
            .start_session()
            .await
            .expect("session should restart");
        let new_watch = adapter
            .watch_action_producer(&sender)
            .await
            .expect("new watch should declare");
        let new_token = adapter
            .declare_action_liveliness(&receiver)
            .await
            .expect("new token should declare");
        assert_eq!(
            new_watch.rx.recv_async().await.expect("new alive event"),
            LivelinessEvent::Alive(())
        );

        drop(old_token);
        assert_matches!(
            new_watch.rx.try_recv(),
            Err(flume::TryRecvError::Empty),
            "an old token guard must not remove the restarted session's token"
        );
        let probe = adapter
            .probe_action_producer(&sender, std::time::Duration::from_secs(1))
            .await
            .expect("probe should issue");
        assert!(probe.resolve().await, "the new token should remain alive");

        drop(new_token);
        assert_eq!(
            new_watch.rx.recv_async().await.expect("new gone event"),
            LivelinessEvent::Gone(())
        );
    }

    /// The liveliness and presence operations refuse to run before
    /// `start_session`, with the error the honez adapter reports too.
    #[tokio::test]
    async fn mock_liveliness_and_presence_operations_need_a_started_session() {
        use crate::error::test_support::assert_session_not_initialized;
        use crate::wire::{ActionWireReceiver, ActionWireSender, SenderTarget};

        let adapter = MockAdapter::default();
        let target = SenderTarget::node("arm", "v1").expect("node target");
        let receiver =
            ActionWireReceiver::new("server_core", "server_inst", target.clone(), "move")
                .expect("valid receiver");
        let sender = ActionWireSender::new("caller_core", "caller_inst", None, target, "move")
            .expect("valid sender");
        let timeout = std::time::Duration::from_secs(1);

        assert_session_not_initialized(
            "declare_action_liveliness",
            adapter.declare_action_liveliness(&receiver).await,
        );
        assert_session_not_initialized(
            "watch_action_producer",
            adapter.watch_action_producer(&sender).await,
        );
        assert_session_not_initialized(
            "probe_action_producer",
            adapter.probe_action_producer(&sender, timeout).await,
        );
        assert_session_not_initialized(
            "declare_core_node_presence",
            adapter
                .declare_core_node_presence(&seg("core"), &seg("instance"))
                .await,
        );
        assert_session_not_initialized(
            "watch_core_node_presence",
            adapter.watch_core_node_presence(None).await,
        );
        assert_session_not_initialized(
            "list_core_node_presence",
            adapter
                .list_core_node_presence(PresenceScope::Session, None, timeout)
                .await,
        );
    }

    /// Issues and collects a presence list (the mock answers instantly, so
    /// the timeout is irrelevant).
    async fn list_presence(
        adapter: &MockAdapter,
        core_node: Option<&Segment>,
    ) -> Vec<CoreNodePresence> {
        adapter
            .list_core_node_presence(
                PresenceScope::Session,
                core_node,
                std::time::Duration::from_secs(1),
            )
            .await
            .expect("presence list should issue")
            .collect()
            .await
            .expect("presence list should collect")
    }

    #[tokio::test]
    async fn mock_core_node_presence_lifecycle_drives_history_watch_and_list() {
        let mut adapter = MockAdapter::default();
        adapter.start_session().await.expect("session should start");

        let token = adapter
            .declare_core_node_presence(&seg("daemon_a"), &seg("generation_1"))
            .await
            .expect("presence token should declare");
        let watch = adapter
            .watch_core_node_presence(Some(&seg("daemon_a")))
            .await
            .expect("presence watch should declare");
        let expected = CoreNodePresence::new("daemon_a", "generation_1");
        assert_eq!(
            watch.rx.recv_async().await.expect("history event"),
            LivelinessEvent::Alive(expected.clone())
        );
        assert_eq!(list_presence(&adapter, None).await, vec![expected.clone()]);

        drop(token);
        assert_eq!(
            watch.rx.recv_async().await.expect("gone event"),
            LivelinessEvent::Gone(expected)
        );
        assert!(list_presence(&adapter, None).await.is_empty());
    }

    #[tokio::test]
    async fn mock_core_node_presence_list_filters_and_preserves_collision_shape() {
        let mut adapter = MockAdapter::default();
        adapter.start_session().await.expect("session should start");

        let _a1 = adapter
            .declare_core_node_presence(&seg("daemon_a"), &seg("generation_1"))
            .await
            .expect("first token should declare");
        let _a2 = adapter
            .declare_core_node_presence(&seg("daemon_a"), &seg("generation_2"))
            .await
            .expect("collision token should declare");
        let _b = adapter
            .declare_core_node_presence(&seg("daemon_b"), &seg("generation_3"))
            .await
            .expect("other token should declare");

        let mut all = list_presence(&adapter, None).await;
        all.sort();
        assert_eq!(
            all,
            vec![
                CoreNodePresence::new("daemon_a", "generation_1"),
                CoreNodePresence::new("daemon_a", "generation_2"),
                CoreNodePresence::new("daemon_b", "generation_3"),
            ]
        );

        let daemon_a_only = list_presence(&adapter, Some(&seg("daemon_a"))).await;
        assert_eq!(daemon_a_only.len(), 2, "both colliding tokens must remain");
        assert!(
            daemon_a_only
                .iter()
                .all(|presence| presence.core_node == "daemon_a")
        );
    }

    #[tokio::test]
    async fn mock_stop_session_reports_core_node_presence_gone() {
        let mut adapter = MockAdapter::default();
        adapter.start_session().await.expect("session should start");
        let _token = adapter
            .declare_core_node_presence(&seg("daemon_a"), &seg("generation_1"))
            .await
            .expect("presence token should declare");
        let watch = adapter
            .watch_core_node_presence(Some(&seg("daemon_a")))
            .await
            .expect("presence watch should declare");
        let expected = CoreNodePresence::new("daemon_a", "generation_1");
        assert_eq!(
            watch.rx.recv_async().await.expect("history event"),
            LivelinessEvent::Alive(expected.clone())
        );

        adapter.stop_session().await.expect("session should stop");
        assert_eq!(
            watch.rx.recv_async().await.expect("gone event"),
            LivelinessEvent::Gone(expected)
        );
    }

    #[tokio::test]
    async fn mock_topic_wildcard_subscriber_drops_secondary_publish() {
        // Mirrors the peppylib integration test against honezd, but in
        // process. Two `publish_topic` calls with the same payload on
        // different link_ids (the first marked primary, the second
        // secondary) must deliver to a wildcard subscriber exactly once
        // (primary only) and to each pinned subscriber exactly once
        // (regardless of marker).
        use crate::wire::{SenderTarget, TopicWireReceiver, TopicWireSender};

        let mut adapter = MockAdapter::default();
        adapter.start_session().await.expect("session should start");

        let target = SenderTarget::contract("depth_camera", "v1").expect("contract target");

        let sender_left = TopicWireSender::new(
            "pub_core",
            "pub_inst",
            target.clone(),
            Some("wrist_left"),
            "frames",
        )
        .expect("sender left");
        let sender_right = TopicWireSender::new(
            "pub_core",
            "pub_inst",
            target.clone(),
            Some("wrist_right"),
            "frames",
        )
        .expect("sender right");

        let recv_any = TopicWireReceiver::new(
            "sub_core",
            "sub_any",
            None,
            None,
            Some(target.clone()),
            None,
            "frames",
        )
        .expect("recv any");
        let recv_left = TopicWireReceiver::new(
            "sub_core",
            "sub_left",
            None,
            None,
            Some(target.clone()),
            Some("wrist_left"),
            "frames",
        )
        .expect("recv left");
        let recv_right = TopicWireReceiver::new(
            "sub_core",
            "sub_right",
            None,
            None,
            Some(target.clone()),
            Some("wrist_right"),
            "frames",
        )
        .expect("recv right");

        let sub_any = adapter
            .subscribe_topic(
                &recv_any,
                SubscriberQoS::Standard,
                TopicRetention::LiveOnly,
                TopicBuffer::Backpressure,
            )
            .await
            .expect("wildcard subscribe");
        let sub_left = adapter
            .subscribe_topic(
                &recv_left,
                SubscriberQoS::Standard,
                TopicRetention::LiveOnly,
                TopicBuffer::Backpressure,
            )
            .await
            .expect("pinned left subscribe");
        let sub_right = adapter
            .subscribe_topic(
                &recv_right,
                SubscriberQoS::Standard,
                TopicRetention::LiveOnly,
                TopicBuffer::Backpressure,
            )
            .await
            .expect("pinned right subscribe");

        let payload = || Payload::from_bytes(bytes::Bytes::from_static(b"frame-0"));

        adapter
            .publish_topic(&sender_left, payload(), PublisherQoS::Standard, true)
            .await
            .expect("primary publish");
        adapter
            .publish_topic(&sender_right, payload(), PublisherQoS::Standard, false)
            .await
            .expect("secondary publish");

        // Wildcard subscriber: receives the primary only.
        let first = sub_any
            .rx
            .recv_async()
            .await
            .expect("wildcard receives once");
        assert_eq!(first.payload().to_bytes().as_ref(), b"frame-0");
        // No second delivery in-process: the secondary was dropped.
        assert!(
            sub_any.rx.try_recv().is_err(),
            "wildcard subscriber must not receive a duplicate"
        );

        // Pinned subscribers each receive their one publish, regardless of
        // whether it was tagged primary or secondary.
        let left = sub_left
            .rx
            .recv_async()
            .await
            .expect("pinned left receives");
        assert_eq!(left.payload().to_bytes().as_ref(), b"frame-0");
        let right = sub_right
            .rx
            .recv_async()
            .await
            .expect("pinned right receives");
        assert_eq!(right.payload().to_bytes().as_ref(), b"frame-0");
    }

    #[tokio::test]
    async fn messenger_declare_topic_publisher_delivers_to_a_subscriber() {
        // Exercises the `Messenger` dispatch wrapper (not the adapter directly):
        // a pre-bound publisher must reach a subscriber on the same topic and be
        // marked primary so a wildcard subscriber keeps it.
        use crate::wire::{SenderTarget, TopicWireReceiver, TopicWireSender};

        let mut messenger = Messenger::new(MessengerAdapter::Mock(MockAdapter::default()));
        messenger
            .start_session()
            .await
            .expect("session should start");

        let target = SenderTarget::contract("depth_camera", "v1").expect("contract target");
        let sender = TopicWireSender::new(
            "pub_core",
            "pub_inst",
            target.clone(),
            Some("wrist"),
            "frames",
        )
        .expect("sender");
        let receiver = TopicWireReceiver::new(
            "sub_core",
            "sub_inst",
            None,
            None,
            Some(target),
            None,
            "frames",
        )
        .expect("receiver");

        let subscription = messenger
            .subscribe_topic(
                &receiver,
                SubscriberQoS::Standard,
                TopicRetention::LiveOnly,
                TopicBuffer::Backpressure,
            )
            .await
            .expect("subscribe");

        let publisher = messenger
            .declare_topic_publisher(&sender, PublisherQoS::Standard, TopicRetention::LiveOnly)
            .expect("declare publisher");
        publisher
            .publish(bytes::Bytes::from_static(b"frame-0"))
            .await
            .expect("publish");

        let received = subscription
            .rx
            .recv_async()
            .await
            .expect("subscriber receives the published frame");
        assert_eq!(received.payload().to_bytes().as_ref(), b"frame-0");
    }

    /// A message carries the turn of its publish, and none when it has none.
    #[tokio::test]
    async fn a_command_arrives_with_the_turn_it_was_published_under() {
        use crate::wire::SenderTarget;

        let mut messenger = Messenger::new(MessengerAdapter::Mock(MockAdapter::default()));
        messenger.start_session().await.expect("a session");
        let contract = SenderTarget::contract("drive_link", "v1").expect("contract target");
        let device = config::runtime::ProducerRef::new("core_b", "backbone");
        let commands = messenger
            .subscribe_topic(
                &TopicWireReceiver::written_to(
                    "core_b",
                    "backbone",
                    contract.clone(),
                    &device,
                    "drive_commands",
                )
                .expect("receiver"),
                SubscriberQoS::Standard,
                TopicRetention::LiveOnly,
                TopicBuffer::Backpressure,
            )
            .await
            .expect("subscribe");
        let publisher = messenger
            .declare_topic_publisher(
                &TopicWireSender::to_device(
                    "core_a",
                    "commander",
                    contract,
                    "drive_commands",
                    &device,
                )
                .expect("sender"),
                PublisherQoS::Standard,
                TopicRetention::LiveOnly,
            )
            .expect("publisher");

        for turn in [TurnId::new(41), None] {
            publisher
                .publish_in_turn(bytes::Bytes::from_static(b"forward"), turn)
                .await
                .expect("publish");
            let command = commands.rx.recv_async().await.expect("a command");
            assert_eq!(command.turn(), turn);
            assert_eq!(command.core_node(), "core_a");
            assert_eq!(command.instance_id(), "commander");
        }
    }

    #[tokio::test]
    async fn messenger_declare_action_feedback_publisher_reaches_goal_subscriber() {
        // The action-feedback dispatch wrapper: feedback pre-bound for a
        // specific (link_id, goal_id) must reach a consumer subscribed to that
        // producer's feedback for the same goal.
        use crate::wire::{ActionWireReceiver, ActionWireSender, SenderTarget};

        let mut messenger = Messenger::new(MessengerAdapter::Mock(MockAdapter::default()));
        messenger
            .start_session()
            .await
            .expect("session should start");

        let target = SenderTarget::node("arm", "v1").expect("node target");
        let receiver =
            ActionWireReceiver::new("server_core", "server_inst", target.clone(), "move")
                .expect("receiver");
        let sender = ActionWireSender::new(
            "caller_core",
            "caller_inst",
            Some(&config::runtime::ProducerRef::new(
                "server_core",
                "server_inst",
            )),
            target,
            "move",
        )
        .expect("sender");

        let subscription = messenger
            .subscribe_action_feedback(
                &sender,
                "g7",
                FeedbackBuffer::new(crate::FeedbackBound::new(
                    std::num::NonZeroUsize::new(8).expect("a bound above zero"),
                )),
            )
            .await
            .expect("subscribe feedback");

        let publisher = messenger
            .declare_action_feedback_publisher(&receiver, "_", "g7", PublisherQoS::Standard)
            .expect("declare feedback publisher");
        publisher
            .publish(bytes::Bytes::from_static(b"progress-50"))
            .await
            .expect("publish feedback");

        let received = subscription
            .rx
            .recv_async()
            .await
            .expect("feedback subscriber receives the goal update");
        assert_eq!(received.payload().to_bytes().as_ref(), b"progress-50");
    }

    /// Retaining topics on the mock, mirroring `tests/retention.rs` on Honez.
    mod retention {
        use super::*;
        use crate::wire::SenderTarget;

        use crate::declared::test_support::latest;

        pub(super) const TOPIC: &str = "robot_mode";

        pub(super) fn target() -> SenderTarget {
            SenderTarget::node("robot", "v1").expect("node target")
        }

        pub(super) fn sender_from(instance: &str) -> TopicWireSender {
            TopicWireSender::new("pub_core", instance, target(), None, TOPIC).expect("sender")
        }

        /// A subscription to the topic from every publishing instance.
        pub(super) fn receiver() -> TopicWireReceiver {
            TopicWireReceiver::new(
                "sub_core",
                "sub_inst",
                None,
                None,
                Some(target()),
                None,
                TOPIC,
            )
            .expect("receiver")
        }

        async fn connected() -> MockAdapter {
            let mut adapter = MockAdapter::default();
            adapter.start_session().await.expect("session should start");
            adapter
        }

        pub(super) async fn publish(
            publisher: &MockPublisher,
            values: impl IntoIterator<Item = u64>,
        ) {
            for value in values {
                publisher
                    .publish(bytes::Bytes::from(value.to_string()), None)
                    .await
                    .expect("publish");
            }
        }

        /// The values waiting in `subscription`, in the order its reader gets
        /// them.
        pub(super) fn waiting(subscription: &Subscription) -> Vec<u64> {
            subscription
                .rx
                .try_iter()
                .map(|message| {
                    String::from_utf8_lossy(&message.payload().to_bytes())
                        .parse()
                        .expect("a number")
                })
                .collect()
        }

        pub(super) async fn subscribe(
            adapter: &MockAdapter,
            retention: TopicRetention,
        ) -> Subscription {
            adapter
                .subscribe_topic(
                    &receiver(),
                    SubscriberQoS::Standard,
                    retention,
                    TopicBuffer::Backpressure,
                )
                .await
                .expect("subscribe")
        }

        pub(super) fn retaining_publisher(adapter: &MockAdapter, depth: usize) -> MockPublisher {
            adapter
                .declare_topic_publisher(
                    &sender_from("pub_inst"),
                    PublisherQoS::Standard,
                    latest(depth),
                )
                .expect("declare the retaining publisher")
        }

        #[tokio::test]
        async fn a_late_subscriber_reads_the_retained_value_then_live_values() {
            let adapter = connected().await;
            let publisher = retaining_publisher(&adapter, 1);
            publish(&publisher, 1..=3).await;

            let subscription = subscribe(&adapter, latest(1)).await;
            assert_eq!(waiting(&subscription), [3]);

            publish(&publisher, 4..=5).await;
            assert_eq!(waiting(&subscription), [4, 5]);
        }

        #[tokio::test]
        async fn a_retention_depth_replays_that_many_oldest_first() {
            let adapter = connected().await;
            let publisher = retaining_publisher(&adapter, 3);
            publish(&publisher, 1..=5).await;

            assert_eq!(waiting(&subscribe(&adapter, latest(3)).await), [3, 4, 5]);
            assert_eq!(waiting(&subscribe(&adapter, latest(1)).await), [5]);
        }

        /// A subscription that asks for more than the topic keeps reads what
        /// the topic keeps.
        #[tokio::test]
        async fn a_topic_keeps_no_more_than_its_depth() {
            let adapter = connected().await;
            let publisher = retaining_publisher(&adapter, 1);
            publish(&publisher, 1..=3).await;

            assert_eq!(waiting(&subscribe(&adapter, latest(3)).await), [3]);
        }

        #[tokio::test]
        async fn a_subscriber_before_any_publication_reads_the_first_one() {
            let adapter = connected().await;
            let publisher = retaining_publisher(&adapter, 1);

            let subscription = subscribe(&adapter, latest(1)).await;
            assert!(waiting(&subscription).is_empty());

            publish(&publisher, [1]).await;
            assert_eq!(waiting(&subscription), [1]);
        }

        #[tokio::test]
        async fn a_live_only_side_replays_nothing() {
            let adapter = connected().await;
            let publisher = retaining_publisher(&adapter, 1);
            publish(&publisher, [1]).await;
            let live_only_subscription = subscribe(&adapter, TopicRetention::LiveOnly).await;
            assert!(waiting(&live_only_subscription).is_empty());
            publish(&publisher, [2]).await;
            assert_eq!(waiting(&live_only_subscription), [2]);

            let live_only_publisher = adapter
                .declare_topic_publisher(
                    &sender_from("live_inst"),
                    PublisherQoS::Standard,
                    TopicRetention::LiveOnly,
                )
                .expect("declare the live-only publisher");
            adapter
                .declare_topic_publisher(
                    &sender_from("live_inst"),
                    PublisherQoS::Important,
                    TopicRetention::LiveOnly,
                )
                .expect("a live-only topic is declared again under any QoS");
            publish(&live_only_publisher, [7]).await;
            assert_eq!(waiting(&subscribe(&adapter, latest(1)).await), [2]);
        }

        #[tokio::test]
        async fn a_subscription_over_two_publishers_reads_one_value_from_each() {
            let adapter = connected().await;
            for (instance, value) in [("inst_a", 10), ("inst_b", 20)] {
                let publisher = adapter
                    .declare_topic_publisher(
                        &sender_from(instance),
                        PublisherQoS::Standard,
                        latest(1),
                    )
                    .expect("declare the retaining publisher");
                publish(&publisher, [value - 1, value]).await;
            }

            let mut replayed = waiting(&subscribe(&adapter, latest(1)).await);
            replayed.sort_unstable();
            assert_eq!(replayed, [10, 20]);
        }

        #[tokio::test]
        async fn a_replay_larger_than_the_queue_tier_fits_the_queue() {
            let tier_size = SubscriberBufferSizes::default().size_for(SubscriberQoS::Standard);
            let depth = tier_size + 72;
            let adapter = connected().await;
            let publisher = retaining_publisher(&adapter, depth);
            publish(&publisher, 1..=depth as u64).await;

            let replayed = waiting(&subscribe(&adapter, latest(depth)).await);
            assert_eq!(replayed, (1..=depth as u64).collect::<Vec<_>>());
        }

        #[tokio::test]
        async fn the_retained_value_outlives_the_publisher_handle() {
            let adapter = connected().await;
            let publisher = retaining_publisher(&adapter, 1);
            publish(&publisher, [1]).await;
            drop(publisher);

            assert_eq!(waiting(&subscribe(&adapter, latest(1)).await), [1]);
        }

        #[tokio::test]
        async fn a_second_declaration_states_the_same_retention_and_qos() {
            let mut adapter = connected().await;
            let sender = sender_from("pub_inst");
            let _publisher = retaining_publisher(&adapter, 1);
            retaining_publisher(&adapter, 1);
            let refused =
                adapter.declare_topic_publisher(&sender, PublisherQoS::Standard, latest(3));
            assert_matches!(
                refused.err(),
                Some(Error::RetainingTopicMismatch { .. }),
                "another depth should be refused"
            );

            let live_only_first = sender_from("live_first");
            adapter
                .declare_topic_publisher(
                    &live_only_first,
                    PublisherQoS::Standard,
                    TopicRetention::LiveOnly,
                )
                .expect("a live-only declaration");
            let refused = adapter.declare_topic_publisher(
                &live_only_first,
                PublisherQoS::Standard,
                latest(1),
            );
            assert_matches!(
                refused.err(),
                Some(Error::RetainingTopicMismatch { .. }),
                "a retaining declaration after a live-only one should be refused"
            );
            let one_shot = adapter
                .publish_topic(
                    &sender,
                    Payload::from_bytes(bytes::Bytes::from_static(b"9")),
                    PublisherQoS::Standard,
                    true,
                )
                .await;
            assert_matches!(
                one_shot,
                Err(Error::RetainingTopicMismatch { .. }),
                "a one-shot publish on a retaining topic should be refused"
            );
        }

        #[tokio::test]
        async fn stopping_the_session_forgets_its_retaining_topics() {
            let mut adapter = connected().await;
            let publisher = retaining_publisher(&adapter, 1);
            publish(&publisher, [1]).await;

            adapter.stop_session().await.expect("session should stop");
            adapter.start_session().await.expect("session should start");

            assert!(waiting(&subscribe(&adapter, latest(1)).await).is_empty());
            retaining_publisher(&adapter, 3);
        }

        /// A session started again without a stop declares its topics anew.
        #[tokio::test]
        async fn starting_the_session_again_forgets_its_retaining_topics() {
            let mut adapter = connected().await;
            let publisher = retaining_publisher(&adapter, 1);
            publish(&publisher, [1]).await;

            adapter.start_session().await.expect("session should start");

            assert!(waiting(&subscribe(&adapter, latest(3)).await).is_empty());
            retaining_publisher(&adapter, 3);
        }
    }
    /// What a mock session measures of its topics.
    mod measurement {
        use super::retention::{
            TOPIC, publish, receiver, retaining_publisher, sender_from, subscribe, waiting,
        };
        use super::*;
        use crate::declared::test_support::latest;
        use crate::{DeliverySamples, SourceStats, TopicStatsSnapshot};

        fn live_publisher(adapter: &MockAdapter, instance: &str) -> MockPublisher {
            adapter
                .declare_topic_publisher(
                    &sender_from(instance),
                    PublisherQoS::Standard,
                    TopicRetention::LiveOnly,
                )
                .expect("declare the publisher")
        }

        fn publish_key(instance: &str) -> String {
            HonezWireFormat::topic_publish(&sender_from(instance))
        }

        /// The first wall time of the stepping clock, well after the epoch.
        const START_NS: u64 = 1_000_000_000;
        /// How far the stepping clock moves at each read.
        const STEP_NS: u64 = 10;

        /// A connected adapter on a clock that moves by [`STEP_NS`] at each
        /// read: a publisher stamps a message at one read and its subscriber
        /// times the arrival at the next one, so each delivery takes
        /// [`STEP_NS`].
        async fn connected() -> MockAdapter {
            let reads = std::sync::atomic::AtomicU64::new(0);
            let mut adapter = MockAdapter::on_test_clock(move || {
                START_NS + STEP_NS * reads.fetch_add(1, Ordering::Relaxed)
            });
            adapter.start_session().await.expect("session should start");
            adapter
        }

        fn snapshot(adapter: &MockAdapter) -> TopicStatsSnapshot {
            adapter.topic_meters().snapshot(DeliverySamples::Included)
        }

        /// The sources of the one subscription of `adapter`.
        fn sources(adapter: &MockAdapter) -> Vec<SourceStats> {
            let mut subscriptions = snapshot(adapter).subscriptions;
            assert_eq!(
                subscriptions.len(),
                1,
                "one subscription: {subscriptions:?}"
            );
            subscriptions.remove(0).sources
        }

        #[tokio::test]
        async fn a_publisher_and_its_subscriber_count_each_message() {
            let adapter = connected().await;
            let publisher = live_publisher(&adapter, "pub_inst");
            let subscription = subscribe(&adapter, TopicRetention::LiveOnly).await;
            publish(&publisher, 1..=3).await;
            assert_eq!(waiting(&subscription), vec![1, 2, 3]);

            let measured = snapshot(&adapter);
            assert_eq!(measured.publishers.len(), 1);
            assert_eq!(measured.publishers[0].keyexpr, publish_key("pub_inst"));
            assert_eq!(measured.publishers[0].published, 3);

            assert_eq!(measured.subscriptions.len(), 1);
            let subscribed = &measured.subscriptions[0];
            assert_eq!(
                subscribed.keyexpr,
                HonezWireFormat::topic_subscribe(&receiver())
            );
            assert_eq!(subscribed.queue_dropped, 0);
            assert_eq!(subscribed.sources.len(), 1);
            let source = &subscribed.sources[0];
            assert_eq!(source.keyexpr, publish_key("pub_inst"));
            assert_eq!(source.stream_id, measured.publishers[0].stream_id);
            assert_eq!((source.received, source.transport_lost), (3, 0));
            assert_eq!(
                source.delivery_ns,
                vec![STEP_NS.cast_signed(); 3],
                "one delivery time a message"
            );
        }

        #[tokio::test]
        async fn a_subscription_measures_each_publisher_apart() {
            let adapter = connected().await;
            let first = live_publisher(&adapter, "pub_a");
            let second = live_publisher(&adapter, "pub_b");
            let _subscription = subscribe(&adapter, TopicRetention::LiveOnly).await;
            publish(&first, 1..=2).await;
            publish(&second, [7]).await;

            let received: Vec<(String, u64)> = sources(&adapter)
                .into_iter()
                .map(|source| (source.keyexpr, source.received))
                .collect();
            assert_eq!(
                received,
                vec![(publish_key("pub_a"), 2), (publish_key("pub_b"), 1)]
            );
        }

        /// The messages a publisher sent before a subscriber joined are not
        /// lost for it.
        #[tokio::test]
        async fn a_late_subscriber_counts_no_earlier_message_as_lost() {
            let adapter = connected().await;
            let publisher = live_publisher(&adapter, "pub_inst");
            publish(&publisher, 1..=5).await;
            let _subscription = subscribe(&adapter, TopicRetention::LiveOnly).await;
            publish(&publisher, 6..=7).await;

            let sources = sources(&adapter);
            assert_eq!((sources[0].received, sources[0].transport_lost), (2, 0));
        }

        /// The handle of a subscription undeclares it when it drops: the
        /// session then measures nothing of it, and a subscription declared
        /// on the same key after it starts its own counts.
        #[tokio::test]
        async fn a_dropped_subscription_leaves_the_snapshot() {
            let adapter = connected().await;
            let publisher = live_publisher(&adapter, "pub_inst");
            let subscription = subscribe(&adapter, TopicRetention::LiveOnly).await;
            publish(&publisher, 1..=2).await;
            assert_eq!(sources(&adapter)[0].received, 2);

            drop(subscription);
            assert_eq!(snapshot(&adapter).subscriptions, Vec::new());
            assert!(
                adapter.subscription_map().lock().unwrap().is_empty(),
                "the subscription left the map"
            );

            let again = subscribe(&adapter, TopicRetention::LiveOnly).await;
            publish(&publisher, [3]).await;
            assert_eq!(waiting(&again), vec![3]);
            assert_eq!(sources(&adapter)[0].received, 1);
        }

        #[tokio::test]
        async fn a_replayed_retained_message_is_counted_and_gives_no_delivery_time() {
            let adapter = connected().await;
            let publisher = retaining_publisher(&adapter, 2);
            publish(&publisher, 1..=4).await;
            let subscription = subscribe(&adapter, latest(2)).await;
            assert_eq!(waiting(&subscription), vec![3, 4]);

            let replayed = sources(&adapter);
            assert_eq!((replayed[0].received, replayed[0].transport_lost), (2, 0));
            assert_eq!(
                replayed[0].delivery_ns,
                Vec::<i64>::new(),
                "a retained message waited in its publisher"
            );

            publish(&publisher, [5]).await;
            let live = sources(&adapter);
            assert_eq!((live[0].received, live[0].transport_lost), (3, 0));
            assert_eq!(
                live[0].delivery_ns,
                vec![STEP_NS.cast_signed()],
                "the live message is timed"
            );
        }

        #[tokio::test]
        async fn a_keep_latest_subscription_reports_the_messages_its_queue_dropped() {
            let adapter = connected().await;
            let publisher = live_publisher(&adapter, "pub_inst");
            let subscription = adapter
                .subscribe_topic(
                    &receiver(),
                    SubscriberQoS::Standard,
                    TopicRetention::LiveOnly,
                    TopicBuffer::KeepLatest,
                )
                .await
                .expect("subscribe");
            let capacity = SubscriberBufferSizes::default().size_for(SubscriberQoS::Standard);
            let over = 5;
            publish(&publisher, 0..(capacity + over) as u64).await;

            let measured = snapshot(&adapter);
            assert_eq!(measured.subscriptions[0].queue_dropped, over as u64);
            let source = &measured.subscriptions[0].sources[0];
            assert_eq!(
                (source.received, source.transport_lost),
                ((capacity + over) as u64, 0),
                "a message the queue dropped arrived: the transport lost none"
            );
            assert_eq!(waiting(&subscription).len(), capacity);
        }

        /// A wildcard subscriber drops the secondary publish of a message, and
        /// counts only the primary one.
        #[tokio::test]
        async fn a_dropped_secondary_publish_is_not_counted() {
            let mut adapter = connected().await;
            let sender_on = |link_id: &str| {
                TopicWireSender::new(
                    "pub_core",
                    "pub_inst",
                    retention::target(),
                    Some(link_id),
                    TOPIC,
                )
                .expect("sender")
            };
            let _subscription = subscribe(&adapter, TopicRetention::LiveOnly).await;
            let payload = || Payload::from_bytes(bytes::Bytes::from_static(b"1"));
            adapter
                .publish_topic(&sender_on("left"), payload(), PublisherQoS::Standard, true)
                .await
                .expect("primary publish");
            adapter
                .publish_topic(
                    &sender_on("right"),
                    payload(),
                    PublisherQoS::Standard,
                    false,
                )
                .await
                .expect("secondary publish");

            let measured = snapshot(&adapter);
            assert_eq!(measured.publishers.len(), 2, "one stream a publish key");
            let received: Vec<(String, u64)> = measured.subscriptions[0]
                .sources
                .iter()
                .map(|source| (source.keyexpr.clone(), source.received))
                .collect();
            assert_eq!(
                received,
                vec![(HonezWireFormat::topic_publish(&sender_on("left")), 1)]
            );
        }

        #[tokio::test]
        async fn a_goal_feedback_stream_is_not_measured() {
            use crate::wire::{ActionWireReceiver, ActionWireSender};

            let adapter = connected().await;
            let target = retention::target();
            let receiver =
                ActionWireReceiver::new("server_core", "server_inst", target.clone(), "move")
                    .expect("receiver");
            let sender = ActionWireSender::new(
                "caller_core",
                "caller_inst",
                Some(&config::runtime::ProducerRef::new(
                    "server_core",
                    "server_inst",
                )),
                target,
                "move",
            )
            .expect("sender");
            let subscription = adapter
                .subscribe_action_feedback(
                    &sender,
                    "g7",
                    FeedbackBuffer::new(crate::FeedbackBound::new(
                        std::num::NonZeroUsize::new(8).expect("a bound above zero"),
                    )),
                )
                .await
                .expect("subscribe feedback");
            let publisher = adapter
                .declare_action_feedback_publisher(&receiver, "_", "g7", PublisherQoS::Standard)
                .expect("declare the feedback publisher");
            publish(&publisher, [50]).await;
            assert_eq!(waiting(&subscription), vec![50]);

            assert_eq!(snapshot(&adapter), TopicStatsSnapshot::default());
        }

        #[tokio::test]
        async fn stopping_the_session_forgets_what_it_measured() {
            let mut adapter = connected().await;
            let publisher = live_publisher(&adapter, "pub_inst");
            let _subscription = subscribe(&adapter, TopicRetention::LiveOnly).await;
            publish(&publisher, [1]).await;
            assert_eq!(snapshot(&adapter).publishers.len(), 1);

            adapter.stop_session().await.expect("session should stop");
            assert_eq!(snapshot(&adapter), TopicStatsSnapshot::default());
        }
    }
}
