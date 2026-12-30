//! The runtime codec against a generated provider node, over the wire.
//!
//! A stub node generated from a fixture contract runs on an ephemeral
//! router. The runtime side reaches it with no generated code at all: the
//! type-erased topic, service and action clients of `peppy-codec`, each
//! converting with a codec laid out from the contract's message formats.
//!
//! Every shape a message format can take crosses the wire in both directions
//! through `echo_everything`, and every optional scalar through
//! `echo_optional_scalars`, present, present at zero and absent: the runtime
//! encodes the fixture JSON into the request, the generated handler decodes it
//! into its typed structs and encodes them back as the response. The response
//! bytes must be the request bytes, so the generated accessors and the runtime
//! codec write the same bytes for the same values, all in one segment, and
//! decode the bytes of each other to the same values. A generated publisher
//! then drives a camera-sized frame to the runtime's subscription, and the
//! runtime walks the `count` action through admission, feedback, completion,
//! cancellation with its reason, a refusal and a failure with a kind of the
//! contract. The `busy` service answers with an error reply of a kind of the
//! contract, and the `ping` service answers two calls with no deadline, the
//! second sent right after the first reply.

use crate::helpers::{
    DEFAULT_WAIT_TIMEOUT, OPTIONAL_SCALARS_FORMAT, OPTIONAL_SCALARS_VALUES, RUST_STUB_EXECUTION,
    SHUTDOWN_SENDER_INSTANCE_ID, TEST_CORE_NODE, assert_exited_successfully, compile_project,
    generate_node_project, implementer_stub_node_config, init_cargo_user_node, save_runtime_config,
    send_shutdown, spawn_cargo_run, test_node_runtime_config, test_producer, test_wait_context,
    wait_for_child, wait_for_health_service_reachable_or_exit,
};
use config::consts::RUNTIME_CONFIG_VAR_NAME;
use config::failure_kind::MemberSection;
use config::node::{Cardinality, MessageFormat, TopicRetention};
use config::runtime::BoundProducers;
use generator::ContractOrigin;
use mcp_test_support::register_contract_members;
use peppy_codec::MessageCodec;
use peppy_codec::consumer::{
    ActionClient, ConsumerError, ConsumerIdentity, GoalOutcome, MemberBinding, ServiceClient,
    TopicConsumer,
};
use peppy_codec::contract::PeppyContractParser;
use peppy_codec::value::bytes_to_base64;
use peppylib::Payload;
use peppylib::config::QoSProfile;
use peppylib::messaging::{
    BoundSetState, CancelState, DEFAULT_FEEDBACK_BOUND, SenderTarget, ServiceMessenger,
    ServiceTarget,
};
use peppylib::runtime::{CancellationToken, subscribe_bound_set_with_watch};
use serde_json::{Value, json};
use std::fs;
use std::time::Duration;
use tempfile::TempDir;

const STUB_INSTANCE_ID: &str = "codec_stub_instance";
/// The slot at which the stub implements the contract, as a link names it.
const STUB_ENDPOINT: &str = "codec_stub_instance/codec_impl";
const STUB_NODE_NAME: &str = "generated_node";
const CONSUMER_INSTANCE_ID: &str = "codec_consumer";
const LINK_ID: &str = "codec_impl";
const CONTRACT_NAME: &str = "codec_fixture";
const CONTRACT_TAG: &str = "v1";

/// The deadline every call gets: generous, because the assertions are about
/// bytes and values, never about timing.
const CALL_DEADLINE: Duration = Duration::from_secs(30);

const FRAME_WIDTH: u16 = 640;
const FRAME_HEIGHT: u16 = 480;

const EVERYTHING_FORMAT: &str =
    include_str!("../../../../peppy-shared/peppy-codec/tests/fixtures/everything.json5");
const FRAME_FORMAT: &str =
    include_str!("../../../../peppy-shared/peppy-codec/tests/fixtures/frame.json5");
const EVERYTHING_FULL: &str =
    include_str!("../../../../peppy-shared/peppy-codec/tests/fixtures/everything.full.json");
const EVERYTHING_MINIMAL: &str =
    include_str!("../../../../peppy-shared/peppy-codec/tests/fixtures/everything.minimal.json");

