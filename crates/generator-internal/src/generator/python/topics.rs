use super::PythonSchemaInfo;
use super::code_builder::{PythonCodeBuilder, emit_nested_classes};
use super::deserialization;
use super::endpoints::OwnMember;
use super::serialization;
use super::services::sender_target_python_expr;
use super::type_mapping::{
    PythonField, collect_fields_from_format, qos_profile_python, retention_python, uses_optional,
};
use crate::error::Result;
use crate::generator::types::{SubscriptionTag, retention_doc};
use config::node::{Cardinality, ConsumedTopic, MessageFormat, NativeEmittedTopic, TopicRetention};

pub(crate) fn capnp_loader_fn_name(schema_info: &PythonSchemaInfo) -> String {
    format!("_{}_capnp", schema_info.file_stem)
}

/// Emits the imports needed by capnp schema loaders. Call this once before
/// emitting any loaders via [`emit_capnp_loader_fn`].
///
/// Schemas are resolved via `importlib.resources.files("peppygen")` so the
/// lookup is independent of where the calling file lives in the package
/// tree: native artifacts at `peppygen/{category}/{leaf}.py` and contract-backed
/// ones nested under `peppygen/{category}/{contract}/{tag}/{leaf}.py` share
/// the same loader body.
pub(crate) fn emit_capnp_preamble(builder: &mut PythonCodeBuilder) {
    builder.add_import("import capnp");
    builder.add_import("import types");
    builder.add_import("from functools import lru_cache");
    builder.add_import("from importlib.resources import files");
}

/// Emits a single `@lru_cache` loader function for a capnp schema.
/// Requires [`emit_capnp_preamble`] to have been called first.
pub(crate) fn emit_capnp_loader_fn(
    builder: &mut PythonCodeBuilder,
    schema_info: &PythonSchemaInfo,
) {
    let loader_fn_name = capnp_loader_fn_name(schema_info);
    builder.line("@lru_cache(maxsize=1)");
    builder.block(
        &format!("def {loader_fn_name}() -> types.ModuleType:"),
        |builder| {
            builder.line(&format!(
                "return capnp.load(str(files(\"peppygen\") / \"capnp\" / \"{}.capnp\"))",
                schema_info.file_stem
            ));
        },
    );
    builder.blank_line();
}

/// Emits the preamble imports and the loader function of one schema. The
/// preamble only registers deduplicated imports, so a module with several
/// schemas calls this once per schema.
pub(crate) fn emit_capnp_schema_loader(
    builder: &mut PythonCodeBuilder,
    schema_info: &PythonSchemaInfo,
) {
    emit_capnp_preamble(builder);
    emit_capnp_loader_fn(builder, schema_info);
}

/// Emits what a publisher module needs before its `build_message`, shared by
/// the emitted topics and the commands: the `Optional` import when a field
/// uses it, the capnp schema loader when the topic has a schema, and the
/// nested dataclasses of the message. Returns the top-level fields, the
/// parameters of `build_message`. A topic without a message format has no
/// fields.
pub(super) fn emit_published_message_types(
    builder: &mut PythonCodeBuilder,
    message_format: Option<&MessageFormat>,
    schema_info: Option<&PythonSchemaInfo>,
) -> Result<Vec<PythonField>> {
    let mut nested_classes = Vec::new();
    let fields = message_format
        .map(|format| collect_fields_from_format(format, "Message", &mut nested_classes))
        .transpose()?
        .unwrap_or_default();

    if uses_optional(&fields, &nested_classes) {
        builder.add_import("from typing import Optional");
    }
    if let Some(info) = schema_info {
        emit_capnp_schema_loader(builder, info);
    }
    emit_nested_classes(builder, &nested_classes);
    Ok(fields)
}

