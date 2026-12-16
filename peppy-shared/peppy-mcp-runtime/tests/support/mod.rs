//! Shared fixture and client helpers for the HTTP integration tests.
//!
//! The fixture is a set of two exposures served on one listener: two tags
//! of one exposure, `camera_and_recording:v1` and `camera_and_recording:v2`,
//! with identical public names but their own identity, prose, handlers, and
//! clock. Every suite drives each endpoint through the real rmcp client
//! over Streamable HTTP; the Peppy side is stubbed, so snapshots are fed
//! through each server's ingest directly.
//!
//! Each integration test binary compiles this module separately and uses a
//! part of it.
#![allow(dead_code, reason = "each test binary uses a part of this module")]

use peppy_config_model::failure_kind::FailureKindName;
use peppy_mcp_catalog::ExposureBundle;
use peppy_mcp_runtime::{
    ActionContext, ActionExit, CancelledGoal, Clock, ExposureServer, ExposureServerBuilder,
    ExposureSet, ProviderFailure, Reading, ResourceIngest, ToolCall,
};
use rmcp::model::{
    ClientCapabilities, ClientConfig, DetailedTask, GetTaskParams, ProgressNotificationParam,
    ProtocolVersion, ServerNotification, TaskStatus, UpdateTaskParams,
};
use rmcp::service::{NotificationContext, RunningService, ServiceError, Subscription};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientHandler, ClientLifecycleMode, ClientServiceExt, RoleClient};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;

pub(crate) const STATUS_URI: &str = "peppy://resource/front_camera.status";
pub(crate) const FRAME_URI: &str = "peppy://resource/front_camera.latest_frame";

/// Guard for waits that are already response-driven; generous on purpose so
/// it only fires when something is genuinely broken.
pub(crate) const GUARD: Duration = Duration::from_secs(30);

pub(crate) type Client = RunningService<RoleClient, ClientConfig>;

/// What a test expects one endpoint of the fixture set to advertise and
/// answer, so a suite can run the same assertions against each endpoint.
#[derive(Debug, Clone)]
pub(crate) struct Expected {
    pub tag: &'static str,
    pub title: &'static str,
    pub instructions: &'static str,
    /// The structured result of the `front_camera.info` tool.
    pub info: Value,
}

/// The two exposures of the fixture set.
pub(crate) fn fixture_exposures() -> [Expected; 2] {
    [
        Expected {
            tag: "v1",
            title: "OpenArm camera",
            instructions: "Observe the front camera on this robot.",
            info: json!({ "width": 640, "height": 480 }),
        },
        Expected {
            tag: "v2",
            title: "OpenArm rear camera",
            instructions: "Observe the rear camera on this robot.",
            info: json!({ "width": 1920, "height": 1080 }),
        },
    ]
}

/// The bundle of one fixture exposure: the same selection under each tag,
/// with the tag's own identity and prose.
pub(crate) fn fixture_bundle(expected: &Expected) -> ExposureBundle {
    let json = BUNDLE_TEMPLATE
        .replace("{tag}", expected.tag)
        .replace("{title}", expected.title)
        .replace("{instructions}", expected.instructions);
    ExposureBundle::from_json_str(&json).expect("fixture bundle parses")
}

