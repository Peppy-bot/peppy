//! The generated modules of a contract's consumer-emitted topics, the commands
//! to the node that implements it, and of the write access that they need.
//!
//! A command has one schema key per slot, which the module of the topic and
//! the test surfaces of the same slot share.

use super::endpoints::SlotEndpoint;
use super::identifiers::rust_identifier_or;
use super::topics::{
    build_bound_producer_accessor_fn, build_subscription_struct, build_topic_build_message,
    build_topic_deserialize_helper, follows_the_set_attrs, qos_profile_tokens,
};
use super::{
    GenerationContext, RustGenerator, SUBSCRIBED_MESSAGE_STRUCT_NAME, collect_function_params,
    doc_attrs, map_declared_message_format, render_tokens,
};
use crate::error::Result;
use crate::generator::naming::{consumed_topic_schema_key, sanitize_component, to_camel_case};
use crate::generator::types::{
    CommandSlot, CommandTopic, ContractOrigin, DependencyContext, DeviceSlot, InterfaceArtifact,
    InterfaceKind, SubscriptionTag,
};
use config::node::WriteAccess;
use proc_macro2::{Literal, TokenStream};
use quote::quote;

/// Where the codec of a command is registered: the schema key of the topic on
/// its slot, and the prefix of the generated schema structs.
pub(super) struct CommandSchema {
    pub key: String,
    pub prefix: String,
}

impl CommandSchema {
    pub(super) fn of_device(origin: &ContractOrigin, topic: &CommandTopic) -> Self {
        let name = rust_identifier_or(&topic.name, "topic");
        Self {
            key: origin.scoped_schema_key(&name),
            prefix: to_camel_case(&name),
        }
    }

    pub(super) fn of_consumer(link_id: &str, topic: &CommandTopic) -> Self {
        let camel = |raw: &str| to_camel_case(&sanitize_component(raw));
        Self {
            key: consumed_topic_schema_key(link_id, &topic.name),
            prefix: format!("{}{}", camel(link_id), camel(&topic.name)),
        }
    }
}

