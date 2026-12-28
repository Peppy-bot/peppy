//! Renderer for the generated `mock` category: one typed `Mock` per link
//! under `mock::{deps,pairings,observed}::<link_id>`, playing the dependency
//! (or pairing peer / observed source) over the real wire under the exact
//! identity the harness seeds. Everything node-invariant (readiness waits,
//! scripting queues, the action engine, producer-loss ordering) lives in
//! `peppylib::testing`; this file emits only the typed veneer: identity
//! consts, per-interface sub-modules reusing the production structs, and the
//! missing-direction codecs on the production schema keys (so the capnp
//! schema set gains zero files).

use super::super::testgen::{
    CommandsSpec, DepActionSpec, DepLinkSpec, DepServiceSpec, DepTopicSpec, MOCK_CORE_NODE,
    MOCK_PEER_LINK_ID, MOCK_SLOT, MOCK_SOURCE_LINK_ID, ObservedLinkSpec, PairTopicSpec,
    PairingLinkSpec, TargetSpec, TestGenRegistry, dep_member_name, mock_instance_id,
    reserved_member_owners, unreserved_member_name,
};
use super::scaffold::sanitize_rust_module_name;
use super::topics::{qos_profile_tokens, retention_tokens};
use super::write_access::CommandSchema;
use super::{
    GenerationContext, RustGenerator, build_deserialize_fn, build_fields_from_params,
    build_serialize_payload, collect_function_params, deserialize_format_fields,
    generate_assignments_from_struct, identifiers, map_declared_message_format, render_tokens,
};
use crate::error::Result;
use crate::generator::naming::{claim_sanitized_name, to_camel_case};
use crate::generator::types::{CommandTopic, InterfaceArtifact, InterfaceKind};
use config::node::{MessageFormat, WriteAccess};
use indexmap::IndexMap;
use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;

