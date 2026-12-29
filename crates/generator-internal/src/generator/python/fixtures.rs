//! Python renderer for the generated `fixtures` category: the per-node
//! harness (`fixtures/harness.py`: ephemeral router + started mocks + seeded
//! `StandaloneConfig` + running node behind the readiness barriers) and typed
//! observation clients for the node's own surface (`emitted_topics`
//! subscriptions, `exposed_services` / `exposed_actions` identity-explicit
//! callers). Lifecycle semantics live in `peppylib.testing.HarnessCore`; this
//! file contributes only what is per-node: mock construction, seeding calls,
//! readiness lists, and typed codecs on the production schema keys.
//!
//! Skipped entirely when the backend was driven without
//! [`set_node_identity`](super::PythonGenerator::set_node_identity): the
//! harness cannot pin the node's own targets without the manifest identity.

use super::super::common::NodeTree;
use super::super::testgen::{
    DepLinkSpec, EmittedSpec, ExposedActionSpec, ExposedServiceSpec, FIXTURE_CORE_NODE,
    FIXTURE_INSTANCE_ID, ObservedLinkSpec, PairingLinkSpec, TargetSpec, TestGenRegistry,
};
use super::PythonGenerator;
use super::code_builder::{PythonCodeBuilder, python_string_literal};
use super::mock::{
    CommandPublisher, emit_command_publisher, emit_local_message_with_deserializer,
    emit_value_deserializer, emit_value_serializer, production_import_line, production_module_path,
    target_python_expr,
};
use super::scaffold::sanitize_python_module_name;
use super::type_mapping::{qos_profile_python, retention_python};
use super::write_access::device_schema_key;
use crate::error::Result;
use crate::generator::naming::claim_sanitized_name;
use crate::generator::types::{
    ContractOrigin, DeviceSlot, InterfaceArtifact, InterfaceKind, scoped_schema_key,
};
use config::node::{Cardinality, WriteAccess};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

/// One `publisher_readiness.append(PublisherReadiness(...))` statement's
/// source lines, for the one that the topic addresses, if any.
fn publisher_readiness_lines(
    target: &str,
    topic: &str,
    addressee: Option<&Addressee<'_>>,
) -> Vec<String> {
    let mut lines = vec![
        "publisher_readiness.append(peppylib.testing.PublisherReadiness(".to_string(),
        format!("    target={target},"),
        format!("    topic={topic:?},"),
    ];
    match addressee {
        None => {}
        Some(Addressee::Peer { link_id, peer }) => {
            lines.push(format!("    link_id={link_id:?},"));
            lines.push(format!("    peer={peer},"));
        }
        Some(Addressee::Device(device)) => lines.push(format!("    device={device},")),
        Some(Addressee::ReadersOf(slot)) => lines.push(format!("    link_id={slot:?},")),
    }
    lines.push("))".to_string());
    lines
}