/// The segment count less one that starts a message of one segment.
const ONE_SEGMENT: [u8; 4] = [0; 4];

const GOAL_FORMAT: &str =
    r#"{ steps: "u32", label: "string", options: { $type: "object", uppercase: "bool" } }"#;
const FEEDBACK_FORMAT: &str = r#"{ step: "u32", note: "string" }"#;
const RESULT_FORMAT: &str = r#"{ total: "u64", notes: { $type: "array", $items: "string" } }"#;

fn fixture_contract() -> String {
    format!(
        r#"{{
        peppy_schema: "contract/v1",
        manifest: {{ name: "{CONTRACT_NAME}", tag: "{CONTRACT_TAG}", description: ["A test contract."] }},
        failure_kinds: {{
            no_steps: "The goal asks for no step",
            unlucky: "The goal asks for an unlucky number of steps",
            busy: "The provider counts and answers nothing else",
        }},
        interfaces: {{
            topics: {{ emits: [
                {{ name: "frame", description: "A test topic.", message_format: {FRAME_FORMAT} }},
            ] }},
            services: [
                {{
                    name: "echo_everything",
                    description: "A test service.",
                    request_message_format: {EVERYTHING_FORMAT},
                    response_message_format: {EVERYTHING_FORMAT},
                }},
                {{
                    name: "echo_optional_scalars",
                    description: "A test service.",
                    request_message_format: {OPTIONAL_SCALARS_FORMAT},
                    response_message_format: {OPTIONAL_SCALARS_FORMAT},
                }},
                {{ name: "ping", description: "A test service." }},
                {{ name: "busy", description: "A test service.", failure_kinds: ["busy"] }},
            ],
            actions: [
                {{
                    name: "count",
                    description: "A test action.",
                    goal_service: {{ request_message_format: {GOAL_FORMAT} }},
                    feedback_topic: {{ message_format: {FEEDBACK_FORMAT} }},
                    result_service: {{ response_message_format: {RESULT_FORMAT} }},
                    failure_kinds: ["no_steps", "unlucky"],
                }},
            ],
        }},
    }}"#
    )
}

/// The generated provider. `echo_everything` and `echo_optional_scalars` move
/// every field of the decoded request into the response; `busy` answers every
/// request with an error reply of the kind `busy`; `count` walks `steps`
/// feedback messages to completion (noting the label, upper-cased when the
/// goal's nested `options` ask for it), parks goals of 100000 or more steps on
/// the cancel signal and ends them cancelled with the reason of its cause,
/// refuses a goal of zero steps with the kind `no_steps`, and fails a goal of
/// 13 steps with the kind `unlucky`; `frame` publishes one camera-sized rgb8
/// frame every 100 ms.
const STUB_MAIN: &str = r#"
use peppygen::emitted_topics::codec_impl::frame;
use peppygen::exposed_actions::codec_impl::count;
use peppygen::exposed_services::codec_impl::{busy, echo_everything, echo_optional_scalars, ping};
use peppygen::{NodeBuilder, Result};
use std::time::{Duration, UNIX_EPOCH};

fn echo(data: echo_everything::RequestData) -> echo_everything::Response {
    use echo_everything::{
        Response, ResponseMaybePose, ResponsePose, ResponseProfile,
        ResponseProfileWhiteBalance, ResponseSamplesItem,
    };
    Response {
        flag: data.flag,
        label: data.label,
        blob: data.blob,
        stamp: data.stamp,
        tiny: data.tiny,
        small: data.small,
        medium: data.medium,
        big: data.big,
        tiny_signed: data.tiny_signed,
        small_signed: data.small_signed,
        medium_signed: data.medium_signed,
        big_signed: data.big_signed,
        ratio: data.ratio,
        precise: data.precise,
        note: data.note,
        attachment: data.attachment,
        seen_at: data.seen_at,
        checksum: data.checksum,
        pixels: data.pixels,
        gains: data.gains,
        offsets: data.offsets,
        flags: data.flags,
        counters: data.counters,
        deltas: data.deltas,
        weights: data.weights,
        tags: data.tags,
        chunks: data.chunks,
        pose: ResponsePose {
            x_m: data.pose.x_m,
            y_m: data.pose.y_m,
            frame: data.pose.frame,
            orientation: data.pose.orientation,
        },
        profile: ResponseProfile {
            gamma: data.profile.gamma,
            white_balance: ResponseProfileWhiteBalance {
                red: data.profile.white_balance.red,
                blue: data.profile.white_balance.blue,
            },
        },
        samples: data
            .samples
            .into_iter()
            .map(|sample| ResponseSamplesItem {
                offset: sample.offset,
                value: sample.value,
                label: sample.label,
                taken_at: sample.taken_at,
                history: sample.history,
                checked_at: sample.checked_at,
            })
            .collect(),
        maybe_pose: data.maybe_pose.map(|pose| ResponseMaybePose { x_m: pose.x_m }),
        maybe_tags: data.maybe_tags,
    }
}