const BUNDLE_TEMPLATE: &str = r#"{
  "bundle_format": 1,
  "schema_mapping_version": 1,
  "exposure": { "name": "camera_and_recording", "tag": "{tag}" },
  "server": {
    "title": "{title}",
    "instructions": "{instructions}"
  },
  "contracts": [
    { "name": "rgb_camera", "tag": "v1", "sha256": "aa", "link_id": "front_camera" },
    { "name": "episode_recording", "tag": "v1", "sha256": "bb", "link_id": "recorder" }
  ],
  "resources": [
    {
      "name": "front_camera.status",
      "uri": "peppy://resource/front_camera.status",
      "description": "Latest camera status.",
      "target": "front_camera",
      "member": "camera_status",
      "policies": {
        "freshness": { "max_age_ms": 2000 },
        "update": { "max_hz": 2.0 }
      },
      "schema": {
        "type": "object",
        "properties": { "battery": { "type": "integer", "minimum": 0, "maximum": 255 } },
        "required": ["battery"],
        "additionalProperties": false
      }
    },
    {
      "name": "front_camera.latest_frame",
      "uri": "peppy://resource/front_camera.latest_frame",
      "description": "Latest frame from the front-facing camera, JPEG encoded.",
      "target": "front_camera",
      "member": "video_stream",
      "policies": {
        "freshness": { "max_age_ms": 2000 },
        "update": { "max_hz": 2.0 },
        "representation": {
          "image": "jpeg",
          "quality": 80,
          "fields": { "data": "frame", "encoding": "encoding", "width": "width", "height": "height" }
        },
        "max_result_bytes": 524288,
        "on_oversize": "downscale"
      },
      "schema": { "type": "object" }
    }
  ],
  "tools": [
    {
      "name": "front_camera.info",
      "description": "Report the camera's resolution, frame rate, and encoding.",
      "target": "front_camera",
      "member": "video_stream_info",
      "operation": "read_only",
      "deadline_ms": 2000,
      "input_schema": { "type": "object", "properties": {}, "additionalProperties": false },
      "output_schema": {
        "type": "object",
        "properties": {
          "width": { "type": "integer", "minimum": 0, "maximum": 65535 },
          "height": { "type": "integer", "minimum": 0, "maximum": 65535 }
        },
        "required": ["width", "height"],
        "additionalProperties": false
      }
    },
    {
      "name": "front_camera.set_brightness",
      "description": "Set the camera brightness in device units.",
      "target": "front_camera",
      "member": "set_brightness",
      "operation": "mutating",
      "deadline_ms": 2000,
      "input_schema": {
        "type": "object",
        "properties": {
          "value": { "type": "integer", "minimum": -64, "maximum": 64 }
        },
        "required": ["value"],
        "additionalProperties": false
      },
      "output_schema": {
        "type": "object",
        "properties": { "applied": { "type": "boolean" } },
        "required": ["applied"],
        "additionalProperties": false
      }
    }
  ],
  "tasks": [
    {
      "name": "recorder.record_episode",
      "description": "Record one teleoperation episode to the local dataset.",
      "target": "recorder",
      "member": "record_episode",
      "operation": "long_running",
      "safety_sensitive": true,
      "confirmation_required": true,
      "deadline_ms": 600000,
      "input_schema": {
        "type": "object",
        "properties": { "episode_name": { "type": "string" } },
        "required": ["episode_name"],
        "additionalProperties": false
      },
      "output_schema": {
        "type": "object",
        "properties": { "frames": { "type": "integer" } },
        "required": ["frames"],
        "additionalProperties": false
      },
      "feedback_schema": {
        "type": "object",
        "properties": { "frame": { "type": "integer" } },
        "required": ["frame"],
        "additionalProperties": false
      }
    },
    {
      "name": "recorder.replay_episode",
      "description": "Replay one recorded episode on the robot.",
      "target": "recorder",
      "member": "replay_episode",
      "operation": "long_running",
      "safety_sensitive": false,
      "confirmation_required": false,
      "deadline_ms": 600000,
      "input_schema": {
        "type": "object",
        "properties": { "episode_name": { "type": "string" } },
        "required": ["episode_name"],
        "additionalProperties": false
      },
      "output_schema": {
        "type": "object",
        "properties": { "frames": { "type": "integer" } },
        "required": ["frames"],
        "additionalProperties": false
      },
      "feedback_schema": {
        "type": "object",
        "properties": { "frame": { "type": "integer" } },
        "required": ["frame"],
        "additionalProperties": false
      }
    }
  ],
  "pictures": [
    {
      "name": "front_camera.look",
      "description": "Look through the front-facing camera: the latest frame as a picture.",
      "target": "front_camera",
      "member": "video_stream",
      "resource": "front_camera.latest_frame",
      "input_schema": { "type": "object", "properties": {}, "additionalProperties": false },
      "output_schema": { "type": "object" }
    }
  ],
  "call_record": {
    "name": "camera.recent_calls",
    "description": "The last state-changing calls of this endpoint, newest first.",
    "keep": 20
  }
}"#;

/// A topic that streams: `value` published through `ingest` every few
/// milliseconds until the stream is stopped, as a camera or a state topic
/// does, so a read that arrives while it runs answers with the next
/// message. The fixture clock stands still, so the interval gate admits
/// the first message of a resource alone; every later one is admitted for
/// a waiting reader.
pub(crate) struct Streaming {
    publisher: tokio::task::JoinHandle<()>,
}

