//! Python renderer for the generated `mock` category: one typed `Mock` per
//! link under `mock/{deps,pairings,observed}/<link_id>.py`, playing the
//! dependency (or pairing peer / observed source) over the real wire under
//! the exact identity the harness seeds. Everything node-invariant lives in
//! `peppylib.testing`; this file emits only the typed veneer: identity
//! constants, per-interface member classes reusing the production
//! dataclasses, and the missing-direction codecs on the production schema
//! keys (so the capnp schema set gains zero files).
//!
//! Mirrors `rust/mock.rs` semantically; the flat-file shape (Python has no
//! nested modules inside one file) flattens the Rust sub-modules into
//! `<Camel(member)>Publisher` / `Service` / `Action` classes and
//! member-prefixed codec/re-export names.

use super::super::naming::{claim_sanitized_name, to_camel_case};
use super::super::testgen::{
    CommandsSpec, DepActionSpec, DepLinkSpec, DepServiceSpec, DepTopicSpec, MOCK_CORE_NODE,
    MOCK_PEER_LINK_ID, MOCK_SLOT, MOCK_SOURCE_LINK_ID, ObservedLinkSpec, PairTopicSpec,
    PairingLinkSpec, TargetSpec, TestGenRegistry, dep_member_name, mock_instance_id,
    reserved_member_owners, unreserved_member_name,
};
use super::code_builder::{PythonCodeBuilder, emit_format_as_dataclass};
use super::deserialization;
use super::scaffold::sanitize_python_module_name;
use super::serialization;
use super::topics::{emit_capnp_loader_fn, emit_capnp_preamble};
use super::type_mapping::{qos_profile_python, retention_python};
use super::write_access::consumer_schema_key;
use super::{PythonGenerator, PythonSchemaInfo};
use crate::error::Result;
use crate::generator::types::{CommandTopic, InterfaceArtifact, InterfaceKind};
use config::node::MessageFormat;
use std::collections::{HashMap, HashSet};

pub(super) fn render(generator: &mut PythonGenerator, registry: &TestGenRegistry) -> Result<()> {
    for (link_id, spec) in &registry.deps {
        let code = render_dep_link(generator, link_id, spec)?;
        generator.push_section(InterfaceArtifact {
            module_path: vec!["deps".to_string(), link_id.clone()],
            kind: InterfaceKind::Mock,
            code_output: code,
        });
    }
    for (link_id, spec) in &registry.pairings {
        let code = render_pairing_link(generator, link_id, spec)?;
        generator.push_section(InterfaceArtifact {
            module_path: vec!["pairings".to_string(), link_id.clone()],
            kind: InterfaceKind::Mock,
            code_output: code,
        });
    }
    for (link_id, spec) in &registry.observed {
        let code = render_observed_link(generator, link_id, spec)?;
        generator.push_section(InterfaceArtifact {
            module_path: vec!["observed".to_string(), link_id.clone()],
            kind: InterfaceKind::Mock,
            code_output: code,
        });
    }
    Ok(())
}

/// `peppylib.SenderTarget` expression for the identity a mock impersonates.
pub(super) fn target_python_expr(target: &TargetSpec) -> String {
    match target {
        TargetSpec::Node { name, tag } => {
            format!("peppylib.SenderTarget.node({name:?}, {tag:?})")
        }
        TargetSpec::Contract { name, tag } => {
            format!("peppylib.SenderTarget.contract({name:?}, {tag:?})")
        }
        TargetSpec::Pairing { name, tag } => {
            format!("peppylib.SenderTarget.pairing({name:?}, {tag:?})")
        }
    }
}

/// Dotted import path of a production generated module:
/// `peppygen.<category>.<segments…>`, each segment sanitized exactly like the
/// tree writer sanitizes the on-disk module names.
pub(super) fn production_module_path<S: AsRef<str>>(category: &str, segments: &[S]) -> String {
    let mut parts = vec!["peppygen".to_string(), category.to_string()];
    parts.extend(
        segments
            .iter()
            .map(|segment| sanitize_python_module_name(segment.as_ref())),
    );
    parts.join(".")
}

/// `from <package> import <leaf> as <alias>` for a production module path.
pub(super) fn production_import_line(dotted: &str, alias: &str) -> String {
    let (package, leaf) = dotted
        .rsplit_once('.')
        .expect("production module path always has at least two segments");
    format!("from {package} import {leaf} as {alias}")
}

/// Claims `raw` as a unique member name (attribute + class/codec prefix)
/// inside one link mock; a collision (e.g. a topic and a service sharing a
/// name on one link) is a hard error naming both, mirroring the scaffold's
/// collision policy.
fn claim_member_name(
    link_id: &str,
    raw: &str,
    owners: &mut HashMap<String, String>,
) -> Result<String> {
    let sanitized = unreserved_member_name(link_id, raw, sanitize_python_module_name);
    claim_sanitized_name(owners, &sanitized, "mock", &format!("{link_id}/{raw}"))?;
    Ok(sanitized)
}

/// Registers `schema_key` (deduping onto the production capnp file) and
/// emits its `@lru_cache` loader once per output file.
fn register_with_loader(
    generator: &mut PythonGenerator,
    builder: &mut PythonCodeBuilder,
    emitted_loaders: &mut HashSet<String>,
    schema_key: &str,
    format: &MessageFormat,
) -> Result<PythonSchemaInfo> {
    let info = generator.register_schema(schema_key, format)?;
    emit_capnp_preamble(builder);
    if emitted_loaders.insert(info.file_stem.clone()) {
        emit_capnp_loader_fn(builder, &info);
    }
    Ok(info)
}

/// A `def <fn_name>(value: <value_type>) -> bytes` serializer over an
/// existing dataclass, registered on `schema_key` (dedupes onto the
/// production schema file).
pub(super) fn emit_value_serializer(
    generator: &mut PythonGenerator,
    builder: &mut PythonCodeBuilder,
    emitted_loaders: &mut HashSet<String>,
    fn_name: &str,
    schema_key: &str,
    format: &MessageFormat,
    value_type: &str,
) -> Result<()> {
    let info = register_with_loader(generator, builder, emitted_loaders, schema_key, format)?;
    builder.block(
        &format!("def {fn_name}(value: {value_type}) -> bytes:"),
        |builder| {
            serialization::emit_new_capnp_message(builder, &info, format, "value");
            builder.line("return capnp_msg.to_bytes()");
        },
    );
    builder.blank_line();
    Ok(())
}

/// A `def <fn_name>(payload: bytes) -> <struct_prefix>` deserializer
/// constructing `<struct_prefix>(…)`. `struct_prefix` may be a dotted
/// `_alias.Class` reference into a production module: the nested-companion
/// references the emitter derives (`{struct_prefix}{CamelField}`) then
/// resolve to that module's own nested dataclass names.
pub(super) fn emit_value_deserializer(
    generator: &mut PythonGenerator,
    builder: &mut PythonCodeBuilder,
    emitted_loaders: &mut HashSet<String>,
    fn_name: &str,
    schema_key: &str,
    format: &MessageFormat,
    struct_prefix: &str,
) -> Result<()> {
    let info = register_with_loader(generator, builder, emitted_loaders, schema_key, format)?;
    deserialization::build_deserialize_fn(builder, &info, format, struct_prefix, fn_name);
    builder.blank_line();
    Ok(())
}

/// A locally-defined dataclass (plus nested companions) and its deserializer,
/// for directions where production defines no consumer dataclass (topics the
/// node emits: the producer side only serializes).
pub(super) fn emit_local_message_with_deserializer(
    generator: &mut PythonGenerator,
    builder: &mut PythonCodeBuilder,
    emitted_loaders: &mut HashSet<String>,
    schema_key: &str,
    format: &MessageFormat,
    class_name: &str,
    fn_name: &str,
) -> Result<()> {
    let info = register_with_loader(generator, builder, emitted_loaders, schema_key, format)?;
    emit_format_as_dataclass(builder, class_name, format)?;
    deserialization::build_deserialize_fn(builder, &info, format, class_name, fn_name);
    builder.blank_line();
    Ok(())
}