/// Who a generated command subscription belongs to.
enum CommandReader<'a> {
    /// The node that implements the contract at this slot and takes the
    /// commands.
    Device(&'a ContractOrigin),
    /// A node that depends on the contract and only looks at the commands.
    Consumer(&'a DependencyContext),
}

pub(super) fn add_device_slot(generator: &mut RustGenerator, slot: &DeviceSlot) -> Result<()> {
    let link_id = slot.origin.link_id.as_str();
    for topic in &slot.commands {
        let schema = CommandSchema::of_device(&slot.origin, topic);
        let reader = CommandReader::Device(&slot.origin);
        add_subscription(generator, link_id, topic, &schema, &reader)?;
    }
    // The endpoints of a slot that offers several have their writers on
    // themselves: the caller holds each one.
    if !slot.origin.offers_named_endpoints() {
        push_write_access(generator, link_id, &build_device_access(link_id));
    }
    Ok(())
}

pub(super) fn add_command_slot(generator: &mut RustGenerator, slot: &CommandSlot) -> Result<()> {
    let link_id = slot.dependency.link_id.as_str();
    if let Some(written) = &slot.written {
        for topic in &written.topics {
            add_publisher(generator, link_id, topic, written.access)?;
        }
    }
    for topic in &slot.read {
        let schema = CommandSchema::of_consumer(link_id, topic);
        let reader = CommandReader::Consumer(&slot.dependency);
        add_subscription(generator, link_id, topic, &schema, &reader)?;
    }
    let access = slot.written.as_ref().map(|written| written.access);
    push_write_access(
        generator,
        link_id,
        &build_consumer_access(&slot.dependency, access),
    );
    Ok(())
}

fn push_write_access(generator: &mut RustGenerator, link_id: &str, tokens: &TokenStream) {
    generator.push_section(InterfaceArtifact {
        module_path: vec![link_id.to_string()],
        kind: InterfaceKind::WriteAccess,
        code_output: render_tokens(tokens),
    });
}

fn add_publisher(
    generator: &mut RustGenerator,
    link_id: &str,
    topic: &CommandTopic,
    access: WriteAccess,
) -> Result<()> {
    let schema = CommandSchema::of_consumer(link_id, topic);
    let artifacts = map_declared_message_format(&schema.key, &topic.message_format)?;
    let mut context = GenerationContext::default();
    let params = collect_function_params(
        Some(&artifacts),
        SUBSCRIBED_MESSAGE_STRUCT_NAME,
        &mut context,
    )?;
    let encoding = generator.prepare_declared_message_encoding(
        &schema.key,
        &schema.prefix,
        &artifacts,
        &params,
    )?;
    let nested_structs = context.into_tokens();
    let build_message =
        build_topic_build_message(&params, Some(&encoding), &Literal::string(&schema.key));

    let topic_name = topic.name.as_str();
    let qos = qos_profile_tokens(&topic.qos_profile);
    let declare_publisher = match access {
        WriteAccess::OnDemand => quote! {
            /// Declares the publisher of this topic. `publish` sends a message
            /// under a grant, to the device of that grant: get one with
            /// `acquire` of this slot's `write_access` module. A grant that
            /// ended is refused.
            pub async fn declare_publisher(
                node_runner: &crate::NodeRunner,
            ) -> crate::Result<peppylib::runtime::GrantedPublisher> {
                let qos = #qos;
                peppylib::runtime::declare_granted_publisher(
                    node_runner,
                    #link_id,
                    #topic_name,
                    qos,
                )
            }
        },
        WriteAccess::WhileLinked => quote! {
            /// Declares the publisher of this topic. `publish` names the bound
            /// device that a message is for. It is refused while the link to
            /// that device has no turn, which `wait_linked` of this slot's
            /// `write_access` module waits for.
            pub async fn declare_publisher(
                node_runner: &crate::NodeRunner,
            ) -> crate::Result<peppylib::runtime::LinkedPublisher> {
                let qos = #qos;
                peppylib::runtime::declare_linked_publisher(
                    node_runner,
                    #link_id,
                    #topic_name,
                    qos,
                )
            }
        },
    };

    generator.push_section(InterfaceArtifact {
        module_path: vec![link_id.to_string(), topic_name.to_string()],
        kind: InterfaceKind::EmittedTopic,
        code_output: render_tokens(&quote! {
            #( #nested_structs )*
            #build_message
            #declare_publisher
        }),
    });
    Ok(())
}

fn add_subscription(
    generator: &mut RustGenerator,
    link_id: &str,
    topic: &CommandTopic,
    schema: &CommandSchema,
    reader: &CommandReader<'_>,
) -> Result<()> {
    let artifacts = map_declared_message_format(&schema.key, &topic.message_format)?;
    let message = generator.prepare_subscribed_message(&schema.key, &schema.prefix, &artifacts)?;
    let decoder = build_topic_deserialize_helper(
        &message.helper_fn_ident,
        &message.struct_ident,
        &message.params,
        &artifacts,
        &message.encoding,
        SUBSCRIBED_MESSAGE_STRUCT_NAME,
    )?;
    let message_structs = message.context.into_tokens();

    let topic_name = topic.name.as_str();
    let SubscriptionParts {
        accessor,
        struct_doc,
        inner_type,
        next_doc,
        tag,
        subscribe_doc,
        endpoint_param,
        subscribe,
    } = match reader {
        CommandReader::Device(origin) => device_subscription(origin, topic_name),
        CommandReader::Consumer(dependency) => consumer_subscription(dependency, topic_name),
    };
    let subscription = build_subscription_struct(
        &struct_doc,
        &inner_type,
        &next_doc,
        tag,
        &message.helper_fn_ident,
        &message.struct_ident,
    );

    let qos = qos_profile_tokens(&topic.qos_profile);
    generator.push_section(InterfaceArtifact {
        module_path: vec![link_id.to_string(), topic_name.to_string()],
        kind: InterfaceKind::ConsumedTopic,
        code_output: render_tokens(&quote! {
            #accessor
            #( #message_structs )*
            #subscription

            #subscribe_doc
            pub async fn subscribe(
                node_runner: &crate::NodeRunner,
                #endpoint_param
            ) -> crate::Result<Subscription> {
                let qos = #qos;
                let inner = #subscribe.await?;
                Ok(Subscription { inner })
            }

            #decoder
        }),
    });
    Ok(())
}

/// What tells the generated command subscription of a device from the one of a
/// consumer.
struct SubscriptionParts {
    accessor: TokenStream,
    struct_doc: TokenStream,
    inner_type: TokenStream,
    next_doc: TokenStream,
    tag: SubscriptionTag,
    subscribe_doc: TokenStream,
    endpoint_param: TokenStream,
    /// The call that opens the subscription, with `qos` in scope.
    subscribe: TokenStream,
}

fn device_subscription(origin: &ContractOrigin, topic_name: &str) -> SubscriptionParts {
    let SlotEndpoint { param, doc, expr } = SlotEndpoint::of(origin);
    let none_once = doc_attrs(&[if origin.offers_named_endpoints() {
        "`Ok(None)` once the endpoint is withdrawn or the node is shutting down,"
    } else {
        "`Ok(None)` once the node is shutting down,"
    }]);
    SubscriptionParts {
        accessor: TokenStream::new(),
        struct_doc: quote! {
            /// A held subscription to the commands of the writer that
            /// has the turn on this node. A command of any other writer
            /// never surfaces.
        },
        inner_type: quote!(peppylib::runtime::CommandSubscription),
        next_doc: quote! {
            /// Awaits the next command.
            ///
            /// Returns `Ok(Some((turn, message)))` for each command,
            #( #none_once )*
            /// and `Err(..)` if a received payload fails to deserialize.
            ///
            /// The turn can end after this call returned and before the
            /// command is applied, and then the command must have no
            /// effect. Keep `turn` with the command, and change what the
            /// command changes only while the permit of
            /// `turn.try_apply()` is held. `turn.is_active()` answers
            /// whether an applied command may still have an effect.
        },
        tag: SubscriptionTag::Turn,
        subscribe_doc: quote! {
            /// Subscribes to the commands that the consumers of the
            /// contract send to this node on this topic. Call this once,
            /// then loop on `Subscription::next`.
            #doc
        },
        endpoint_param: param,
        subscribe: quote! {
            peppylib::runtime::subscribe_commands(node_runner, #expr, #topic_name, qos)
        },
    }
}

fn consumer_subscription(dependency: &DependencyContext, topic_name: &str) -> SubscriptionParts {
    let link_id = dependency.link_id.as_str();
    let follows_the_set = follows_the_set_attrs(dependency.cardinality);
    SubscriptionParts {
        accessor: build_bound_producer_accessor_fn(dependency),
        struct_doc: quote! {
            /// A held subscription to the commands that the devices
            /// bound to this slot take from their writers. A command
            /// of a writer without the turn never surfaces.
            #( #follows_the_set )*
        },
        inner_type: quote!(peppylib::runtime::WrittenSubscription),
        next_doc: quote! {
            /// Awaits the next command that a bound device takes.
            ///
            /// Returns `Ok(Some((device, message)))` for each
            /// command, `Ok(None)` once the node is shutting down,
            /// and `Err(..)` if a received payload fails to
            /// deserialize.
        },
        tag: SubscriptionTag::Device,
        subscribe_doc: quote! {
            /// Subscribes to what the devices bound to this slot are
            /// commanded on this topic. This node only looks at the
            /// commands: it needs no write access, and it never holds
            /// up a writer.
        },
        endpoint_param: TokenStream::new(),
        subscribe: quote! {
            peppylib::runtime::subscribe_written(node_runner, #link_id, #topic_name, qos)
        },
    }
}

/// The write access of a contract that the node implements.
fn build_device_access(link_id: &str) -> TokenStream {
    quote! {
        /// The writer whose commands this node takes now, or `None`.
        pub fn writer(
            node_runner: &crate::NodeRunner,
        ) -> crate::Result<Option<peppylib::write_access::WriterRef>> {
            Ok(node_runner.device_endpoint(#link_id)?.writer())
        }

        /// The writer of this node and every change of it, "no writer"
        /// included.
        pub fn watch_writer(
            node_runner: &crate::NodeRunner,
        ) -> crate::Result<peppylib::write_access::WriterWatch> {
            Ok(node_runner.device_endpoint(#link_id)?.watch_writer())
        }

        /// Decides which writers this node takes, also while it has none:
        /// `admit` answers `Ok`, or the reason that the writer is refused with.
        /// It is asked when a writer is linked, not at each turn. Every writer
        /// is taken until it is set, so set it during setup.
        pub fn admit_writers(
            node_runner: &crate::NodeRunner,
            admit: impl Fn(
                &peppylib::write_access::WriterRef,
                peppylib::write_access::WriteAccess,
            ) -> std::result::Result<(), String>
            + Send
            + Sync
            + 'static,
        ) -> crate::Result<()> {
            node_runner.device_endpoint(#link_id)?.admit_writers(admit);
            Ok(())
        }
    }
}

/// The write access of a contract that the node depends on: how it gets its
/// turn, when it writes, and who has it.
fn build_consumer_access(
    dependency: &DependencyContext,
    access: Option<WriteAccess>,
) -> TokenStream {
    let link_id = dependency.link_id.as_str();
    let accessor = build_bound_producer_accessor_fn(dependency);
    let turn_fn = match access {
        None => TokenStream::new(),
        Some(WriteAccess::OnDemand) => quote! {
            /// Asks for the exclusive write access to `device`, one of the
            /// devices bound to this slot. The answer comes at once: the grant,
            /// or `Error::WriteAccessHeld` with the writer that has it, or
            /// `Error::WriteAccessRefused` with another reason.
            ///
            /// The access stays with this node until `release`, also while the
            /// node sends nothing. Dropping the grant releases it too.
            /// `WriteGrant::ended` answers when it ends without a release.
            pub async fn acquire(
                node_runner: &crate::NodeRunner,
                device: &peppylib::messaging::ProducerRef,
            ) -> crate::Result<peppylib::write_access::WriteGrant> {
                node_runner.endpoint_writer(#link_id, device).await?.acquire().await
            }
        },
        Some(WriteAccess::WhileLinked) => quote! {
            /// Waits until this node has the write access to `device`, one of
            /// the devices bound to this slot. The access comes with the link,
            /// as soon as both nodes run, and stays until one of them ends or an
            /// operator frees the device. Answers `false` when this node shuts
            /// down first.
            pub async fn wait_linked(
                node_runner: &crate::NodeRunner,
                device: &peppylib::messaging::ProducerRef,
            ) -> crate::Result<bool> {
                Ok(node_runner.endpoint_writer(#link_id, device).await?.wait_linked().await)
            }

            /// Waits until this node has no write access to `device`, one of
            /// the devices bound to this slot: `device` ended, or an operator
            /// freed it. Stop what drives `device` then. Answers `false` when
            /// this node shuts down first.
            pub async fn wait_unlinked(
                node_runner: &crate::NodeRunner,
                device: &peppylib::messaging::ProducerRef,
            ) -> crate::Result<bool> {
                Ok(node_runner.endpoint_writer(#link_id, device).await?.wait_unlinked().await)
            }
        },
    };
    quote! {
        #accessor

        #turn_fn

        /// Who writes to `device`, one of the devices bound to this slot, and
        /// every change of it, "no writer" included. Asks the daemon of the
        /// device first, and fails when that daemon does not answer.
        pub async fn watch_writer(
            node_runner: &crate::NodeRunner,
            device: &peppylib::messaging::ProducerRef,
        ) -> crate::Result<peppylib::write_access::WriterWatch> {
            node_runner.watch_writer(#link_id, device).await
        }
    }
}
