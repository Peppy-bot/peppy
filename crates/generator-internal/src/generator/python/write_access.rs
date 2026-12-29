//! The generated modules of a contract's consumer-emitted topics, the commands
//! to the node that implements it, and of the write access that they need.
//! Mirrors `rust/write_access.rs`.

use super::code_builder::PythonCodeBuilder;
use super::endpoints::SlotEndpoint;
use super::services::emit_bound_producer_accessor_fn;
use super::topics::{
    emit_build_message_fn, emit_consumed_message, emit_published_message_types,
    emit_subscription_class, follows_the_set_suffix,
};
use super::type_mapping::qos_profile_python;
use super::{PythonGenerator, PythonSchemaInfo};
use crate::error::Result;
use crate::generator::naming::consumed_topic_schema_key;
use crate::generator::types::{
    CommandSlot, CommandTopic, ContractOrigin, DependencyContext, DeviceSlot, InterfaceArtifact,
    InterfaceKind, SubscriptionTag,
};
use config::node::WriteAccess;

/// Who a generated command subscription belongs to.
enum CommandReader<'a> {
    /// The node that implements the contract at this slot and takes the
    /// commands.
    Device(&'a ContractOrigin),
    /// A node that depends on the contract and only looks at the commands.
    Consumer(&'a DependencyContext),
}

/// The schema key of a command that the node takes.
pub(super) fn device_schema_key(origin: &ContractOrigin, topic: &CommandTopic) -> String {
    origin.scoped_schema_key(&topic.name)
}

/// The schema key of a command that the node sends or reads.
pub(super) fn consumer_schema_key(link_id: &str, topic: &CommandTopic) -> String {
    consumed_topic_schema_key(link_id, &topic.name)
}

pub(super) fn add_device_slot(generator: &mut PythonGenerator, slot: &DeviceSlot) -> Result<()> {
    let link_id = slot.origin.link_id.as_str();
    for topic in &slot.commands {
        let schema_info = generator.register_schema(
            &device_schema_key(&slot.origin, topic),
            &topic.message_format,
        )?;
        let reader = CommandReader::Device(&slot.origin);
        let code = build_subscription(link_id, topic, &schema_info, &reader)?;
        push_topic(
            generator,
            link_id,
            topic,
            InterfaceKind::ConsumedTopic,
            code,
        );
    }
    // The endpoints of a slot that offers several have their writers on
    // themselves: the caller holds each one.
    if !slot.offers_named_endpoints() {
        push_write_access(generator, link_id, build_device_access(link_id));
    }
    Ok(())
}

pub(super) fn add_command_slot(generator: &mut PythonGenerator, slot: &CommandSlot) -> Result<()> {
    let link_id = slot.dependency.link_id.as_str();
    if let Some(written) = &slot.written {
        for topic in &written.topics {
            let schema_info = generator
                .register_schema(&consumer_schema_key(link_id, topic), &topic.message_format)?;
            let code = build_publisher(link_id, topic, &schema_info, written.access)?;
            push_topic(generator, link_id, topic, InterfaceKind::EmittedTopic, code);
        }
    }
    for topic in &slot.read {
        let schema_info = generator
            .register_schema(&consumer_schema_key(link_id, topic), &topic.message_format)?;
        let reader = CommandReader::Consumer(&slot.dependency);
        let code = build_subscription(link_id, topic, &schema_info, &reader)?;
        push_topic(
            generator,
            link_id,
            topic,
            InterfaceKind::ConsumedTopic,
            code,
        );
    }
    let access = slot.written.as_ref().map(|written| written.access);
    push_write_access(
        generator,
        link_id,
        build_consumer_access(&slot.dependency, access),
    );
    Ok(())
}

fn push_topic(
    generator: &mut PythonGenerator,
    link_id: &str,
    topic: &CommandTopic,
    kind: InterfaceKind,
    code: String,
) {
    generator.push_section(InterfaceArtifact {
        module_path: vec![link_id.to_string(), topic.name.clone()],
        kind,
        code_output: code,
    });
}

fn push_write_access(generator: &mut PythonGenerator, link_id: &str, code: String) {
    generator.push_section(InterfaceArtifact {
        module_path: vec![link_id.to_string()],
        kind: InterfaceKind::WriteAccess,
        code_output: code,
    });
}

/// The names that address a command on its slot.
fn emit_topic_constants(builder: &mut PythonCodeBuilder, link_id: &str, topic: &CommandTopic) {
    builder.add_import("import peppylib");
    builder.lines([
        format!("TOPIC_NAME = {:?}", topic.name),
        format!("LINK_ID = {link_id:?}"),
        format!("QOS = {}", qos_profile_python(&topic.qos_profile)),
    ]);
    builder.blank_line();
}

fn build_publisher(
    link_id: &str,
    topic: &CommandTopic,
    schema_info: &PythonSchemaInfo,
    access: WriteAccess,
) -> Result<String> {
    let mut builder = PythonCodeBuilder::new();
    let format = Some(&topic.message_format);
    let fields = emit_published_message_types(&mut builder, format, Some(schema_info))?;
    emit_topic_constants(&mut builder, link_id, topic);
    emit_build_message_fn(&mut builder, &fields, Some(schema_info), format);

    let (class, method, doc) = match access {
        WriteAccess::OnDemand => (
            "GrantedPublisher",
            "declare_granted_publisher",
            "Declare the publisher of this topic. `publish(grant, payload)` sends a message \
             under a grant, to the device of that grant: get one with `acquire` of this \
             slot's `write_access` module. A grant that ended is refused.",
        ),
        WriteAccess::WhileLinked => (
            "LinkedPublisher",
            "declare_linked_publisher",
            "Declare the publisher of this topic. `publish(device, payload)` names the bound \
             device that a message is for. It is refused while the link to that device has \
             no turn, which `wait_linked` of this slot's `write_access` module waits for.",
        ),
    };
    builder.block(
        &format!(
            "async def declare_publisher(node_runner: peppylib.NodeRunner) -> peppylib.{class}:"
        ),
        |builder| {
            builder.docstring(doc);
            builder.line(&format!(
                "return node_runner.{method}(LINK_ID, TOPIC_NAME, QOS)"
            ));
        },
    );
    Ok(builder.build())
}

fn build_subscription(
    link_id: &str,
    topic: &CommandTopic,
    schema_info: &PythonSchemaInfo,
    reader: &CommandReader<'_>,
) -> Result<String> {
    let mut builder = PythonCodeBuilder::new();
    builder.add_import("from typing import Optional, Tuple");
    emit_consumed_message(&mut builder, &topic.message_format, schema_info)?;
    emit_topic_constants(&mut builder, link_id, topic);

    let (subscription_doc, tag, subscribe_doc, param, method, reads) = match reader {
        CommandReader::Device(origin) => {
            let SlotEndpoint { param, doc, expr } = SlotEndpoint::of(origin);
            let mut subscribe_doc = vec![
                "Subscribe to the commands that the consumers of the contract send to this node \
                 on this topic. Call this once, then loop on `Subscription.next`.",
            ];
            subscribe_doc.extend(doc);
            (
                "A held subscription to the commands of the writer that has the turn on this \
                 node. A command of any other writer never surfaces. Each message comes with \
                 its turn, which can end before the command is applied, and then the command \
                 must have no effect: keep the turn with the command, and change what the \
                 command changes only while the permit of `turn.try_apply()` is held. \
                 `turn.is_active()` answers whether an applied command may still have an effect."
                    .to_string(),
                SubscriptionTag::Turn,
                subscribe_doc.join(" "),
                param,
                "subscribe_commands",
                expr,
            )
        }
        CommandReader::Consumer(dependency) => {
            emit_bound_producer_accessor_fn(&mut builder, dependency);
            builder.blank_line();
            let follows_the_set = follows_the_set_suffix(dependency.cardinality);
            (
                format!(
                    "A held subscription to the commands that the devices bound to this slot \
                     take from their writers. A command of a writer without the turn never \
                     surfaces.{follows_the_set}"
                ),
                SubscriptionTag::Device,
                "Subscribe to what the devices bound to this slot are commanded on this \
                 topic. This node only looks at the commands: it needs no write access, and \
                 it never holds up a writer."
                    .to_string(),
                "",
                "subscribe_written",
                "LINK_ID".to_string(),
            )
        }
    };
    emit_subscription_class(&mut builder, &subscription_doc, tag);
    builder.blank_line();
    builder.block(
        &format!("async def subscribe(node_runner: peppylib.NodeRunner{param}) -> Subscription:"),
        |builder| {
            builder.docstring(&subscribe_doc);
            builder.line(&format!(
                "return Subscription(await node_runner.{method}({reads}, TOPIC_NAME, QOS))"
            ));
        },
    );
    Ok(builder.build())
}

/// The write access of a contract that the node implements.
fn build_device_access(link_id: &str) -> String {
    let mut builder = PythonCodeBuilder::new();
    builder.add_import("import peppylib");
    builder.add_import("from typing import Callable, Optional");
    builder.line(&format!("LINK_ID = {link_id:?}"));
    builder.blank_line();
    builder.py(r#"
def writer(node_runner: peppylib.NodeRunner) -> Optional[peppylib.WriterRef]:
    """The writer whose commands this node takes now, or `None`."""
    return node_runner.device_endpoint(LINK_ID).writer()
"#);
    builder.blank_line();
    builder.py(r#"
def watch_writer(node_runner: peppylib.NodeRunner) -> peppylib.WriterWatch:
    """The writer of this node and every change of it, "no writer" included."""
    return node_runner.device_endpoint(LINK_ID).watch_writer()
"#);
    builder.blank_line();
    builder.py(r#"
def admit_writers(
    node_runner: peppylib.NodeRunner,
    admit: Callable[[peppylib.WriterRef, peppylib.WriteAccess], Optional[str]],
) -> None:
    """Decides which writers this node takes, also while it has none.

    `admit` answers `None` for a writer that is taken, or the reason that it is
    refused with. It is asked when a writer is linked, not at each turn. Every
    writer is taken until it is set, so set it during setup.
    """
    node_runner.device_endpoint(LINK_ID).admit_writers(admit)
"#);
    builder.build()
}

/// The write access of a contract that the node depends on: how it gets its
/// turn, when it writes, and who has it.
fn build_consumer_access(dependency: &DependencyContext, access: Option<WriteAccess>) -> String {
    let mut builder = PythonCodeBuilder::new();
    builder.add_import("import peppylib");
    builder.line(&format!("LINK_ID = {:?}", dependency.link_id));
    builder.blank_line();
    emit_bound_producer_accessor_fn(&mut builder, dependency);
    builder.blank_line();
    match access {
        None => {}
        Some(WriteAccess::OnDemand) => {
            builder.py(r#"
async def acquire(
    node_runner: peppylib.NodeRunner, device: peppylib.ProducerRef
) -> peppylib.WriteGrant:
    """Asks for the exclusive write access to `device`, one of the devices bound to this slot.

    The answer comes at once: the grant, or `peppylib.WriteAccessHeld` with the
    writer that has it, or `peppylib.WriteAccessRefused` with another reason.

    The access stays with this node until `release`, also while the node sends
    nothing. The grant is an async context manager that releases it at the end
    of the block. `WriteGrant.ended` answers when it ends without a release.
    """
    writer = await node_runner.endpoint_writer(LINK_ID, device)
    return await writer.acquire()
"#);
            builder.blank_line();
        }
        Some(WriteAccess::WhileLinked) => {
            builder.py(r#"
async def wait_linked(node_runner: peppylib.NodeRunner, device: peppylib.ProducerRef) -> bool:
    """Waits until this node has the write access to `device`, one of the devices bound to
    this slot.

    The access comes with the link, as soon as both nodes run, and stays until
    one of them ends or an operator frees the device. Answers `False` when this
    node shuts down first.
    """
    writer = await node_runner.endpoint_writer(LINK_ID, device)
    return await writer.wait_linked()
"#);
            builder.blank_line();
            builder.py(r#"
async def wait_unlinked(node_runner: peppylib.NodeRunner, device: peppylib.ProducerRef) -> bool:
    """Waits until this node has no write access to `device`, one of the devices bound to
    this slot: `device` ended, or an operator freed it.

    Stop what drives `device` then. Answers `False` when this node shuts down
    first.
    """
    writer = await node_runner.endpoint_writer(LINK_ID, device)
    return await writer.wait_unlinked()
"#);
            builder.blank_line();
        }
    }
    builder.py(r#"
async def watch_writer(
    node_runner: peppylib.NodeRunner, device: peppylib.ProducerRef
) -> peppylib.WriterWatch:
    """Who writes to `device`, one of the devices bound to this slot, and every change of it,
    "no writer" included.

    Asks the daemon of the device first, and fails when that daemon does not
    answer.
    """
    return await node_runner.watch_writer(LINK_ID, device)
"#);
    builder.build()
}