/// Who a topic of the node addresses, as Python expressions.
enum Addressee<'a> {
    /// The peer of the node's pairing slot `link_id`.
    Peer { link_id: &'a str, peer: &'a str },
    /// The device that the node writes to.
    Device(&'a str),
    /// The readers of the endpoint of the implementation slot.
    ReadersOf(&'a str),
}

/// `attr=local` kwargs for one mocks group: every local binding is the
/// group-prefixed attr (`dep_x = ...`), so the pair derives from the attr
/// alone instead of being tracked in a parallel vector.
fn mock_kwargs(attrs: &[String], prefix: &str) -> String {
    attrs
        .iter()
        .map(|attr| format!("{attr}={prefix}_{attr}"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn render(
    generator: &mut PythonGenerator,
    registry: &TestGenRegistry,
    to_path: &Path,
) -> Result<()> {
    let Some((node_name, node_tag)) = registry.node_identity.clone() else {
        return Ok(());
    };

    let mut emitted_members: Vec<EmittedMember> = Vec::new();
    let mut owners: HashMap<String, String> = HashMap::new();
    for spec in &registry.own.emitted {
        let (artifact, member) = render_emitted_topic(generator, &node_name, &node_tag, spec)?;
        generator.push_section(artifact);
        let Some(member) = member else {
            continue;
        };
        claim_sanitized_name(&mut owners, &member.attr, "fixtures emitted", &spec.name)?;
        emitted_members.push(member);
    }

    for spec in &registry.own.services {
        let artifact = render_exposed_service(generator, &node_name, &node_tag, spec)?;
        generator.push_section(artifact);
    }

    for spec in &registry.own.actions {
        let artifact = render_exposed_action(generator, &node_name, &node_tag, spec)?;
        generator.push_section(artifact);
    }

    for slot in &registry.own.devices {
        render_commands(generator, slot)?;
    }

    let node_dir = match generator.node_tree {
        NodeTree::Source => Some(sync_time_node_dir(to_path)),
        NodeTree::Staged => None,
    };
    let harness = render_harness(
        &generator.parameters,
        registry,
        &node_name,
        &node_tag,
        &emitted_members,
        node_dir.as_deref(),
    );
    generator.push_section(InterfaceArtifact {
        module_path: vec!["harness".to_string()],
        kind: InterfaceKind::Fixture,
        code_output: harness,
    });
    Ok(())
}

/// The absolute node directory baked at generation time into a
/// [`NodeTree::Source`] harness: the canonicalized output path minus the
/// trailing `.peppy/libs/peppygen`. Last-resort fallback for the harness's
/// node-dir resolution (after the explicit argument and the cwd walk).
fn sync_time_node_dir(to_path: &Path) -> String {
    let canonical = std::fs::canonicalize(to_path).unwrap_or_else(|_| to_path.to_path_buf());
    let node_dir = if canonical.ends_with(config::consts::PEPPYGEN_OUTPUT_PATH) {
        canonical
            .ancestors()
            .nth(
                Path::new(config::consts::PEPPYGEN_OUTPUT_PATH)
                    .components()
                    .count(),
            )
            .map_or_else(|| canonical.clone(), Path::to_path_buf)
    } else {
        canonical
    };
    node_dir.to_string_lossy().into_owned()
}

/// The fixtures module path of one of the node's own interfaces: `category`
/// first, then the leaf nested under its link when contract-backed, exactly
/// as the production module of that interface nests.
fn own_surface_module_path(
    category: &str,
    origin: Option<&ContractOrigin>,
    name: &str,
) -> Vec<String> {
    let mut module_path = vec![category.to_string()];
    match origin {
        Some(origin) => module_path.extend(origin.module_path_for(name)),
        None => module_path.push(name.to_string()),
    }
    module_path
}

/// The node's own publish/serve identity for a surface, baked at generation
/// time: its contract target when contract-routed, else the manifest target.
fn own_target_expr(node_name: &str, node_tag: &str, origin: Option<&ContractOrigin>) -> String {
    match origin {
        Some(origin) => target_python_expr(&TargetSpec::Contract {
            name: origin.contract_name.clone(),
            tag: origin.contract_tag.clone(),
        }),
        None => target_python_expr(&TargetSpec::Node {
            name: node_name.to_string(),
            tag: node_tag.to_string(),
        }),
    }
}

/// How a fixture that has the `harness` addresses a surface of the node.
struct NodeAddress {
    /// The parameter that names the endpoint at a slot that offers several, or
    /// nothing.
    param: &'static str,
    /// What the docstring of the function says about `param`, with a leading
    /// space, or nothing.
    doc: &'static str,
    /// The `peppylib.ProducerRef`.
    producer: String,
}

impl NodeAddress {
    fn of(origin: Option<&ContractOrigin>) -> Self {
        let Some(origin) = origin else {
            return Self {
                param: "",
                doc: "",
                producer: "harness.node_producer_ref()".to_string(),
            };
        };
        let link_id = origin.link_id.as_str();
        if !origin.offers_named_endpoints() {
            return Self {
                param: "",
                doc: "",
                producer: format!("harness.node_endpoint({link_id:?})"),
            };
        }
        Self {
            param: ", endpoint: str",
            doc: " `endpoint` names one of the endpoints of the slot: `<copy>.<part>`, or \
                  `<part>` outside a robot copy.",
            producer: format!("harness.node_endpoint(f\"{link_id}/{{endpoint}}\")"),
        }
    }
}

fn emit_fixture_identity(builder: &mut PythonCodeBuilder) {
    builder.line(&format!("FIXTURE_CORE_NODE = {FIXTURE_CORE_NODE:?}"));
    builder.line(&format!("FIXTURE_INSTANCE_ID = {FIXTURE_INSTANCE_ID:?}"));
    builder.blank_line();
}

// ---------------------------------------------------------------------------
// emitted topics
// ---------------------------------------------------------------------------

struct EmittedMember {
    /// Sanitized attribute name on `Emitted` (and `_emit_{attr}` alias).
    attr: String,
    /// Dotted import path of the fixtures module.
    module: String,
    topic: String,
    target_expr: String,
    /// The slot whose one endpoint emits the topic, or `None` for a topic of
    /// the node itself.
    slot: Option<String>,
}

/// The fixture of an emitted topic. The harness subscribes to the topics that
/// the node emits as long as it runs, which the member stands for; a test
/// subscribes to the ones of an endpoint that the node opens.
fn render_emitted_topic(
    generator: &mut PythonGenerator,
    node_name: &str,
    node_tag: &str,
    spec: &EmittedSpec,
) -> Result<(InterfaceArtifact, Option<EmittedMember>)> {
    let topic_name = spec.name.as_str();
    // Same key the Python production module registered, so the codec lands
    // on the identical capnp file.
    let schema_key = scoped_schema_key(spec.origin.as_ref(), topic_name);
    let target = own_target_expr(node_name, node_tag, spec.origin.as_ref());
    let qos = qos_profile_python(&spec.qos);

    let mut builder = PythonCodeBuilder::new();
    builder.add_import("import peppylib");
    builder.add_import("from typing import Optional");
    let mut loaders = HashSet::new();

    builder.line(&format!("TOPIC_NAME = {topic_name:?}"));
    emit_fixture_identity(&mut builder);

    // The emitted direction has no production consumer dataclass (the
    // node-side module only serializes), so the fixtures module defines its
    // own.
    emit_local_message_with_deserializer(
        generator,
        &mut builder,
        &mut loaders,
        &schema_key,
        &spec.format,
        "Message",
        "_deserialize_message",
    )?;

    let named_by_the_test = spec
        .origin
        .as_ref()
        .is_some_and(ContractOrigin::offers_named_endpoints);
    builder.block("class Subscription:", |builder| {
        builder.py(r#"
"""A held subscription to the node's emissions on this topic.

It keeps the newest messages the test has not read, up to the queue size of
the topic's QoS tier, or its retention depth when that is larger: when the
queue is full, a new message drops the oldest unread one. A test can leave it
unread, and its unread messages never hold up the other messages to the
harness's session.
"""
"#);
        builder.blank_line();
        if named_by_the_test {
            builder.py(r#"
def __init__(self, inner, reader) -> None:
    self._inner = inner
    self._reader = reader

def stop(self) -> None:
    """Ends the subscription and the link of its mocked reader to the endpoint."""
    self._inner = None
    self._reader.stop()
"#);
        } else {
            builder.py(r"
def __init__(self, inner) -> None:
    self._inner = inner
");
        }
        builder.blank_line();
        builder.py(r#"
async def next(self) -> Optional[Message]:
    """Awaits the node's next message on this topic; `None` once the fixture session closes."""
    message = await self._inner.on_next_message()
    if message is None:
        return None
    return _deserialize_message(message.payload)
"#);
    });
    builder.blank_line();

    let emit_open = |builder: &mut PythonCodeBuilder, session: &str| {
        builder.call(
            "inner = await peppylib.TopicMessenger.subscribe(",
            &[
                &format!("{session},"),
                "FIXTURE_CORE_NODE,",
                "FIXTURE_INSTANCE_ID,",
                &format!("{target},"),
                "TOPIC_NAME,",
                "producer,",
                &format!("{qos},"),
                &format!("retention={},", retention_python(spec.retention)),
                "buffer=peppylib.TopicBuffer.KeepLatest,",
            ],
            ")",
        );
    };
    if named_by_the_test {
        builder.add_import("import peppylib.testing");
        let NodeAddress {
            param,
            doc,
            producer,
        } = NodeAddress::of(spec.origin.as_ref());
        builder.block(
            &format!("async def subscribe(harness{param}) -> Subscription:"),
            |builder| {
                builder.docstring(&format!(
                    "Subscribes to this topic at one endpoint, also before the node opens it, \
                     and links a mocked reader to the endpoint until `Subscription.stop`.{doc}"
                ));
                builder.line(&format!("producer = {producer}"));
                emit_open(builder, "harness.session");
                builder.call(
                    "await harness._wait_publisher_ready(peppylib.testing.PublisherReadiness(",
                    &[
                        &format!("target={target},"),
                        "topic=TOPIC_NAME,",
                        "link_id=producer.endpoint.to_wire_segment(),",
                    ],
                    "))",
                );
                builder.line(
                    "reader = await harness.reader_as(FIXTURE_INSTANCE_ID, str(producer.endpoint))",
                );
                builder.line("return Subscription(inner, reader)");
            },
        );
    } else {
        let producer = match &spec.origin {
            Some(origin) => format!(
                "peppylib.testing.node_endpoint(node_instance_id, {:?})",
                origin.link_id
            ),
            None => "peppylib.ProducerRef(peppylib.testing.STANDALONE_CORE_NODE, node_instance_id)"
                .to_string(),
        };
        builder.block(
            "async def subscribe(session, node_instance_id: str) -> Subscription:",
            |builder| {
                builder.docstring(
                    "Opens the observation subscription, pinned to the node under test; the \
                     harness calls this before the node boots and barriers on it, so the node's \
                     very first publish is captured.",
                );
                builder.line(&format!("producer = {producer}"));
                emit_open(builder, "session");
                builder.line("return Subscription(inner)");
            },
        );
    }

    let module_path = own_surface_module_path("emitted_topics", spec.origin.as_ref(), topic_name);
    let module = production_module_path("fixtures", &module_path);
    let doc = if named_by_the_test {
        format!(
            "Typed observation of the topic `{topic_name}`, which the node emits at each \
             endpoint of its slot that it opens."
        )
    } else {
        format!(
            "Typed observation of the node's emitted topic `{topic_name}`: the harness \
             subscribes before the node boots (pinned to the node's identity) and barriers \
             on the subscription, so the node's very first publish is captured."
        )
    };
    let code = format!("\"\"\"{doc}\"\"\"\n\n{}", builder.build());
    Ok((
        InterfaceArtifact {
            module_path,
            kind: InterfaceKind::Fixture,
            code_output: code,
        },
        (!named_by_the_test).then(|| EmittedMember {
            // Contract-backed topics nest under their link_id in the tree;
            // the flat Emitted attr mirrors that scoping so same-name topics
            // from different links coexist.
            attr: match &spec.origin {
                Some(origin) => {
                    sanitize_python_module_name(&format!("{}_{}", origin.link_id, topic_name))
                }
                None => sanitize_python_module_name(topic_name),
            },
            module,
            topic: topic_name.to_string(),
            target_expr: target,
            slot: spec.origin.as_ref().map(|origin| origin.link_id.clone()),
        }),
    ))
}

// ---------------------------------------------------------------------------
// commands of a contract that the node implements
// ---------------------------------------------------------------------------

fn render_commands(generator: &mut PythonGenerator, slot: &DeviceSlot) -> Result<()> {
    let link_id = slot.origin.link_id.as_str();
    for topic in &slot.commands {
        let topic_name = topic.name.as_str();
        let mut builder = PythonCodeBuilder::new();
        builder.add_import("import peppylib");
        builder.add_import("import peppylib.testing");
        builder.add_import(&production_import_line(
            &production_module_path("consumed_topics", &[link_id, topic_name]),
            "_production",
        ));
        builder.line("Message = _production.Message");
        builder.blank_line();
        emit_command_publisher(
            generator,
            &mut builder,
            &mut HashSet::new(),
            &CommandPublisher {
                class: "Publisher".to_string(),
                serialize_fn: "_serialize_message".to_string(),
                message: "_production.Message".to_string(),
                schema_key: device_schema_key(&slot.origin, topic),
                topic,
            },
        )?;
        let linked_by = if slot.offers_named_endpoints() {
            "`Harness.device`"
        } else {
            "`Harness.devices`"
        };
        let doc = format!(
            "Typed commands to the node on `{topic_name}`: a mocked writer sends them, \
             which {linked_by} links to the node."
        );
        generator.push_section(InterfaceArtifact {
            module_path: vec![
                "consumed_topics".to_string(),
                link_id.to_string(),
                topic_name.to_string(),
            ],
            kind: InterfaceKind::Fixture,
            code_output: format!("\"\"\"{doc}\"\"\"\n\n{}", builder.build()),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// exposed services
// ---------------------------------------------------------------------------

/// Re-exports the `FailureKind` and `Failure` of the production module, so a
/// test reads the failures of the node under test from its fixture.
fn emit_failure_reexports(builder: &mut PythonCodeBuilder) {
    builder.lines([
        "FailureKind = _production.FailureKind",
        "Failure = _production.Failure",
    ]);
    builder.blank_line();
}

fn render_exposed_service(
    generator: &mut PythonGenerator,
    node_name: &str,
    node_tag: &str,
    spec: &ExposedServiceSpec,
) -> Result<InterfaceArtifact> {
    let service_name = spec.name.as_str();
    // Same keys the Python production module registered, so the codecs land
    // on the identical capnp files.
    let request_key = scoped_schema_key(spec.origin.as_ref(), &format!("{service_name}_request"));
    let response_key = scoped_schema_key(spec.origin.as_ref(), &format!("{service_name}_response"));
    let target = own_target_expr(node_name, node_tag, spec.origin.as_ref());

    let module_path =
        own_surface_module_path("exposed_services", spec.origin.as_ref(), service_name);
    let production = production_module_path("exposed_services", &module_path[1..]);

    let mut builder = PythonCodeBuilder::new();
    builder.add_import("import peppylib");
    builder.add_import("import peppylib.testing");
    builder.add_import(&production_import_line(&production, "_production"));
    let mut loaders = HashSet::new();

    builder.line(&format!("SERVICE_NAME = {service_name:?}"));
    emit_fixture_identity(&mut builder);
    emit_failure_reexports(&mut builder);

    let request_param = if let Some(format) = &spec.request {
        emit_value_serializer(
            generator,
            &mut builder,
            &mut loaders,
            "_serialize_request",
            &request_key,
            format,
            "_production.RequestData",
        )?;
        builder.line("RequestData = _production.RequestData");
        builder.blank_line();
        ", request: _production.RequestData"
    } else {
        ""
    };
    let return_ty = if let Some(format) = &spec.response {
        emit_value_deserializer(
            generator,
            &mut builder,
            &mut loaders,
            "_deserialize_response",
            &response_key,
            format,
            "_production.Response",
        )?;
        builder.line("Response = _production.Response");
        builder.blank_line();
        "_production.Response"
    } else {
        "None"
    };

    let NodeAddress {
        param: endpoint_param,
        doc: endpoint_doc,
        producer,
    } = NodeAddress::of(spec.origin.as_ref());
    builder.block(
        &format!(
            "async def poll(harness{endpoint_param}{request_param}, timeout: float) -> {return_ty}:"
        ),
        |builder| {
            builder.docstring(&format!(
                "Polls the node's exposed service `{service_name}` once from the fixture \
                 session (a fresh, identity-explicit caller pinned to the node under test), \
                 gating on reachability first. `timeout` bounds the reachability gate and the \
                 poll individually. An error reply of the node raises the member's \
                 `Failure`.{endpoint_doc}"
            ));
            builder.line(&format!("producer = {producer}"));
            builder.call(
                "await peppylib.testing.wait_service_reachable(",
                &[
                    "harness.session,",
                    "FIXTURE_CORE_NODE,",
                    "FIXTURE_INSTANCE_ID,",
                    &format!("{target},"),
                    "SERVICE_NAME,",
                    "producer,",
                    "timeout,",
                ],
                ")",
            );
            let request_payload = if spec.request.is_some() {
                "_serialize_request(request)"
            } else {
                "b\"\""
            };
            builder.block("try:", |builder| {
                builder.call(
                    if spec.response.is_some() {
                        "response_message = await peppylib.ServiceMessenger.poll("
                    } else {
                        "await peppylib.ServiceMessenger.poll("
                    },
                    &[
                        "harness.session,",
                        "FIXTURE_CORE_NODE,",
                        "FIXTURE_INSTANCE_ID,",
                        &format!("{target},"),
                        "SERVICE_NAME,",
                        "producer,",
                        &format!("{request_payload},"),
                        "timeout,",
                    ],
                    ")",
                );
            });
            builder.block("except peppylib.FailureError as error:", |builder| {
                builder.line("raise Failure(*error.args) from None");
            });
            builder.line(if spec.response.is_some() {
                "return _deserialize_response(response_message.payload)"
            } else {
                "return None"
            });
        },
    );

    let doc = format!(
        "Identity-explicit caller for the node's exposed service `{service_name}`: \
         polls from the fixture session, pinned to the node under test, gating on \
         reachability first (the fixture session is a fresh caller)."
    );
    Ok(InterfaceArtifact {
        module_path,
        kind: InterfaceKind::Fixture,
        code_output: format!("\"\"\"{doc}\"\"\"\n\n{}", builder.build()),
    })
}

// ---------------------------------------------------------------------------
// exposed actions
// ---------------------------------------------------------------------------

fn render_exposed_action(
    generator: &mut PythonGenerator,
    node_name: &str,
    node_tag: &str,
    spec: &ExposedActionSpec,
) -> Result<InterfaceArtifact> {
    let action_name = spec.name.as_str();
    // Same keys the Python production module registered.
    let goal_key = scoped_schema_key(spec.origin.as_ref(), &format!("{action_name}_goal_request"));
    let goal_response_key = scoped_schema_key(
        spec.origin.as_ref(),
        &format!("{action_name}_goal_response"),
    );
    let feedback_key = scoped_schema_key(spec.origin.as_ref(), &format!("{action_name}_feedback"));
    let result_key = scoped_schema_key(
        spec.origin.as_ref(),
        &format!("{action_name}_result_response"),
    );
    let target = own_target_expr(node_name, node_tag, spec.origin.as_ref());

    let module_path = own_surface_module_path("exposed_actions", spec.origin.as_ref(), action_name);
    let production = production_module_path("exposed_actions", &module_path[1..]);

    let mut builder = PythonCodeBuilder::new();
    builder.add_import("import peppylib");
    builder.add_import("import peppylib.testing");
    builder.add_import("from enum import IntEnum");
    builder.add_import(&production_import_line(&production, "_production"));
    let mut loaders = HashSet::new();

    builder.line(&format!("ACTION_NAME = {action_name:?}"));
    emit_fixture_identity(&mut builder);
    emit_failure_reexports(&mut builder);

    if let Some(format) = &spec.goal_request {
        emit_value_serializer(
            generator,
            &mut builder,
            &mut loaders,
            "_serialize_goal_request",
            &goal_key,
            format,
            "_production.GoalRequestData",
        )?;
        builder.line("GoalRequestData = _production.GoalRequestData");
        builder.blank_line();
    }
    if let Some(format) = &spec.goal_response {
        emit_value_deserializer(
            generator,
            &mut builder,
            &mut loaders,
            "_deserialize_goal_response",
            &goal_response_key,
            format,
            "_production.GoalResponse",
        )?;
        builder.line("GoalResponse = _production.GoalResponse");
        builder.blank_line();
    }

    // Cancel-ack states, mirroring the runtime's framework envelope (decoded
    // engine-side; no per-action schema).
    builder.py(r"
class CancelState(IntEnum):
    SIGNALLED = 0
    ALREADY_TERMINAL = 1
    UNKNOWN = 2
");
    builder.blank_line();
    builder.dataclass(
        "CancelResponse",
        &[
            ("core_node", "str"),
            ("instance_id", "str"),
            ("state", "CancelState"),
        ],
    );

    builder.py(r"
class ResultStatus(IntEnum):
    COMPLETED = 0
    CANCELLED = 1
    ABANDONED = 2
    EXPIRED = 3
    FAILED = 4
");
    builder.blank_line();

    // Result data: fixtures deserialize; production defines no struct.
    builder.add_import("from typing import Optional");
    let mut result_fields = vec![
        ("core_node", "str"),
        ("instance_id", "str"),
        ("status", "ResultStatus"),
    ];
    if let Some(format) = &spec.result {
        emit_local_message_with_deserializer(
            generator,
            &mut builder,
            &mut loaders,
            &result_key,
            format,
            "ResultData",
            "_deserialize_result",
        )?;
        result_fields.push(("data", "Optional[ResultData]"));
    }
    result_fields.extend([
        ("failure", "Optional[Failure]"),
        ("cancel_reason", "Optional[str]"),
    ]);
    builder.dataclass("ResultResponse", &result_fields);

    // Feedback: fixtures deserialize; production defines no struct.
    if let Some(format) = &spec.feedback {
        emit_local_message_with_deserializer(
            generator,
            &mut builder,
            &mut loaders,
            &feedback_key,
            format,
            "Feedback",
            "_deserialize_feedback",
        )?;
    }

    builder.block("class GoalHandle:", |builder| {
        builder.docstring(&format!(
            "A goal in flight against the node's action `{action_name}`; construct \
             with `send_goal`. Attributes: `accepted` (whether the node accepted the \
             goal), `refusal` (the `Failure` of a refused goal, else `None`){}.",
            if spec.goal_response.is_some() {
                ", `data` (the decoded goal response of an accepted goal, else `None`)"
            } else {
                ""
            }
        ));
        builder.blank_line();
        if spec.feedback.is_some() {
            builder.py(r#"
async def on_next_feedback(self) -> Feedback:
    """Receives the next decoded feedback message for this goal.

    Raises RuntimeError when the node closed the stream cleanly
    (end-of-stream sentinel), ConnectionError when the node instance
    disappeared without closing it, in which case get_result resolves to
    ResultStatus.ABANDONED, and peppylib.FeedbackOverflowError when this
    caller fell behind by more unread messages than its bound.
    """
    feedback = await self._inner.on_next_feedback()
    return _deserialize_feedback(feedback.payload)
"#);
            builder.blank_line();
        }
        builder.py(r#"
async def cancel_goal(self, timeout: float) -> CancelResponse:
    """Requests cancellation of this goal."""
    reply = await peppylib.ActionMessenger.cancel_goal(
        self._messenger,
        self._inner,
        timeout,
    )
    return CancelResponse(
        core_node=reply.core_node,
        instance_id=reply.instance_id,
        state=CancelState(reply.state),
    )
"#);
        builder.blank_line();
        builder.block(
            "async def get_result(self, timeout: float) -> ResultResponse:",
            |builder| {
                builder.py(r#"
"""Retrieves the goal's terminal result."""
reply = await peppylib.ActionMessenger.request_result(
    self._messenger,
    self._inner,
    timeout,
)
status = ResultStatus(reply.status)
failure = None
if status is ResultStatus.FAILED:
    failure = Failure(reply.failure_kind, reply.failure_message)
"#);
                // A result-bearing action decodes the body, and only on the two
                // terminal states that carry one.
                if spec.result.is_some() {
                    builder.py(r"
data = None
if status in (ResultStatus.COMPLETED, ResultStatus.CANCELLED):
    data = _deserialize_result(reply.body)
return ResultResponse(
    core_node=reply.core_node,
    instance_id=reply.instance_id,
    status=status,
    data=data,
    failure=failure,
    cancel_reason=reply.cancel_reason,
)
");
                } else {
                    builder.py(r"
return ResultResponse(
    core_node=reply.core_node,
    instance_id=reply.instance_id,
    status=status,
    failure=failure,
    cancel_reason=reply.cancel_reason,
)
");
                }
            },
        );
    });
    builder.blank_line();

    let request_param = if spec.goal_request.is_some() {
        ", request: _production.GoalRequestData"
    } else {
        ""
    };
    let NodeAddress {
        param: endpoint_param,
        doc: endpoint_doc,
        producer,
    } = NodeAddress::of(spec.origin.as_ref());
    builder.block(
        &format!(
            "async def send_goal(harness{endpoint_param}{request_param}, timeout: float, \
             feedback_bound: Optional[int] = None) -> GoalHandle:"
        ),
        |builder| {
            builder.docstring(&format!(
                "Sends a goal to the node from the fixture session (a fresh, \
                 identity-explicit caller pinned to the node under test), gating on \
                 reachability first, and decodes the admission reply. The handle keeps \
                 up to `feedback_bound` unread feedback messages (None takes the \
                 default of peppylib).{endpoint_doc}"
            ));
            builder.line(&format!("producer = {producer}"));
            builder.call(
                "await peppylib.testing.wait_action_reachable(",
                &[
                    "harness.session,",
                    "FIXTURE_CORE_NODE,",
                    "FIXTURE_INSTANCE_ID,",
                    &format!("{target},"),
                    "ACTION_NAME,",
                    "producer,",
                    "timeout,",
                ],
                ")",
            );
            builder.line(if spec.goal_request.is_some() {
                "user_goal_payload = _serialize_goal_request(request)"
            } else {
                "user_goal_payload = b\"\""
            });
            builder.call(
                "inner = await peppylib.ActionMessenger.send_goal(",
                &[
                    "harness.session,",
                    "FIXTURE_CORE_NODE,",
                    "FIXTURE_INSTANCE_ID,",
                    &format!("{target},"),
                    "ACTION_NAME,",
                    "producer,",
                    "user_goal_payload,",
                    "feedback_bound,",
                    "timeout,",
                ],
                ")",
            );
            builder.py(r"
handle = GoalHandle()
handle._messenger = harness.session
handle._inner = inner
handle.accepted = inner.accepted
handle.refusal = None if inner.accepted else Failure(inner.refusal_kind, inner.refusal_message)
");
            if spec.goal_response.is_some() {
                // An accepted goal carries the declared response; a refused
                // one carries none.
                builder.py(r"
handle.data = _deserialize_goal_response(inner.goal_reply_body) if inner.accepted else None
");
            }
            builder.line("return handle");
        },
    );

    let doc = format!(
        "Identity-explicit caller for the node's exposed action `{action_name}`: drives \
         the full goal lifecycle from the fixture session, pinned to the node under \
         test, gating on reachability first."
    );
    Ok(InterfaceArtifact {
        module_path,
        kind: InterfaceKind::Fixture,
        code_output: format!("\"\"\"{doc}\"\"\"\n\n{}", builder.build()),
    })
}

// ---------------------------------------------------------------------------
// harness
// ---------------------------------------------------------------------------

/// One extra `start(...)` keyword for a slot whose cardinality admits
/// overrides.
struct SlotKwarg {
    name: String,
    default: String,
    doc: String,
}

/// The `start` keyword arguments and the `_start` statements of every slot,
/// collected before either is emitted, in the order the slots are visited.
/// `publisher_readiness` also receives the barriers on the node's emitted
/// topics, after those of the slots.
#[derive(Default)]
struct HarnessParts {
    slot_kwargs: Vec<SlotKwarg>,
    mock_starts: Vec<String>,
    seeding: Vec<String>,
    publisher_readiness: Vec<Vec<String>>,
    service_readiness: Vec<String>,
}

/// The dict literal of a parameter group, the schema itself (the harness's
/// `_DEFAULT_PARAMETERS`) or a nested group, synthesized from the declared
/// defaults; `None` when any reachable leaf lacks one (the node's own boot
/// validation then raises the canonical missing-parameter error).
fn default_group_literal(fields: &config::ParameterSchema) -> Option<String> {
    let mut parts = Vec::new();
    for (key, spec) in fields {
        parts.push(format!(
            "{}: {}",
            serde_json::to_string(key).ok()?,
            default_spec_literal(spec)?
        ));
    }
    Some(format!("{{{}}}", parts.join(", ")))
}

fn default_spec_literal(spec: &config::ParameterSpec) -> Option<String> {
    match spec {
        config::ParameterSpec::Primitive {
            default: Some(default),
            ..
        } => {
            let value = serde_json::to_value(default).ok()?;
            Some(python_json_literal(&value))
        }
        config::ParameterSpec::Primitive { default: None, .. }
        | config::ParameterSpec::Array { .. } => None,
        config::ParameterSpec::Group(fields) => default_group_literal(fields),
    }
}

/// A JSON value as a Python literal (JSON string/number literals are valid
/// Python; the booleans and null differ).
fn python_json_literal(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Bool(true) => "True".to_string(),
        serde_json::Value::Bool(false) => "False".to_string(),
        serde_json::Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

/// Emits a namespace class holding one attribute per link.
fn emit_namespace_class(
    builder: &mut PythonCodeBuilder,
    class_name: &str,
    doc: &str,
    attrs: &[String],
) {
    builder.block(&format!("class {class_name}:"), |builder| {
        builder.docstring(doc);
        if !attrs.is_empty() {
            builder.blank_line();
            let mut params = vec!["self".to_string()];
            params.extend(attrs.iter().cloned());
            builder.block(
                &format!("def __init__({}) -> None:", params.join(", ")),
                |builder| {
                    builder.lines(attrs.iter().map(|attr| format!("self.{attr} = {attr}")));
                },
            );
        }
    });
    builder.blank_line();
}

fn render_harness(
    parameters: &config::ParameterSchema,
    registry: &TestGenRegistry,
    node_name: &str,
    node_tag: &str,
    emitted_members: &[EmittedMember],
    node_dir: Option<&str>,
) -> String {
    let mut builder = PythonCodeBuilder::new();
    builder.add_import("import os");
    builder.add_import("import peppylib");
    builder.add_import("import peppylib.testing");
    builder.add_import("from peppygen import parameters as _parameters");

    let mut parts = HarnessParts::default();
    let mut dep_attrs: Vec<String> = Vec::new();
    let mut pairing_attrs: Vec<String> = Vec::new();
    let mut observed_attrs: Vec<String> = Vec::new();

    for (link_id, spec) in &registry.deps {
        let attr = sanitize_python_module_name(link_id);
        let alias = format!("_dep_{attr}");
        builder.add_import(&production_import_line(
            &production_module_path("mock", &["deps", link_id]),
            &alias,
        ));
        let local = format!("dep_{attr}");
        render_dep_harness_parts(link_id, spec, &attr, &alias, &local, &mut parts);
        dep_attrs.push(attr);
    }

    for (link_id, spec) in &registry.pairings {
        let attr = sanitize_python_module_name(link_id);
        let alias = format!("_pair_{attr}");
        builder.add_import(&production_import_line(
            &production_module_path("mock", &["pairings", link_id]),
            &alias,
        ));
        let local = format!("pair_{attr}");
        render_pairing_harness_parts(link_id, spec, &attr, &alias, &local, &mut parts);
        pairing_attrs.push(attr);
    }

    for (link_id, spec) in &registry.observed {
        let attr = sanitize_python_module_name(link_id);
        let alias = format!("_obs_{attr}");
        builder.add_import(&production_import_line(
            &production_module_path("mock", &["observed", link_id]),
            &alias,
        ));
        let local = format!("obs_{attr}");
        render_observed_harness_parts(link_id, spec, &attr, &alias, &local, &mut parts);
        observed_attrs.push(attr);
    }

    // Emitted-topic subscriptions: opened on the fixture session before the
    // node boots, then barriered on.
    let mut emitted_subscribes: Vec<String> = Vec::new();
    let mut emitted_attrs: Vec<String> = Vec::new();
    for member in emitted_members {
        let alias = format!("_emit_{}", member.attr);
        builder.add_import(&production_import_line(&member.module, &alias));
        let local = format!("emitted_{}", member.attr);
        emitted_subscribes.push(format!(
            "{local} = await {alias}.subscribe(session, instance_id)"
        ));
        parts.publisher_readiness.push(publisher_readiness_lines(
            &member.target_expr,
            &member.topic,
            member.slot.as_deref().map(Addressee::ReadersOf).as_ref(),
        ));
        emitted_attrs.push(member.attr.clone());
    }

    // -----------------------------------------------------------------
    // Module body
    // -----------------------------------------------------------------

    builder.line(&format!("FIXTURE_CORE_NODE = {FIXTURE_CORE_NODE:?}"));
    builder.line(&format!("FIXTURE_INSTANCE_ID = {FIXTURE_INSTANCE_ID:?}"));
    builder.line(&format!("NODE_NAME = {node_name:?}"));
    builder.line(&format!("NODE_TAG = {node_tag:?}"));
    builder.line("_NODE_CONFIG_FILE = \"peppy.json5\"");
    builder.line(&match node_dir {
        Some(node_dir) => format!("_SYNC_TIME_NODE_DIR = {}", python_string_literal(node_dir)),
        None => "_SYNC_TIME_NODE_DIR = None".to_string(),
    });
    match default_group_literal(parameters) {
        Some(literal) => builder.line(&format!("_DEFAULT_PARAMETERS = {literal}")),
        None => builder.py(r"
# At least one parameter has no schema default: `parameters=None`
# defers to the node's own boot validation, which raises the
# canonical missing-parameter error before `setup` runs.
_DEFAULT_PARAMETERS = None
"),
    }
    builder.blank_line();

    builder.py(r#"
def _hydrate_parameters(parameters):
    """The typed Parameters `setup` receives: the caller's override
    verbatim, or the schema defaults hydrated the way `NodeBuilder().run`
    would hydrate them."""
    if parameters is not None:
        return parameters
    if _DEFAULT_PARAMETERS is None:
        return None
    return _parameters.Parameters.from_dict(_DEFAULT_PARAMETERS)
"#);
    builder.blank_line();

    emit_namespace_class(
        &mut builder,
        "DepMocks",
        "One attribute per mocked dependency slot.",
        &dep_attrs,
    );
    emit_namespace_class(
        &mut builder,
        "PairingMocks",
        "One attribute per mocked pairing slot.",
        &pairing_attrs,
    );
    emit_namespace_class(
        &mut builder,
        "ObservedMocks",
        "One attribute per mocked observer slot.",
        &observed_attrs,
    );

    builder.py(r"
# Aggregates the three namespace classes above and tears the whole set down.
# Node-invariant, so it lives in peppylib.testing; bound here under its
# historical name so `harness.mocks`'s type stays importable from this module.
Mocks = peppylib.testing.Mocks
");
    builder.blank_line();

    emit_namespace_class(
        &mut builder,
        "Emitted",
        "Typed subscriptions to the node's emitted topics, opened before the node \
         booted (so its very first publish is captured). Each keeps the newest \
         messages the test has not read and never holds up the harness's session.",
        &emitted_attrs,
    );

    let device_slots: Vec<(String, &str)> = registry
        .own
        .devices
        .iter()
        .filter(|slot| !slot.offers_named_endpoints())
        .map(|slot| {
            let link_id = slot.origin.link_id.as_str();
            (sanitize_python_module_name(link_id), link_id)
        })
        .collect();
    let takes_commands = !device_slots.is_empty();
    if takes_commands {
        let attrs: Vec<String> = device_slots.iter().map(|(attr, _)| attr.clone()).collect();
        emit_namespace_class(
            &mut builder,
            "Devices",
            "The contracts whose commands the node takes, one attribute per \
             implementation slot. `writer_as` links a mocked writer once the node's \
             `setup` returned; the `Publisher` of a topic under \
             `fixtures.consumed_topics` sends the commands of that writer.",
            &attrs,
        );
    }

    builder.block("class Harness:", |builder| {
        builder.docstring(
            "Generated test harness: ephemeral router + started mocks + seeded \
             `StandaloneConfig` + the node running in-process behind the readiness \
             barriers. Construct with `start(...)`; tear down with `await shutdown()` (or \
             let `async with start(...)` do it).",
        );
        builder.blank_line();
        builder.py(r#"
def __init__(
    self, core, mocks, emitted, clock, session, router, instance_id, devices=None
) -> None:
    self._core = core
    #: Every started mock, one attribute-group per namespace.
    self.mocks = mocks
    #: Observation subscriptions to the node's own emissions.
    self.emitted = emitted
    #: The daemon-clock stand-in serving `peppylib.clock.synchronize` and
    #: the `clock` topic, in the shape the `clock` argument asked for. The
    #: service answers wall time in every mode (skewable via
    #: `set_offset_ns`); `await clock.tick(...)` drives the simulated domain,
    #: is only accepted under `clock="consumer"`, and returns once the
    #: instance's clock has read the tick.
    self.clock = clock
    #: The fixture caller/observer session (not the node's).
    self.session = session
    self._router = router
    #: The node-under-test's instance id.
    self.instance_id = instance_id
    #: The node as the device of mocked writers, one per implementation slot
    #: that takes commands at its one endpoint, or `None` without such a slot.
    self.devices = devices

@property
def node_runner(self):
    """The running node, for calling its runtime surface directly."""
    return self._core.node_runner

def node_producer_ref(self) -> peppylib.ProducerRef:
    """The node-under-test's wire identity."""
    return peppylib.ProducerRef(self._core.bound_core_node(), self.instance_id)
"#);
        builder.blank_line();
        emit_endpoint_methods(builder, registry);
        builder.py(r#"
def setup_finished(self) -> bool:
    """Whether the node's `setup` has returned."""
    return self._core.setup_finished()

async def shutdown(self) -> None:
    """Tears the fixture down in lifecycle order: node convergence
    (cancel -> bounded setup await -> shutdown hooks, propagating a setup
    error or the failure that ended the node), then the clock stand-in, the
    fixture session and the mocks, then the router."""
    try:
        await self._core.shutdown()
    finally:
        clock = self.clock
        self.clock = None
        if clock is not None:
            await clock.close()
        self.emitted = None
        self.devices = None
        self.session = None
        mocks = self.mocks
        self.mocks = None
        if mocks is not None:
            await mocks.stop_all()
        router = self._router
        self._router = None
        if router is not None:
            await router.shutdown()
"#);
    });
    builder.blank_line();

    builder.block("class _HarnessStart:", |builder| {
        builder.docstring(
            "What `start` returns: awaitable (`harness = await start(...)`) and async \
             context manager (`async with start(...) as harness:`, shutdown runs even \
             when the test body fails).",
        );
        builder.blank_line();
        builder.py(r"
def __init__(self, coro) -> None:
    self._coro = coro
    self._harness = None

def __await__(self):
    return self._coro.__await__()

async def __aenter__(self) -> Harness:
    self._harness = await self._coro
    return self._harness

async def __aexit__(self, exc_type, exc, tb) -> None:
    harness = self._harness
    self._harness = None
    if harness is not None:
        await harness.shutdown()
");
    });
    builder.blank_line();

    // ---- start() + _start() -----------------------------------------
    let mut kwarg_params = String::new();
    let mut kwarg_args = String::new();
    for kwarg in &parts.slot_kwargs {
        let _ = write!(kwarg_params, ", {}={}", kwarg.name, kwarg.default);
        let _ = write!(kwarg_args, ", {}", kwarg.name);
    }

    builder.block(
        &format!(
            "def start(setup, *, parameters=None, instance_id=None, node_dir=None, \
             clock=\"wall\"{kwarg_params}):"
        ),
        |builder| {
            builder.py(r#"
"""Boots the full fixture: ephemeral router + started mocks + seeded
StandaloneConfig + the node running in-process behind the readiness
barriers. `setup` is the node's real entry point (the exact
`async def setup(params, node_runner)` shape `NodeBuilder().run`
takes), spawned only after every readiness barrier passed.

Usable both ways:

    harness = await start(setup)   # then: await harness.shutdown()
    async with start(setup) as harness: ...   # shutdown on exit

`parameters` is the typed `peppygen.parameters.Parameters` override
(`None` uses the schema defaults); `instance_id` overrides the unique
generated one; `node_dir` points at the directory holding the node's
peppy.json5 when neither the working directory nor the sync-time path
resolves it; `clock` is which clock the node boots on, the test-side
spelling of a deployment's `framework.clock`. `"wall"` (the default)
reads OS wall time, which the harness clock ticks like a daemon.
`"consumer"` binds the node to the harness's simulated domain, where
`peppygen.clock.now_ns` reads no time until the test advances it with
`await harness.clock.tick(...)`, which returns once the instance's clock
has read the tick. `"publisher"` makes the node the
instance supplying that domain: it publishes its own instants and the
test reads them back with
`peppylib.clock.subscribe(harness.node_runner, peppylib.TopicBuffer.KeepLatest)`,
which keeps the newest ticks and never holds up the node's session when the
test reads late.
"#);
            // One paragraph per slot the deployment lets a test vary.
            if !parts.slot_kwargs.is_empty() {
                builder.blank_line();
                builder.lines(parts.slot_kwargs.iter().map(|kwarg| &kwarg.doc));
            }
            builder.line("\"\"\"");
            builder.line(&format!(
                "return _HarnessStart(_start(setup, parameters, instance_id, node_dir, \
                 clock{kwarg_args}))"
            ));
        },
    );
    builder.blank_line();

    builder.block(
        &format!(
            "async def _start(setup, parameters, instance_id, node_dir, \
             harness_clock{kwarg_args}) -> Harness:"
        ),
        |builder| {
            builder.py(r"
node_dir = peppylib.testing.resolve_node_dir(node_dir, _SYNC_TIME_NODE_DIR, _NODE_CONFIG_FILE)
if instance_id is None:
    instance_id = peppylib.testing.unique_test_instance_id()
router = await peppylib.testing.EphemeralRouter.start()
");
            builder.block("try:", |builder| {
                builder.lines(&parts.mock_starts);
                builder.line("session = await router.connect()");
                builder.lines(&emitted_subscribes);
                builder.py(r"
# The daemon-clock stand-in lives on the fixture session under the
# standalone core-node identity, where the node's `synchronize` polls
# and its clock subscription listens.
clock = await peppylib.testing.MockClock.start(
    session,
    peppylib.testing.STANDALONE_CORE_NODE,
    peppylib.testing.MOCK_CLOCK_INSTANCE_ID,
    harness_clock,
)
standalone = (
    peppylib.StandaloneConfig()
    .with_messaging(router.host, router.port)
    .with_instance_id(instance_id)
    .with_clock(clock.binding())
)
if parameters is not None:
    standalone = standalone.with_parameters(parameters)
");
                builder.lines(&parts.seeding);
                builder.line("publisher_readiness = []");
                for entry in &parts.publisher_readiness {
                    builder.lines(entry);
                }
                builder.line("service_readiness = [clock.readiness()]");
                builder.lines(&parts.service_readiness);
                builder.call(
                    "core = await peppylib.testing.HarnessCore.start(",
                    &[
                        "os.path.join(node_dir, _NODE_CONFIG_FILE),",
                        "standalone,",
                        "publisher_readiness,",
                        "setup,",
                        "parameters=_hydrate_parameters(parameters),",
                        "service_readiness=service_readiness,",
                    ],
                    ")",
                );
                builder.line("await clock.attach(core.node_runner)");
                builder.block("return Harness(", |builder| {
                    builder.line("core=core,");
                    builder.call(
                        "mocks=Mocks(",
                        &[
                            &format!("deps=DepMocks({}),", mock_kwargs(&dep_attrs, "dep")),
                            &format!(
                                "pairings=PairingMocks({}),",
                                mock_kwargs(&pairing_attrs, "pair")
                            ),
                            &format!(
                                "observed=ObservedMocks({}),",
                                mock_kwargs(&observed_attrs, "obs")
                            ),
                        ],
                        "),",
                    );
                    builder.line(&format!(
                        "emitted=Emitted({}),",
                        mock_kwargs(&emitted_attrs, "emitted")
                    ));
                    builder.lines([
                        "clock=clock,",
                        "session=session,",
                        "router=router,",
                        "instance_id=instance_id,",
                    ]);
                    if takes_commands {
                        let devices: Vec<String> = device_slots
                            .iter()
                            .map(|(attr, link_id)| {
                                format!("{attr}=core.device(session, {link_id:?})")
                            })
                            .collect();
                        builder.line(&format!("devices=Devices({}),", devices.join(", ")));
                    }
                });
                builder.line(")");
            });
            builder.block("except BaseException:", |builder| {
                // A failed boot must still release the router (and its
                // mesh-serialization lock); Rust gets this from Drop, Python has
                // no async drop hook.
                builder.py(r"
await router.shutdown()
raise
");
            });
        },
    );

    let doc = "Generated test harness: ephemeral router + started mocks + seeded \
               StandaloneConfig + the node running in-process behind the readiness \
               barriers. Construct with `start(...)`.";
    format!("\"\"\"{doc}\"\"\"\n\n{}", builder.build())
}

/// The methods of the harness that address an endpoint of the node, for a node
/// that implements a contract.
fn emit_endpoint_methods(builder: &mut PythonCodeBuilder, registry: &TestGenRegistry) {
    if !registry.own.implements_a_contract() {
        return;
    }
    builder.py(r#"
def node_endpoint(self, name: str) -> peppylib.ProducerRef:
    """The address of the endpoint `name` of the node under test: `<slot>` at an
    implementation slot that offers one endpoint, and `<slot>/<endpoint>` at one
    that offers several."""
    return peppylib.testing.node_endpoint(self.instance_id, name)

async def reader_as(self, instance_id: str, name: str) -> peppylib.testing.HarnessReader:
    """Links the mocked reader `instance_id` to the endpoint `name` of the node,
    also before the node opens it, until `HarnessReader.stop`:
    `DeviceEndpoint.is_linked` answers whether one is linked. `name` is the one of
    `node_endpoint`."""
    return await self._core.reader_as(instance_id, name)
"#);
    builder.blank_line();
    if registry
        .own
        .devices
        .iter()
        .any(DeviceSlot::offers_named_endpoints)
    {
        builder.py(r#"
def device(self, name: str) -> peppylib.testing.HarnessDevice:
    """The endpoint `name` that the node has open, as the device of the mocked
    writers that `writer_as` links to it. `name` is the one of `node_endpoint`."""
    return self._core.device(self.session, name)
"#);
        builder.blank_line();
    }
    let emits_at_named_endpoints = registry.own.emitted.iter().any(|topic| {
        topic
            .origin
            .as_ref()
            .is_some_and(ContractOrigin::offers_named_endpoints)
    });
    if emits_at_named_endpoints {
        builder.py(r"
async def _wait_publisher_ready(self, probe: peppylib.testing.PublisherReadiness) -> None:
    await self._core.wait_publisher_ready(probe)
");
        builder.blank_line();
    }
}

/// The default of a set slot's instance-count kwarg: the fewest instances
/// its cardinality admits.
fn default_instance_count(cardinality: Cardinality) -> usize {
    match cardinality {
        Cardinality::One | Cardinality::OneOrMore => 1,
        Cardinality::ZeroOrOne | Cardinality::ZeroOrMore => 0,
    }
}

/// Starts one mock per member of a dependency or observer set slot: the names
/// of the members come from the `names_kwarg` override when given, else
/// `count_kwarg` instance ids are generated. `after_start` runs after each
/// start, when `{local}` ends with the started mock. Returns the local holding
/// the names, which the slot's seeding iterates.
fn push_instance_set_mock_starts(
    parts: &mut HarnessParts,
    alias: &str,
    local: &str,
    count_kwarg: &str,
    names_kwarg: &str,
    after_start: Option<&str>,
) -> String {
    let names_local = format!("{local}_member_names");
    parts.mock_starts.push(format!(
        "{names_local} = list({names_kwarg}) if {names_kwarg} is not None else \
         [f\"{{{alias}.MOCK_INSTANCE_ID}}-{{index}}\" for index in range({count_kwarg})]"
    ));
    parts.mock_starts.push(format!("{local} = []"));
    parts
        .mock_starts
        .push(format!("for member in {names_local}:"));
    parts.mock_starts.push(format!(
        "    {local}.append(await {alias}.Mock.start(router, member))"
    ));
    if let Some(statement) = after_start {
        parts.mock_starts.push(format!("    {statement}"));
    }
    names_local
}

/// How a test names the mocks of a dependency slot in `start`: by the target of
/// the link to each one at a contract slot, whose producers are endpoints, and
/// by its instance id at a node slot.
struct MockNaming {
    by_target: bool,
}

impl MockNaming {
    fn of(target: &TargetSpec) -> Self {
        Self {
            by_target: target.is_at_an_endpoint(),
        }
    }

    /// The name of the mock of a slot that holds one at most, as a Python
    /// expression, after the `start` keyword that names it at a contract slot.
    fn declare_sole(
        &self,
        parts: &mut HarnessParts,
        link_id: &str,
        attr: &str,
        alias: &str,
        local: &str,
    ) -> String {
        let default = format!("{alias}.MOCK_INSTANCE_ID");
        if !self.by_target {
            return default;
        }
        let kwarg = format!("{attr}_target");
        parts.slot_kwargs.push(SlotKwarg {
            name: kwarg.clone(),
            default: "None".to_string(),
            doc: format!(
                "{kwarg}: the mock producer of the `{link_id}` dependency slot, written as a \
                 launcher writes the target of a link: `<instance_id>/<slot>/<endpoint>`, or \
                 an instance id alone. For nodes that read the name of an endpoint."
            ),
        });
        let name = format!("{local}_target");
        parts.mock_starts.push(format!(
            "{name} = {kwarg} if {kwarg} is not None else {default}"
        ));
        name
    }

    /// The `start` keyword that names the mocks of a slot that holds several.
    fn declare_set(
        &self,
        parts: &mut HarnessParts,
        link_id: &str,
        attr: &str,
        count_kwarg: &str,
    ) -> String {
        let (kwarg, doc) = if self.by_target {
            let kwarg = format!("{attr}_targets");
            let doc = format!(
                "{kwarg}: explicit mock producers for the `{link_id}` dependency slot, \
                 overriding `{count_kwarg}` when given. Each is written as a launcher writes \
                 the target of a link: `<instance_id>/<slot>/<endpoint>`, or an instance id \
                 alone. For nodes that classify producers by name."
            );
            (kwarg, doc)
        } else {
            let kwarg = format!("{attr}_instance_ids");
            let doc = format!(
                "{kwarg}: explicit instance ids for the `{link_id}` mock producers, \
                 overriding `{count_kwarg}` when given. For nodes that classify producers by \
                 instance name."
            );
            (kwarg, doc)
        };
        parts.slot_kwargs.push(SlotKwarg {
            name: kwarg.clone(),
            default: "None".to_string(),
            doc,
        });
        kwarg
    }

    /// What the node's slot is seeded with for the mock `name`, a Python
    /// expression.
    fn seeded_as(&self, alias: &str, name: &str) -> String {
        if self.by_target {
            format!("{alias}.producer_ref_for({name}).link_target()")
        } else {
            name.to_string()
        }
    }
}

/// The harness statements of one pairing slot: its mock start, its peer
/// pin seeding and the readiness barriers on the topics the node emits to
/// the mock peer.
fn render_pairing_harness_parts(
    link_id: &str,
    spec: &PairingLinkSpec,
    attr: &str,
    alias: &str,
    local: &str,
    parts: &mut HarnessParts,
) {
    // The mock subscribes to every topic the node emits on this slot;
    // barrier on each, addressed to the mock's identity, so the node's
    // first publish routes.
    let pairing_target = target_python_expr(&TargetSpec::Pairing {
        name: spec.pairing_name.clone(),
        tag: spec.pairing_tag.clone(),
    });
    let readiness_of = |peer_expr: &str| -> Vec<Vec<String>> {
        spec.node_emits
            .iter()
            .map(|topic| {
                let peer = Addressee::Peer {
                    link_id,
                    peer: peer_expr,
                };
                publisher_readiness_lines(&pairing_target, &topic.name, Some(&peer))
            })
            .collect()
    };
    match spec.cardinality {
        Cardinality::One | Cardinality::ZeroOrOne => {
            parts.mock_starts.push(format!(
                "{local} = await {alias}.Mock.start(router, instance_id)"
            ));
            if spec.cardinality == Cardinality::ZeroOrOne {
                // The mock still starts when vacant: its pinned subscription is
                // what resolves the publisher-readiness barrier, and an unpaired
                // node's publishes on the slot are legal no-ops, so only the
                // pin seeding is withheld.
                let kwarg = format!("{attr}_vacant");
                parts.slot_kwargs.push(SlotKwarg {
                    name: kwarg.clone(),
                    default: "False".to_string(),
                    doc: format!(
                        "{kwarg}: boot with the `zero_or_one` pairing slot `{link_id}` \
                         unpaired (the peer pin is not seeded; the still-started \
                         mock's subscriptions stay silent)."
                    ),
                });
                parts.seeding.push(format!("if not {kwarg}:"));
                parts.seeding.push(format!(
                    "    standalone = standalone.with_peer_pin({link_id:?}, \
                     {alias}.MOCK_CORE_NODE, {alias}.MOCK_INSTANCE_ID, {alias}.PEER_LINK_ID)"
                ));
            } else {
                parts.seeding.push(format!(
                    "standalone = standalone.with_peer_pin({link_id:?}, {alias}.MOCK_CORE_NODE, \
                     {alias}.MOCK_INSTANCE_ID, {alias}.PEER_LINK_ID)"
                ));
            }
            parts
                .publisher_readiness
                .extend(readiness_of(&format!("{alias}.peer_info()")));
        }
        Cardinality::OneOrMore | Cardinality::ZeroOrMore => {
            let kwarg = format!("{attr}_instances");
            parts.slot_kwargs.push(SlotKwarg {
                name: kwarg.clone(),
                default: default_instance_count(spec.cardinality).to_string(),
                doc: format!(
                    "{kwarg}: how many mock peers to pair into the `{link_id}` \
                     pairing slot, each under its own instance id and outside any \
                     copy."
                ),
            });
            let members_kwarg = format!("{attr}_members");
            parts.slot_kwargs.push(SlotKwarg {
                name: members_kwarg.clone(),
                default: "None".to_string(),
                doc: format!(
                    "{members_kwarg}: explicit mock peers for the `{link_id}` pairing \
                     slot as a dict of instance id to the copy it belongs to (`None` \
                     outside a copy), overriding `{kwarg}` when given. For nodes \
                     that group pairs by copy or classify peers by instance name."
                ),
            });
            let members_local = format!("{local}_member_specs");
            parts.mock_starts.push(format!(
                "{members_local} = list({members_kwarg}.items()) if {members_kwarg} is \
                 not None else [(f\"{{{alias}.MOCK_INSTANCE_ID}}-{{index}}\", None) for \
                 index in range({kwarg})]"
            ));
            parts.mock_starts.push(format!("{local} = []"));
            parts.mock_starts.push(format!(
                "for member_instance_id, _member_copy in {members_local}:"
            ));
            parts.mock_starts.push(format!(
                "    {local}.append(await {alias}.Mock.start(router, instance_id, \
                 member_instance_id))"
            ));
            parts.seeding.push(format!(
                "for member_instance_id, member_copy in {members_local}:"
            ));
            parts
                .seeding
                .push("    if member_copy is None:".to_string());
            parts.seeding.push(format!(
                "        standalone = standalone.with_peer_pin({link_id:?}, \
                 {alias}.MOCK_CORE_NODE, member_instance_id, {alias}.PEER_LINK_ID)"
            ));
            parts.seeding.push("    else:".to_string());
            parts.seeding.push(format!(
                "        standalone = standalone.with_peer_pin_in_copy({link_id:?}, \
                 {alias}.MOCK_CORE_NODE, member_instance_id, {alias}.PEER_LINK_ID, \
                 member_copy)"
            ));
            let per_member = readiness_of(&format!("{alias}.peer_info_for(member_instance_id)"));
            if !per_member.is_empty() {
                let mut block = vec![format!(
                    "for member_instance_id, _member_copy in {members_local}:"
                )];
                block.extend(
                    per_member
                        .into_iter()
                        .flatten()
                        .map(|line| format!("    {line}")),
                );
                parts.publisher_readiness.push(block);
            }
        }
    }
}

/// The harness statements of one observer slot: its mock source starts and
/// their observed-source seeding.
fn render_observed_harness_parts(
    link_id: &str,
    spec: &ObservedLinkSpec,
    attr: &str,
    alias: &str,
    local: &str,
    parts: &mut HarnessParts,
) {
    match spec.cardinality {
        Cardinality::One => {
            parts
                .mock_starts
                .push(format!("{local} = await {alias}.Mock.start(router)"));
            parts.seeding.push(format!(
                "standalone = standalone.with_observed_source({link_id:?}, \
                 {alias}.MOCK_CORE_NODE, {alias}.MOCK_INSTANCE_ID, {alias}.SOURCE_LINK_ID)"
            ));
        }
        Cardinality::ZeroOrOne => {
            let kwarg = format!("{attr}_vacant");
            parts.slot_kwargs.push(SlotKwarg {
                name: kwarg.clone(),
                default: "False".to_string(),
                doc: format!(
                    "{kwarg}: leave the `{link_id}` observer slot empty (its \
                     cardinality admits an empty set)."
                ),
            });
            parts.mock_starts.push(format!("{local} = None"));
            parts.mock_starts.push(format!("if not {kwarg}:"));
            parts
                .mock_starts
                .push(format!("    {local} = await {alias}.Mock.start(router)"));
            parts.seeding.push(format!("if not {kwarg}:"));
            parts.seeding.push(format!(
                "    standalone = standalone.with_observed_source({link_id:?}, \
                 {alias}.MOCK_CORE_NODE, {alias}.MOCK_INSTANCE_ID, {alias}.SOURCE_LINK_ID)"
            ));
        }
        Cardinality::OneOrMore | Cardinality::ZeroOrMore => {
            let kwarg = format!("{attr}_instances");
            parts.slot_kwargs.push(SlotKwarg {
                name: kwarg.clone(),
                default: default_instance_count(spec.cardinality).to_string(),
                doc: format!(
                    "{kwarg}: how many mock sources to start for the `{link_id}` \
                     observer slot."
                ),
            });
            let ids_kwarg = format!("{attr}_instance_ids");
            parts.slot_kwargs.push(SlotKwarg {
                name: ids_kwarg.clone(),
                default: "None".to_string(),
                doc: format!(
                    "{ids_kwarg}: explicit instance ids for the `{link_id}` mock \
                     sources, overriding `{kwarg}` when given. For nodes that \
                     classify sources by instance name."
                ),
            });
            let names_local =
                push_instance_set_mock_starts(parts, alias, local, &kwarg, &ids_kwarg, None);
            parts.seeding.push(format!("for member in {names_local}:"));
            parts.seeding.push(format!(
                "    standalone = standalone.with_observed_source({link_id:?}, \
                 {alias}.MOCK_CORE_NODE, member, {alias}.SOURCE_LINK_ID)"
            ));
        }
    }
}

/// The harness statements of one dependency slot: its mock producer starts,
/// their bound-producer seeding and the readiness probes of the services
/// and actions they serve.
fn render_dep_harness_parts(
    link_id: &str,
    spec: &DepLinkSpec,
    attr: &str,
    alias: &str,
    local: &str,
    parts: &mut HarnessParts,
) {
    let target = target_python_expr(&spec.target);
    let naming = MockNaming::of(&spec.target);

    // One ServiceReadiness entry per served interface per mock instance,
    // probed from the node's session before its setup runs.
    let per_instance_readiness = |mock: &str, indent: &str| -> Vec<String> {
        let mut entries = Vec::new();
        for (name, kind) in spec
            .services
            .iter()
            .map(|service| (service.name.as_str(), "service"))
            .chain(
                spec.actions
                    .iter()
                    .map(|action| (action.name.as_str(), "action")),
            )
        {
            entries.push(format!(
                "{indent}service_readiness.append(peppylib.testing.ServiceReadiness(\
                 target={target}, name={name:?}, producer={alias}.producer_ref_for(\
                 {mock}), kind={kind:?}))"
            ));
        }
        entries
    };

    let written = spec
        .commands
        .as_ref()
        .and_then(|commands| commands.written.as_ref());
    // One PublisherReadiness entry per command that the node sends, per mock
    // instance: the mock subscribes before the node exists.
    let per_instance_commands = |mock: &str| -> Vec<Vec<String>> {
        let device = format!("{alias}.producer_ref_for({mock})");
        written
            .iter()
            .flat_map(|written| &written.topics)
            .map(|topic| {
                publisher_readiness_lines(&target, &topic.name, Some(&Addressee::Device(&device)))
            })
            .collect()
    };
    let guarded = |guard: &str, entries: Vec<Vec<String>>| -> Vec<Vec<String>> {
        if entries.is_empty() {
            return entries;
        }
        let mut block = vec![guard.to_string()];
        block.extend(
            entries
                .into_iter()
                .flatten()
                .map(|line| format!("    {line}")),
        );
        vec![block]
    };
    // The node's slot is linked to each mock that the node writes to, as the
    // daemon of the node does before its setup.
    let link = |mock: &str| {
        written.map(|written| {
            let access = match written.access {
                WriteAccess::WhileLinked => "WhileLinked",
                WriteAccess::OnDemand => "OnDemand",
            };
            format!(
                "await {mock}.device.link(peppylib.ProducerRef(\
                 peppylib.testing.STANDALONE_CORE_NODE, instance_id), {link_id:?}, \
                 peppylib.WriteAccess.{access})"
            )
        })
    };

    match spec.cardinality {
        Cardinality::One => {
            let mock = naming.declare_sole(parts, link_id, attr, alias, local);
            parts.mock_starts.push(format!(
                "{local} = await {alias}.Mock.start(router, {mock})"
            ));
            parts.mock_starts.extend(link(local));
            parts
                .publisher_readiness
                .extend(per_instance_commands(&mock));
            parts.seeding.push(format!(
                "standalone = standalone.with_bound_producer({link_id:?}, \
                 {alias}.MOCK_CORE_NODE, {})",
                naming.seeded_as(alias, &mock)
            ));
            parts
                .service_readiness
                .extend(per_instance_readiness(&mock, ""));
        }
        Cardinality::ZeroOrOne => {
            let kwarg = format!("{attr}_vacant");
            parts.slot_kwargs.push(SlotKwarg {
                name: kwarg.clone(),
                default: "False".to_string(),
                doc: format!(
                    "{kwarg}: leave the `{link_id}` dependency slot vacant (its \
                     cardinality admits an empty binding)."
                ),
            });
            let mock = naming.declare_sole(parts, link_id, attr, alias, local);
            parts.mock_starts.push(format!("{local} = None"));
            parts.mock_starts.push(format!("if not {kwarg}:"));
            parts.mock_starts.push(format!(
                "    {local} = await {alias}.Mock.start(router, {mock})"
            ));
            parts
                .mock_starts
                .extend(link(local).map(|statement| format!("    {statement}")));
            parts.publisher_readiness.extend(guarded(
                &format!("if not {kwarg}:"),
                per_instance_commands(&mock),
            ));
            parts.seeding.push(format!("if {kwarg}:"));
            parts.seeding.push(format!(
                "    standalone = standalone.with_vacant_producer_slot({link_id:?})"
            ));
            parts.seeding.push("else:".to_string());
            parts.seeding.push(format!(
                "    standalone = standalone.with_bound_producer({link_id:?}, \
                 {alias}.MOCK_CORE_NODE, {})",
                naming.seeded_as(alias, &mock)
            ));
            let entries = per_instance_readiness(&mock, "    ");
            if !entries.is_empty() {
                parts.service_readiness.push(format!("if not {kwarg}:"));
                parts.service_readiness.extend(entries);
            }
        }
        Cardinality::OneOrMore | Cardinality::ZeroOrMore => {
            let kwarg = format!("{attr}_instances");
            parts.slot_kwargs.push(SlotKwarg {
                name: kwarg.clone(),
                default: default_instance_count(spec.cardinality).to_string(),
                doc: format!(
                    "{kwarg}: how many mock producer instances to start and bind for \
                     the `{link_id}` dependency slot."
                ),
            });
            let names_kwarg = naming.declare_set(parts, link_id, attr, &kwarg);
            let names_local = push_instance_set_mock_starts(
                parts,
                alias,
                local,
                &kwarg,
                &names_kwarg,
                link(&format!("{local}[-1]")).as_deref(),
            );
            parts.publisher_readiness.extend(guarded(
                &format!("for member in {names_local}:"),
                per_instance_commands("member"),
            ));
            parts.seeding.push(format!("for member in {names_local}:"));
            parts.seeding.push(format!(
                "    standalone = standalone.with_bound_producer({link_id:?}, \
                 {alias}.MOCK_CORE_NODE, {})",
                naming.seeded_as(alias, "member")
            ));
            let entries = per_instance_readiness("member", "    ");
            if !entries.is_empty() {
                parts
                    .service_readiness
                    .push(format!("for member in {names_local}:"));
                parts.service_readiness.extend(entries);
            }
        }
    }
}