/// Emits the pure `build_message(...) -> bytes` serializer shared by the
/// emitted topics and the commands. Pure (no `node_runner`, no I/O), so a
/// publish loop can build the payload off the asyncio event loop thread
/// and hand only the finished bytes to the loop, keeping per-message
/// serialization off the loop's GIL time.
pub(super) fn emit_build_message_fn(
    builder: &mut PythonCodeBuilder,
    fields: &[PythonField],
    schema_info: Option<&PythonSchemaInfo>,
    message_format: Option<&MessageFormat>,
) {
    let field_params: Vec<String> = fields
        .iter()
        .map(|field| format!("{}: {}", field.name, field.type_str))
        .collect();
    builder.block(
        &format!("def build_message({}) -> bytes:", field_params.join(", ")),
        |builder| {
            let Some((info, fmt)) = schema_info.zip(message_format) else {
                builder.line("return b\"\"");
                return;
            };
            serialization::emit_new_capnp_message(builder, info, fmt, "");
            builder.line("return capnp_msg.to_bytes()");
        },
    );
    builder.blank_line();
}

/// The tag's Python type annotation, spliced into `next()`'s signature.
fn tag_annotation(tag: SubscriptionTag) -> &'static str {
    match tag {
        SubscriptionTag::Producer | SubscriptionTag::Device => "peppylib.ProducerRef",
        SubscriptionTag::Turn => "peppylib.Turn",
    }
}

/// The set-following sentence as a docstring suffix, empty on a scalar slot.
pub(super) fn follows_the_set_suffix(cardinality: Cardinality) -> String {
    crate::generator::types::follows_the_set_doc(cardinality)
        .map_or_default(|sentence| format!(" {sentence}"))
}

/// Emits what a consumer module decodes into, shared by the bound-set
/// and the command consumers: the capnp schema loader, the `Message` dataclass
/// after its nested dataclasses (dependency order), then the
/// `_deserialize_payload` helper that `Subscription.next` calls.
pub(super) fn emit_consumed_message(
    builder: &mut PythonCodeBuilder,
    arguments: &MessageFormat,
    schema_info: &PythonSchemaInfo,
) -> Result<()> {
    let mut nested_classes = Vec::new();
    let fields = collect_fields_from_format(arguments, "Message", &mut nested_classes)?;

    emit_capnp_schema_loader(builder, schema_info);
    emit_nested_classes(builder, &nested_classes);
    let field_refs: Vec<(&str, &str)> = fields
        .iter()
        .map(|f| (f.name.as_str(), f.type_str.as_str()))
        .collect();
    builder.dataclass("Message", &field_refs);
    deserialization::build_deserialize_fn(
        builder,
        schema_info,
        arguments,
        "Message",
        "_deserialize_payload",
    );
    Ok(())
}