pub(super) fn render(generator: &mut RustGenerator, registry: &TestGenRegistry) -> Result<()> {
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

/// `SenderTarget` expression for the identity a mock impersonates. Expands
/// with a trailing `?`, so it must appear inside a `Result` function.
pub(super) fn target_expr(target: &TargetSpec) -> TokenStream {
    match target {
        TargetSpec::Node { name, tag } => {
            quote!(peppylib::messaging::SenderTarget::node(#name, #tag)?)
        }
        TargetSpec::Contract { name, tag } => {
            quote!(peppylib::messaging::SenderTarget::contract(#name, #tag)?)
        }
        TargetSpec::Pairing { name, tag } => {
            quote!(peppylib::messaging::SenderTarget::pairing(#name, #tag)?)
        }
    }
}

/// Path to a production generated module: `crate::<category>::<segments…>`,
/// each segment sanitized exactly like the tree writer sanitizes the on-disk
/// module names.
pub(super) fn production_module(category: &str, segments: &[&str]) -> TokenStream {
    let category_ident = Ident::new(category, Span::call_site());
    let segment_idents: Vec<Ident> = segments
        .iter()
        .map(|segment| Ident::new(&sanitize_rust_module_name(segment), Span::call_site()))
        .collect();
    quote!(crate::#category_ident #(::#segment_idents)*)
}

/// Claims `raw` as a unique member name (module + field) inside one link
/// mock; a collision (e.g. a topic and a service sharing a name on one link)
/// is a hard error naming both, mirroring the scaffold's collision policy.
fn claim_member_name(
    link_id: &str,
    raw: &str,
    owners: &mut std::collections::HashMap<String, String>,
) -> Result<Ident> {
    let sanitized = unreserved_member_name(link_id, raw, sanitize_rust_module_name);
    claim_sanitized_name(owners, &sanitized, "mock", &format!("{link_id}/{raw}"))?;
    Ok(Ident::new(&sanitized, Span::call_site()))
}

/// The schema-side inputs every generated codec shares: the schema key it
/// registers on, the struct prefix its capnp artifacts carry, and the message
/// format it walks.
#[derive(Clone, Copy)]
pub(super) struct CodecSpec<'a> {
    pub schema_key: &'a str,
    pub struct_prefix: &'a str,
    pub format: &'a MessageFormat,
}

/// A `fn #fn_ident(value: &#ty) -> peppylib::Payload`
/// serializer over an existing struct, registered on the spec's schema key
/// (dedupes onto the production schema file).
pub(super) fn build_struct_serializer(
    generator: &mut RustGenerator,
    fn_ident: &Ident,
    spec: CodecSpec<'_>,
    value_ty: &TokenStream,
) -> Result<TokenStream> {
    let CodecSpec {
        schema_key,
        struct_prefix,
        format,
    } = spec;
    let artifacts = map_declared_message_format(schema_key, format)?;
    let info = generator.register_schema(schema_key, struct_prefix, &artifacts)?;
    let builder_type = info.builder_type_tokens();
    let builder_ident = Ident::new("root", Span::call_site());
    let value_ident = Ident::new("value", Span::call_site());
    let assignments = generate_assignments_from_struct(&builder_ident, format, &value_ident)?;
    let body = build_serialize_payload(&builder_type, &[], &assignments);
    Ok(quote! {
        fn #fn_ident(value: &#value_ty) -> peppylib::Payload {
            #body
        }
    })
}

/// A `fn #fn_ident(payload: &[u8]) -> crate::Result<#return_ty>` deserializer
/// constructing `#return_ty { … }`. `nested_prefix` must match the prefix the
/// module defining `#return_ty` used for its nested companion structs, so the
/// emitted references resolve (the veneer glob-imports that module).
/// `context_label` names the message in the errors of the deserializer.
pub(super) fn build_struct_deserializer(
    generator: &mut RustGenerator,
    fn_ident: &Ident,
    spec: CodecSpec<'_>,
    context_label: &str,
    return_ty: &TokenStream,
    nested_prefix: &str,
) -> Result<TokenStream> {
    let CodecSpec {
        schema_key,
        struct_prefix,
        format,
    } = spec;
    let artifacts = map_declared_message_format(schema_key, format)?;
    let info = generator.register_schema(schema_key, struct_prefix, &artifacts)?;
    let reader_type = info.reader_type_tokens();
    let context_expr = quote!(String::from(#context_label));
    let (field_statements, field_inits) =
        deserialize_format_fields(format, nested_prefix, &context_expr)?;
    let result_expr = quote!(#return_ty { #(#field_inits),* });
    Ok(build_deserialize_fn(
        fn_ident,
        format,
        &reader_type,
        &context_expr,
        return_ty,
        &field_statements,
        &result_expr,
    ))
}

/// A locally-defined struct (plus its nested companions) and the
/// deserializer that constructs it.
pub(super) struct LocalStructCodec {
    pub struct_items: Vec<TokenStream>,
    pub deserializer: TokenStream,
}

/// A locally-defined `struct_name` struct (plus nested companions, prefixed
/// by `struct_name`) and its deserializer, for directions where production
/// defines no struct: topics the node emits (the producer side only
/// serializes) and the feedback and result of an action the node exposes.
pub(super) fn build_local_struct_with_deserializer(
    generator: &mut RustGenerator,
    spec: CodecSpec<'_>,
    context_label: &str,
    struct_name: &str,
    fn_ident: &Ident,
) -> Result<LocalStructCodec> {
    let CodecSpec {
        schema_key,
        struct_prefix,
        format,
    } = spec;
    let artifacts = map_declared_message_format(schema_key, format)?;
    let mut context = GenerationContext::default();
    let struct_ident = Ident::new(struct_name, Span::call_site());
    let params = collect_function_params(Some(&artifacts), struct_name, &mut context)?;
    context.add_struct(struct_ident.clone(), build_fields_from_params(&params));
    let struct_items = context.into_tokens();

    let info = generator.register_schema(schema_key, struct_prefix, &artifacts)?;
    let reader_type = info.reader_type_tokens();
    let context_expr = quote!(String::from(#context_label));
    let (field_statements, field_inits) =
        deserialize_format_fields(format, struct_name, &context_expr)?;
    let return_ty = quote!(#struct_ident);
    let result_expr = quote!(#struct_ident { #(#field_inits),* });
    let deserializer = build_deserialize_fn(
        fn_ident,
        format,
        &reader_type,
        &context_expr,
        &return_ty,
        &field_statements,
        &result_expr,
    );
    Ok(LocalStructCodec {
        struct_items,
        deserializer,
    })
}

/// The local `Message` struct of a topic the node emits and its
/// deserializer, as one item list.
pub(super) fn build_local_message_with_deserializer(
    generator: &mut RustGenerator,
    spec: CodecSpec<'_>,
    context_label: &str,
    fn_ident: &Ident,
) -> Result<TokenStream> {
    let LocalStructCodec {
        struct_items,
        deserializer,
    } = build_local_struct_with_deserializer(generator, spec, context_label, "Message", fn_ident)?;
    Ok(quote! {
        #( #struct_items )*
        #deserializer
    })
}

// ---------------------------------------------------------------------------
// deps
// ---------------------------------------------------------------------------

/// Where the mock of a dependency slot serves: its instance itself, or an
/// endpoint of it for a contract. The members of the mock take the endpoint in
/// `param` and pass it on.
struct MockAddress {
    target: TokenStream,
    /// The parameter that carries the endpoint, or nothing.
    param: TokenStream,
    /// The argument for `param` in `Mock::start_as`, or nothing.
    arg: TokenStream,
    /// The `link_id` of the topics of the mock.
    link_id: TokenStream,
    /// What its services and actions are served as.
    served: TokenStream,
}

impl MockAddress {
    fn of(target: &TargetSpec) -> Self {
        let at_an_endpoint = target.is_at_an_endpoint();
        let target = target_expr(target);
        if !at_an_endpoint {
            return Self {
                served: target.clone(),
                target,
                param: TokenStream::new(),
                arg: TokenStream::new(),
                link_id: quote!(None),
            };
        }
        Self {
            served: quote!(#target.at(endpoint.clone())),
            target,
            param: quote!(endpoint: &peppylib::messaging::EndpointRef,),
            arg: quote!(&endpoint,),
            link_id: quote!(Some(&endpoint.to_wire_segment())),
        }
    }

    /// The items that name a mock by the target of a link to it: the accessors
    /// of its wire identity, what `start_as` says about its target, and the
    /// statement that reads this target.
    fn items(&self) -> AddressItems {
        if self.param.is_empty() {
            return AddressItems {
                accessors: quote! {
                    /// The default mock's wire identity, as the harness seeds it.
                    pub fn producer_ref() -> peppylib::messaging::ProducerRef {
                        producer_ref_for(MOCK_INSTANCE_ID)
                    }

                    /// [`producer_ref`] under an explicit instance id (multi-instance slots).
                    pub fn producer_ref_for(
                        instance_id: &str,
                    ) -> peppylib::messaging::ProducerRef {
                        peppylib::messaging::ProducerRef::new(MOCK_CORE_NODE, instance_id)
                    }
                },
                start_doc: quote! {
                    /// [`Mock::start`] under an explicit instance id, for slots bound
                    /// to several mock instances.
                },
                start_param: quote!(instance_id: &str),
                read_target: TokenStream::new(),
            };
        }
        AddressItems {
            accessors: quote! {
                /// The implementation slot of a mock whose target names none.
                pub const MOCK_SLOT: &str = #MOCK_SLOT;

                /// The default mock's wire identity, as the harness seeds it.
                pub fn producer_ref() -> crate::Result<peppylib::messaging::ProducerRef> {
                    producer_ref_for(MOCK_INSTANCE_ID)
                }

                /// [`producer_ref`] of the mock that [`Mock::start_as`] starts for
                /// `target`.
                pub fn producer_ref_for(
                    target: &str,
                ) -> crate::Result<peppylib::messaging::ProducerRef> {
                    let (instance_id, endpoint) =
                        peppylib::testing::mock_address(target, MOCK_SLOT)?;
                    Ok(peppylib::messaging::ProducerRef::new(MOCK_CORE_NODE, instance_id)
                        .at(endpoint))
                }
            },
            start_doc: quote! {
                /// [`Mock::start`] for an explicit target, written as a launcher
                /// writes the target of a link: `<instance_id>/<slot>/<endpoint>` for
                /// a named endpoint, `<instance_id>/<slot>`, or `<instance_id>` for
                /// the slot [`MOCK_SLOT`]. Mocks of one instance are its endpoints.
            },
            start_param: quote!(target: &str),
            read_target: quote! {
                let (instance_id, endpoint) =
                    peppylib::testing::mock_address(target, MOCK_SLOT)?;
                let instance_id = instance_id.as_str();
            },
        }
    }
}

struct AddressItems {
    accessors: TokenStream,
    start_doc: TokenStream,
    start_param: TokenStream,
    read_target: TokenStream,
}

struct MemberModule {
    module: TokenStream,
    module_ident: Ident,
    field_ty: TokenStream,
    construct: TokenStream,
}

/// The four derived lists every mock-module assembly needs, from one
/// `members` vector, one helper so a new derived list lands in all three
/// mock kinds (deps, pairings, observed) at once.
struct MemberParts<'a> {
    modules: Vec<&'a TokenStream>,
    fields: Vec<TokenStream>,
    constructs: Vec<&'a TokenStream>,
    field_names: Vec<&'a Ident>,
}

fn member_parts(members: &[MemberModule]) -> MemberParts<'_> {
    MemberParts {
        modules: members.iter().map(|member| &member.module).collect(),
        fields: members
            .iter()
            .map(|member| {
                let name = &member.module_ident;
                let ty = &member.field_ty;
                quote!(pub #name: #ty)
            })
            .collect(),
        constructs: members.iter().map(|member| &member.construct).collect(),
        field_names: members.iter().map(|member| &member.module_ident).collect(),
    }
}

fn render_dep_link(
    generator: &mut RustGenerator,
    link_id: &str,
    spec: &DepLinkSpec,
) -> Result<String> {
    let mut owners = reserved_member_owners();
    let mut members: Vec<MemberModule> = Vec::new();
    let address = MockAddress::of(&spec.target);

    for topic in &spec.topics {
        let member = dep_member_name(link_id, &topic.module_link, &topic.name);
        let module_ident = claim_member_name(link_id, &member, &mut owners)?;
        members.push(render_dep_topic(generator, topic, &address, module_ident)?);
    }
    for service in &spec.services {
        let member = dep_member_name(link_id, &service.module_link, &service.name);
        let module_ident = claim_member_name(link_id, &member, &mut owners)?;
        members.push(render_dep_service(
            generator,
            &spec.producer_name,
            service,
            &address,
            module_ident,
        )?);
    }
    let mut action_stops: Vec<TokenStream> = Vec::with_capacity(spec.actions.len());
    for action in &spec.actions {
        let member = dep_member_name(link_id, &action.module_link, &action.name);
        let module_ident = claim_member_name(link_id, &member, &mut owners)?;
        action_stops.push(quote!(self.#module_ident.stop();));
        members.push(render_dep_action(
            generator,
            &spec.producer_name,
            action,
            &address,
            module_ident,
        )?);
    }
    let device = match &spec.commands {
        Some(commands) => render_device(generator, link_id, commands, &mut owners, &mut members)?,
        None => DeviceTokens::default(),
    };

    let default_instance = mock_instance_id(link_id);
    let AddressItems {
        accessors,
        start_doc,
        start_param,
        read_target,
    } = address.items();
    let MemberParts {
        modules,
        fields,
        constructs,
        field_names,
    } = member_parts(&members);
    let DeviceTokens {
        field: device_field,
        construct: device_construct,
        init: device_init,
        stop: device_stop,
        modules: device_modules,
    } = device;

    let doc = format!(
        "Mock producer for the `{link_id}` dependency slot: plays the dependency over the \
         real wire under the identity the harness seeds into the slot's bound set. One \
         messaging session per mock, so [`Mock::stop`] is a whole-producer loss."
    );
    let tokens = quote! {
        #![doc = #doc]

        /// This node's consumer-slot link_id.
        pub const LINK_ID: &str = #link_id;
        /// Core-node segment of the mock's wire identity.
        pub const MOCK_CORE_NODE: &str = #MOCK_CORE_NODE;
        /// Default instance segment of the mock's wire identity.
        pub const MOCK_INSTANCE_ID: &str = #default_instance;

        #accessors

        /// One mocked producer instance for this slot. Fields are the typed
        /// per-interface surfaces; construct with [`Mock::start`].
        pub struct Mock {
            _session: peppylib::MessengerHandle,
            #device_field
            #( #fields ),*
        }

        impl Mock {
            /// Connects a dedicated session and declares every interface of
            /// this dependency now (publishers, queryables, action engines),
            /// under the default [`MOCK_INSTANCE_ID`].
            pub async fn start(
                router: &peppylib::testing::EphemeralRouter,
            ) -> crate::Result<Self> {
                Self::start_as(router, MOCK_INSTANCE_ID).await
            }

            #start_doc
            pub async fn start_as(
                router: &peppylib::testing::EphemeralRouter,
                #start_param,
            ) -> crate::Result<Self> {
                #read_target
                let session = router.connect().await?;
                #device_construct
                #( #constructs )*
                Ok(Self {
                    _session: session,
                    #device_init
                    #( #field_names ),*
                })
            }

            /// Simulates this producer dying mid-flight, deterministically:
            /// live action goals are disarmed (their eventual drop emits no
            /// clean close), then every declaration and the session drop,
            /// releasing the liveliness tokens consumers latch on.
            pub fn stop(self) {
                #device_stop
                #( #action_stops )*
            }
        }

        #( #modules )*
        #( #device_modules )*
    };
    Ok(render_tokens(&tokens))
}

fn render_dep_topic(
    generator: &mut RustGenerator,
    spec: &DepTopicSpec,
    address: &MockAddress,
    module_ident: Ident,
) -> Result<MemberModule> {
    let MockAddress {
        target,
        param,
        arg,
        link_id,
        ..
    } = address;
    let topic_name = spec.name.as_str();
    let production = production_module("consumed_topics", &[&spec.module_link, topic_name]);
    // `module_link` is the slot's consumer-side link_id, the same value
    // `add_consumed_topic` keys the schema on. The mock must pass exactly what
    // the consumer passes so both resolve one per-slot capnp file (and the
    // `register_schema` mismatch guard sees identical text, not a collision).
    let schema_key =
        crate::generator::naming::consumed_topic_schema_key(&spec.module_link, topic_name);
    let struct_prefix = format!(
        "{}{}",
        to_camel_case(&crate::generator::naming::sanitize_component(
            &spec.module_link
        )),
        to_camel_case(&crate::generator::naming::sanitize_component(topic_name)),
    );
    let serialize_ident = Ident::new("serialize_message", Span::call_site());
    let serializer = build_struct_serializer(
        generator,
        &serialize_ident,
        CodecSpec {
            schema_key: &schema_key,
            struct_prefix: &struct_prefix,
            format: &spec.format,
        },
        &quote!(Message),
    )?;

    let retention = retention_tokens(spec.retention);
    let doc = format!(
        "Typed mock publisher for the consumed topic `{topic_name}`: publishes over the \
         real wire as this mock's identity; the first publish waits for the node's \
         subscription to match (no sleeps), and no subscriber within the readiness \
         timeout is a loud error."
    );
    let module = quote! {
        #[doc = #doc]
        pub mod #module_ident {
            pub use #production::Message;
            #[allow(unused_imports)]
            use #production::*;

            pub struct Publisher {
                core: peppylib::testing::TestTopicPublisher,
            }

            impl Publisher {
                pub(super) async fn declare(
                    session: &peppylib::MessengerHandle,
                    instance_id: &str,
                    #param
                ) -> crate::Result<Self> {
                    let core = peppylib::testing::TestTopicPublisher::declare(
                        session,
                        super::MOCK_CORE_NODE,
                        instance_id,
                        #target,
                        #link_id,
                        #topic_name,
                        peppylib::config::QoSProfile::Standard,
                        #retention,
                    )
                    .await?;
                    Ok(Self { core })
                }

                /// Publishes one typed message; lazily waits for the node's
                /// subscription before the first delivery.
                pub async fn publish(&self, message: &Message) -> crate::Result<()> {
                    self.core.publish(serialize_message(message)).await
                }

                /// Waits until the node's subscription for this topic is
                /// visible; returns whether it matched within `timeout`.
                pub async fn wait_for_subscriber(
                    &self,
                    timeout: std::time::Duration,
                ) -> crate::Result<bool> {
                    self.core.wait_for_subscriber(timeout).await
                }
            }

            #serializer
        }
    };
    Ok(MemberModule {
        module,
        field_ty: quote!(#module_ident::Publisher),
        construct: quote! {
            let #module_ident =
                #module_ident::Publisher::declare(&session, instance_id, #arg).await?;
        },
        module_ident,
    })
}

/// What a contract slot with consumer-emitted topics adds to its mock, which
/// is then a device. Empty for every other slot.
#[derive(Default)]
struct DeviceTokens {
    field: TokenStream,
    construct: TokenStream,
    init: TokenStream,
    stop: TokenStream,
    /// The modules of the commands that the node only reads: the test declares
    /// their publishers, so the mock holds none.
    modules: Vec<TokenStream>,
}

/// How the node uses one command of its slot.
#[derive(Default)]
struct CommandUse<'a> {
    written: Option<&'a CommandTopic>,
    read: Option<&'a CommandTopic>,
}

fn render_device(
    generator: &mut RustGenerator,
    link_id: &str,
    spec: &CommandsSpec,
    owners: &mut std::collections::HashMap<String, String>,
    members: &mut Vec<MemberModule>,
) -> Result<DeviceTokens> {
    let mut uses: IndexMap<&str, CommandUse<'_>> = IndexMap::new();
    for topic in spec.written.iter().flat_map(|written| &written.topics) {
        uses.entry(&topic.name).or_default().written = Some(topic);
    }
    for topic in &spec.read {
        uses.entry(&topic.name).or_default().read = Some(topic);
    }
    let mut modules = Vec::new();
    for (name, command) in uses {
        let module_ident = claim_member_name(link_id, name, owners)?;
        let module = render_device_command(generator, link_id, &command, &module_ident)?;
        if command.written.is_none() {
            modules.push(module);
            continue;
        }
        members.push(MemberModule {
            module,
            field_ty: quote!(#module_ident::Subscription),
            construct: quote! {
                let #module_ident = #module_ident::Subscription::open(&device).await?;
            },
            module_ident,
        });
    }

    let (name, tag) = (spec.contract_name.as_str(), spec.contract_tag.as_str());
    Ok(DeviceTokens {
        field: quote! {
            /// The mock as a device: who writes to it, other writers beside the
            /// node, and the end of a turn.
            pub device: peppylib::testing::HarnessDevice,
        },
        construct: quote! {
            let device = peppylib::testing::HarnessDevice::mock(
                &session,
                &peppylib::messaging::ProducerRef::new(MOCK_CORE_NODE, instance_id)
                    .at(endpoint.clone()),
                peppylib::write_access::ContractKey::new(#name, #tag),
            )
            .await?;
        },
        init: quote!(device,),
        stop: quote!(self.device.stop();),
        modules,
    })
}

pub(super) fn write_access_tokens(access: WriteAccess) -> TokenStream {
    match access {
        WriteAccess::WhileLinked => quote!(peppylib::write_access::WriteAccess::WhileLinked),
        WriteAccess::OnDemand => quote!(peppylib::write_access::WriteAccess::OnDemand),
    }
}

/// The module of one command of a mocked device: the subscription to what the
/// node sends, and the publisher of what the node reads.
fn render_device_command(
    generator: &mut RustGenerator,
    link_id: &str,
    command: &CommandUse<'_>,
    module_ident: &Ident,
) -> Result<TokenStream> {
    let mut items = Vec::new();
    if let Some(topic) = command.read {
        let schema = CommandSchema::of_consumer(link_id, topic);
        let production = production_module("consumed_topics", &[link_id, &topic.name]);
        items.push(quote! {
            pub use #production::Message;
            #[allow(unused_imports)]
            use #production::*;
        });
        items.push(render_command_publisher(generator, &schema, topic)?);
    }
    if let Some(topic) = command.written {
        let topic_name = topic.name.as_str();
        let schema = CommandSchema::of_consumer(link_id, topic);
        let codec = CodecSpec {
            schema_key: &schema.key,
            struct_prefix: &schema.prefix,
            format: &topic.message_format,
        };
        let context_label = format!("mock device receive {topic_name}");
        let fn_ident = Ident::new("deserialize_message", Span::call_site());
        items.push(if command.read.is_some() {
            build_struct_deserializer(
                generator,
                &fn_ident,
                codec,
                &context_label,
                &quote!(Message),
                "Message",
            )?
        } else {
            build_local_message_with_deserializer(generator, codec, &context_label, &fn_ident)?
        });
        let qos = qos_profile_tokens(&topic.qos_profile);
        items.push(quote! {
            /// A held subscription to every command that the node sends to this
            /// mock on this topic. It keeps the newest commands the test has not
            /// read, up to the queue size of the topic's QoS tier, and its
            /// unread commands never hold up the other messages to the mock's
            /// session.
            pub struct Subscription {
                inner: peppylib::testing::HarnessCommands,
            }

            impl Subscription {
                pub(super) async fn open(
                    device: &peppylib::testing::HarnessDevice,
                ) -> crate::Result<Self> {
                    let inner = device.commands(#topic_name, #qos).await?;
                    Ok(Self { inner })
                }

                /// Awaits the node's next command, with the turn that it was
                /// sent under: `device.turn()` is the one that the mock takes
                /// commands of now. `Ok(None)` once the mock's session closes.
                #[allow(clippy::should_implement_trait)]
                pub async fn next(
                    &mut self,
                ) -> crate::Result<Option<(peppylib::write_access::TurnId, Message)>> {
                    let Some((turn, message)) = self.inner.on_next_message().await else {
                        return Ok(None);
                    };
                    let message = deserialize_message(message.payload_bytes().as_ref())?;
                    Ok(Some((turn, message)))
                }
            }
        });
    }
    let doc = "Typed commands of this mocked device.";
    Ok(quote! {
        #[doc = #doc]
        pub mod #module_ident {
            #( #items )*
        }
    })
}

/// The typed publisher of a command that a mocked writer sends, over the
/// `Message` struct in scope.
pub(super) fn render_command_publisher(
    generator: &mut RustGenerator,
    schema: &CommandSchema,
    topic: &CommandTopic,
) -> Result<TokenStream> {
    let serializer = build_struct_serializer(
        generator,
        &Ident::new("serialize_message", Span::call_site()),
        CodecSpec {
            schema_key: &schema.key,
            struct_prefix: &schema.prefix,
            format: &topic.message_format,
        },
        &quote!(Message),
    )?;
    let topic_name = topic.name.as_str();
    let qos = qos_profile_tokens(&topic.qos_profile);
    Ok(quote! {
        /// The commands of one mocked writer on this topic.
        pub struct Publisher {
            core: peppylib::testing::MockCommandPublisher,
        }

        impl Publisher {
            /// Declares the publisher of `writer`, which
            /// `HarnessDevice::writer_as` links to the device.
            pub async fn declare(
                writer: &peppylib::testing::MockWriter,
            ) -> crate::Result<Self> {
                let core = writer.publisher(#topic_name, #qos).await?;
                Ok(Self { core })
            }

            /// Publishes one command under the turn that the writer has now, or
            /// under none while it has none. The first publish waits for the
            /// subscription of the device.
            pub async fn publish(&self, message: &Message) -> crate::Result<()> {
                self.core.publish(serialize_message(message)).await
            }

            /// Publishes one command under `turn`, which may have ended: a late
            /// command that the device must drop.
            pub async fn publish_in_turn(
                &self,
                turn: peppylib::write_access::TurnId,
                message: &Message,
            ) -> crate::Result<()> {
                self.core.publish_in_turn(turn, serialize_message(message)).await
            }
        }

        #serializer
    })
}

fn render_dep_service(
    generator: &mut RustGenerator,
    producer_name: &str,
    spec: &DepServiceSpec,
    address: &MockAddress,
    module_ident: Ident,
) -> Result<MemberModule> {
    let MockAddress {
        param, arg, served, ..
    } = address;
    let service_name = spec.name.as_str();
    let production = production_module("consumed_services", &[&spec.module_link, service_name]);
    let request_key =
        crate::generator::naming::consumed_service_request_schema_key(producer_name, service_name);
    let response_key =
        crate::generator::naming::consumed_service_response_schema_key(producer_name, service_name);
    let struct_prefix = identifiers::consumed_service_struct_prefix(service_name);

    let deserialize_ident = Ident::new("deserialize_request", Span::call_site());
    let serialize_ident = Ident::new("serialize_response", Span::call_site());

    let request_codec = match &spec.request {
        Some(format) => Some(build_struct_deserializer(
            generator,
            &deserialize_ident,
            CodecSpec {
                schema_key: &request_key,
                struct_prefix: &struct_prefix,
                format,
            },
            &format!("mock {service_name} request"),
            &quote!(Request),
            &struct_prefix,
        )?),
        None => None,
    };
    let response_codec = match &spec.response {
        Some(format) => Some(build_struct_serializer(
            generator,
            &serialize_ident,
            CodecSpec {
                schema_key: &response_key,
                struct_prefix: &struct_prefix,
                format,
            },
            &quote!(ResponseData),
        )?),
        None => None,
    };

    let request_reexport = spec
        .request
        .as_ref()
        .map(|_| quote!(pub use #production::Request;));
    let response_reexport = spec
        .response
        .as_ref()
        .map(|_| quote!(pub use #production::ResponseData;));

    let response_payload = if spec.response.is_some() {
        quote!(serialize_response(&response))
    } else {
        quote!(peppylib::Payload::new())
    };
    let response_param = if spec.response.is_some() {
        quote!(response: ResponseData)
    } else {
        quote!()
    };

    // Request-less services park callers just the same, but there is nothing
    // to decode: next_request yields only the responder, and the capture
    // buffer degrades to a call count.
    let (next_request_method, captured_method) = if spec.request.is_some() {
        (
            quote! {
                /// The next unscripted request, decoded, with the responder
                /// the test must use to answer it. Errors after `timeout`.
                pub async fn next_request(
                    &self,
                    timeout: std::time::Duration,
                ) -> crate::Result<(Request, Responder)> {
                    let (context, responder) = self.core.next_request(timeout).await?;
                    let request = deserialize_request(
                        context.message().payload_bytes().as_ref(),
                    )?;
                    Ok((request, Responder { inner: responder }))
                }
            },
            quote! {
                /// Every request received so far (scripted and manual alike),
                /// decoded, in arrival order.
                pub fn captured(&self) -> crate::Result<Vec<Request>> {
                    self.core
                        .captured()
                        .iter()
                        .map(|captured| {
                            deserialize_request(captured.message.payload_bytes().as_ref())
                        })
                        .collect()
                }
            },
        )
    } else {
        (
            quote! {
                /// Parks until the node's next unscripted call, returning the
                /// responder the test must use to answer it. Errors after
                /// `timeout`.
                pub async fn next_request(
                    &self,
                    timeout: std::time::Duration,
                ) -> crate::Result<Responder> {
                    let (_context, responder) = self.core.next_request(timeout).await?;
                    Ok(Responder { inner: responder })
                }
            },
            quote! {
                /// How many calls the node has made so far.
                pub fn captured_count(&self) -> usize {
                    self.core.captured().len()
                }
            },
        )
    };

    let enqueue_doc = "Enqueues one response to be served automatically to the next \
                       inbound request (FIFO across repeated calls); only unscripted \
                       requests park for `next_request`.";
    let doc = format!(
        "Typed mock server for the consumed service `{service_name}`: a background pump \
         captures every request; scripted responses serve automatically, unscripted \
         requests park for `next_request`."
    );
    let module = quote! {
        #[doc = #doc]
        pub mod #module_ident {
            #request_reexport
            #response_reexport
            pub use #production::{Failure, FailureKind};
            #[allow(unused_imports)]
            use #production::*;

            pub struct Service {
                core: peppylib::testing::MockServiceCore,
            }

            /// Answers exactly one parked request; consumed by use.
            pub struct Responder {
                inner: peppylib::messaging::ServiceResponder,
            }

            impl Service {
                pub(super) async fn listen(
                    session: &peppylib::MessengerHandle,
                    instance_id: &str,
                    #param
                ) -> crate::Result<Self> {
                    let core = peppylib::testing::MockServiceCore::listen(
                        session,
                        super::MOCK_CORE_NODE,
                        instance_id,
                        #served,
                        #service_name,
                    )
                    .await?;
                    Ok(Self { core })
                }

                #next_request_method

                #[doc = #enqueue_doc]
                pub fn enqueue_response(&self, #response_param) -> crate::Result<()> {
                    self.core.enqueue_response(#response_payload);
                    Ok(())
                }

                #captured_method
            }

            impl Responder {
                /// Sends the typed response for the parked request.
                pub async fn respond(self, #response_param) -> crate::Result<()> {
                    self.inner.respond(#response_payload).await
                }

                /// Answers the parked request with an error reply: a failure
                /// kind that this member declares and a message.
                pub async fn respond_failure(
                    self,
                    kind: FailureKind,
                    message: impl Into<String>,
                ) -> crate::Result<()> {
                    self.inner
                        .respond_failure(Failure::new(kind, message).to_wire())
                        .await
                }
            }

            #request_codec
            #response_codec
        }
    };
    Ok(MemberModule {
        module,
        field_ty: quote!(#module_ident::Service),
        construct: quote! {
            let #module_ident =
                #module_ident::Service::listen(&session, instance_id, #arg).await?;
        },
        module_ident,
    })
}

fn render_dep_action(
    generator: &mut RustGenerator,
    producer_name: &str,
    spec: &DepActionSpec,
    address: &MockAddress,
    module_ident: Ident,
) -> Result<MemberModule> {
    let MockAddress {
        param, arg, served, ..
    } = address;
    let action_name = spec.name.as_str();
    let production = production_module("consumed_actions", &[&spec.module_link, action_name]);
    let keys = crate::generator::naming::consumed_action_schema_keys(producer_name, action_name);
    let action_struct_name = format!(
        "{}Action",
        identifiers::consumed_action_type_prefix(producer_name, action_name)
    );
    let has_feedback = spec.messages.feedback.is_some();

    let mut codecs: Vec<TokenStream> = Vec::new();
    let mut reexports: Vec<TokenStream> = Vec::new();
    if spec.messages.goal_request.is_some() {
        reexports.push(quote!(pub use #production::GoalRequest;));
    }
    if spec.messages.goal_response.is_some() {
        reexports.push(quote!(pub use #production::GoalResponseData;));
    }
    if spec.messages.feedback.is_some() {
        reexports.push(quote!(pub use #production::FeedbackMessage;));
    }
    if spec.messages.result_response.is_some() {
        reexports.push(quote!(pub use #production::ResultResponseData;));
    }

    // Goal request: the node serializes, the mock decodes (reusing the
    // production `GoalRequest` struct, whose nested companions carry the
    // `{Action}Goal` prefix).
    let request_field = if let Some(format) = &spec.messages.goal_request {
        let fn_ident = Ident::new("deserialize_goal_request", Span::call_site());
        codecs.push(build_struct_deserializer(
            generator,
            &fn_ident,
            CodecSpec {
                schema_key: &keys.goal_request,
                struct_prefix: &format!("{action_struct_name}GoalMessage"),
                format,
            },
            &format!("mock {action_name} goal request"),
            &quote!(GoalRequest),
            &format!("{action_struct_name}Goal"),
        )?);
        Some(quote! {
            /// The decoded goal request.
            pub request: GoalRequest,
        })
    } else {
        None
    };
    let decode_request = if spec.messages.goal_request.is_some() {
        quote! {
            let request = deserialize_goal_request(pending.request_bytes())?;
        }
    } else {
        quote!()
    };
    let request_init = if spec.messages.goal_request.is_some() {
        quote!(request,)
    } else {
        quote!()
    };

    let (accept_param, accept_payload) = if let Some(format) = &spec.messages.goal_response {
        let fn_ident = Ident::new("serialize_goal_response", Span::call_site());
        codecs.push(build_struct_serializer(
            generator,
            &fn_ident,
            CodecSpec {
                schema_key: &keys.goal_response,
                struct_prefix: &format!("{action_struct_name}GoalResponse"),
                format,
            },
            &quote!(GoalResponseData),
        )?);
        (
            quote!(response: GoalResponseData),
            quote!(serialize_goal_response(&response)),
        )
    } else {
        (quote!(), quote!(peppylib::Payload::new()))
    };

    let publish_feedback_method = if let Some(format) = &spec.messages.feedback {
        let fn_ident = Ident::new("serialize_feedback", Span::call_site());
        codecs.push(build_struct_serializer(
            generator,
            &fn_ident,
            CodecSpec {
                schema_key: &keys.feedback,
                struct_prefix: &format!("{action_struct_name}FeedbackMessage"),
                format,
            },
            &quote!(FeedbackMessage),
        )?);
        quote! {
            /// Publishes one typed feedback message for this goal.
            pub async fn publish_feedback(
                &self,
                feedback: &FeedbackMessage,
            ) -> crate::Result<()> {
                let payload = serialize_feedback(feedback);
                let payload = peppylib::messaging::NonEmptyPayload::try_new(payload)
                    .map_err(|_| peppylib::PeppyError::Io(std::io::Error::other(
                        "feedback serialized to zero bytes; empty is reserved for \
                         end-of-stream",
                    )))?;
                self.context.publish_feedback(payload).await?;
                Ok(())
            }
        }
    } else {
        quote!()
    };

    let (complete_param, complete_payload) = if let Some(format) = &spec.messages.result_response {
        let fn_ident = Ident::new("serialize_result", Span::call_site());
        codecs.push(build_struct_serializer(
            generator,
            &fn_ident,
            CodecSpec {
                schema_key: &keys.result_response,
                struct_prefix: &format!("{action_struct_name}ResultResponse"),
                format,
            },
            &quote!(ResultResponseData),
        )?);
        (
            Some(quote!(result: &ResultResponseData)),
            quote!(serialize_result(result)),
        )
    } else {
        (None, quote!(peppylib::Payload::new()))
    };
    let cancelled_params =
        std::iter::once(quote!(reason: impl Into<String>)).chain(complete_param.clone());

    let doc = format!(
        "Typed mock action server for the consumed action `{action_name}`, on the real \
         `ConcurrentAction` engine: identical goal lifecycle to a production producer, \
         plus deterministic producer-loss via the owning mock's `stop()`."
    );
    let module = quote! {
        #[doc = #doc]
        pub mod #module_ident {
            #( #reexports )*
            #[allow(unused_imports)]
            use #production::*;

            pub use #production::{Failure, FailureKind};

            pub struct Action {
                core: peppylib::testing::MockActionServerCore,
            }

            impl Action {
                pub(super) async fn expose(
                    session: &peppylib::MessengerHandle,
                    instance_id: &str,
                    #param
                ) -> crate::Result<Self> {
                    let core = peppylib::testing::MockActionServerCore::expose(
                        session,
                        super::MOCK_CORE_NODE,
                        instance_id,
                        #served,
                        #action_name,
                        #has_feedback,
                    )
                    .await?;
                    Ok(Self { core })
                }

                /// Parks until the node sends a goal, bounded by `timeout`;
                /// the returned goal awaits the test's admission decision.
                pub async fn next_goal(
                    &mut self,
                    timeout: std::time::Duration,
                ) -> crate::Result<PendingGoal> {
                    let pending = self.core.next_goal(timeout).await?;
                    #decode_request
                    Ok(PendingGoal { pending, #request_init })
                }

                pub(super) fn stop(self) {
                    self.core.stop();
                }
            }

            /// A goal received by the mock, awaiting accept/refuse.
            pub struct PendingGoal {
                pending: peppylib::testing::MockPendingGoal,
                #request_field
            }

            impl PendingGoal {
                /// The client-generated correlation id for this goal.
                pub fn goal_id(&self) -> &str {
                    self.pending.goal_id()
                }

                /// Accepts the goal; the returned handle drives feedback and
                /// completion.
                pub async fn accept(self, #accept_param) -> crate::Result<ActiveGoal> {
                    let context = self.pending.accept(#accept_payload).await?;
                    Ok(ActiveGoal { context })
                }

                /// Refuses the goal with a failure kind that this member
                /// declares and a message. A refusal carries no goal
                /// response.
                pub async fn refuse(
                    self,
                    kind: FailureKind,
                    message: impl Into<String>,
                ) -> crate::Result<()> {
                    self.pending.refuse(Failure::new(kind, message).to_wire()).await
                }
            }

            /// An accepted goal: drives feedback and terminal completion.
            pub struct ActiveGoal {
                context: std::sync::Arc<peppylib::messaging::GoalContext>,
            }

            impl ActiveGoal {
                #publish_feedback_method

                /// Resolves when this goal receives its cancel signal: a
                /// cancel request of the node, or the end of the node.
                pub async fn cancel_signal(&self) {
                    self.context.cancel_signal().await
                }

                /// Whether this goal received its cancel signal.
                pub fn is_cancelled(&self) -> bool {
                    self.context.is_cancelled()
                }

                /// Why this goal received its cancel signal; `None` before
                /// it did. `CancelCause::reason` gives a reason for
                /// `complete_cancelled`.
                pub fn cancel_cause(&self) -> Option<peppylib::messaging::CancelCause> {
                    self.context.cancel_cause()
                }

                /// Ends the goal with the status completed: a success.
                pub async fn complete(&self, #complete_param) -> crate::Result<()> {
                    self.context.complete(#complete_payload).await?;
                    Ok(())
                }

                /// Ends the goal with the status failed: a failure kind
                /// that this member declares, a message, and no result.
                pub async fn fail(
                    &self,
                    kind: FailureKind,
                    message: impl Into<String>,
                ) -> crate::Result<()> {
                    self.context.fail(Failure::new(kind, message).to_wire()).await?;
                    Ok(())
                }

                /// Ends the goal with the status cancelled, for `reason`.
                pub async fn complete_cancelled(
                    &self,
                    #(#cancelled_params),*
                ) -> crate::Result<()> {
                    self.context
                        .complete_cancelled(reason, #complete_payload)
                        .await?;
                    Ok(())
                }
            }

            #( #codecs )*
        }
    };
    Ok(MemberModule {
        module,
        field_ty: quote!(#module_ident::Action),
        construct: quote! {
            let #module_ident =
                #module_ident::Action::expose(&session, instance_id, #arg).await?;
        },
        module_ident,
    })
}

// ---------------------------------------------------------------------------
// pairings
// ---------------------------------------------------------------------------

fn render_pairing_link(
    generator: &mut RustGenerator,
    link_id: &str,
    spec: &PairingLinkSpec,
) -> Result<String> {
    let mut owners = reserved_member_owners();
    let mut members: Vec<MemberModule> = Vec::new();
    let pairing_target = target_expr(&TargetSpec::Pairing {
        name: spec.pairing_name.clone(),
        tag: spec.pairing_tag.clone(),
    });

    // Topics the node consumes: the mock publishes as the paired peer.
    for topic in &spec.node_consumes {
        let module_ident = claim_member_name(link_id, &topic.name, &mut owners)?;
        members.push(render_pair_publisher(
            generator,
            link_id,
            topic,
            &pairing_target,
            module_ident,
        )?);
    }
    // Topics the node emits: the mock subscribes, triple-pinned to the node.
    for topic in &spec.node_emits {
        let module_ident = claim_member_name(link_id, &topic.name, &mut owners)?;
        members.push(render_pair_subscription(
            generator,
            link_id,
            topic,
            &pairing_target,
            module_ident,
        )?);
    }

    let default_instance = mock_instance_id(link_id);
    let pairing_name = spec.pairing_name.as_str();
    let pairing_tag = spec.pairing_tag.as_str();
    let MemberParts {
        modules,
        fields,
        constructs,
        field_names,
    } = member_parts(&members);

    let doc = format!(
        "Mock peer for the `{link_id}` pairing slot: publishes the topics the node \
         consumes to the node's slot and holds pinned subscriptions to the topics \
         the node emits, under the pin identity the harness seeds (`peer_info()`); \
         a multi slot starts several instances with distinct instance ids."
    );
    let tokens = quote! {
        #![doc = #doc]

        /// This node's own pairing-slot link_id.
        pub const LINK_ID: &str = #link_id;
        pub const PAIRING_NAME: &str = #pairing_name;
        pub const PAIRING_TAG: &str = #pairing_tag;
        /// The mock peer's own (complementary) slot id: what the node's
        /// `paired()` reports as `peer_link_id` under the harness.
        pub const PEER_LINK_ID: &str = #MOCK_PEER_LINK_ID;
        /// Core-node segment of the mock's wire identity.
        pub const MOCK_CORE_NODE: &str = #MOCK_CORE_NODE;
        /// Default instance segment of the mock's wire identity.
        pub const MOCK_INSTANCE_ID: &str = #default_instance;

        /// The default mock peer's wire identity.
        pub fn producer_ref() -> peppylib::messaging::ProducerRef {
            peppylib::messaging::ProducerRef::new(MOCK_CORE_NODE, MOCK_INSTANCE_ID)
        }

        /// The full pin identity the harness seeds for this slot: what the
        /// node's `paired()` / `wait_paired()` resolve to.
        pub fn peer_info() -> peppylib::messaging::PeerInfo {
            peer_info_for(MOCK_INSTANCE_ID)
        }

        /// [`peer_info`] under an explicit instance id (multi slots): the
        /// `info` of the member the node's `peers()` lists for it.
        pub fn peer_info_for(instance_id: &str) -> peppylib::messaging::PeerInfo {
            peppylib::messaging::PeerInfo {
                producer: peppylib::messaging::ProducerRef::new(MOCK_CORE_NODE, instance_id),
                peer_link_id: PEER_LINK_ID.to_string(),
            }
        }

        /// One mock peer instance for this slot; construct with
        /// [`Mock::start`] / [`Mock::start_as`].
        pub struct Mock {
            _session: peppylib::MessengerHandle,
            #( #fields ),*
        }

        impl Mock {
            /// Connects a dedicated session, declares the peer publishers and
            /// opens the pinned subscriptions to the node's emissions, under
            /// the default [`MOCK_INSTANCE_ID`]. `node_instance_id` is the
            /// node-under-test's instance id (the harness passes its own).
            pub async fn start(
                router: &peppylib::testing::EphemeralRouter,
                node_instance_id: &str,
            ) -> crate::Result<Self> {
                Self::start_as(router, MOCK_INSTANCE_ID, node_instance_id).await
            }

            /// [`Mock::start`] under an explicit instance id, for pairing
            /// several mock peers into one multi slot.
            pub async fn start_as(
                router: &peppylib::testing::EphemeralRouter,
                instance_id: &str,
                node_instance_id: &str,
            ) -> crate::Result<Self> {
                let session = router.connect().await?;
                // The node under test on its slot: the peer every publisher
                // of this mock addresses and every subscription pins.
                let node = peppylib::messaging::PeerInfo {
                    producer: peppylib::messaging::ProducerRef::new(
                        peppylib::testing::STANDALONE_CORE_NODE,
                        node_instance_id,
                    ),
                    peer_link_id: LINK_ID.to_string(),
                };
                #( #constructs )*
                Ok(Self {
                    _session: session,
                    #( #field_names ),*
                })
            }

            /// Simulates the peer disappearing: every declaration and the
            /// session drop.
            pub fn stop(self) {}
        }

        #( #modules )*
    };
    Ok(render_tokens(&tokens))
}

fn render_pair_publisher(
    generator: &mut RustGenerator,
    link_id: &str,
    spec: &PairTopicSpec,
    pairing_target: &TokenStream,
    module_ident: Ident,
) -> Result<MemberModule> {
    let topic_name = spec.name.as_str();
    let production = production_module("paired_topics", &[link_id, topic_name]);
    let schema_key = crate::generator::naming::peer_schema_key(link_id, topic_name);
    let schema_prefix = to_camel_case(&schema_key);
    let qos = qos_profile_tokens(&spec.qos);
    let serialize_ident = Ident::new("serialize_message", Span::call_site());
    let serializer = build_struct_serializer(
        generator,
        &serialize_ident,
        CodecSpec {
            schema_key: &schema_key,
            struct_prefix: &schema_prefix,
            format: &spec.format,
        },
        &quote!(Message),
    )?;

    let doc = format!(
        "Typed peer publisher for `{topic_name}` (the node consumes this direction): \
         publishes from the mock peer's slot to the node's slot, so the node's \
         pinned subscription receives it."
    );
    let module = quote! {
        #[doc = #doc]
        pub mod #module_ident {
            pub use #production::Message;
            #[allow(unused_imports)]
            use #production::*;

            pub struct Publisher {
                core: peppylib::testing::TestTopicPublisher,
            }

            impl Publisher {
                pub(super) async fn declare(
                    session: &peppylib::MessengerHandle,
                    instance_id: &str,
                    node: &peppylib::messaging::PeerInfo,
                ) -> crate::Result<Self> {
                    let core = peppylib::testing::TestTopicPublisher::declare_to_peer(
                        session,
                        super::MOCK_CORE_NODE,
                        instance_id,
                        #pairing_target,
                        super::PEER_LINK_ID,
                        #topic_name,
                        #qos,
                        node.clone(),
                    )
                    .await?;
                    Ok(Self { core })
                }

                /// Publishes one typed message; lazily waits for the node's
                /// pinned subscription before the first delivery.
                pub async fn publish(&self, message: &Message) -> crate::Result<()> {
                    self.core.publish(serialize_message(message)).await
                }

                /// Waits until the node's pinned subscription is visible;
                /// returns whether it matched within `timeout`.
                pub async fn wait_for_subscriber(
                    &self,
                    timeout: std::time::Duration,
                ) -> crate::Result<bool> {
                    self.core.wait_for_subscriber(timeout).await
                }
            }

            #serializer
        }
    };
    Ok(MemberModule {
        module,
        field_ty: quote!(#module_ident::Publisher),
        construct: quote! {
            let #module_ident =
                #module_ident::Publisher::declare(&session, instance_id, &node).await?;
        },
        module_ident,
    })
}

fn render_pair_subscription(
    generator: &mut RustGenerator,
    link_id: &str,
    spec: &PairTopicSpec,
    pairing_target: &TokenStream,
    module_ident: Ident,
) -> Result<MemberModule> {
    let topic_name = spec.name.as_str();
    let schema_key = crate::generator::naming::peer_schema_key(link_id, topic_name);
    let schema_prefix = to_camel_case(&schema_key);
    let qos = qos_profile_tokens(&spec.qos);
    let deserialize_ident = Ident::new("deserialize_message", Span::call_site());
    // The node-emitted direction has no production consumer struct (the
    // production module only serializes), so the veneer defines its own.
    let message_and_deserializer = build_local_message_with_deserializer(
        generator,
        CodecSpec {
            schema_key: &schema_key,
            struct_prefix: &schema_prefix,
            format: &spec.format,
        },
        &format!("mock peer receive {topic_name}"),
        &deserialize_ident,
    )?;

    let doc = format!(
        "Typed subscription to `{topic_name}` (the node emits this direction): pinned \
         to the node's identity and slot id exactly as a real paired peer would be."
    );
    let module = quote! {
        #[doc = #doc]
        pub mod #module_ident {
            /// A held subscription to the node's emissions on this slot. It
            /// keeps the newest messages the test has not read, up to the
            /// queue size of the topic's QoS tier: when the queue is full, a
            /// new message drops the oldest unread one. A test can leave it
            /// unread, and its unread messages never hold up the other
            /// messages to the mock's session.
            pub struct Subscription {
                inner: peppylib::messaging::Subscription,
            }

            impl Subscription {
                pub(super) async fn open(
                    session: &peppylib::MessengerHandle,
                    instance_id: &str,
                    node: &peppylib::messaging::PeerInfo,
                ) -> crate::Result<Self> {
                    // The exact wire shape of a paired peer's subscription:
                    // node identity, pairing target, the node's own slot
                    // link_id and the mock's own slot all pinned. No
                    // pin-following, since the mock's peer (the node under
                    // test) is known from construction.
                    let inner = peppylib::testing::subscribe_peer_pinned(
                        session,
                        super::MOCK_CORE_NODE,
                        instance_id,
                        super::PEER_LINK_ID,
                        #pairing_target,
                        &node.producer,
                        super::LINK_ID,
                        #topic_name,
                        #qos,
                    )
                    .await?;
                    Ok(Self { inner })
                }

                /// Awaits the node's next message on this topic; `Ok(None)`
                /// once the mock's session closes.
                #[allow(clippy::should_implement_trait)]
                pub async fn next(&mut self) -> crate::Result<Option<Message>> {
                    let Some(message) = self.inner.on_next_message().await else {
                        return Ok(None);
                    };
                    let message = deserialize_message(message.payload_bytes().as_ref())?;
                    Ok(Some(message))
                }
            }

            #message_and_deserializer
        }
    };
    Ok(MemberModule {
        module,
        field_ty: quote!(#module_ident::Subscription),
        construct: quote! {
            let #module_ident =
                #module_ident::Subscription::open(&session, instance_id, &node).await?;
        },
        module_ident,
    })
}

// ---------------------------------------------------------------------------
// observed
// ---------------------------------------------------------------------------

fn render_observed_link(
    generator: &mut RustGenerator,
    link_id: &str,
    spec: &ObservedLinkSpec,
) -> Result<String> {
    let mut owners = reserved_member_owners();
    let mut members: Vec<MemberModule> = Vec::new();
    let pairing_target = target_expr(&TargetSpec::Pairing {
        name: spec.pairing_name.clone(),
        tag: spec.pairing_tag.clone(),
    });

    for topic in &spec.topics {
        let module_ident = claim_member_name(link_id, &topic.name, &mut owners)?;
        members.push(render_observed_publisher(
            generator,
            link_id,
            topic,
            &pairing_target,
            module_ident,
        )?);
    }

    let default_instance = mock_instance_id(link_id);
    let pairing_name = spec.pairing_name.as_str();
    let pairing_tag = spec.pairing_tag.as_str();
    let MemberParts {
        modules,
        fields,
        constructs,
        field_names,
    } = member_parts(&members);

    let doc = format!(
        "Mock observed source for the `{link_id}` observer slot: a publish-only pairing \
         member under the source identity the harness seeds (`source()`); multi-member \
         slots start several instances with distinct instance ids."
    );
    let tokens = quote! {
        #![doc = #doc]

        /// This node's own observer-slot link_id.
        pub const LINK_ID: &str = #link_id;
        pub const PAIRING_NAME: &str = #pairing_name;
        pub const PAIRING_TAG: &str = #pairing_tag;
        /// The producer-side link_id mock sources publish under.
        pub const SOURCE_LINK_ID: &str = #MOCK_SOURCE_LINK_ID;
        /// The slot of the peer each mock source publishes to: a pairing
        /// emission names its peer, and the node observes every pair of the
        /// source's slot.
        pub const PEER_LINK_ID: &str = #MOCK_PEER_LINK_ID;
        /// Core-node segment of the mock's wire identity.
        pub const MOCK_CORE_NODE: &str = #MOCK_CORE_NODE;
        /// Default instance segment of the mock's wire identity.
        pub const MOCK_INSTANCE_ID: &str = #default_instance;

        /// The default mock source, as the harness seeds it.
        pub fn source() -> peppylib::messaging::ObservedSource {
            source_for(MOCK_INSTANCE_ID)
        }

        /// The peer a mock source under `instance_id` publishes to.
        pub fn peer_of(instance_id: &str) -> peppylib::messaging::PeerInfo {
            peppylib::messaging::PeerInfo {
                producer: peppylib::messaging::ProducerRef::new(
                    MOCK_CORE_NODE,
                    format!("{instance_id}-peer"),
                ),
                peer_link_id: PEER_LINK_ID.to_string(),
            }
        }

        /// [`source`] under an explicit instance id (multi-member slots).
        pub fn source_for(instance_id: &str) -> peppylib::messaging::ObservedSource {
            peppylib::messaging::ObservedSource {
                producer: peppylib::messaging::ProducerRef::new(MOCK_CORE_NODE, instance_id),
                source_link_id: SOURCE_LINK_ID.to_string(),
                peer: None,
            }
        }

        /// One mock source instance for this slot; construct with
        /// [`Mock::start`] / [`Mock::start_as`].
        pub struct Mock {
            _session: peppylib::MessengerHandle,
            #( #fields ),*
        }

        impl Mock {
            /// Connects a dedicated session and declares this source's
            /// publishers under the default [`MOCK_INSTANCE_ID`].
            pub async fn start(
                router: &peppylib::testing::EphemeralRouter,
            ) -> crate::Result<Self> {
                Self::start_as(router, MOCK_INSTANCE_ID).await
            }

            /// [`Mock::start`] under an explicit instance id, for observing
            /// several mock sources at once.
            pub async fn start_as(
                router: &peppylib::testing::EphemeralRouter,
                instance_id: &str,
            ) -> crate::Result<Self> {
                let session = router.connect().await?;
                #( #constructs )*
                Ok(Self {
                    _session: session,
                    #( #field_names ),*
                })
            }

            /// Simulates this source disappearing: every declaration and the
            /// session drop. (Standalone observation liveness never changes,
            /// so the node keeps observing; messages simply stop.)
            pub fn stop(self) {}
        }

        #( #modules )*
    };
    Ok(render_tokens(&tokens))
}

fn render_observed_publisher(
    generator: &mut RustGenerator,
    link_id: &str,
    spec: &PairTopicSpec,
    pairing_target: &TokenStream,
    module_ident: Ident,
) -> Result<MemberModule> {
    let topic_name = spec.name.as_str();
    let production = production_module("paired_topics", &[link_id, topic_name]);
    let schema_key = crate::generator::naming::peer_schema_key(link_id, topic_name);
    let schema_prefix = to_camel_case(&schema_key);
    let qos = qos_profile_tokens(&spec.qos);
    let serialize_ident = Ident::new("serialize_message", Span::call_site());
    let serializer = build_struct_serializer(
        generator,
        &serialize_ident,
        CodecSpec {
            schema_key: &schema_key,
            struct_prefix: &schema_prefix,
            format: &spec.format,
        },
        &quote!(Message),
    )?;

    let doc = format!(
        "Typed source publisher for the observed topic `{topic_name}`: publishes from \
         the mock source's slot to its own peer, so the node's generation-checked \
         observation subscription receives it."
    );
    let module = quote! {
        #[doc = #doc]
        pub mod #module_ident {
            pub use #production::Message;
            #[allow(unused_imports)]
            use #production::*;

            pub struct Publisher {
                core: peppylib::testing::TestTopicPublisher,
            }

            impl Publisher {
                pub(super) async fn declare(
                    session: &peppylib::MessengerHandle,
                    instance_id: &str,
                ) -> crate::Result<Self> {
                    let core = peppylib::testing::TestTopicPublisher::declare_to_peer(
                        session,
                        super::MOCK_CORE_NODE,
                        instance_id,
                        #pairing_target,
                        super::SOURCE_LINK_ID,
                        #topic_name,
                        #qos,
                        super::peer_of(instance_id),
                    )
                    .await?;
                    Ok(Self { core })
                }

                /// Publishes one typed message; lazily waits for the node's
                /// observation subscription before the first delivery.
                pub async fn publish(&self, message: &Message) -> crate::Result<()> {
                    self.core.publish(serialize_message(message)).await
                }

                /// Waits until the node's observation subscription is
                /// visible; returns whether it matched within `timeout`.
                pub async fn wait_for_subscriber(
                    &self,
                    timeout: std::time::Duration,
                ) -> crate::Result<bool> {
                    self.core.wait_for_subscriber(timeout).await
                }
            }

            #serializer
        }
    };
    Ok(MemberModule {
        module,
        field_ty: quote!(#module_ident::Publisher),
        construct: quote! {
            let #module_ident = #module_ident::Publisher::declare(&session, instance_id).await?;
        },
        module_ident,
    })
}