fn echo_optional(data: echo_optional_scalars::RequestData) -> echo_optional_scalars::Response {
    use echo_optional_scalars::{
        Response, ResponseMaybePose, ResponseMaybeTrack, ResponseMaybeTrackPointsItem,
        ResponseOptionalFloat64, ResponsePose, ResponsePoseOptionalBool, ResponseSamplesItem,
    };
    Response {
        label: data.label,
        flag: data.flag,
        tiny: data.tiny,
        small: data.small,
        medium: data.medium,
        big: data.big,
        tiny_signed: data.tiny_signed,
        small_signed: data.small_signed,
        medium_signed: data.medium_signed,
        big_signed: data.big_signed,
        ratio: data.ratio,
        precise: data.precise,
        pose: ResponsePose {
            x_m: data.pose.x_m,
            yaw: data.pose.yaw,
            armed: data.pose.armed,
            optional_bool: ResponsePoseOptionalBool {
                value: data.pose.optional_bool.value,
            },
        },
        samples: data
            .samples
            .into_iter()
            .map(|sample| ResponseSamplesItem {
                value: sample.value,
                attempts: sample.attempts,
            })
            .collect(),
        maybe_pose: data.maybe_pose.map(|pose| ResponseMaybePose {
            yaw: pose.yaw,
            armed: pose.armed,
        }),
        maybe_track: data.maybe_track.map(|track| ResponseMaybeTrack {
            points: track
                .points
                .into_iter()
                .map(|point| ResponseMaybeTrackPointsItem {
                    x_m: point.x_m,
                    attempts: point.attempts,
                })
                .collect(),
        }),
        optional_float64: ResponseOptionalFloat64 {
            value: data.optional_float64.value,
        },
    }
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        let runner = node_runner.clone();
        tokio::spawn(async move {
            echo_everything::handle_requests(&runner, |request| Ok(echo(request.data)))
                .await
                .expect("serve echo_everything");
        });
        let runner = node_runner.clone();
        tokio::spawn(async move {
            echo_optional_scalars::handle_requests(&runner, |request| {
                Ok(echo_optional(request.data))
            })
            .await
            .expect("serve echo_optional_scalars");
        });
        let runner = node_runner.clone();
        tokio::spawn(async move {
            ping::handle_requests(&runner, |_request| Ok(()))
                .await
                .expect("serve ping");
        });
        let runner = node_runner.clone();
        tokio::spawn(async move {
            busy::handle_requests(&runner, |_request| {
                Err(busy::Failure::new(busy::FailureKind::Busy, "the stub only counts"))
            })
            .await
            .expect("serve busy");
        });
        let runner = node_runner.clone();
        tokio::spawn(async move {
            let mut action = count::ActionHandle::expose(&runner)
                .await
                .expect("expose count");
            loop {
                let next = action
                    .handle_goal_next_request(|request| -> Result<count::GoalDecision> {
                        if request.data.steps == 0 {
                            return Ok(count::GoalDecision::refuse(
                                count::FailureKind::NoSteps,
                                "steps must be positive",
                            ));
                        }
                        Ok(count::GoalDecision::accept())
                    })
                    .await;
                let Ok(Some(ctx)) = next else { break };
                let steps = ctx.request().data.steps;
                if steps == 13 {
                    ctx.fail(count::FailureKind::Unlucky, "13 steps bring bad luck")
                        .await
                        .expect("fail");
                    continue;
                }
                let label = if ctx.request().data.options.uppercase {
                    ctx.request().data.label.to_uppercase()
                } else {
                    ctx.request().data.label.clone()
                };
                let note = |step: u32| format!("{label}#{step}");
                if steps >= 100000 {
                    let mut step = 0;
                    loop {
                        step += 1;
                        ctx.publish_feedback(step, note(step)).await.expect("publish feedback");
                        tokio::select! {
                            _ = ctx.cancel_signal() => break,
                            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                        }
                    }
                    let reason = ctx.cancel_cause().expect("the goal is cancelled").reason();
                    ctx.complete_cancelled(reason, u64::from(step), vec![note(step)])
                        .await
                        .expect("complete cancelled");
                } else {
                    let mut notes = Vec::new();
                    for step in 1..=steps {
                        notes.push(note(step));
                        ctx.publish_feedback(step, note(step)).await.expect("publish feedback");
                    }
                    ctx.complete(u64::from(steps), notes).await.expect("complete");
                }
            }
        });
        let runner = node_runner.clone();
        tokio::spawn(async move {
            let publisher = frame::declare_publisher(&runner)
                .await
                .expect("declare frame publisher");
            let pixels: Vec<u8> = Vec::from_fn(640usize * 480 * 3, |i| (i % 251) as u8);
            let stamp = UNIX_EPOCH + Duration::new(1_700_000_000, 500_000_000);
            loop {
                let payload = frame::build_message(pixels.clone(), "rgb8".to_owned(), 640, 480, stamp)
                    .expect("build frame");
                publisher.publish(payload).await.expect("publish frame");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        Ok(())
    })
}
"#;

fn format(text: &str) -> MessageFormat {
    json5::from_str(text).expect("the fixture format parses")
}

fn codec(name: &str, text: &str) -> MessageCodec {
    MessageCodec::new(name, &format(text)).expect("the fixture format lays out")
}

fn binding(member: &str) -> MemberBinding {
    MemberBinding {
        target: SenderTarget::contract(CONTRACT_NAME, CONTRACT_TAG).expect("valid target"),
        member: member.to_string(),
    }
}

fn expected_frame() -> Value {
    let pixels: Vec<u8> = Vec::from_fn(FRAME_WIDTH as usize * FRAME_HEIGHT as usize * 3, |i| {
        u8::try_from(i % 251).unwrap()
    });
    json!({
        "frame": bytes_to_base64(&pixels),
        "encoding": "rgb8",
        "width": FRAME_WIDTH,
        "height": FRAME_HEIGHT,
        "stamp": "2023-11-14T22:13:20.500000000Z",
    })
}

/// Bounds a wait on the provider by [`DEFAULT_WAIT_TIMEOUT`]; the provider
/// answers on its own schedule and the assertion is never about timing.
async fn bounded<T>(what: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(DEFAULT_WAIT_TIMEOUT, future)
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen within {DEFAULT_WAIT_TIMEOUT:?}"))
}

/// The `everything` fixture with each text and each list with no `$length`
/// repeated, so that the message outgrows the first segment of a default
/// Cap'n Proto message.
fn large_everything() -> Value {
    let repeats = 1021;
    let mut value: Value = serde_json::from_str(EVERYTHING_FULL).expect("fixture json");
    for field in ["label", "note"] {
        value[field] = Value::from(value[field].as_str().expect("a text").repeat(repeats));
    }
    for field in [
        "flags",
        "counters",
        "deltas",
        "weights",
        "tags",
        "chunks",
        "samples",
        "maybe_tags",
    ] {
        let items = value[field].as_array().expect("a list").clone();
        value[field] = Value::from(vec![items; repeats].concat());
    }
    value
}

/// Calls the echo service `member` with the bytes that `codec` encodes for
/// `value` and proves that the generated handler writes the same bytes: it
/// decodes the request into its typed structs, and the response it encodes
/// from them is byte for byte the request, in one segment, which `codec`
/// decodes back to `value`.
async fn assert_echo_round_trips(
    messenger: &peppylib::MessengerHandle,
    identity: &ConsumerIdentity,
    member: &str,
    codec: &MessageCodec,
    value: &Value,
) {
    let request = codec.encode(value).expect("the fixture encodes");
    let producer = test_producer(TEST_CORE_NODE, STUB_ENDPOINT);
    let response = bounded(
        "the echo answers",
        ServiceMessenger::poll(
            messenger,
            &identity.core_node,
            &identity.instance_id,
            binding(member).target,
            member,
            ServiceTarget::Producer(&producer),
            Payload::from(request.clone()),
            CALL_DEADLINE,
        ),
    )
    .await
    .unwrap_or_else(|error| panic!("{member} succeeds: {error:?}"));
    let echoed = response.payload_bytes();
    assert_eq!(
        echoed.as_ref(),
        request.as_slice(),
        "the generated handler of {member} writes the bytes the runtime codec wrote for {value}"
    );
    assert!(
        echoed.starts_with(&ONE_SEGMENT),
        "the generated handler of {member} counts the words of its response"
    );
    assert_eq!(
        codec.decode(echoed.as_ref()).expect("the echo decodes"),
        *value,
        "the runtime codec reads the bytes of the generated handler of {member} back"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_runtime_codec_exchanges_every_message_shape_with_a_generated_node() {
    let instance =
        pmi::HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("failed to start honez router for test");
    let (router_host, router_port) = (instance.host.clone(), instance.port);

    // --- The generated provider.
    let temp_dir =
        TempDir::new_in(config_test_support::test_tmp_root()).expect("temp dir for the stub");
    let contract = PeppyContractParser::from_content(&fixture_contract()).expect("contract parses");
    let origin = ContractOrigin {
        link_id: LINK_ID.to_string(),
        contract_name: CONTRACT_NAME.to_string(),
        contract_tag: CONTRACT_TAG.to_string(),
        cardinality: Cardinality::One,
        failure_kinds: contract.failure_kinds.clone(),
    };
    let member_kinds = |section, name| contract.failure_kinds.of(section, name);
    let user_node = generate_node_project::<generator::RustGenerator>(
        &temp_dir,
        &implementer_stub_node_config(CONTRACT_NAME, LINK_ID, RUST_STUB_EXECUTION),
        |stub_generator| register_contract_members(stub_generator, &contract, &origin),
    );
    let runtime_config =
        test_node_runtime_config(&router_host, router_port, STUB_NODE_NAME, STUB_INSTANCE_ID);
    let config_str = save_runtime_config(&runtime_config, temp_dir.path());
    init_cargo_user_node(&user_node);
    fs::write(user_node.join("src").join("main.rs"), STUB_MAIN).expect("write stub main");
    compile_project(&user_node);

    let mut stub_child = spawn_cargo_run(&user_node, &[(RUNTIME_CONFIG_VAR_NAME, &config_str)]);

    // --- The runtime side: one session, no generated code.
    let messenger = peppylib::MessengerHandle::connect(&router_host, router_port)
        .await
        .expect("the consumer session connects");
    let wait = test_wait_context(&messenger);
    wait_for_health_service_reachable_or_exit(
        &wait,
        STUB_NODE_NAME,
        STUB_INSTANCE_ID,
        &mut stub_child,
        &user_node,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;
    let identity = ConsumerIdentity {
        core_node: TEST_CORE_NODE.to_string(),
        instance_id: CONSUMER_INSTANCE_ID.to_string(),
    };
    let producer = test_producer(TEST_CORE_NODE, STUB_ENDPOINT);

    // --- Every shape, both directions, through the echo services.
    let everything = codec("echo_everything", EVERYTHING_FORMAT);
    let fixtures = [EVERYTHING_FULL, EVERYTHING_MINIMAL]
        .map(|fixture| serde_json::from_str(fixture).expect("fixture json"));
    for value in fixtures.into_iter().chain([large_everything()]) {
        assert_echo_round_trips(
            &messenger,
            &identity,
            "echo_everything",
            &everything,
            &value,
        )
        .await;
    }
    let optional_scalars = codec("echo_optional_scalars", OPTIONAL_SCALARS_FORMAT);
    for fixture in OPTIONAL_SCALARS_VALUES {
        let value: Value = serde_json::from_str(fixture).expect("fixture json");
        assert_echo_round_trips(
            &messenger,
            &identity,
            "echo_optional_scalars",
            &optional_scalars,
            &value,
        )
        .await;
    }

    // A member without formats carries nothing either way.
    let ping = ServiceClient::new(None, None, member_kinds(MemberSection::Service, "ping"));
    let answer = bounded(
        "ping answers",
        ping.call(
            &messenger,
            &identity,
            &binding("ping"),
            &producer,
            &json!({}),
            CALL_DEADLINE,
        ),
    )
    .await
    .expect("ping succeeds");
    assert_eq!(answer, json!({}));

    // A call with no deadline gets no retry: when no queryable of the
    // provider receives it, the caller is unreachable at once. The second
    // call goes out right after the first reply, so the provider answers it
    // only when its endpoint stays declared between two requests.
    for call in ["first", "second"] {
        let answer = bounded(
            "ping answers a call with no deadline",
            ping.call(
                &messenger,
                &identity,
                &binding("ping"),
                &producer,
                &json!({}),
                None::<Duration>,
            ),
        )
        .await
        .unwrap_or_else(|error| panic!("the {call} call with no deadline is answered: {error:?}"));
        assert_eq!(answer, json!({}));
    }

    // An error reply of the generated provider reaches the runtime with its
    // kind and message.
    let busy = ServiceClient::new(None, None, member_kinds(MemberSection::Service, "busy"));
    let error = bounded(
        "busy answers",
        busy.call(
            &messenger,
            &identity,
            &binding("busy"),
            &producer,
            &json!({}),
            CALL_DEADLINE,
        ),
    )
    .await
    .expect_err("busy gives an error reply");
    let ConsumerError::Messaging(error) = error else {
        panic!("the error reply is a messaging error, not {error:?}");
    };
    let failure = error
        .failure()
        .expect("the error reply carries its failure");
    assert_eq!(failure.kind().as_str(), "busy");
    assert_eq!(failure.message(), "the stub only counts");

    // --- A generated publisher to the runtime's subscription.
    let shutdown = CancellationToken::new();
    let (_frame_producers, bound) = tokio::sync::watch::channel(BoundSetState::seeded(
        BoundProducers::from(test_producer(TEST_CORE_NODE, STUB_ENDPOINT)),
    ));
    let mut frames = TopicConsumer::new(
        subscribe_bound_set_with_watch(
            messenger.clone(),
            identity.core_node.clone(),
            identity.instance_id.clone(),
            bound,
            binding("frame").target,
            binding("frame").member,
            QoSProfile::Standard,
            TopicRetention::LiveOnly,
            shutdown.clone(),
        )
        .await
        .expect("the frame producer declares"),
        codec("frame", FRAME_FORMAT),
    );
    let (from, message) = bounded("a frame arrives", frames.next_message())
        .await
        .expect("the subscription is open");
    assert_eq!(from, producer);
    let frame = frames.decode(&message).expect("the frame decodes");
    assert_eq!(frame, expected_frame());
    assert_eq!(
        frames.codec().encode(&frame).expect("the frame re-encodes"),
        message.payload_bytes().as_ref(),
        "the runtime re-encodes the generated publisher's bytes exactly"
    );
    assert!(
        message.payload_bytes().starts_with(&ONE_SEGMENT),
        "the generated publisher counts the words of a camera frame"
    );
    shutdown.cancel();

    // --- The action walk: completion with feedback, cancellation, refusal,
    // failure.
    let count = ActionClient::new(
        Some(codec("count_goal", GOAL_FORMAT)),
        Some(codec("count_feedback", FEEDBACK_FORMAT)),
        Some(codec("count_result", RESULT_FORMAT)),
        member_kinds(MemberSection::Action, "count"),
    );
    let fire = |goal: Value| {
        let count = count.clone();
        let messenger = &messenger;
        let identity = &identity;
        let producer = &producer;
        async move {
            bounded(
                "the goal is admitted",
                count.fire_goal(
                    messenger,
                    identity,
                    &binding("count"),
                    producer,
                    &goal,
                    DEFAULT_FEEDBACK_BOUND,
                    CALL_DEADLINE,
                ),
            )
            .await
            .expect("the goal is sent")
        }
    };

    let mut handle = fire(json!({
        "steps": 3,
        "label": "abc",
        "options": { "uppercase": true },
    }))
    .await;
    assert!(handle.accepted(), "a positive goal is accepted");
    let mut feedback = Vec::new();
    while let Some(value) = bounded("feedback or the end of the stream", handle.next_feedback())
        .await
        .expect("feedback decodes")
    {
        feedback.push(value);
    }
    assert_eq!(
        feedback,
        [
            json!({ "step": 1, "note": "ABC#1" }),
            json!({ "step": 2, "note": "ABC#2" }),
            json!({ "step": 3, "note": "ABC#3" }),
        ],
        "the generated handler decoded the nested goal options"
    );
    let outcome = bounded(
        "the result answers",
        handle.result(&messenger, CALL_DEADLINE),
    )
    .await
    .expect("the result is requested");
    assert_eq!(
        outcome,
        GoalOutcome::Completed(json!({ "total": "3", "notes": ["ABC#1", "ABC#2", "ABC#3"] }))
    );

    let mut handle = fire(json!({
        "steps": 100_000,
        "label": "long",
        "options": { "uppercase": false },
    }))
    .await;
    assert!(handle.accepted());
    let first = bounded("the parked goal reports progress", handle.next_feedback())
        .await
        .expect("feedback decodes")
        .expect("the stream is open");
    assert_eq!(first["note"], "long#1");
    let cancel = bounded(
        "the cancel is acknowledged",
        handle.cancel(&messenger, CALL_DEADLINE),
    )
    .await
    .expect("the cancel is sent");
    assert_eq!(cancel, CancelState::Signalled);
    while bounded("the feedback stream closes", handle.next_feedback())
        .await
        .expect("feedback decodes")
        .is_some()
    {}
    let outcome = bounded(
        "the result answers",
        handle.result(&messenger, CALL_DEADLINE),
    )
    .await
    .expect("the result is requested");
    // The provider ends the goal with the reason of its cause and the step
    // the cancel reached, which depends on when the cancel arrived: the body
    // names that same step twice.
    let GoalOutcome::Cancelled {
        reason,
        result: body,
    } = outcome
    else {
        panic!("the goal ends cancelled, not {outcome:?}");
    };
    assert_eq!(reason, "cancelled by its caller");
    let total = body["total"].as_str().expect("the total is a u64 decimal");
    assert_eq!(body["notes"], json!([format!("long#{total}")]));

    let handle = fire(json!({
        "steps": 0,
        "label": "none",
        "options": { "uppercase": false },
    }))
    .await;
    assert!(!handle.accepted(), "a zero-step goal is refused");
    let refusal = handle.refusal().expect("the refusal carries its failure");
    assert_eq!(refusal.kind().as_str(), "no_steps");
    assert_eq!(refusal.message(), "steps must be positive");

    // A failed goal gives its kind and message, and no result.
    let mut handle = fire(json!({
        "steps": 13,
        "label": "unlucky",
        "options": { "uppercase": false },
    }))
    .await;
    assert!(handle.accepted());
    while bounded("the feedback stream closes", handle.next_feedback())
        .await
        .expect("feedback decodes")
        .is_some()
    {}
    let outcome = bounded(
        "the result answers",
        handle.result(&messenger, CALL_DEADLINE),
    )
    .await
    .expect("the result is requested");
    let GoalOutcome::Failed(failure) = outcome else {
        panic!("the goal fails, not {outcome:?}");
    };
    assert_eq!(failure.kind().as_str(), "unlucky");
    assert_eq!(failure.message(), "13 steps bring bad luck");

    // --- Teardown: cooperative shutdown through the framework service.
    send_shutdown(
        &messenger,
        TEST_CORE_NODE,
        SHUTDOWN_SENDER_INSTANCE_ID,
        STUB_NODE_NAME,
        TEST_CORE_NODE,
        STUB_INSTANCE_ID,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;
    let output = wait_for_child(&mut stub_child, Some(Duration::from_secs(10)), &user_node);
    assert_exited_successfully("the generated stub", &output);
}