/// Emits the held-`Subscription` class shared by the bound-set and the
/// command consumer modules; the docstring and the identity tag differ.
/// `next()` mirrors the Rust `Subscription::next`: a `(tag, message)` tuple,
/// or `None` once the subscription has closed.
pub(super) fn emit_subscription_class(
    builder: &mut PythonCodeBuilder,
    docstring: &str,
    tag: SubscriptionTag,
) {
    let annotation = tag_annotation(tag);
    let binding = tag.binding();
    builder.block("class Subscription:", |builder| {
        builder.docstring(docstring);
        builder.blank_line();
        builder.py(r"
def __init__(self, inner) -> None:
    self._inner = inner
");
        builder.blank_line();
        builder.block(
            &format!("async def next(self) -> Optional[Tuple[{annotation}, Message]]:"),
            |builder| {
                builder.py(r"
item = await self._inner.on_next_message()
if item is None:
    return None
");
                builder.line(&format!("{binding}, raw_message = item"));
                builder.line("message = _deserialize_payload(raw_message.payload)");
                builder.line(&format!("return {binding}, message"));
            },
        );
        builder.blank_line();
        builder.py(r#"
def __aiter__(self) -> "Subscription":
    return self
"#);
        builder.blank_line();
        builder.block(
            &format!("async def __anext__(self) -> Tuple[{annotation}, Message]:"),
            |builder| {
                builder.py(r"
result = await self.next()
if result is None:
    raise StopAsyncIteration
return result
");
            },
        );
    });
}

/// Generates Python code for an emitted (publishing) topic.
pub(super) fn build_emitted_topic(
    topic: &NativeEmittedTopic,
    schema_info: Option<&PythonSchemaInfo>,
    origin: Option<&crate::generator::types::ContractOrigin>,
) -> Result<String> {
    let mut builder = PythonCodeBuilder::new();
    let fields =
        emit_published_message_types(&mut builder, topic.message_format.as_ref(), schema_info)?;

    builder.add_import("import peppylib");

    let qos = qos_profile_python(&topic.qos_profile);
    let retention = retention_python(topic.retention);
    let publisher = OwnMember::of(
        origin,
        "declare_endpoint_publisher",
        "peppylib.TopicMessenger.declare_publisher",
    );

    // Module-level topic constants, shared by build_message and
    // declare_publisher.
    builder.line(&format!("TOPIC_NAME = \"{}\"", topic.name));
    builder.line(&format!("QOS = {qos}"));
    builder.line(&format!("RETENTION = {retention}"));
    builder.blank_line();

    emit_build_message_fn(
        &mut builder,
        &fields,
        schema_info,
        topic.message_format.as_ref(),
    );

    // declare_publisher: take the central messenger lock ONCE and return a
    // lock-free publisher whose publish(payload) never re-takes that lock.
    // Declare once, then publish per message (a camera streaming frames, a
    // sensor at rate), with build_message.
    builder.block(
        &format!(
            "async def declare_publisher(node_runner: peppylib.NodeRunner{}) -> peppylib.TopicPublisher:",
            publisher.param
        ),
        |builder| {
            let doc: Vec<String> = retention_doc(topic.retention)
                .into_iter()
                .chain(publisher.doc.iter().map(ToString::to_string))
                .collect();
            if !doc.is_empty() {
                builder.docstring(&doc.join(" "));
            }
            publisher.emit_open(builder, "return", &["TOPIC_NAME,", "QOS,", "RETENTION,"]);
        },
    );

    Ok(builder.build())
}

/// Generates Python code for a consumed (receiving) topic.
pub(super) fn build_consumed_topic(
    topic: &ConsumedTopic,
    arguments: &MessageFormat,
    retention: TopicRetention,
    schema_info: &PythonSchemaInfo,
    dependency: &crate::generator::types::DependencyContext,
) -> Result<String> {
    let topic_name = topic.name.as_str();
    let mut builder = PythonCodeBuilder::new();

    // Optional covers any Optional fields in the dataclasses and the closed
    // sentinel of `Subscription.next`; Tuple wraps the `(producer, message)`
    // pair each message yields (the producer itself is a structured
    // `peppylib.ProducerRef`).
    builder.add_import("from typing import Optional, Tuple");
    emit_consumed_message(&mut builder, arguments, schema_info)?;

    // Generate the held-subscription consumer API. `subscribe()` covers the
    // slot's complete bound producer set (one pinned wire subscription per
    // member, merged behind one object) and yields `(producer, message)`
    // pairs; the shape is identical for every cardinality, only the size of
    // the set changes.
    builder.add_import("import peppylib");

    crate::generator::python::services::emit_bound_producer_accessor_fn(&mut builder, dependency);

    builder.blank_line();
    let follows_the_set = follows_the_set_suffix(dependency.cardinality);
    emit_subscription_class(
        &mut builder,
        &format!(
            "A merged subscription covering every producer bound to this slot. \
Per-producer order is preserved (no total order across producers), and ready \
producers are merged fairly; filter on the yielded producer to follow a single \
member.{follows_the_set}"
        ),
        SubscriptionTag::Producer,
    );

    builder.blank_line();
    let from_target = sender_target_python_expr(
        dependency.origin.as_ref(),
        &format!("{:?}", dependency.producer_name),
        &format!("{:?}", dependency.producer_tag),
    );
    builder.block(
        "async def subscribe(node_runner: peppylib.NodeRunner) -> Subscription:",
        |builder| {
            if let Some(sentence) = retention_doc(retention) {
                builder.docstring(&sentence);
            }
            builder.line(&format!("topic_name = \"{topic_name}\""));
            builder.call(
                "inner = await node_runner.subscribe_bound_set(",
                &[
                    // The slot's bound producer set, followed as the daemon
                    // grows or shrinks it. It is empty on a zero_or_more slot
                    // bound to nothing and on a vacant zero_or_one slot, where
                    // the subscription yields nothing until shutdown.
                    &format!("{:?},", dependency.link_id),
                    &format!("{from_target},"),
                    "topic_name,",
                    "peppylib.QoSProfile.Standard,",
                    &format!("retention={},", retention_python(retention)),
                ],
                ")",
            );
            builder.line("return Subscription(inner)");
        },
    );

    Ok(builder.build())
}
