//! What the tests of the bridges share: the runtime surface of a task,
//! scripted, a runtime whose clock moves only when the test advances it, a
//! simulation that the test ticks, an exposure served on a loopback port, and the reader of a call's event
//! stream.

use crate::bridges::TaskSurface;
use config::runtime::{ClockBinding, ClockDomainId, ClockIncarnation, CoreNodeName, Name};
use peppy_mcp_runtime::{ExposureServer, ExposureSet};
use peppylib::clock::{ClockPublisher, PeppyClock};
use peppylib::messaging::MessengerHandle;
use peppylib::runtime::{NodeRunner, Processor, StandaloneConfig};
use peppylib::testing::{EphemeralRouter, READINESS_TIMEOUT, STANDALONE_CORE_NODE};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

/// The runtime surface, scripted: cancellation fires when the test says so
/// and every feedback message is kept for the assertions.
pub(crate) struct ScriptedSurface {
    pub(crate) cancel: CancellationToken,
    feedback: watch::Sender<Vec<String>>,
    /// How many times the bridge has asked for the client's cancel: once
    /// per turn of the loop that follows the goal.
    cancel_watches: watch::Sender<usize>,
}

impl ScriptedSurface {
    pub(crate) fn new() -> Self {
        Self {
            cancel: CancellationToken::new(),
            feedback: watch::Sender::new(Vec::new()),
            cancel_watches: watch::Sender::new(0),
        }
    }

    /// Returns once the bridge follows the admitted goal: its bound is
    /// armed, and it watches for the client's cancel.
    pub(crate) async fn followed(&self) {
        let mut watches = self.cancel_watches.subscribe();
        tokio::time::timeout(READINESS_TIMEOUT, watches.wait_for(|watches| *watches > 0))
            .await
            .expect("the bridge follows the goal")
            .expect("the surface outlives the wait");
    }

    pub(crate) fn feedback(&self) -> Vec<String> {
        self.feedback.borrow().clone()
    }

    /// Returns once the bridge has reported `count` feedback messages.
    pub(crate) async fn reported(&self, count: usize) {
        let mut reported = self.feedback.subscribe();
        tokio::time::timeout(
            READINESS_TIMEOUT,
            reported.wait_for(|messages| messages.len() >= count),
        )
        .await
        .unwrap_or_else(|_| panic!("the bridge never reported feedback message {count}"))
        .expect("the surface outlives the wait");
    }
}

impl TaskSurface for ScriptedSurface {
    async fn report_feedback(&self, message: String) {
        self.feedback.send_modify(|messages| messages.push(message));
    }

    fn cancel_requested(&self) -> impl Future<Output = ()> + Send {
        self.cancel_watches.send_modify(|watches| *watches += 1);
        self.cancel.cancelled()
    }
}

/// Counts the warnings one module logs on the thread it runs on. A feedback
/// message that does not convert leaves no other trace, so the count is how
/// a test knows the bridge has taken one.
struct ModuleWarnings {
    module: &'static str,
    logged: watch::Sender<usize>,
}

impl ModuleWarnings {
    fn counts(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN && metadata.target() == self.module
    }
}

impl tracing::Subscriber for ModuleWarnings {
    fn register_callsite(
        &self,
        _metadata: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        // Every test thread has a subscriber of its own: each event asks the
        // one of the thread it happens on.
        tracing::subscriber::Interest::sometimes()
    }

    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        self.counts(metadata)
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if self.counts(event.metadata()) {
            self.logged.send_modify(|logged| *logged += 1);
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// What a test does to the clock of a [`PausedRuntime`].
enum ClockChange {
    /// Moves it forward at once.
    Advance(Duration),
    /// Lets it run with the machine's, for the rest of the work.
    Resume,
}

/// A bridge's work on a runtime of its own, whose clock moves only when the
/// test advances it. The mesh and the provider keep real time, so between
/// two advances every step is one of the peers acting, and the bridge's
/// bounds see exactly the time the test gives them. The runtime runs on one
/// thread, so what the bridge does in one step, such as showing a message
/// and starting a new window, is never split by an advance. The runtime
/// runs the tasks the work spawned until the test drops this handle, also
/// after the work gave its output.
pub(crate) struct PausedRuntime<T> {
    clock: mpsc::UnboundedSender<(ClockChange, oneshot::Sender<()>)>,
    /// How many warnings the module under test has logged.
    warnings: watch::Receiver<usize>,
    output: oneshot::Receiver<T>,
}

impl<T: Send + 'static> PausedRuntime<T> {
    /// Starts the work `start` gives on a paused runtime, counting the
    /// warnings `module` logs there. `session` is the mesh session the work
    /// uses: Honez refuses to close a session from a current-thread runtime,
    /// so the session outlives the runtime even when the test ends first, and
    /// the tasks the runtime drops never hold its last handle.
    pub(crate) fn spawn<F, Fut>(session: MessengerHandle, module: &'static str, start: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
    {
        let (clock, mut clock_changes) =
            mpsc::unbounded_channel::<(ClockChange, oneshot::Sender<()>)>();
        let (logged, warnings) = watch::channel(0);
        let (output_sender, output) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let _warnings = tracing::subscriber::set_default(ModuleWarnings { module, logged });
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .expect("the paused runtime builds");
            runtime.block_on(async move {
                // A blocking task that is still running keeps Tokio from
                // moving the paused clock on its own while the work waits on
                // the mesh: only an advance the test asks for moves it.
                let (hold_clock, clock_released) = std::sync::mpsc::channel::<()>();
                let clock_guard = tokio::task::spawn_blocking(move || {
                    let _ = clock_released.recv();
                });
                let mut work = tokio::spawn(start());
                let mut output_sender = Some(output_sender);
                loop {
                    tokio::select! {
                        output = &mut work, if output_sender.is_some() => {
                            let output = output.expect("the work does not panic");
                            if let Some(sender) = output_sender.take() {
                                let _ = sender.send(output);
                            }
                        }
                        change = clock_changes.recv() => {
                            // The test dropped its end: the runtime's work is
                            // over.
                            let Some((change, changed)) = change else { break };
                            match change {
                                ClockChange::Advance(by) => tokio::time::advance(by).await,
                                ClockChange::Resume => tokio::time::resume(),
                            }
                            let _ = changed.send(());
                        }
                    }
                }
                drop(hold_clock);
                clock_guard.await.expect("the clock guard ends");
            });
            drop(runtime);
            drop(session);
        });
        Self {
            clock,
            warnings,
            output,
        }
    }