/// One per-interface member of a link mock.
struct MockMember {
    /// The sanitized attribute name on `Mock`.
    attr: String,
    /// The `await <Class>._declare(...)`-style construction statement placed
    /// in `Mock.start`, binding a local named `attr`.
    construct: String,
    /// `self.<attr>._stop()` for action members (disarm before drop).
    action_stop: Option<String>,
    /// `await self.<attr>._close()` for service members (pump teardown).
    service_close: Option<String>,
}

/// Emits the shared `Mock` aggregate class from its member list.
fn emit_mock_class<S: AsRef<str>>(
    builder: &mut PythonCodeBuilder,
    doc: &str,
    start_doc: &str,
    stop_doc: &str,
    start_params: &str,
    start_prologue: &[S],
    members: &[MockMember],
) {
    builder.block("class Mock:", |builder| {
        builder.docstring(doc);
        builder.blank_line();

        let mut init_params = vec!["self".to_string(), "session".to_string()];
        init_params.extend(members.iter().map(|member| member.attr.clone()));
        builder.block(
            &format!("def __init__({}) -> None:", init_params.join(", ")),
            |builder| {
                builder.lines(["self._session = session", "self._stopped = False"]);
                builder.lines(
                    members
                        .iter()
                        .map(|member| format!("self.{attr} = {attr}", attr = member.attr)),
                );
            },
        );
        builder.blank_line();

        builder.line("@classmethod");
        builder.block(
            &format!("async def start({start_params}) -> \"Mock\":"),
            |builder| {
                builder.docstring(start_doc);
                builder.lines(start_prologue);
                builder.line("session = await router.connect()");
                builder.lines(members.iter().map(|member| &member.construct));
                let mut construct_args = vec!["session".to_string()];
                construct_args.extend(members.iter().map(|member| member.attr.clone()));
                builder.line(&format!("return cls({})", construct_args.join(", ")));
            },
        );
        builder.blank_line();

        builder.block("async def stop(self) -> None:", |builder| {
            builder.docstring(stop_doc);
            builder.block("if self._stopped:", |builder| builder.line("return"));
            builder.line("self._stopped = True");
            // Rust ordering: live action goals are disarmed first, then
            // everything drops. Python adds the service pump teardown (no Drop
            // hook exists), and CPython refcounting releases the declarations
            // and the session.
            builder.lines(
                members
                    .iter()
                    .filter_map(|member| member.action_stop.as_ref()),
            );
            builder.lines(
                members
                    .iter()
                    .filter_map(|member| member.service_close.as_ref()),
            );
            builder.lines(
                members
                    .iter()
                    .map(|member| format!("self.{} = None", member.attr)),
            );
            builder.line("self._session = None");
        });
    });
    builder.blank_line();
}

// ---------------------------------------------------------------------------
// deps
// ---------------------------------------------------------------------------

/// Where the mock of a dependency slot serves: its instance itself, or an
/// endpoint of it for a contract.
struct MockAddress {
    target: String,
    at_an_endpoint: bool,
}

impl MockAddress {
    fn of(target: &TargetSpec) -> Self {
        Self {
            target: target_python_expr(target),
            at_an_endpoint: target.is_at_an_endpoint(),
        }
    }