impl Streaming {
    /// Starts the stream. When the gate admits a message at once, as it
    /// does for the first message of a resource, that message is published
    /// before this returns, so a read that the test sends next finds a
    /// snapshot: a read of a resource with no snapshot is refused at once,
    /// it does not wait for a message.
    pub(crate) fn of(ingest: ResourceIngest, value: Value) -> Self {
        let publish_if_admitted = move |ingest: &ResourceIngest| {
            if let Some(token) = ingest.admit() {
                ingest.publish(token, value.clone()).expect("publishes");
            }
        };
        publish_if_admitted(&ingest);
        let publisher = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                publish_if_admitted(&ingest);
            }
        });
        Self { publisher }
    }

    /// Ends the stream; no message is published once this returns.
    pub(crate) async fn stop(self) {
        self.publisher.abort();
        let _ = self.publisher.await;
    }
}

/// One served endpoint of the fixture set, with the in-process handle its
/// snapshots are fed through and the manual clock its policies run on.
pub(crate) struct Endpoint {
    pub url: String,
    pub expected: Expected,
    pub server: ExposureServer,
    pub nanos: Arc<AtomicU64>,
}

impl Endpoint {
    /// The path the endpoint is served at on the shared listener.
    pub(crate) fn path(&self) -> String {
        self.server.endpoint_path()
    }
}

/// The fixture set as served: every endpoint plus the listener they share.
pub(crate) struct ServedSet {
    pub base_url: String,
    pub endpoints: Vec<Endpoint>,
    pub shutdown: tokio_util::sync::CancellationToken,
    served: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl ServedSet {
    /// Cancels the listener and settles the serve task. Ending a test this
    /// way is what turns a serve failure into a named failure here, rather
    /// than into whatever timed out downstream of it.
    pub(crate) async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(GUARD, self.served)
            .await
            .expect("the serve task ends once the token is cancelled")
            .expect("the serve task does not panic")
            .expect("serving the set succeeds");
    }

    /// The URL of a path on the shared listener.
    pub(crate) fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }
}

/// A server for one fixture exposure over `bundle` on its own manual
/// clock, with the camera tool handlers registered and the task handler
/// left to the caller.
pub(crate) fn fixture_server(
    expected: &Expected,
    bundle: ExposureBundle,
) -> (ExposureServerBuilder, Arc<AtomicU64>) {
    let (clock, nanos) = manual_clock();
    let builder = with_camera_tools(ExposureServer::builder(bundle).with_clock(clock), expected);
    (builder, nanos)
}

/// The result a recorder goal cancelled before its first frame ends with.
pub(crate) fn cancelled_episode() -> Value {
    json!({ "frames": 0 })
}

/// The reason a recorder goal that its client cancelled ends with: the
/// words of a peppylib provider.
pub(crate) const CANCELLED_BY_ITS_CALLER: &str = "cancelled by its caller";

/// The goal behind both recorder actions: reports ``<verb> `<episode>` ``
/// as feedback, parks on cancellation for `wait_for_cancel` and then ends
/// cancelled with [`cancelled_episode`] for [`CANCELLED_BY_ITS_CALLER`],
/// completes otherwise.
async fn episode_goal(
    verb: &str,
    input: Value,
    context: ActionContext,
) -> Result<Value, ActionExit> {
    let episode = input["episode_name"]
        .as_str()
        .expect("validated string")
        .to_string();
    context.report_feedback(format!("{verb} `{episode}`")).await;
    if episode == "wait_for_cancel" {
        context.cancel_requested().await;
        return Err(ActionExit::Cancelled(CancelledGoal {
            result: cancelled_episode(),
            reason: CANCELLED_BY_ITS_CALLER.to_owned(),
        }));
    }
    Ok(json!({ "frames": 120 }))
}

/// Asserts that `task` ended as a task does when its goal ends cancelled:
/// `cancelled`, its status message saying so with the reason and
/// [`cancelled_episode`].
pub(crate) fn assert_ended_cancelled(task: &DetailedTask) {
    assert_eq!(task.status(), TaskStatus::Cancelled, "{:?}", task.payload);
    assert_eq!(
        task.task.status_message,
        Some(format!(
            "the action was cancelled: {CANCELLED_BY_ITS_CALLER}: {}",
            cancelled_episode()
        ))
    );
}