    /// Moves the runtime's clock forward by `by`, firing every timer due by
    /// then.
    pub(crate) async fn advance(&self, by: Duration) {
        self.change_clock(ClockChange::Advance(by)).await;
    }

    /// Lets the runtime's clock run with the machine's from here on, so the
    /// work's own pauses end.
    pub(crate) async fn resume(&self) {
        self.change_clock(ClockChange::Resume).await;
    }

    async fn change_clock(&self, change: ClockChange) {
        let (changed, done) = oneshot::channel();
        self.clock
            .send((change, changed))
            .expect("the paused runtime still runs");
        done.await.expect("the runtime's clock changed");
    }

    /// Returns once the module under test has logged `count` warnings.
    pub(crate) async fn logged_warnings(&self, count: usize) {
        let mut warnings = self.warnings.clone();
        tokio::time::timeout(
            READINESS_TIMEOUT,
            warnings.wait_for(|logged| *logged >= count),
        )
        .await
        .unwrap_or_else(|_| panic!("the bridge never logged warning {count}"))
        .expect("the bridge's log outlives the wait");
    }

    /// The output of the work, once it gives it. The runtime goes on with
    /// the tasks the work spawned.
    pub(crate) async fn ended(&mut self) -> T {
        tokio::time::timeout(READINESS_TIMEOUT, &mut self.output)
            .await
            .expect("the work gives its output")
            .expect("the paused runtime runs until the work gives its output")
    }

    /// The output of the work; the runtime stops after it.
    pub(crate) async fn outcome(mut self) -> T {
        self.ended().await
    }
}

/// The instant a [`SimulatedClock`] starts at.
const FIRST_INSTANT_NS: u64 = 1;

/// A simulation whose time moves only when the test ticks it, with the
/// clock of an instance in it.
pub(crate) struct SimulatedClock {
    pub(crate) clock: PeppyClock,
    publisher: ClockPublisher,
    /// The instance, which publishes the time of the simulation.
    _instance: NodeRunner,
}

impl SimulatedClock {
    /// A simulation on `router` that ticked once.
    pub(crate) async fn start(router: &EphemeralRouter) -> Self {
        let domain = ClockDomainId::new(
            Name::new("simulation").expect("a valid domain name"),
            CoreNodeName::new(STANDALONE_CORE_NODE).expect("a valid core node name"),
            ClockIncarnation::try_from(1).expect("one is not zero"),
        );
        let standalone = StandaloneConfig::new()
            .with_messaging(router.host(), router.port())
            .with_clock(ClockBinding::publisher(domain));
        let directory = tempfile::tempdir().expect("a directory for the manifest");
        let manifest = directory.path().join("peppy.json5");
        std::fs::write(
            &manifest,
            r#"{
                peppy_schema: "node/v1",
                manifest: { name: "simulator", tag: "v1", description: ["A simulator."] },
                execution: { language: "rust", run_cmd: ["./simulator"] },
            }"#,
        )
        .expect("the manifest is written");
        let processor =
            Processor::new_standalone(&manifest, &standalone).expect("the instance is configured");
        let instance = NodeRunner::new(processor)
            .await
            .expect("the instance starts");
        let publisher = ClockPublisher::for_node(&instance)
            .await
            .expect("the clock's topic is declared")
            .expect("the instance publishes the simulation's time");
        publisher
            .publish(FIRST_INSTANT_NS)
            .await
            .expect("the simulation ticks");
        let clock = peppylib::clock::for_node(&instance)
            .await
            .expect("the instance has a clock");
        Self {
            clock,
            publisher,
            _instance: instance,
        }
    }

    /// Ticks the simulation once, `by` after its newest tick.
    pub(crate) async fn advance(&self, by: Duration) {
        let newest_ns = self.clock.now_ns().expect("the simulation ticked");
        self.publisher
            .publish(newest_ns + config::duration::saturating_nanos(by))
            .await
            .expect("the simulation ticks");
    }

    /// Ticks the simulation once at its first instant, and returns once the
    /// clock stepped back to it.
    pub(crate) async fn reset(&self) {
        let mut clock = self.clock.clone();
        let steps_back = clock.steps_back();
        self.publisher
            .publish(FIRST_INSTANT_NS)
            .await
            .expect("the simulation ticks");
        while clock.steps_back() == steps_back {
            clock.next_tick().await;
        }
    }
}