    /// The parameters after `cls` of the function that opens a member, which
    /// `Mock.start` passes in the same order.
    fn member_params(&self) -> &'static str {
        if self.at_an_endpoint {
            "session, instance_id, endpoint"
        } else {
            "session, instance_id"
        }
    }

    /// What the services and actions of the mock are served as.
    fn served(&self) -> String {
        if self.at_an_endpoint {
            format!("{}.at(endpoint)", self.target)
        } else {
            self.target.clone()
        }
    }

    /// Emits the functions that give the wire identity of a mock.
    fn emit_accessors(&self, builder: &mut PythonCodeBuilder) {
        builder.py(r#"
def producer_ref() -> peppylib.ProducerRef:
    """The default mock's wire identity, as the harness seeds it."""
    return producer_ref_for(MOCK_INSTANCE_ID)
"#);
        builder.blank_line();
        if self.at_an_endpoint {
            builder.py(r#"
def producer_ref_for(target: str) -> peppylib.ProducerRef:
    """`producer_ref` of the mock that `Mock.start` starts for `target`."""
    instance_id, endpoint = peppylib.testing.mock_address(target, MOCK_SLOT)
    return peppylib.ProducerRef(MOCK_CORE_NODE, instance_id, endpoint)
"#);
        } else {
            builder.py(r#"
def producer_ref_for(instance_id: str) -> peppylib.ProducerRef:
    """`producer_ref` under an explicit instance id (multi-instance slots)."""
    return peppylib.ProducerRef(MOCK_CORE_NODE, instance_id)
"#);
        }
        builder.blank_line();
    }

    fn start(&self) -> MockStart {
        if self.at_an_endpoint {
            return MockStart {
                doc: "Connects a dedicated session and declares every interface of this \
                      dependency now (publishers, queryables, action engines). `target` names \
                      the mock as a launcher writes the target of a link: \
                      `<instance_id>/<slot>/<endpoint>` for a named endpoint, \
                      `<instance_id>/<slot>`, or `<instance_id>` for the slot `MOCK_SLOT`; \
                      `None` is `MOCK_INSTANCE_ID`. Mocks of one instance are its endpoints.",
                params: "cls, router: peppylib.testing.EphemeralRouter, target: Optional[str] = None",
                prologue: &[
                    "if target is None:",
                    "    target = MOCK_INSTANCE_ID",
                    "instance_id, endpoint = peppylib.testing.mock_address(target, MOCK_SLOT)",
                ],
            };
        }
        MockStart {
            doc: "Connects a dedicated session and declares every interface of this dependency \
                  now (publishers, queryables, action engines), under `MOCK_INSTANCE_ID` unless \
                  an explicit instance id is given (multi-instance slots).",
            params: "cls, router: peppylib.testing.EphemeralRouter, instance_id: Optional[str] = None",
            prologue: &[
                "if instance_id is None:",
                "    instance_id = MOCK_INSTANCE_ID",
            ],
        }
    }
}

/// How `Mock.start` takes the name of a mock and reads it.
struct MockStart {
    doc: &'static str,
    params: &'static str,
    prologue: &'static [&'static str],
}

fn render_dep_link(
    generator: &mut PythonGenerator,
    link_id: &str,
    spec: &DepLinkSpec,
) -> Result<String> {
    let mut builder = PythonCodeBuilder::new();
    builder.add_import("import peppylib");
    builder.add_import("import peppylib.testing");
    builder.add_import("from typing import Optional");
    let mut loaders = HashSet::new();
    let mut owners = reserved_member_owners();
    let address = MockAddress::of(&spec.target);
    let default_instance = mock_instance_id(link_id);

    builder.lines([
        format!("LINK_ID = {link_id:?}"),
        format!("MOCK_CORE_NODE = {MOCK_CORE_NODE:?}"),
        format!("MOCK_INSTANCE_ID = {default_instance:?}"),
    ]);
    if address.at_an_endpoint {
        builder.lines([
            "#: The implementation slot of a mock whose target names none.".to_string(),
            format!("MOCK_SLOT = {MOCK_SLOT:?}"),
        ]);
    }
    builder.blank_line();
    address.emit_accessors(&mut builder);

    let mut members: Vec<MockMember> = Vec::new();
    for topic in &spec.topics {
        let member = dep_member_name(link_id, &topic.module_link, &topic.name);
        let attr = claim_member_name(link_id, &member, &mut owners)?;
        members.push(render_dep_topic(
            generator,
            &mut builder,
            &mut loaders,
            topic,
            &address,
            attr,
        )?);
    }
    for service in &spec.services {
        let member = dep_member_name(link_id, &service.module_link, &service.name);
        let attr = claim_member_name(link_id, &member, &mut owners)?;
        members.push(render_dep_service(
            generator,
            &mut builder,
            &mut loaders,
            &spec.producer_name,
            service,
            &address,
            attr,
        )?);
    }
    for action in &spec.actions {
        let member = dep_member_name(link_id, &action.module_link, &action.name);
        let attr = claim_member_name(link_id, &member, &mut owners)?;
        members.push(render_dep_action(
            generator,
            &mut builder,
            &mut loaders,
            &spec.producer_name,
            action,
            &address,
            attr,
        )?);
    }
    if let Some(commands) = &spec.commands {
        render_device(
            generator,
            &mut builder,
            &mut loaders,
            link_id,
            commands,
            &mut owners,
            &mut members,
        )?;
    }

    let doc = format!(
        "Mock producer for the `{link_id}` dependency slot: plays the dependency over \
         the real wire under the identity the harness seeds into the slot's bound set. \
         One messaging session per mock, so `stop()` is a whole-producer loss."
    );
    let start = address.start();
    emit_mock_class(
        &mut builder,
        &doc,
        start.doc,
        "Simulates this producer dying mid-flight, deterministically: live action \
         goals are disarmed (their eventual release emits no clean close), then every \
         declaration and the session are released, dropping the liveliness tokens \
         consumers latch on.",
        start.params,
        start.prologue,
        &members,
    );

    let module_doc =
        format!("Mock producer for the `{link_id}` dependency slot (generated; see `Mock`).");
    Ok(format!("\"\"\"{module_doc}\"\"\"\n\n{}", builder.build()))
}

/// Makes the mock of a contract slot with consumer-emitted topics a device:
/// its `device`, a subscription to each command that the node sends, and a
/// publisher class for each command that the node reads, which the test
/// declares for a mocked writer.
fn render_device(
    generator: &mut PythonGenerator,
    builder: &mut PythonCodeBuilder,
    loaders: &mut HashSet<String>,
    link_id: &str,
    spec: &CommandsSpec,
    owners: &mut HashMap<String, String>,
    members: &mut Vec<MockMember>,
) -> Result<()> {
    members.push(MockMember {
        attr: "device".to_string(),
        construct: format!(
            "device = await peppylib.testing.HarnessDevice.mock(session, \
             peppylib.ProducerRef(MOCK_CORE_NODE, instance_id, endpoint), {:?}, {:?})",
            spec.contract_name, spec.contract_tag
        ),
        action_stop: Some("self.device.stop()".to_string()),
        service_close: None,
    });
    let mut read_attrs: HashMap<&str, String> = HashMap::new();
    for topic in &spec.read {
        let attr = claim_member_name(link_id, &topic.name, owners)?;
        let production = production_module_path("consumed_topics", &[link_id, topic.name.as_str()]);
        let alias = format!("_{attr}");
        builder.add_import(&production_import_line(&production, &alias));
        let camel = to_camel_case(&attr);
        builder.line(&format!("{camel}Message = {alias}.Message"));
        builder.blank_line();
        emit_command_publisher(
            generator,
            builder,
            loaders,
            &CommandPublisher {
                class: format!("{camel}Publisher"),
                serialize_fn: format!("_serialize_{attr}_message"),
                message: format!("{alias}.Message"),
                schema_key: consumer_schema_key(link_id, topic),
                topic,
            },
        )?;
        read_attrs.insert(&topic.name, attr);
    }
    for topic in spec.written.iter().flat_map(|written| &written.topics) {
        let read_attr = read_attrs.get(topic.name.as_str());
        let attr = match read_attr {
            Some(attr) => attr.clone(),
            None => claim_member_name(link_id, &topic.name, owners)?,
        };
        members.push(render_command_subscription(
            generator,
            builder,
            loaders,
            link_id,
            topic,
            attr,
            read_attr.is_some(),
        )?);
    }
    Ok(())
}

/// The subscription of a mocked device to one command that the node sends.
/// `message_defined` when the publisher of the same command already brought its
/// message class.
fn render_command_subscription(
    generator: &mut PythonGenerator,
    builder: &mut PythonCodeBuilder,
    loaders: &mut HashSet<String>,
    link_id: &str,
    topic: &CommandTopic,
    attr: String,
    message_defined: bool,
) -> Result<MockMember> {
    let topic_name = topic.name.as_str();
    let camel = to_camel_case(&attr);
    let message_class = format!("{camel}Message");
    let deserialize_fn = format!("_deserialize_{attr}_message");
    let schema_key = consumer_schema_key(link_id, topic);
    if message_defined {
        emit_value_deserializer(
            generator,
            builder,
            loaders,
            &deserialize_fn,
            &schema_key,
            &topic.message_format,
            &format!("_{attr}.Message"),
        )?;
    } else {
        emit_local_message_with_deserializer(
            generator,
            builder,
            loaders,
            &schema_key,
            &topic.message_format,
            &message_class,
            &deserialize_fn,
        )?;
    }
    builder.add_import("from typing import Optional, Tuple");

    let qos = qos_profile_python(&topic.qos_profile);
    builder.block(&format!("class {camel}Subscription:"), |builder| {
        builder.multiline_docstring(
            &format!("Every command that the node sends to this mock on `{topic_name}`."),
            [
                "It keeps the newest commands the test has not read, up to the queue size of",
                "the topic's QoS tier, and its unread commands never hold up the other",
                "messages to the mock's session.",
            ],
        );
        builder.blank_line();
        builder.py(r"
def __init__(self, inner) -> None:
    self._inner = inner
");
        builder.blank_line();
        builder.line("@classmethod");
        builder.block("async def _open(cls, device):", |builder| {
            builder.line(&format!(
                "return cls(await device.commands({topic_name:?}, {qos}))"
            ));
        });
        builder.blank_line();
        builder.block(
            &format!("async def next(self) -> Optional[Tuple[int, {message_class}]]:"),
            |builder| {
                builder.docstring(
                    "Awaits the node's next command, with the turn that it was sent under: \
                     `device.turn()` is the one that the mock takes commands of now. `None` \
                     once the mock's session closes.",
                );
                builder.py(r"
item = await self._inner.on_next_message()
if item is None:
    return None
turn, message = item
");
                builder.line(&format!("return turn, {deserialize_fn}(message.payload)"));
            },
        );
    });
    builder.blank_line();

    Ok(MockMember {
        construct: format!("{attr} = await {camel}Subscription._open(device)"),
        attr,
        action_stop: None,
        service_close: None,
    })
}

/// The names of a generated publisher of one command, and what it serializes.
pub(super) struct CommandPublisher<'a> {
    pub class: String,
    pub serialize_fn: String,
    /// The message class in scope.
    pub message: String,
    pub schema_key: String,
    pub topic: &'a CommandTopic,
}

/// The typed publisher of a command that a mocked writer sends.
pub(super) fn emit_command_publisher(
    generator: &mut PythonGenerator,
    builder: &mut PythonCodeBuilder,
    loaders: &mut HashSet<String>,
    publisher: &CommandPublisher<'_>,
) -> Result<()> {
    let CommandPublisher {
        class,
        serialize_fn,
        message,
        schema_key,
        topic,
    } = publisher;
    emit_value_serializer(
        generator,
        builder,
        loaders,
        serialize_fn,
        schema_key,
        &topic.message_format,
        message,
    )?;
    let topic_name = topic.name.as_str();
    let qos = qos_profile_python(&topic.qos_profile);
    builder.block(&format!("class {class}:"), |builder| {
        builder.docstring(&format!(
            "The commands of one mocked writer on `{topic_name}`."
        ));
        builder.blank_line();
        builder.py(r"
def __init__(self, core) -> None:
    self._core = core
");
        builder.blank_line();
        builder.line("@classmethod");
        builder.block(
            &format!("async def declare(cls, writer: peppylib.testing.MockWriter) -> \"{class}\":"),
            |builder| {
                builder.docstring(
                    "Declares the publisher of `writer`, which `HarnessDevice.writer_as` links \
                     to the device.",
                );
                builder.line(&format!(
                    "return cls(await writer.publisher({topic_name:?}, {qos}))"
                ));
            },
        );
        builder.blank_line();
        builder.block(
            &format!("async def publish(self, message: {message}) -> None:"),
            |builder| {
                builder.docstring(
                    "Publishes one command under the turn that the writer has now, or under \
                     none while it has none. The first publish waits for the subscription of \
                     the device.",
                );
                builder.line(&format!(
                    "await self._core.publish({serialize_fn}(message))"
                ));
            },
        );
        builder.blank_line();
        builder.block(
            &format!("async def publish_in_turn(self, turn: int, message: {message}) -> None:"),
            |builder| {
                builder.docstring(
                    "Publishes one command under `turn`, which may have ended: a late command \
                     that the device must drop.",
                );
                builder.line(&format!(
                    "await self._core.publish_in_turn(turn, {serialize_fn}(message))"
                ));
            },
        );
    });
    builder.blank_line();
    Ok(())
}

fn render_dep_topic(
    generator: &mut PythonGenerator,
    builder: &mut PythonCodeBuilder,
    loaders: &mut HashSet<String>,
    spec: &DepTopicSpec,
    address: &MockAddress,
    attr: String,
) -> Result<MockMember> {
    let topic_name = spec.name.as_str();
    let mut declare_args = vec![
        "session,".to_string(),
        "MOCK_CORE_NODE,".to_string(),
        "instance_id,".to_string(),
        format!("{},", address.target),
        format!("{topic_name:?},"),
        "peppylib.QoSProfile.Standard,".to_string(),
        format!("retention={},", retention_python(spec.retention)),
    ];
    if address.at_an_endpoint {
        declare_args.push("link_id=endpoint.to_wire_segment(),".to_string());
    }
    // `module_link` is the slot's consumer-side link_id, the same value
    // `add_consumed_topic` keys the schema on. The mock must pass exactly what
    // the consumer passes so both resolve one per-slot capnp file (and the
    // `register_schema` mismatch guard sees identical text, not a collision).
    let schema_key =
        crate::generator::naming::consumed_topic_schema_key(&spec.module_link, topic_name);
    emit_publisher_member(
        generator,
        builder,
        loaders,
        attr,
        &PublisherVeneer {
            production: production_module_path(
                "consumed_topics",
                &[spec.module_link.as_str(), topic_name],
            ),
            schema_key,
            format: &spec.format,
            class_doc: format!(
                "Typed mock publisher for the consumed topic `{topic_name}`: publishes over \
                 the real wire as this mock's identity; the first publish waits for the node's \
                 subscription to match (no sleeps), and no subscriber within the readiness \
                 timeout is a loud error."
            ),
            declare_params: address.member_params(),
            declare_call: "core = await peppylib.testing.TestTopicPublisher.declare(",
            declare_args,
            publish_doc: "Publishes one typed message; lazily waits for the node's subscription \
                          before the first delivery.",
            wait_doc: "Waits until the node's subscription for this topic is visible; returns \
                       whether it matched within `timeout`.",
        },
    )
}

/// What differs between the publisher members of the dependency, pairing
/// peer and observed source mocks. Every text is emitted verbatim.
struct PublisherVeneer<'a> {
    /// Dotted path of the production module whose `Message` is published.
    production: String,
    /// The production schema key the serializer registers on.
    schema_key: String,
    format: &'a MessageFormat,
    class_doc: String,
    /// The parameters of `_declare` after `cls`, which `Mock.start` passes
    /// in the same order.
    declare_params: &'static str,
    /// The opening line of the `peppylib.testing.TestTopicPublisher` call.
    declare_call: &'static str,
    declare_args: Vec<String>,
    publish_doc: &'static str,
    wait_doc: &'static str,
}

/// Emits a typed publisher member over `peppylib.testing.TestTopicPublisher`:
/// the serializer on the production schema key, the re-exported production
/// `Message`, and the `<Camel>Publisher` class `Mock.start` declares.
fn emit_publisher_member(
    generator: &mut PythonGenerator,
    builder: &mut PythonCodeBuilder,
    loaders: &mut HashSet<String>,
    attr: String,
    veneer: &PublisherVeneer<'_>,
) -> Result<MockMember> {
    let alias = format!("_{attr}");
    builder.add_import(&production_import_line(&veneer.production, &alias));
    let camel = to_camel_case(&attr);
    let serialize_fn = format!("_serialize_{attr}_message");
    emit_value_serializer(
        generator,
        builder,
        loaders,
        &serialize_fn,
        &veneer.schema_key,
        veneer.format,
        &format!("{alias}.Message"),
    )?;

    // Re-export the production message dataclass under a member-prefixed name
    // (one flat file per link; the Rust veneer re-exports per sub-module).
    builder.line(&format!("{camel}Message = {alias}.Message"));
    builder.blank_line();

    let declare_params = veneer.declare_params;
    let declare_args: Vec<&str> = veneer.declare_args.iter().map(String::as_str).collect();
    builder.block(&format!("class {camel}Publisher:"), |builder| {
        builder.docstring(&veneer.class_doc);
        builder.blank_line();
        builder.py(r"
def __init__(self, core) -> None:
    self._core = core
");
        builder.blank_line();
        builder.line("@classmethod");
        builder.block(
            &format!("async def _declare(cls, {declare_params}):"),
            |builder| {
                builder.call(veneer.declare_call, &declare_args, ")");
                builder.line("return cls(core)");
            },
        );
        builder.blank_line();
        builder.block(
            &format!("async def publish(self, message: {alias}.Message) -> None:"),
            |builder| {
                builder.docstring(veneer.publish_doc);
                builder.line(&format!(
                    "await self._core.publish({serialize_fn}(message))"
                ));
            },
        );
        builder.blank_line();
        builder.block(
            "async def wait_for_subscriber(self, timeout: float) -> bool:",
            |builder| {
                builder.docstring(veneer.wait_doc);
                builder.line("return await self._core.wait_for_subscriber(timeout)");
            },
        );
    });
    builder.blank_line();

    Ok(MockMember {
        construct: format!("{attr} = await {camel}Publisher._declare({declare_params})"),
        attr,
        action_stop: None,
        service_close: None,
    })
}

/// Re-exports the `FailureKind` and `Failure` of the production module
/// `alias` under the member's `camel` prefix, beside its message types.
fn emit_failure_aliases(builder: &mut PythonCodeBuilder, camel: &str, alias: &str) {
    builder.line(&format!("{camel}FailureKind = {alias}.FailureKind"));
    builder.line(&format!("{camel}Failure = {alias}.Failure"));
    builder.blank_line();
}

fn render_dep_service(
    generator: &mut PythonGenerator,
    builder: &mut PythonCodeBuilder,
    loaders: &mut HashSet<String>,
    producer_name: &str,
    spec: &DepServiceSpec,
    address: &MockAddress,
    attr: String,
) -> Result<MockMember> {
    let service_name = spec.name.as_str();
    let params = address.member_params();
    let production = production_module_path(
        "consumed_services",
        &[spec.module_link.as_str(), service_name],
    );
    let alias = format!("_{attr}");
    builder.add_import(&production_import_line(&production, &alias));
    let camel = to_camel_case(&attr);
    let request_key =
        crate::generator::naming::consumed_service_request_schema_key(producer_name, service_name);
    let response_key =
        crate::generator::naming::consumed_service_response_schema_key(producer_name, service_name);
    let deserialize_fn = format!("_deserialize_{attr}_request");
    let serialize_fn = format!("_serialize_{attr}_response");
    emit_failure_aliases(builder, &camel, &alias);

    if let Some(format) = &spec.request {
        emit_value_deserializer(
            generator,
            builder,
            loaders,
            &deserialize_fn,
            &request_key,
            format,
            &format!("{alias}.Request"),
        )?;
        builder.line(&format!("{camel}Request = {alias}.Request"));
        builder.blank_line();
    }
    if let Some(format) = &spec.response {
        emit_value_serializer(
            generator,
            builder,
            loaders,
            &serialize_fn,
            &response_key,
            format,
            &format!("{alias}.ResponseData"),
        )?;
        builder.line(&format!("{camel}ResponseData = {alias}.ResponseData"));
        builder.blank_line();
    }

    // A response-less service takes no `response` parameter at all, so the
    // parameter list is spliced rather than each signature written twice.
    let (response_arg, response_payload) = if spec.response.is_some() {
        (
            format!(", response: {alias}.ResponseData"),
            format!("{serialize_fn}(response)"),
        )
    } else {
        (String::new(), "b\"\"".to_string())
    };

    // Responder first, so the Service annotations referencing it resolve at
    // definition time.
    builder.block(&format!("class {camel}Responder:"), |builder| {
        builder.docstring("Answers exactly one parked request; consumed by use.");
        builder.blank_line();
        builder.py(r"
def __init__(self, inner) -> None:
    self._inner = inner
");
        builder.blank_line();
        builder.block(
            &format!("async def respond(self{response_arg}) -> None:"),
            |builder| {
                builder.docstring("Sends the typed response for the parked request.");
                builder.line(&format!("await self._inner.respond({response_payload})"));
            },
        );
        builder.blank_line();
        builder.block(
            &format!(
                "async def respond_failure(self, kind: {alias}.FailureKind, message: str) -> None:"
            ),
            |builder| {
                builder.multiline_docstring(
                    "Answers the parked request with an error reply.",
                    [
                        "A failure kind that this member declares and a message: raises",
                        "ValueError for any other kind.",
                    ],
                );
                builder.line(&format!("failure = {alias}.Failure(kind, message)"));
                builder
                    .line("await self._inner.respond_failure(failure.kind.value, failure.message)");
            },
        );
    });
    builder.blank_line();

    if spec.request.is_some() {
        builder.add_import("from typing import Tuple");
        builder.add_import("from typing import List");
    }
    builder.block(&format!("class {camel}Service:"), |builder| {
        builder.docstring(&format!(
            "Typed mock server for the consumed service `{service_name}`: a background \
             pump captures every request; scripted responses serve automatically, unscripted \
             requests park for `next_request`."
        ));
        builder.blank_line();
        builder.py(r"
def __init__(self, core) -> None:
    self._core = core
");
        builder.blank_line();
        builder.line("@classmethod");
        builder.block(&format!("async def _listen(cls, {params}):"), |builder| {
            builder.call(
                "core = await peppylib.testing.MockServiceCore.listen(",
                &[
                    "session,",
                    "MOCK_CORE_NODE,",
                    "instance_id,",
                    &format!("{},", address.served()),
                    &format!("{service_name:?},"),
                ],
                ")",
            );
            builder.line("return cls(core)");
        });
        builder.blank_line();

        // With a request body the parked request is handed over decoded, so
        // `next_request` yields a pair; without one there is nothing to decode
        // and it yields the responder alone.
        if spec.request.is_some() {
            builder.block(
                &format!(
                    "async def next_request(self, timeout: float) -> Tuple[{alias}.Request, {camel}Responder]:"
                ),
                |builder| {
                    builder.docstring(
                        "The next unscripted request, decoded, with the responder the test must \
                         use to answer it. Errors after `timeout`.",
                    );
                    builder.line("context, responder = await self._core.next_request(timeout)");
                    builder.line(&format!("request = {deserialize_fn}(context.payload)"));
                    builder.line(&format!("return request, {camel}Responder(responder)"));
                },
            );
        } else {
            builder.block(
                &format!("async def next_request(self, timeout: float) -> {camel}Responder:"),
                |builder| {
                    builder.docstring(
                        "Parks until the node's next unscripted call, returning the responder \
                         the test must use to answer it. Errors after `timeout`.",
                    );
                    builder.line("_context, responder = await self._core.next_request(timeout)");
                    builder.line(&format!("return {camel}Responder(responder)"));
                },
            );
        }
        builder.blank_line();

        builder.block(
            &format!("def enqueue_response(self{response_arg}) -> None:"),
            |builder| {
                builder.docstring(
                    "Enqueues one response to be served automatically to the next inbound \
                     request (FIFO across repeated calls); only unscripted requests park for \
                     `next_request`.",
                );
                builder.line(&format!("self._core.enqueue_response({response_payload})"));
            },
        );
        builder.blank_line();

        // Same split: capture reads back decoded requests when there is a body
        // to decode, and degrades to a bare count when there is not.
        if spec.request.is_some() {
            builder.block(
                &format!("def captured(self) -> List[{alias}.Request]:"),
                |builder| {
                    builder.docstring(
                        "Every request received so far (scripted and manual alike), decoded, \
                         in arrival order.",
                    );
                    builder.call(
                        "return [",
                        &[
                            &format!("{deserialize_fn}(captured.payload)"),
                            "for captured in self._core.captured()",
                        ],
                        "]",
                    );
                },
            );
        } else {
            builder.block("def captured_count(self) -> int:", |builder| {
                builder.docstring("How many calls the node has made so far.");
                builder.line("return len(self._core.captured())");
            });
        }
        builder.blank_line();

        builder.block("async def _close(self) -> None:", |builder| {
            builder.line("await self._core.close()");
        });
    });
    builder.blank_line();

    Ok(MockMember {
        construct: format!("{attr} = await {camel}Service._listen({params})"),
        action_stop: None,
        service_close: Some(format!("await self.{attr}._close()")),
        attr,
    })
}

fn render_dep_action(
    generator: &mut PythonGenerator,
    builder: &mut PythonCodeBuilder,
    loaders: &mut HashSet<String>,
    producer_name: &str,
    spec: &DepActionSpec,
    address: &MockAddress,
    attr: String,
) -> Result<MockMember> {
    let action_name = spec.name.as_str();
    let params = address.member_params();
    let production = production_module_path(
        "consumed_actions",
        &[spec.module_link.as_str(), action_name],
    );
    let alias = format!("_{attr}");
    builder.add_import(&production_import_line(&production, &alias));
    let camel = to_camel_case(&attr);
    let keys = crate::generator::naming::consumed_action_schema_keys(producer_name, action_name);
    let has_feedback = spec.messages.feedback.is_some();

    let deserialize_request_fn = format!("_deserialize_{attr}_goal_request");
    let serialize_response_fn = format!("_serialize_{attr}_goal_response");
    let serialize_feedback_fn = format!("_serialize_{attr}_feedback");
    let serialize_result_fn = format!("_serialize_{attr}_result");
    emit_failure_aliases(builder, &camel, &alias);

    if let Some(format) = &spec.messages.goal_request {
        emit_value_deserializer(
            generator,
            builder,
            loaders,
            &deserialize_request_fn,
            &keys.goal_request,
            format,
            &format!("{alias}.GoalRequest"),
        )?;
        builder.line(&format!("{camel}GoalRequest = {alias}.GoalRequest"));
        builder.blank_line();
    }
    if let Some(format) = &spec.messages.goal_response {
        emit_value_serializer(
            generator,
            builder,
            loaders,
            &serialize_response_fn,
            &keys.goal_response,
            format,
            &format!("{alias}.GoalResponseData"),
        )?;
        builder.line(&format!(
            "{camel}GoalResponseData = {alias}.GoalResponseData"
        ));
        builder.blank_line();
    }
    if let Some(format) = &spec.messages.feedback {
        emit_value_serializer(
            generator,
            builder,
            loaders,
            &serialize_feedback_fn,
            &keys.feedback,
            format,
            &format!("{alias}.FeedbackMessage"),
        )?;
        builder.line(&format!("{camel}FeedbackMessage = {alias}.FeedbackMessage"));
        builder.blank_line();
    }
    if let Some(format) = &spec.messages.result_response {
        emit_value_serializer(
            generator,
            builder,
            loaders,
            &serialize_result_fn,
            &keys.result_response,
            format,
            &format!("{alias}.ResultResponseData"),
        )?;
        builder.line(&format!(
            "{camel}ResultResponseData = {alias}.ResultResponseData"
        ));
        builder.blank_line();
    }

    // A result-less action takes no `result` parameter at all, so the
    // parameter list is spliced rather than each signature written twice.
    let (complete_arg, complete_payload) = if spec.messages.result_response.is_some() {
        (
            format!(", result: {alias}.ResultResponseData"),
            format!("{serialize_result_fn}(result)"),
        )
    } else {
        (String::new(), "b\"\"".to_string())
    };

    // ActiveGoal first, then PendingGoal, then Action: annotations resolve at
    // definition time without forward references.
    builder.block(&format!("class {camel}ActiveGoal:"), |builder| {
        builder.docstring("An accepted goal: drives feedback and terminal completion.");
        builder.blank_line();
        builder.py(r"
def __init__(self, context) -> None:
    self._context = context
");
        builder.blank_line();
        if has_feedback {
            builder.block(
                &format!(
                    "async def publish_feedback(self, feedback: {alias}.FeedbackMessage) -> None:"
                ),
                |builder| {
                    builder.docstring("Publishes one typed feedback message for this goal.");
                    builder.line(&format!(
                        "await self._context.publish_feedback({serialize_feedback_fn}(feedback))"
                    ));
                },
            );
            builder.blank_line();
        }
        builder.block("async def cancel_signal(self) -> None:", |builder| {
            builder.docstring(
                "Waits for the cancel signal of this goal: a cancel request of the node, or the end of the node.",
            );
            builder.line("await self._context.cancel_signal()");
        });
        builder.blank_line();
        builder.block("def is_cancelled(self) -> bool:", |builder| {
            builder.docstring("Whether this goal received its cancel signal.");
            builder.line("return self._context.is_cancelled()");
        });
        builder.blank_line();
        builder.add_import("from typing import Literal");
        builder.block(
            "def cancel_cause(self) -> Literal[\"caller\", \"sender_gone\", \"endpoint_withdrawn\"] | None:",
            |builder| {
                builder.docstring("Why this goal received its cancel signal; None before it did.");
                builder.line("return self._context.cancel_cause");
            },
        );
        builder.blank_line();
        builder.block("def cancel_reason(self) -> str | None:", |builder| {
            builder.docstring(
                "The reason that the cause of the cancel signal gives, for complete_cancelled; None before the goal received its cancel signal.",
            );
            builder.line("return self._context.cancel_reason");
        });
        builder.blank_line();
        builder.block(
            &format!("async def complete(self{complete_arg}) -> None:"),
            |builder| {
                builder.docstring("Ends the goal with the status completed: a success.");
                builder.line(&format!("await self._context.complete({complete_payload})"));
            },
        );
        builder.blank_line();
        builder.block(
            &format!("async def fail(self, kind: {alias}.FailureKind, message: str) -> None:"),
            |builder| {
                builder.docstring(
                    "Ends the goal with the status failed: a failure kind that this member declares, a message, and no result.",
                );
                builder.line(&format!("failure = {alias}.Failure(kind, message)"));
                builder.line("await self._context.fail(failure.kind.value, failure.message)");
            },
        );
        builder.blank_line();
        builder.block(
            &format!("async def complete_cancelled(self, reason: str{complete_arg}) -> None:"),
            |builder| {
                builder.docstring("Ends the goal with the status cancelled, for `reason`.");
                builder.line(&format!(
                    "await self._context.complete_cancelled(reason, {complete_payload})"
                ));
            },
        );
        builder.blank_line();
    });
    builder.blank_line();

    builder.block(&format!("class {camel}PendingGoal:"), |builder| {
        builder.docstring("A goal received by the mock, awaiting accept/refuse.");
        builder.blank_line();
        if spec.messages.goal_request.is_some() {
            builder.py(r"
def __init__(self, pending, request) -> None:
    self._pending = pending
    #: The decoded goal request.
    self.request = request
");
        } else {
            builder.py(r"
def __init__(self, pending) -> None:
    self._pending = pending
");
        }
        builder.blank_line();
        builder.py(r#"
@property
def goal_id(self) -> str:
    """The client-generated correlation id for this goal."""
    return self._pending.goal_id
"#);
        builder.blank_line();
        let (accept_param, accept_payload) = if spec.messages.goal_response.is_some() {
            (
                format!(", response: {alias}.GoalResponseData"),
                format!("{serialize_response_fn}(response)"),
            )
        } else {
            (String::new(), "b\"\"".to_string())
        };
        builder.block(
            &format!("async def accept(self{accept_param}) -> {camel}ActiveGoal:"),
            |builder| {
                builder.docstring(
                    "Accepts the goal; the returned handle drives feedback and completion.",
                );
                builder.line(&format!(
                    "context = await self._pending.accept({accept_payload})"
                ));
                builder.line(&format!("return {camel}ActiveGoal(context)"));
            },
        );
        builder.blank_line();
        builder.block(
            &format!("async def refuse(self, kind: {alias}.FailureKind, message: str) -> None:"),
            |builder| {
                builder.multiline_docstring(
                    "Refuses the goal with a failure kind that this member declares and a message.",
                    ["Raises ValueError for any other kind. A refusal carries no goal response."],
                );
                builder.line(&format!("failure = {alias}.Failure(kind, message)"));
                builder.line("await self._pending.refuse(failure.kind.value, failure.message)");
            },
        );
    });
    builder.blank_line();

    builder.block(&format!("class {camel}Action:"), |builder| {
        builder.docstring(&format!(
            "Typed mock action server for the consumed action `{action_name}`, on the \
             real `ConcurrentAction` engine: identical goal lifecycle to a production \
             producer, plus deterministic producer-loss via the owning mock's `stop()`."
        ));
        builder.blank_line();
        builder.py(r"
def __init__(self, core) -> None:
    self._core = core
");
        builder.blank_line();
        builder.line("@classmethod");
        builder.block(&format!("async def _expose(cls, {params}):"), |builder| {
            builder.call(
                "core = await peppylib.testing.MockActionServerCore.expose(",
                &[
                    "session,",
                    "MOCK_CORE_NODE,",
                    "instance_id,",
                    &format!("{},", address.served()),
                    &format!("{action_name:?},"),
                    if has_feedback { "True," } else { "False," },
                ],
                ")",
            );
            builder.line("return cls(core)");
        });
        builder.blank_line();
        builder.block(
            &format!("async def next_goal(self, timeout: float) -> {camel}PendingGoal:"),
            |builder| {
                builder.docstring(
                    "Parks until the node sends a goal, bounded by `timeout`; the returned \
                     goal awaits the test's admission decision.",
                );
                builder.line("pending = await self._core.next_goal(timeout)");
                if spec.messages.goal_request.is_some() {
                    builder.line(&format!(
                        "request = {deserialize_request_fn}(pending.request_bytes)"
                    ));
                    builder.line(&format!("return {camel}PendingGoal(pending, request)"));
                } else {
                    builder.line(&format!("return {camel}PendingGoal(pending)"));
                }
            },
        );
        builder.blank_line();
        builder.block("def _stop(self) -> None:", |builder| {
            builder.line("self._core.stop()");
        });
    });
    builder.blank_line();

    Ok(MockMember {
        construct: format!("{attr} = await {camel}Action._expose({params})"),
        action_stop: Some(format!("self.{attr}._stop()")),
        service_close: None,
        attr,
    })
}

// ---------------------------------------------------------------------------
// pairings
// ---------------------------------------------------------------------------

fn render_pairing_link(
    generator: &mut PythonGenerator,
    link_id: &str,
    spec: &PairingLinkSpec,
) -> Result<String> {
    let mut builder = PythonCodeBuilder::new();
    builder.add_import("import peppylib");
    builder.add_import("import peppylib.testing");
    let mut loaders = HashSet::new();
    let mut owners = reserved_member_owners();
    let pairing_target = target_python_expr(&TargetSpec::Pairing {
        name: spec.pairing_name.clone(),
        tag: spec.pairing_tag.clone(),
    });
    let default_instance = mock_instance_id(link_id);

    builder.lines([
        format!("LINK_ID = {link_id:?}"),
        format!("PAIRING_NAME = {:?}", spec.pairing_name),
        format!("PAIRING_TAG = {:?}", spec.pairing_tag),
        format!("PEER_LINK_ID = {MOCK_PEER_LINK_ID:?}"),
        format!("MOCK_CORE_NODE = {MOCK_CORE_NODE:?}"),
        format!("MOCK_INSTANCE_ID = {default_instance:?}"),
    ]);
    builder.blank_line();

    builder.py(r#"
def producer_ref() -> peppylib.ProducerRef:
    """The default mock peer's wire identity."""
    return peppylib.ProducerRef(MOCK_CORE_NODE, MOCK_INSTANCE_ID)
"#);
    builder.blank_line();

    builder.block("def peer_info() -> peppylib.PeerInfo:", |builder| {
        builder.docstring(
            "The full pin identity the harness seeds for this slot: what the node's \
             `paired()` / `wait_paired()` resolve to.",
        );
        builder.line("return peer_info_for(MOCK_INSTANCE_ID)");
    });
    builder.blank_line();

    builder.block(
        "def peer_info_for(instance_id: str) -> peppylib.PeerInfo:",
        |builder| {
            builder.docstring(
                "`peer_info` under an explicit instance id (multi slots): the `info` of \
                 the member the node's `peers()` lists for it.",
            );
            builder.line(
                "return peppylib.PeerInfo(peppylib.ProducerRef(MOCK_CORE_NODE, instance_id), \
                 PEER_LINK_ID)",
            );
        },
    );
    builder.blank_line();

    let mut members: Vec<MockMember> = Vec::new();
    // Topics the node consumes: the mock publishes as the paired peer.
    for topic in &spec.node_consumes {
        let attr = claim_member_name(link_id, &topic.name, &mut owners)?;
        members.push(render_pair_publisher(
            generator,
            &mut builder,
            &mut loaders,
            link_id,
            topic,
            &pairing_target,
            attr,
        )?);
    }
    // Topics the node emits: the mock subscribes, triple-pinned to the node.
    for topic in &spec.node_emits {
        let attr = claim_member_name(link_id, &topic.name, &mut owners)?;
        members.push(render_pair_subscription(
            generator,
            &mut builder,
            &mut loaders,
            link_id,
            topic,
            &pairing_target,
            attr,
        )?);
    }

    builder.add_import("from typing import Optional");
    let doc = format!(
        "Mock peer for the `{link_id}` pairing slot: publishes the topics the node \
         consumes to the node's slot and holds pinned subscriptions to the topics \
         the node emits, under the pin identity the harness seeds (`peer_info()`); \
         a multi slot starts several instances with distinct instance ids."
    );
    emit_mock_class(
        &mut builder,
        &doc,
        "Connects a dedicated session, declares the peer publishers and opens the \
         pinned subscriptions to the node's emissions, under `MOCK_INSTANCE_ID` \
         unless an explicit instance id is given (multi slots). `node_instance_id` \
         is the node-under-test's instance id (the harness passes its own).",
        "Simulates the peer disappearing: every declaration and the session are \
         released.",
        "cls, router: peppylib.testing.EphemeralRouter, node_instance_id: str, \
         instance_id: Optional[str] = None",
        &[
            "if instance_id is None:".to_string(),
            "    instance_id = MOCK_INSTANCE_ID".to_string(),
            "# The node under test on its slot: the peer every publisher of this".to_string(),
            "# mock addresses and every subscription pins.".to_string(),
            "node = peppylib.PeerInfo(".to_string(),
            "    peppylib.ProducerRef(peppylib.testing.STANDALONE_CORE_NODE, node_instance_id),"
                .to_string(),
            "    LINK_ID,".to_string(),
            ")".to_string(),
        ],
        &members,
    );

    let module_doc = format!("Mock peer for the `{link_id}` pairing slot (generated; see `Mock`).");
    Ok(format!("\"\"\"{module_doc}\"\"\"\n\n{}", builder.build()))
}

fn render_pair_publisher(
    generator: &mut PythonGenerator,
    builder: &mut PythonCodeBuilder,
    loaders: &mut HashSet<String>,
    link_id: &str,
    spec: &PairTopicSpec,
    pairing_target: &str,
    attr: String,
) -> Result<MockMember> {
    let topic_name = spec.name.as_str();
    let qos = qos_profile_python(&spec.qos);
    emit_publisher_member(
        generator,
        builder,
        loaders,
        attr,
        &PublisherVeneer {
            production: production_module_path("paired_topics", &[link_id, topic_name]),
            schema_key: crate::generator::naming::peer_schema_key(link_id, topic_name),
            format: &spec.format,
            class_doc: format!(
                "Typed peer publisher for `{topic_name}` (the node consumes this \
                 direction): publishes from the mock peer's slot to the node's slot, so \
                 the node's pinned subscription receives it."
            ),
            declare_params: "session, instance_id, node",
            declare_call: "core = await peppylib.testing.TestTopicPublisher.declare_to_peer(",
            declare_args: vec![
                "session,".to_string(),
                "MOCK_CORE_NODE,".to_string(),
                "instance_id,".to_string(),
                format!("{pairing_target},"),
                "PEER_LINK_ID,".to_string(),
                format!("{topic_name:?},"),
                format!("{qos},"),
                "node,".to_string(),
            ],
            publish_doc: "Publishes one typed message; lazily waits for the node's pinned \
                          subscription before the first delivery.",
            wait_doc: "Waits until the node's pinned subscription is visible; returns whether \
                       it matched within `timeout`.",
        },
    )
}

fn render_pair_subscription(
    generator: &mut PythonGenerator,
    builder: &mut PythonCodeBuilder,
    loaders: &mut HashSet<String>,
    link_id: &str,
    spec: &PairTopicSpec,
    pairing_target: &str,
    attr: String,
) -> Result<MockMember> {
    let topic_name = spec.name.as_str();
    let camel = to_camel_case(&attr);
    let schema_key = crate::generator::naming::peer_schema_key(link_id, topic_name);
    let qos = qos_profile_python(&spec.qos);
    let deserialize_fn = format!("_deserialize_{attr}_message");
    let message_class = format!("{camel}Message");
    // The node-emitted direction has no production consumer dataclass (the
    // production module only serializes), so the veneer defines its own.
    emit_local_message_with_deserializer(
        generator,
        builder,
        loaders,
        &schema_key,
        &spec.format,
        &message_class,
        &deserialize_fn,
    )?;
    builder.add_import("from typing import Optional");

    builder.block(&format!("class {camel}Subscription:"), |builder| {
        builder.multiline_docstring(
            &format!(
                "Typed subscription to `{topic_name}` (the node emits this direction): \
                 pinned to the node's identity and slot id exactly as a real paired peer \
                 would be."
            ),
            [
                "It keeps the newest messages the test has not read, up to the queue size of",
                "the topic's QoS tier: when the queue is full, a new message drops the oldest",
                "unread one. A test can leave it unread, and its unread messages never hold up",
                "the other messages to the mock's session.",
            ],
        );
        builder.blank_line();
        builder.py(r"
def __init__(self, inner) -> None:
    self._inner = inner
");
        builder.blank_line();
        builder.line("@classmethod");
        builder.block(
            "async def _open(cls, session, instance_id, node):",
            |builder| {
                builder.py(r"
# The exact wire shape of a paired peer's subscription: node
# identity, pairing target, the node's own slot link_id and the
# mock's own slot all pinned. No pin-following: the mock's peer
# (the node under test) is known from construction.
");
                builder.call(
                    "inner = await peppylib.TopicMessenger.subscribe_peer_pinned(",
                    &[
                        "session,",
                        "MOCK_CORE_NODE,",
                        "instance_id,",
                        "PEER_LINK_ID,",
                        &format!("{pairing_target},"),
                        "node.producer,",
                        "LINK_ID,",
                        &format!("{topic_name:?},"),
                        &format!("{qos},"),
                    ],
                    ")",
                );
                builder.line("return cls(inner)");
            },
        );
        builder.blank_line();
        builder.block(
            &format!("async def next(self) -> Optional[{message_class}]:"),
            |builder| {
                builder.docstring(
                    "Awaits the node's next message on this topic; `None` once the mock's \
                     session closes.",
                );
                builder.py(r"
message = await self._inner.on_next_message()
if message is None:
    return None
");
                builder.line(&format!("return {deserialize_fn}(message.payload)"));
            },
        );
    });
    builder.blank_line();

    Ok(MockMember {
        construct: format!("{attr} = await {camel}Subscription._open(session, instance_id, node)"),
        attr,
        action_stop: None,
        service_close: None,
    })
}

// ---------------------------------------------------------------------------
// observed
// ---------------------------------------------------------------------------

fn render_observed_link(
    generator: &mut PythonGenerator,
    link_id: &str,
    spec: &ObservedLinkSpec,
) -> Result<String> {
    let mut builder = PythonCodeBuilder::new();
    builder.add_import("import peppylib");
    builder.add_import("import peppylib.testing");
    builder.add_import("from typing import Optional");
    let mut loaders = HashSet::new();
    let mut owners = reserved_member_owners();
    let pairing_target = target_python_expr(&TargetSpec::Pairing {
        name: spec.pairing_name.clone(),
        tag: spec.pairing_tag.clone(),
    });
    let default_instance = mock_instance_id(link_id);

    builder.lines([
        format!("LINK_ID = {link_id:?}"),
        format!("PAIRING_NAME = {:?}", spec.pairing_name),
        format!("PAIRING_TAG = {:?}", spec.pairing_tag),
        format!("SOURCE_LINK_ID = {MOCK_SOURCE_LINK_ID:?}"),
        format!("PEER_LINK_ID = {MOCK_PEER_LINK_ID:?}"),
        format!("MOCK_CORE_NODE = {MOCK_CORE_NODE:?}"),
        format!("MOCK_INSTANCE_ID = {default_instance:?}"),
    ]);
    builder.blank_line();

    builder.py(r#"
def source() -> peppylib.ObservedSource:
    """The default mock source, as the harness seeds it."""
    return source_for(MOCK_INSTANCE_ID)
"#);
    builder.blank_line();

    builder.py(r#"
def peer_of(instance_id: str) -> peppylib.PeerInfo:
    """The peer a mock source under `instance_id` publishes to: a pairing
    emission names its peer, and the node observes every pair of the source's
    slot."""
    return peppylib.PeerInfo(
        peppylib.ProducerRef(MOCK_CORE_NODE, f"{instance_id}-peer"),
        PEER_LINK_ID,
    )
"#);
    builder.blank_line();

    builder.py(r#"
def source_for(instance_id: str) -> peppylib.ObservedSource:
    """`source` under an explicit instance id (multi-member slots)."""
    return peppylib.ObservedSource(
        peppylib.ProducerRef(MOCK_CORE_NODE, instance_id),
        SOURCE_LINK_ID,
    )
"#);
    builder.blank_line();

    let mut members: Vec<MockMember> = Vec::new();
    for topic in &spec.topics {
        let attr = claim_member_name(link_id, &topic.name, &mut owners)?;
        members.push(render_observed_publisher(
            generator,
            &mut builder,
            &mut loaders,
            link_id,
            topic,
            &pairing_target,
            attr,
        )?);
    }

    let doc = format!(
        "Mock observed source for the `{link_id}` observer slot: a publish-only \
         pairing member under the source identity the harness seeds (`source()`); \
         multi-member slots start several instances with distinct instance ids."
    );
    emit_mock_class(
        &mut builder,
        &doc,
        "Connects a dedicated session and declares this source's publishers, under \
         `MOCK_INSTANCE_ID` unless an explicit instance id is given (multi-member \
         slots).",
        "Simulates this source disappearing: every declaration and the session are \
         released. (Standalone observation liveness never changes, so the node keeps \
         observing; messages simply stop.)",
        "cls, router: peppylib.testing.EphemeralRouter, instance_id: Optional[str] = None",
        &[
            "if instance_id is None:".to_string(),
            "    instance_id = MOCK_INSTANCE_ID".to_string(),
        ],
        &members,
    );

    let module_doc =
        format!("Mock observed source for the `{link_id}` observer slot (generated; see `Mock`).");
    Ok(format!("\"\"\"{module_doc}\"\"\"\n\n{}", builder.build()))
}

fn render_observed_publisher(
    generator: &mut PythonGenerator,
    builder: &mut PythonCodeBuilder,
    loaders: &mut HashSet<String>,
    link_id: &str,
    spec: &PairTopicSpec,
    pairing_target: &str,
    attr: String,
) -> Result<MockMember> {
    let topic_name = spec.name.as_str();
    let qos = qos_profile_python(&spec.qos);
    emit_publisher_member(
        generator,
        builder,
        loaders,
        attr,
        &PublisherVeneer {
            production: production_module_path("paired_topics", &[link_id, topic_name]),
            schema_key: crate::generator::naming::peer_schema_key(link_id, topic_name),
            format: &spec.format,
            class_doc: format!(
                "Typed source publisher for the observed topic `{topic_name}`: publishes \
                 from the mock source's slot to its own peer, so the node's \
                 generation-checked observation subscription receives it."
            ),
            declare_params: "session, instance_id",
            declare_call: "core = await peppylib.testing.TestTopicPublisher.declare_to_peer(",
            declare_args: vec![
                "session,".to_string(),
                "MOCK_CORE_NODE,".to_string(),
                "instance_id,".to_string(),
                format!("{pairing_target},"),
                "SOURCE_LINK_ID,".to_string(),
                format!("{topic_name:?},"),
                format!("{qos},"),
                "peer_of(instance_id),".to_string(),
            ],
            publish_doc: "Publishes one typed message; lazily waits for the node's observation \
                          subscription before the first delivery.",
            wait_doc: "Waits until the node's observation subscription is visible; returns \
                       whether it matched within `timeout`.",
        },
    )
}