/// The `recorder.record_episode` handler, behind the confirmation-gated
/// action.
pub(crate) async fn record_episode(
    call: ToolCall,
    context: ActionContext,
) -> Result<Value, ActionExit> {
    episode_goal("recording", call.input, context).await
}

/// The `recorder.replay_episode` handler, behind the action with no
/// confirmation gate.
pub(crate) async fn replay_episode(
    call: ToolCall,
    context: ActionContext,
) -> Result<Value, ActionExit> {
    episode_goal("replaying", call.input, context).await
}

/// Serves the full fixture set: both exposures with their tool handlers and
/// both recorder task handlers.
pub(crate) async fn start_set() -> ServedSet {
    start_set_with(|builder| {
        builder
            .with_task("recorder.record_episode", record_episode)
            .with_task("recorder.replay_episode", replay_episode)
    })
    .await
}

/// Serves the fixture set with its tool handlers and the task handlers
/// `register_tasks` adds to the builder of each endpoint, in set order.
pub(crate) async fn start_set_with(
    mut register_tasks: impl FnMut(ExposureServerBuilder) -> ExposureServerBuilder,
) -> ServedSet {
    let mut servers = Vec::new();
    for expected in fixture_exposures() {
        let (builder, nanos) = fixture_server(&expected, fixture_bundle(&expected));
        let server = register_tasks(builder)
            .build()
            .expect("bundle and handlers agree");
        servers.push((expected, server, nanos));
    }
    serve_set(servers).await
}

/// Serves the fixture set stripped of its tasks, so no endpoint advertises
/// the tasks extension.
pub(crate) async fn start_task_less_set() -> ServedSet {
    let mut servers = Vec::new();
    for expected in fixture_exposures() {
        let mut bundle = fixture_bundle(&expected);
        bundle.tasks.clear();
        let (builder, nanos) = fixture_server(&expected, bundle);
        let server = builder.build().expect("bundle and handlers agree");
        servers.push((expected, server, nanos));
    }
    serve_set(servers).await
}

fn manual_clock() -> (Clock, Arc<AtomicU64>) {
    let nanos = Arc::new(AtomicU64::new(0));
    let source = Arc::clone(&nanos);
    (
        Clock::from_fn(move || Reading {
            nanos: source.load(Ordering::SeqCst),
            steps_back: 0,
        }),
        nanos,
    )
}

fn with_camera_tools(builder: ExposureServerBuilder, expected: &Expected) -> ExposureServerBuilder {
    let info = expected.info.clone();
    builder
        .with_tool("front_camera.info", move |_call: ToolCall| {
            let info = info.clone();
            async move { Ok(info) }
        })
        .with_tool("front_camera.set_brightness", async |call: ToolCall| {
            let value = call.input["value"].as_i64().expect("validated integer");
            if value == 13 {
                return Err(peppy_mcp_runtime::ToolCallError::Failed(reserved_value()));
            }
            Ok(json!({ "applied": true }))
        })
}

/// The error reply of `front_camera.set_brightness` for the value 13: a
/// kind of the camera's contract and its message.
pub(crate) fn reserved_value() -> ProviderFailure {
    ProviderFailure::new(
        FailureKindName::parse("reserved_value").expect("a valid failure kind name"),
        "13 is reserved",
    )
}

/// Binds an OS-assigned loopback port and serves the servers as one set.
pub(crate) async fn serve_set(
    servers: Vec<(Expected, ExposureServer, Arc<AtomicU64>)>,
) -> ServedSet {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("an OS-assigned loopback port binds");
    let address = listener
        .local_addr()
        .expect("bound listener has an address");
    let base_url = format!("http://{address}");
    let set = ExposureSet::new(
        servers
            .iter()
            .map(|(_, server, _)| server.clone())
            .collect(),
    )
    .expect("distinct exposures compose");
    let shutdown = tokio_util::sync::CancellationToken::new();
    let served = tokio::spawn(set.serve(listener, shutdown.clone()));

    let endpoints = servers
        .into_iter()
        .map(|(expected, server, nanos)| Endpoint {
            url: format!("{base_url}{}", server.endpoint_path()),
            expected,
            server,
            nanos,
        })
        .collect();
    ServedSet {
        base_url,
        endpoints,
        shutdown,
        served,
    }
}

pub(crate) async fn connect(url: &str) -> Client {
    connect_as(url, ClientConfig::default()).await
}