/// The response stream of a call, read one server-sent event at a time.
pub(crate) struct Events {
    response: reqwest::Response,
    unread: String,
}

impl Events {
    /// The stream of a call whose headers say it streams events.
    pub(crate) fn of(response: reqwest::Response) -> Self {
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        assert!(
            content_type.starts_with("text/event-stream"),
            "the call answers with an event stream, not with {content_type:?}"
        );
        Self {
            response,
            unread: String::new(),
        }
    }

    /// The JSON-RPC message the next event carries. An event without data
    /// carries no message and is passed over.
    pub(crate) async fn next_message(&mut self) -> Value {
        loop {
            if let Some(end) = self.unread.find("\n\n") {
                let event: String = self.unread.drain(..end + 2).collect();
                let data: Vec<&str> = event
                    .lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .map(str::trim_start)
                    .collect();
                if data.is_empty() {
                    continue;
                }
                return serde_json::from_str(&data.join("\n"))
                    .expect("an event carries one JSON-RPC message");
            }
            let chunk = tokio::time::timeout(READINESS_TIMEOUT, self.response.chunk())
                .await
                .expect("the next event arrives")
                .expect("the stream is readable")
                .expect("the stream carries another event");
            let text = std::str::from_utf8(&chunk).expect("server-sent events are text");
            self.unread.push_str(&text.replace("\r\n", "\n"));
        }
    }
}

/// One exposure served on a loopback port, as `serve` serves it, which a
/// test calls with raw HTTP requests, so it reads the response stream of
/// the call itself.
pub(crate) struct LoopbackEndpoint {
    url: String,
    shutdown: CancellationToken,
    served: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl LoopbackEndpoint {
    /// Serves `server` on a port that the operating system gives.
    pub(crate) async fn serve(server: ExposureServer) -> Self {
        let path = server.endpoint_path();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("an OS-assigned loopback port binds");
        let address = listener
            .local_addr()
            .expect("a bound listener has an address");
        let set = ExposureSet::new(vec![server]).expect("one exposure composes");
        let shutdown = CancellationToken::new();
        let served = tokio::spawn(set.serve(listener, shutdown.clone()));
        Self {
            url: format!("http://{address}{path}"),
            shutdown,
            served,
        }
    }

    /// Calls `tool` with `arguments` as a client without the tasks
    /// extension, with `progress_token` when one is given. Returns once the
    /// response headers arrive.
    pub(crate) fn call_tool(
        &self,
        tool: &str,
        arguments: &Value,
        progress_token: Option<&str>,
    ) -> impl Future<Output = reqwest::Response> + Send + 'static + use<> {
        let mut meta = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": "raw", "version": "0" },
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        if let Some(token) = progress_token {
            meta["progressToken"] = json!(token);
        }
        let request = reqwest::Client::new()
            .post(&self.url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", tool)
            .body(
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": arguments, "_meta": meta }
                })
                .to_string(),
            );
        async move {
            tokio::time::timeout(READINESS_TIMEOUT, request.send())
                .await
                .expect("the response headers arrive")
                .expect("the call opens")
        }
    }

    /// The JSON-RPC answer of a call that carries no progress token, whose
    /// response is the answer alone.
    pub(crate) async fn answer_of(&self, tool: &str, arguments: Value) -> Value {
        let mut events = Events::of(self.call_tool(tool, &arguments, None).await);
        let answer = events.next_message().await;
        assert_eq!(answer["id"], 1, "{answer}");
        answer
    }

    /// Stops the listener and settles the serve task.
    pub(crate) async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(READINESS_TIMEOUT, self.served)
            .await
            .expect("the serve task ends once the token is cancelled")
            .expect("the serve task does not panic")
            .expect("serving the endpoint succeeds");
    }
}