/// Connects a client that names itself `name` at `version`, the identity
/// the call record keeps.
pub(crate) async fn connect_named(url: &str, name: &str, version: &str) -> Client {
    let mut info = ClientConfig::default();
    info.client_info = rmcp::model::Implementation::new(name, version);
    connect_as(url, info).await
}

/// Connects a client that declares the SEP-2663 tasks extension capability;
/// in discover mode the SDK attaches it to every request's `_meta`.
pub(crate) async fn connect_with_tasks(url: &str) -> Client {
    let mut info = ClientConfig::default();
    info.capabilities = ClientCapabilities::builder().enable_tasks().build();
    connect_as(url, info).await
}

/// A client without the tasks extension that keeps every progress
/// notification the server sends it. The rmcp client runs the handler of
/// each notification on a task of its own, so a notification can be kept
/// after the call that it belongs to returned, and the log does not show
/// the order of the wire: [`sse_messages`] reads that order.
#[derive(Clone)]
pub(crate) struct ProgressLog {
    progress: mpsc::UnboundedSender<ProgressNotificationParam>,
}

impl ClientHandler for ProgressLog {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::default()
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.progress
            .send(params)
            .expect("the test holds the receiver");
    }
}

/// Connects a [`ProgressLog`] client; the receiver yields what it logged.
pub(crate) async fn connect_logging_progress(
    url: &str,
) -> (
    RunningService<RoleClient, ProgressLog>,
    mpsc::UnboundedReceiver<ProgressNotificationParam>,
) {
    let (progress, received) = mpsc::unbounded_channel();
    let client = connect_as(url, ProgressLog { progress }).await;
    (client, received)
}

async fn connect_as<H: ClientHandler>(url: &str, handler: H) -> RunningService<RoleClient, H> {
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(url.to_string()),
    );
    handler
        .serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("client negotiates 2026-07-28 over loopback")
}

pub(crate) fn protocol_error(error: ServiceError) -> rmcp::ErrorData {
    match error {
        ServiceError::McpError(data) => data,
        other => panic!("expected a protocol error, got {other:?}"),
    }
}

/// The JSON-RPC messages of an SSE stream of an endpoint, in the order of
/// the stream. The endpoint writes each message as one `data` line, and
/// the priming event of a stream that a client can resume as an empty one,
/// which carries no message.
pub(crate) fn sse_messages(stream: &str) -> Vec<Value> {
    stream
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|data| data.strip_prefix(' ').unwrap_or(data))
        .filter(|data| !data.is_empty())
        .map(|data| {
            serde_json::from_str(data)
                .unwrap_or_else(|error| panic!("`{data}` is not a JSON-RPC message: {error}"))
        })
        .collect()
}

/// Polls `tasks/get` until the task satisfies `accept`; the wait is bounded
/// by [`GUARD`] and driven by server responses, not by elapsed host time.
pub(crate) async fn poll_task_until(
    client: &Client,
    task_id: &str,
    description: &str,
    accept: impl Fn(&DetailedTask) -> bool,
) -> DetailedTask {
    tokio::time::timeout(GUARD, async {
        loop {
            let result = client
                .get_task(GetTaskParams::new(task_id))
                .await
                .expect("tasks/get answers");
            if accept(&result.task) {
                return result.task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("task `{task_id}` never reached: {description}"))
}

/// The next notification `subscription` receives, bounded by [`GUARD`]
/// and driven by the server's publish, not by elapsed host time.
pub(crate) async fn next_notification(subscription: &mut Subscription) -> ServerNotification {
    tokio::time::timeout(GUARD, subscription.next())
        .await
        .expect("a notification arrives")
        .expect("the subscription stream is healthy")
        .expect("the stream did not end")
}

pub(crate) fn confirmation_accept(task_id: &str) -> UpdateTaskParams {
    UpdateTaskParams::new(
        task_id,
        [("confirmation".to_string(), json!({ "action": "accept" }))]
            .into_iter()
            .collect(),
    )
}

/// A tiny valid rgb8 frame in the shape the JPEG representation expects.
pub(crate) fn sample_rgb8_frame() -> Value {
    let pixels: Vec<u8> = (0..251).cycle().take(8 * 8 * 3).collect();
    let pixels_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &pixels);
    json!({
        "frame": pixels_b64,
        "encoding": "rgb8",
        "width": 8,
        "height": 8,
    })
}
