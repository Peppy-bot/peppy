//! Renderer for the generated `fixtures` category: the per-node `Harness`
//! (ephemeral router + started mocks + seeded `StandaloneConfig` + running
//! node behind the readiness barriers) and typed observation clients for the
//! node's own surface (`emitted_topics` subscriptions, `exposed_services` /
//! `exposed_actions` identity-explicit callers). Lifecycle semantics live in
//! `peppylib::testing::HarnessCore`; this file contributes only what is
//! per-node: mock construction, seeding calls, readiness lists, and typed
//! codecs on the production schema keys.
//!
//! Skipped entirely when the backend was driven without
//! [`set_node_identity`](super::RustGenerator::set_node_identity): the
//! harness cannot pin the node's own targets without the manifest identity.

use super::super::testgen::{
    DepLinkSpec, EmittedSpec, ExposedActionSpec, ExposedServiceSpec, FIXTURE_CORE_NODE,
    FIXTURE_INSTANCE_ID, ObservedLinkSpec, PairingLinkSpec, TargetSpec, TestGenRegistry,
};
use super::identifiers::suffixed_rust_identifier;
use super::mock::{
    CodecSpec, build_local_message_with_deserializer, build_local_struct_with_deserializer,
    build_struct_deserializer, build_struct_serializer, production_module,
    render_command_publisher, target_expr, write_access_tokens,
};
use super::scaffold::sanitize_rust_module_name;
use super::topics::{qos_profile_tokens, retention_tokens};
use super::write_access::CommandSchema;
use super::{
    ResultDecoder, ResultOutcomeTokens, RustGenerator, build_result_outcome, doc_attrs,
    identifiers, render_tokens,
};
use crate::error::Result;
use crate::generator::naming::{claim_sanitized_name, sanitize_node_display_name, to_camel_case};
use crate::generator::types::{
    ContractOrigin, DeviceSlot, InterfaceArtifact, InterfaceKind, scoped_schema_key,
};
use config::node::Cardinality;
use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use std::collections::HashMap;
use std::path::Path;

pub(super) fn render(generator: &mut RustGenerator, registry: &TestGenRegistry) -> Result<()> {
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
        // The field ident is origin-scoped (contract-backed topics share
        // leaf names across links), so it doubles as the uniqueness key.
        claim_sanitized_name(
            &mut owners,
            &member.field.to_string(),
            "fixtures emitted",
            &spec.name,
        )?;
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

    let harness = render_harness(registry, &node_name, &node_tag, &emitted_members);
    generator.push_section(InterfaceArtifact {
        module_path: vec!["harness".to_string()],
        kind: InterfaceKind::Fixture,
        code_output: harness,
    });
    Ok(())
}

/// The node's own publish/serve identity for a surface, baked at generation
/// time: its contract target when contract-routed, else the manifest target.
fn own_target_expr(
    node_name: &str,
    node_tag: &str,
    origin: Option<&ContractOrigin>,
) -> TokenStream {
    match origin {
        Some(origin) => target_expr(&TargetSpec::Contract {
            name: origin.contract_name.clone(),
            tag: origin.contract_tag.clone(),
        }),
        None => target_expr(&TargetSpec::Node {
            name: node_name.to_string(),
            tag: node_tag.to_string(),
        }),
    }
}

/// How a fixture that has the `harness` addresses a surface of the node.
struct NodeAddress {
    /// The parameter that names the endpoint at a slot that offers several, or
    /// nothing.
    param: TokenStream,
    /// The doc lines of `param`, after the ones of the function.
    doc: TokenStream,
    /// The statement that binds `producer`, in a function that returns a
    /// `crate::Result`.
    producer: TokenStream,
}

impl NodeAddress {
    fn of(origin: Option<&ContractOrigin>) -> Self {
        let Some(origin) = origin else {
            return Self {
                param: TokenStream::new(),
                doc: TokenStream::new(),
                producer: quote!(let producer = harness.node_producer_ref();),
            };
        };
        let link_id = origin.link_id.as_str();
        if !origin.offers_named_endpoints() {
            return Self {
                param: TokenStream::new(),
                doc: TokenStream::new(),
                producer: quote!(let producer = harness.node_endpoint(#link_id)?;),
            };
        }
        let doc = doc_attrs(&[
            "",
            "`endpoint` names one of the endpoints of the slot: `<copy>.<part>`, or",
            "`<part>` outside a robot copy.",
        ]);
        let format = format!("{link_id}/{{endpoint}}");
        Self {
            param: quote!(endpoint: &str,),
            doc: quote!(#( #doc )*),
            producer: quote! {
                let endpoint = format!(#format);
                let producer = harness.node_endpoint(&endpoint)?;
            },
        }
    }
}

// ---------------------------------------------------------------------------
// emitted topics
// ---------------------------------------------------------------------------

struct EmittedMember {
    field: Ident,
    module: TokenStream,
    topic: String,
    origin_target: TokenStream,
    /// The slot whose one endpoint emits the topic, or `None` for a topic of
    /// the node itself.
    slot: Option<String>,
}

/// The fixture of an emitted topic. The harness subscribes to the topics that
/// the node emits as long as it runs, which the member stands for; a test
/// subscribes to the ones of an endpoint that the node opens.
fn render_emitted_topic(
    generator: &mut RustGenerator,
    node_name: &str,
    node_tag: &str,
    spec: &EmittedSpec,
) -> Result<(InterfaceArtifact, Option<EmittedMember>)> {
    let topic_name = spec.name.as_str();
    let fn_name = identifiers::rust_identifier_or(topic_name, "topic");
    let schema_key = scoped_schema_key(spec.origin.as_ref(), &fn_name);
    let schema_prefix = to_camel_case(&fn_name);
    let target = own_target_expr(node_name, node_tag, spec.origin.as_ref());
    let qos = qos_profile_tokens(&spec.qos);
    let retention = retention_tokens(spec.retention);

    let deserialize_ident = Ident::new("deserialize_message", Span::call_site());
    // The emitted direction has no production consumer struct (the node-side
    // module only serializes), so the fixtures module defines its own.
    let message_and_deserializer = build_local_message_with_deserializer(
        generator,
        CodecSpec {
            schema_key: &schema_key,
            struct_prefix: &schema_prefix,
            format: &spec.format,
        },
        &format!("fixtures observe {topic_name}"),
        &deserialize_ident,
    )?;

    let named_by_the_test = spec
        .origin
        .as_ref()
        .is_some_and(ContractOrigin::offers_named_endpoints);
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
    let open = |session: TokenStream| {
        quote! {
            peppylib::TopicMessenger::subscribe(
                #session,
                #FIXTURE_CORE_NODE,
                #FIXTURE_INSTANCE_ID,
                #target,
                #topic_name,
                &producer,
                #qos,
                #retention,
                peppylib::messaging::TopicBuffer::KeepLatest,
            )
            .await?
        }
    };
    let (reader_field, subscribe) = if named_by_the_test {
        let NodeAddress {
            param,
            doc,
            producer,
        } = NodeAddress::of(spec.origin.as_ref());
        let open = open(quote!(harness.session()));
        (
            quote! {
                /// The mocked reader of this subscription.
                _reader: peppylib::testing::HarnessReader,
            },
            quote! {
                /// Subscribes to this topic at one endpoint, also before the node
                /// opens it, and links a mocked reader to the endpoint for as long
                /// as the subscription is kept.
                #doc
                pub async fn subscribe(
                    harness: &crate::fixtures::harness::Harness,
                    #param
                ) -> crate::Result<Subscription> {
                    #producer
                    let inner = #open;
                    harness
                        .wait_publisher_ready(&peppylib::testing::PublisherReadiness {
                            target: #target,
                            link_id: producer
                                .endpoint
                                .as_ref()
                                .map(peppylib::messaging::EndpointRef::to_wire_segment),
                            peer: None,
                            device: None,
                            topic: #topic_name.to_string(),
                        })
                        .await?;
                    let reader = harness.reader_as(#FIXTURE_INSTANCE_ID, &endpoint).await?;
                    Ok(Subscription { inner, _reader: reader })
                }
            },
        )
    } else {
        let producer = if let Some(origin) = &spec.origin {
            let link_id = origin.link_id.as_str();
            quote!(peppylib::testing::node_endpoint(node_instance_id, #link_id)?)
        } else {
            quote! {
                peppylib::messaging::ProducerRef::new(
                    peppylib::testing::STANDALONE_CORE_NODE,
                    node_instance_id,
                )
            }
        };
        let open = open(quote!(session));
        (
            TokenStream::new(),
            quote! {
                pub(crate) async fn subscribe(
                    session: &peppylib::MessengerHandle,
                    node_instance_id: &str,
                ) -> crate::Result<Subscription> {
                    let producer = #producer;
                    let inner = #open;
                    Ok(Subscription { inner })
                }
            },
        )
    };
    let module = quote! {
        #![doc = #doc]

        /// A held subscription to the node's emissions on this topic. It
        /// keeps the newest messages the test has not read, up to the queue
        /// size of the topic's QoS tier, or its retention depth when that is
        /// larger: when the queue is full, a new message drops the oldest
        /// unread one. A test can leave it unread, and its unread messages
        /// never hold up the other messages to the harness's session.
        pub struct Subscription {
            inner: peppylib::messaging::Subscription,
            #reader_field
        }

        #subscribe

        impl Subscription {
            /// Awaits the node's next message on this topic; `Ok(None)` once
            /// the fixture session closes.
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
    };

    let mut module_path = vec!["emitted_topics".to_string()];
    match &spec.origin {
        Some(origin) => module_path.extend(origin.module_path_for(topic_name)),
        None => module_path.push(topic_name.to_string()),
    }
    // Contract-backed topics nest under their link_id in the tree; the flat
    // Emitted field mirrors that scoping so same-name topics from different
    // links coexist.
    let field_name = match &spec.origin {
        Some(origin) => format!("{}_{}", origin.link_id, topic_name),
        None => topic_name.to_string(),
    };
    let field = Ident::new(&sanitize_rust_module_name(&field_name), Span::call_site());
    // The module path already starts with the `emitted_topics` category, so
    // it is the whole path of this module under `crate::fixtures`.
    let segments: Vec<&str> = module_path.iter().map(String::as_str).collect();
    let production_path = production_module("fixtures", &segments);
    let member = (!named_by_the_test).then(|| EmittedMember {
        field,
        module: production_path,
        topic: topic_name.to_string(),
        origin_target: target.clone(),
        slot: spec.origin.as_ref().map(|origin| origin.link_id.clone()),
    });
    Ok((
        InterfaceArtifact {
            module_path,
            kind: InterfaceKind::Fixture,
            code_output: render_tokens(&module),
        },
        member,
    ))
}

// ---------------------------------------------------------------------------
// commands of a contract that the node implements
// ---------------------------------------------------------------------------

fn render_commands(generator: &mut RustGenerator, slot: &DeviceSlot) -> Result<()> {
    let link_id = slot.origin.link_id.as_str();
    for topic in &slot.commands {
        let topic_name = topic.name.as_str();
        let production = production_module("consumed_topics", &[link_id, topic_name]);
        let schema = CommandSchema::of_device(&slot.origin, topic);
        let publisher = render_command_publisher(generator, &schema, topic)?;
        let linked_by = if slot.offers_named_endpoints() {
            "`Harness::device`"
        } else {
            "`Harness::devices`"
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
            code_output: render_tokens(&quote! {
                #![doc = #doc]

                pub use #production::Message;
                #[allow(unused_imports)]
                use #production::*;

                #publisher
            }),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// exposed services
// ---------------------------------------------------------------------------

fn render_exposed_service(
    generator: &mut RustGenerator,
    node_name: &str,
    node_tag: &str,
    spec: &ExposedServiceSpec,
) -> Result<InterfaceArtifact> {
    let service_name = spec.name.as_str();
    let fn_name = identifiers::rust_identifier_or(service_name, "service");
    let request_key = scoped_schema_key(spec.origin.as_ref(), &fn_name);
    let response_key = scoped_schema_key(spec.origin.as_ref(), &format!("{fn_name}_response"));
    let schema_prefix = to_camel_case(&fn_name);
    let target = own_target_expr(node_name, node_tag, spec.origin.as_ref());

    let mut module_path = vec!["exposed_services".to_string()];
    match &spec.origin {
        Some(origin) => module_path.extend(origin.module_path_for(service_name)),
        None => module_path.push(service_name.to_string()),
    }
    let surface_segments: Vec<&str> = module_path[1..].iter().map(String::as_str).collect();
    let production = production_module("exposed_services", &surface_segments);

    let serialize_ident = Ident::new("serialize_request", Span::call_site());
    let deserialize_ident = Ident::new("deserialize_response", Span::call_site());

    let mut reexports: Vec<TokenStream> = Vec::new();
    let mut codecs: Vec<TokenStream> = Vec::new();

    let (request_param, request_payload) = match &spec.request {
        Some(format) => {
            reexports.push(quote!(pub use #production::RequestData;));
            codecs.push(build_struct_serializer(
                generator,
                &serialize_ident,
                CodecSpec {
                    schema_key: &request_key,
                    struct_prefix: &schema_prefix,
                    format,
                },
                &quote!(RequestData),
            )?);
            (
                quote!(request: &RequestData,),
                quote!(serialize_request(request)),
            )
        }
        None => (quote!(), quote!(peppylib::Payload::new())),
    };

    let (return_ty, decode_response) = match &spec.response {
        Some(format) => {
            reexports.push(quote!(pub use #production::Response;));
            codecs.push(build_struct_deserializer(
                generator,
                &deserialize_ident,
                CodecSpec {
                    schema_key: &response_key,
                    struct_prefix: &format!("{schema_prefix}Response"),
                    format,
                },
                &format!("fixtures poll {service_name} response"),
                &quote!(Response),
                "Response",
            )?);
            (
                quote!(Response),
                quote!(deserialize_response(
                    response_message.payload_bytes().as_ref()
                )),
            )
        }
        None => (
            quote!(()),
            quote! {{
                let _ = response_message;
                Ok(())
            }},
        ),
    };

    let doc = format!(
        "Identity-explicit caller for the node's exposed service `{service_name}`: polls \
         from the fixture session, pinned to the node under test, gating on reachability \
         first (the fixture session is a fresh caller)."
    );
    let NodeAddress {
        param: endpoint_param,
        doc: endpoint_doc,
        producer,
    } = NodeAddress::of(spec.origin.as_ref());
    let module = quote! {
        #![doc = #doc]

        #( #reexports )*
        pub use #production::{Failure, FailureKind};
        #[allow(unused_imports)]
        use #production::*;

        /// Polls the node's service once and decodes the reply. `timeout`
        /// bounds the reachability gate and the poll individually. An error
        /// reply of the node is `Error::ServiceFailed`: `Failure::of` reads
        /// its failure.
        #endpoint_doc
        pub async fn poll(
            harness: &crate::fixtures::harness::Harness,
            #endpoint_param
            #request_param
            timeout: std::time::Duration,
        ) -> crate::Result<#return_ty> {
            #producer
            peppylib::testing::wait_service_reachable(
                harness.session(),
                #FIXTURE_CORE_NODE,
                #FIXTURE_INSTANCE_ID,
                #target,
                #service_name,
                &producer,
                timeout,
            )
            .await?;
            let response_message = peppylib::ServiceMessenger::poll(
                harness.session(),
                #FIXTURE_CORE_NODE,
                #FIXTURE_INSTANCE_ID,
                #target,
                #service_name,
                peppylib::messaging::ServiceTarget::Producer(&producer),
                #request_payload,
                timeout,
            )
            .await
            .map_err(Failure::reject_undeclared_kind)?;
            #decode_response
        }

        #( #codecs )*
    };
    Ok(InterfaceArtifact {
        module_path,
        kind: InterfaceKind::Fixture,
        code_output: render_tokens(&module),
    })
}

// ---------------------------------------------------------------------------
// exposed actions
// ---------------------------------------------------------------------------

fn render_exposed_action(
    generator: &mut RustGenerator,
    node_name: &str,
    node_tag: &str,
    spec: &ExposedActionSpec,
) -> Result<InterfaceArtifact> {
    let action_name = spec.name.as_str();
    let base_name = identifiers::rust_identifier_or(action_name, "action");
    let goal_key = scoped_schema_key(spec.origin.as_ref(), &format!("{base_name}_goal"));
    let goal_response_key =
        scoped_schema_key(spec.origin.as_ref(), &format!("{base_name}_goal_response"));
    let feedback_key =
        scoped_schema_key(spec.origin.as_ref(), &format!("emit_{base_name}_feedback"));
    let result_key = scoped_schema_key(
        spec.origin.as_ref(),
        &format!("{base_name}_result_response"),
    );
    let action_prefix = to_camel_case(&base_name);
    let target = own_target_expr(node_name, node_tag, spec.origin.as_ref());

    let mut module_path = vec!["exposed_actions".to_string()];
    match &spec.origin {
        Some(origin) => module_path.extend(origin.module_path_for(action_name)),
        None => module_path.push(sanitize_node_display_name(action_name)),
    }
    let surface_segments: Vec<&str> = module_path[1..].iter().map(String::as_str).collect();
    let production = production_module("exposed_actions", &surface_segments);

    let mut reexports: Vec<TokenStream> = Vec::new();
    let mut codecs: Vec<TokenStream> = Vec::new();
    let mut extra_items: Vec<TokenStream> = Vec::new();

    // Goal request: fixtures serialize (production only deserializes).
    let (goal_param, goal_payload) = match &spec.goal_request {
        Some(format) => {
            reexports.push(quote!(pub use #production::GoalRequestData;));
            let fn_ident = Ident::new("serialize_goal_request", Span::call_site());
            codecs.push(build_struct_serializer(
                generator,
                &fn_ident,
                CodecSpec {
                    schema_key: &goal_key,
                    struct_prefix: &format!("{action_prefix}Goal"),
                    format,
                },
                &quote!(GoalRequestData),
            )?);
            (
                quote!(request: &GoalRequestData,),
                quote!(serialize_goal_request(request)),
            )
        }
        None => (quote!(), quote!(peppylib::Payload::new())),
    };

    // Goal response: fixtures deserialize into the production `GoalResponse`.
    let (data_field, decode_goal_response, data_init) = match &spec.goal_response {
        Some(format) => {
            reexports.push(quote!(pub use #production::GoalResponse;));
            let fn_ident = Ident::new("deserialize_goal_response", Span::call_site());
            codecs.push(build_struct_deserializer(
                generator,
                &fn_ident,
                CodecSpec {
                    schema_key: &goal_response_key,
                    struct_prefix: &format!("{action_prefix}GoalResponse"),
                    format,
                },
                &format!("fixtures {action_name} goal response"),
                &quote!(GoalResponse),
                "GoalResponse",
            )?);
            (
                quote! {
                    /// The declared goal response of an accepted goal;
                    /// `None` for a refused goal.
                    pub data: Option<GoalResponse>,
                },
                quote! {
                    let data = match &reply.answer {
                        peppylib::messaging::GoalAnswer::Accepted(response) => {
                            Some(deserialize_goal_response(response.as_ref())?)
                        }
                        peppylib::messaging::GoalAnswer::Refused(_) => None,
                    };
                },
                quote!(data,),
            )
        }
        None => (quote!(), quote!(), quote!()),
    };

    // Feedback: fixtures deserialize; production defines no struct.
    let feedback_method = match &spec.feedback {
        Some(format) => {
            let feedback = build_local_struct_with_deserializer(
                generator,
                CodecSpec {
                    schema_key: &feedback_key,
                    struct_prefix: &format!("{action_prefix}Feedback"),
                    format,
                },
                &format!("fixtures {action_name} feedback"),
                "Feedback",
                &Ident::new("deserialize_feedback", Span::call_site()),
            )?;
            extra_items.extend(feedback.struct_items);
            codecs.push(feedback.deserializer);
            quote! {
                /// Receives the next decoded feedback message for this goal.
                ///
                /// Terminal errors that end a drain loop:
                /// `Error::ActionFeedbackChannelClosed` on a clean close,
                /// `Error::ActionFeedbackProducerGone` when the node instance
                /// disappeared without closing the stream, and
                /// `Error::ActionFeedbackOverflow` when this caller fell
                /// behind by more unread messages than its bound.
                pub async fn on_next_feedback(&mut self) -> crate::Result<Feedback> {
                    let feedback = self.inner.on_next_feedback().await?;
                    let payload = feedback.payload_bytes();
                    deserialize_feedback(payload.as_ref())
                }
            }
        }
        None => quote!(),
    };

    // Result: fixtures deserialize; production defines no struct.
    let result_decoder = match &spec.result {
        Some(format) => {
            let data_name = "ResultData";
            let fn_ident = Ident::new("deserialize_result", Span::call_site());
            let result = build_local_struct_with_deserializer(
                generator,
                CodecSpec {
                    schema_key: &result_key,
                    struct_prefix: &format!("{action_prefix}ResultResponse"),
                    format,
                },
                &format!("fixtures {action_name} result"),
                data_name,
                &fn_ident,
            )?;
            extra_items.extend(result.struct_items);
            codecs.push(result.deserializer);
            Some(ResultDecoder {
                data_ident: Ident::new(data_name, Span::call_site()),
                deserialize_fn_ident: fn_ident,
            })
        }
        None => None,
    };
    let ResultOutcomeTokens {
        variants: outcome_variants,
        decode: decode_result,
    } = build_result_outcome(
        &Ident::new("ResultOutcome", Span::call_site()),
        result_decoder.as_ref(),
    );

    let doc = format!(
        "Identity-explicit caller for the node's exposed action `{action_name}`: drives \
         the full goal lifecycle from the fixture session, pinned to the node under \
         test, gating on reachability first."
    );
    let NodeAddress {
        param: endpoint_param,
        doc: endpoint_doc,
        producer,
    } = NodeAddress::of(spec.origin.as_ref());
    let module = quote! {
        #![doc = #doc]

        #( #reexports )*
        pub use #production::{Failure, FailureKind};
        #[allow(unused_imports)]
        use #production::*;

        #( #extra_items )*

        /// A goal in flight against the node's action.
        pub struct GoalHandle {
            messenger: peppylib::MessengerHandle,
            inner: peppylib::messaging::ActionGoalHandle,
            /// Whether the node accepted the goal: `refusal` is `None`.
            pub accepted: bool,
            /// The failure the node refused the goal with; `None` for an
            /// accepted goal.
            pub refusal: Option<Failure>,
            #data_field
        }

        /// Sends a goal to the node and decodes the admission reply. The
        /// handle keeps up to `feedback_bound` unread feedback messages.
        #endpoint_doc
        pub async fn send_goal(
            harness: &crate::fixtures::harness::Harness,
            #endpoint_param
            #goal_param
            feedback_bound: peppylib::messaging::FeedbackBound,
            timeout: std::time::Duration,
        ) -> crate::Result<GoalHandle> {
            #producer
            peppylib::testing::wait_action_reachable(
                harness.session(),
                #FIXTURE_CORE_NODE,
                #FIXTURE_INSTANCE_ID,
                #target,
                #action_name,
                &producer,
                timeout,
            )
            .await?;
            let inner = peppylib::ActionMessenger::send_goal(
                harness.session(),
                #FIXTURE_CORE_NODE,
                #FIXTURE_INSTANCE_ID,
                #target,
                #action_name,
                Some(&producer),
                #goal_payload,
                feedback_bound,
                timeout,
            )
            .await?;
            let reply = inner.goal_reply();
            let refusal = reply.refusal().map(Failure::from_wire).transpose()?;
            #decode_goal_response
            Ok(GoalHandle {
                messenger: harness.session().clone(),
                accepted: refusal.is_none(),
                inner,
                refusal,
                #data_init
            })
        }

        /// How a finished goal ended.
        #[derive(Debug, Clone)]
        #[allow(dead_code)]
        pub enum ResultOutcome {
            #outcome_variants
        }

        /// The decoded result reply.
        #[derive(Debug, Clone)]
        #[allow(dead_code)]
        pub struct ResultResponse {
            pub instance_id: String,
            pub core_node: String,
            pub outcome: ResultOutcome,
        }

        /// Cancel acknowledgement states, mirroring the runtime's.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[allow(dead_code)]
        pub enum CancelState {
            Signalled,
            AlreadyTerminal,
            Unknown,
        }

        impl GoalHandle {
            #feedback_method

            /// Requests cancellation of this goal.
            pub async fn cancel_goal(
                &self,
                timeout: std::time::Duration,
            ) -> crate::Result<CancelState> {
                let response = peppylib::ActionMessenger::cancel_goal(
                    &self.messenger,
                    &self.inner,
                    timeout,
                )
                .await?;
                let state = match peppylib::messaging::decode_cancel_ack(
                    response.payload_bytes().as_ref(),
                )? {
                    peppylib::messaging::CancelState::Signalled => CancelState::Signalled,
                    peppylib::messaging::CancelState::AlreadyTerminal => {
                        CancelState::AlreadyTerminal
                    }
                    peppylib::messaging::CancelState::Unknown => CancelState::Unknown,
                };
                Ok(state)
            }

            /// Retrieves the goal's terminal result.
            pub async fn get_result(
                &self,
                timeout: std::time::Duration,
            ) -> crate::Result<ResultResponse> {
                let reply = peppylib::ActionMessenger::request_result(
                    &self.messenger,
                    &self.inner,
                    timeout,
                )
                .await?;
                #decode_result
                Ok(ResultResponse {
                    instance_id: reply.instance_id,
                    core_node: reply.core_node,
                    outcome,
                })
            }
        }

        #( #codecs )*
    };
    Ok(InterfaceArtifact {
        module_path,
        kind: InterfaceKind::Fixture,
        code_output: render_tokens(&module),
    })
}

// ---------------------------------------------------------------------------
// harness
// ---------------------------------------------------------------------------

/// The pieces of the harness that every slot contributes to, in slot
/// order: the `Config` knobs and their defaults, the mock starts, the
/// seeding calls and the readiness statements.
#[derive(Default)]
struct HarnessParts {
    config_fields: Vec<TokenStream>,
    config_defaults: Vec<TokenStream>,
    mock_starts: Vec<TokenStream>,
    seeding: Vec<TokenStream>,
    publisher_readiness: Vec<TokenStream>,
    service_readiness: Vec<TokenStream>,
}

/// The started mocks of one slot kind: the fields of its mocks struct and
/// the locals that initialize them.
#[derive(Default)]
struct MockGroup {
    fields: Vec<TokenStream>,
    inits: Vec<Ident>,
}

fn render_harness(
    registry: &TestGenRegistry,
    node_name: &str,
    node_tag: &str,
    emitted_members: &[EmittedMember],
) -> String {
    let mut parts = HarnessParts::default();
    let mut dep_mocks = MockGroup::default();
    let mut pairing_mocks = MockGroup::default();
    let mut observed_mocks = MockGroup::default();

    for (link_id, spec) in &registry.deps {
        render_dep_harness_parts(link_id, spec, &mut parts, &mut dep_mocks);
    }
    for (link_id, spec) in &registry.pairings {
        render_pairing_harness_parts(link_id, spec, &mut parts, &mut pairing_mocks);
    }
    for (link_id, spec) in &registry.observed {
        render_observed_harness_parts(link_id, spec, &mut parts, &mut observed_mocks);
    }

    // Emitted-topic subscriptions: opened on the fixture session before the
    // node boots, then barriered on.
    let mut emitted_fields: Vec<TokenStream> = Vec::new();
    let mut emitted_subscribes: Vec<TokenStream> = Vec::new();
    let mut emitted_inits: Vec<&Ident> = Vec::new();
    for member in emitted_members {
        let field = &member.field;
        let module = &member.module;
        let topic = member.topic.as_str();
        let target = &member.origin_target;
        let link_id = if let Some(slot) = &member.slot {
            quote!(Some(#slot.to_string()))
        } else {
            quote!(None)
        };
        emitted_fields.push(quote!(pub #field: #module::Subscription));
        emitted_subscribes.push(quote! {
            let #field = #module::subscribe(&session, &instance_id).await?;
        });
        emitted_inits.push(field);
        parts.publisher_readiness.push(quote! {
            publisher_readiness.push(peppylib::testing::PublisherReadiness {
                target: #target,
                link_id: #link_id,
                peer: None,
                device: None,
                topic: #topic.to_string(),
            });
        });
    }

    let HarnessParts {
        config_fields,
        config_defaults,
        mock_starts,
        seeding,
        publisher_readiness,
        service_readiness,
    } = parts;
    let MockGroup {
        fields: dep_mock_fields,
        inits: dep_mock_inits,
    } = dep_mocks;
    let MockGroup {
        fields: pairing_mock_fields,
        inits: pairing_mock_inits,
    } = pairing_mocks;
    let MockGroup {
        fields: observed_mock_fields,
        inits: observed_mock_inits,
    } = observed_mocks;

    // Every publisher readiness statement pushes onto the list, so a node
    // with none (it emits nothing, on its own surface or a pairing slot)
    // declares the list immutable.
    let publisher_readiness_binding = if publisher_readiness.is_empty() {
        quote!(publisher_readiness)
    } else {
        quote!(mut publisher_readiness)
    };

    // `shutdown` drops the emitted subscriptions ahead of the session they
    // live on. A node emitting nothing has an empty `Emitted` with nothing to
    // tear down (dropping it trips `clippy::drop_non_drop`), so the field is
    // left to `..` instead.
    let (emitted_binding, emitted_teardown) = if emitted_members.is_empty() {
        (quote!(), quote!())
    } else {
        (quote!(emitted,), quote!(drop(emitted);))
    };

    let DeviceFixtures {
        items: device_items,
        field: devices_field,
        init: devices_init,
        binding: devices_binding,
        teardown: devices_teardown,
    } = render_device_fixtures(&registry.own.devices);
    let endpoint_methods = render_endpoint_methods(registry);

    let parameters_seed = quote! {
        if let Some(parameters) = &config.parameters {
            standalone = standalone.with_parameters(parameters);
        }
    };

    // `<node>/peppy.json5` reached from the generated crate's manifest dir:
    // one `..` per component of the peppygen output path, then the config
    // file name, so the two consts stay the single source of the layout.
    let config_path_suffix = format!(
        "/{}/{}",
        Path::new(config::consts::PEPPYGEN_OUTPUT_PATH)
            .components()
            .map(|_| "..")
            .collect::<Vec<_>>()
            .join("/"),
        config::consts::NODE_CONFIG_FILE,
    );

    let doc = "Generated test harness: ephemeral router + started mocks + seeded \
               `StandaloneConfig` + the node running in-process behind the readiness \
               barriers. Construct with [`Harness::start`] (or [`Harness::start_with`] \
               for parameter/slot overrides); tear down with [`Harness::shutdown`].";
    let tokens = quote! {
        #![doc = #doc]

        /// Wire identity of the fixture caller/observer session.
        pub const FIXTURE_CORE_NODE: &str = #FIXTURE_CORE_NODE;
        pub const FIXTURE_INSTANCE_ID: &str = #FIXTURE_INSTANCE_ID;
        /// The node's manifest identity, baked at sync time.
        pub const NODE_NAME: &str = #node_name;
        pub const NODE_TAG: &str = #node_tag;

        /// The node's `peppy.json5`, resolved relative to the generated
        /// crate's manifest (always `<node>/.peppy/libs/peppygen`).
        pub const PEPPY_CONFIG_PATH: &str =
            concat!(env!("CARGO_MANIFEST_DIR"), #config_path_suffix);

        /// One mock peer of a multi pairing slot, as [`Config`] names it:
        /// its instance id and the copy it belongs to, `None` outside a copy.
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct PeerMemberSpec {
            pub instance_id: String,
            pub copy: Option<String>,
        }

        /// Optional overrides for [`Harness::start_with`].
        pub struct Config {
            /// Typed parameters for the node; `None` uses the schema
            /// defaults (an error at boot if a required parameter has none).
            pub parameters: Option<crate::Parameters>,
            /// Explicit node instance id; `None` generates a unique one.
            pub instance_id: Option<String>,
            /// Which clock the node boots on, the test-side spelling of a
            /// deployment's `framework.clock`.
            ///
            /// `Wall` (the default) reads OS wall time, which the harness
            /// clock ticks like a daemon. `Consumer` binds the node to the
            /// harness's simulated domain, where `peppygen::clock::now_ns`
            /// reads no time until the test advances it with
            /// [`Harness::clock`]'s `tick`. `Publisher` makes the node the
            /// instance supplying that domain: it publishes its own instants
            /// and the test reads them back with
            /// `peppylib::clock::subscribe(harness.node_runner(),
            /// peppylib::messaging::TopicBuffer::KeepLatest)`, which keeps
            /// the newest ticks and never holds up the node's session when
            /// the test reads late.
            pub clock: peppylib::testing::HarnessClock,
            #( #config_fields ),*
        }

        // Not derivable in general: multi-instance slot counts default
        // per-cardinality (1 for one_or_more).
        #[allow(clippy::derivable_impls)]
        impl Default for Config {
            fn default() -> Self {
                Self {
                    parameters: None,
                    instance_id: None,
                    clock: peppylib::testing::HarnessClock::Wall,
                    #( #config_defaults ),*
                }
            }
        }

        /// Every started mock, one field per link. Returned alongside the
        /// harness so a test can consume an individual mock (`stop()` is
        /// producer-loss) without giving up the harness.
        pub struct Mocks {
            pub deps: DepMocks,
            pub pairings: PairingMocks,
            pub observed: ObservedMocks,
        }

        pub struct DepMocks {
            #( #dep_mock_fields ),*
        }

        pub struct PairingMocks {
            #( #pairing_mock_fields ),*
        }

        pub struct ObservedMocks {
            #( #observed_mock_fields ),*
        }

        /// Typed subscriptions to the node's emitted topics, opened before
        /// the node booted (so its very first publish is captured). Each
        /// keeps the newest messages the test has not read and never holds
        /// up the harness's session.
        pub struct Emitted {
            #( #emitted_fields ),*
        }

        #device_items

        pub struct Harness {
            core: peppylib::testing::HarnessCore,
            /// Observation subscriptions to the node's own emissions.
            pub emitted: Emitted,
            #devices_field
            /// The daemon-clock stand-in serving `peppylib`'s
            /// `clock::synchronize` and the `clock` topic, in the shape
            /// `Config::clock` asked for. The service answers wall time in
            /// every mode (skewable via `set_offset_ns`); `tick` drives the
            /// simulated domain, is only accepted under
            /// `HarnessClock::Consumer`, and resolves once the instance's
            /// clock has read the tick.
            pub clock: peppylib::testing::MockClock,
            session: peppylib::MessengerHandle,
            router: Option<peppylib::testing::EphemeralRouter>,
            instance_id: String,
        }

        impl Harness {
            /// Boots the full fixture under default configuration. `setup`
            /// is the node's real entry point (the exact closure shape
            /// `NodeBuilder::run` takes), spawned only after every readiness
            /// barrier passed.
            pub async fn start<F, Fut>(setup: F) -> crate::Result<(Self, Mocks)>
            where
                F: FnOnce(crate::Parameters, std::sync::Arc<crate::NodeRunner>) -> Fut,
                Fut: std::future::Future<Output = crate::Result<()>> + Send + 'static,
            {
                Self::start_with(Config::default(), setup).await
            }

            /// [`Harness::start`] with parameter / slot overrides.
            // vec_init_then_push: the readiness list is assembled by
            // generated per-slot statements (conditionals and loops among
            // them), not a fixed literal.
            #[allow(clippy::vec_init_then_push)]
            pub async fn start_with<F, Fut>(
                config: Config,
                setup: F,
            ) -> crate::Result<(Self, Mocks)>
            where
                F: FnOnce(crate::Parameters, std::sync::Arc<crate::NodeRunner>) -> Fut,
                Fut: std::future::Future<Output = crate::Result<()>> + Send + 'static,
            {
                let router = peppylib::testing::EphemeralRouter::start().await?;
                let instance_id = config
                    .instance_id
                    .clone()
                    .unwrap_or_else(peppylib::testing::unique_test_instance_id);

                #( #mock_starts )*

                let session = router.connect().await?;
                #( #emitted_subscribes )*

                // The daemon-clock stand-in lives on the fixture session
                // under the standalone core-node identity, where the node's
                // `synchronize` polls and its clock subscription listens.
                let mut clock = peppylib::testing::MockClock::start(
                    &session,
                    peppylib::testing::STANDALONE_CORE_NODE,
                    peppylib::testing::MOCK_CLOCK_INSTANCE_ID,
                    config.clock,
                )
                .await?;

                let mut standalone = peppylib::runtime::StandaloneConfig::new()
                    .with_messaging(router.host(), router.port())
                    .with_instance_id(instance_id.clone())
                    .with_clock(clock.binding()?);
                #parameters_seed
                #( #seeding )*

                let #publisher_readiness_binding: Vec<peppylib::testing::PublisherReadiness> =
                    Vec::new();
                #( #publisher_readiness )*
                let mut service_readiness: Vec<peppylib::testing::ServiceReadiness> =
                    Vec::new();
                service_readiness.push(clock.readiness()?);
                #( #service_readiness )*

                let core = peppylib::testing::HarnessCore::start::<crate::Parameters, _, _>(
                    PEPPY_CONFIG_PATH,
                    standalone,
                    &publisher_readiness,
                    &service_readiness,
                    setup,
                )
                .await?;
                clock.attach(core.node_runner()).await?;

                let harness = Harness {
                    #devices_init
                    core,
                    emitted: Emitted {
                        #( #emitted_inits ),*
                    },
                    clock,
                    session,
                    router: Some(router),
                    instance_id,
                };
                let mocks = Mocks {
                    deps: DepMocks {
                        #( #dep_mock_inits ),*
                    },
                    pairings: PairingMocks {
                        #( #pairing_mock_inits ),*
                    },
                    observed: ObservedMocks {
                        #( #observed_mock_inits ),*
                    },
                };
                Ok((harness, mocks))
            }

            /// The running node, for calling its runtime surface directly.
            pub fn node_runner(&self) -> &std::sync::Arc<crate::NodeRunner> {
                self.core.node_runner()
            }

            /// The fixture caller/observer session (not the node's).
            pub fn session(&self) -> &peppylib::MessengerHandle {
                &self.session
            }

            /// The node-under-test's instance id.
            pub fn instance_id(&self) -> &str {
                &self.instance_id
            }

            /// The node-under-test's wire identity.
            pub fn node_producer_ref(&self) -> peppylib::messaging::ProducerRef {
                peppylib::messaging::ProducerRef::new(
                    self.core.bound_core_node(),
                    &self.instance_id,
                )
            }

            #endpoint_methods

            /// Whether the node's `setup` has returned.
            pub fn setup_finished(&self) -> bool {
                self.core.setup_finished()
            }

            /// Tears the fixture down in lifecycle order: node convergence
            /// (cancel → bounded setup await → shutdown hooks, propagating a
            /// setup error or the failure that ended the node), then the
            /// clock stand-in, then the fixture session, then the router.
            pub async fn shutdown(self) -> crate::Result<()> {
                let Harness {
                    core,
                    #emitted_binding
                    #devices_binding
                    clock,
                    session,
                    router,
                    ..
                } = self;
                let result = core.shutdown().await;
                drop(clock);
                #emitted_teardown
                #devices_teardown
                drop(session);
                if let Some(router) = router {
                    router.shutdown().await?;
                }
                result
            }
        }
    };
    render_tokens(&tokens)
}

/// The methods of the harness that address an endpoint of the node, for a node
/// that implements a contract.
fn render_endpoint_methods(registry: &TestGenRegistry) -> TokenStream {
    if !registry.own.implements_a_contract() {
        return TokenStream::new();
    }
    let device = if registry
        .own
        .devices
        .iter()
        .any(DeviceSlot::offers_named_endpoints)
    {
        quote! {
            /// The endpoint `name` that the node has open, as the device of the
            /// mocked writers that `writer_as` links to it. `name` is the one of
            /// [`Harness::node_endpoint`].
            pub fn device(&self, name: &str) -> crate::Result<peppylib::testing::HarnessDevice> {
                self.core.device(&self.session, name)
            }
        }
    } else {
        TokenStream::new()
    };
    let emits_at_named_endpoints = registry.own.emitted.iter().any(|topic| {
        topic
            .origin
            .as_ref()
            .is_some_and(ContractOrigin::offers_named_endpoints)
    });
    let wait_publisher_ready = if emits_at_named_endpoints {
        quote! {
            pub(crate) async fn wait_publisher_ready(
                &self,
                probe: &peppylib::testing::PublisherReadiness,
            ) -> crate::Result<()> {
                self.core.wait_publisher_ready(probe).await
            }
        }
    } else {
        TokenStream::new()
    };
    quote! {
        /// The address of the endpoint `name` of the node under test: `<slot>`
        /// at an implementation slot that offers one endpoint, and
        /// `<slot>/<endpoint>` at one that offers several.
        pub fn node_endpoint(
            &self,
            name: &str,
        ) -> crate::Result<peppylib::messaging::ProducerRef> {
            peppylib::testing::node_endpoint(&self.instance_id, name)
        }

        /// Links the mocked reader `instance_id` to the endpoint `name` of the
        /// node, also before the node opens it, for as long as the answer is
        /// kept: `DeviceEndpoint::is_linked` answers whether one is linked.
        /// `name` is the one of [`Harness::node_endpoint`].
        pub async fn reader_as(
            &self,
            instance_id: &str,
            name: &str,
        ) -> crate::Result<peppylib::testing::HarnessReader> {
            self.core.reader_as(instance_id, name).await
        }

        #device

        #wait_publisher_ready
    }
}

/// What the contracts that the node implements add to its harness when their
/// consumers emit topics: a device for each slot that offers one endpoint.
/// Empty for every other node.
#[derive(Default)]
struct DeviceFixtures {
    items: TokenStream,
    field: TokenStream,
    init: TokenStream,
    binding: TokenStream,
    teardown: TokenStream,
}

fn render_device_fixtures(slots: &[DeviceSlot]) -> DeviceFixtures {
    let mut slots = slots
        .iter()
        .filter(|slot| !slot.offers_named_endpoints())
        .peekable();
    if slots.peek().is_none() {
        return DeviceFixtures::default();
    }
    let (fields, inits): (Vec<_>, Vec<_>) = slots
        .map(|slot| {
            let link_id = slot.origin.link_id.as_str();
            let field = Ident::new(&sanitize_rust_module_name(link_id), Span::call_site());
            (
                quote!(pub #field: peppylib::testing::HarnessDevice),
                quote!(#field: core.device(&session, #link_id)?),
            )
        })
        .unzip();
    DeviceFixtures {
        items: quote! {
            /// The contracts whose commands the node takes, one field per
            /// implementation slot. `writer_as` links a mocked writer once the
            /// node's `setup` returned; the `Publisher` of a topic under
            /// `fixtures::consumed_topics` sends the commands of that writer.
            pub struct Devices {
                #( #fields ),*
            }
        },
        field: quote! {
            /// The node as the device of mocked writers.
            pub devices: Devices,
        },
        init: quote! {
            devices: Devices {
                #( #inits ),*
            },
        },
        binding: quote!(devices,),
        teardown: quote!(drop(devices);),
    }
}

/// How a test names the mocks of a dependency slot in the `Config`: by the
/// target of the link to each one at a contract slot, whose producers are
/// endpoints, and by its instance id at a node slot.
struct MockNaming {
    by_target: bool,
}

impl MockNaming {
    fn of(target: &TargetSpec) -> Self {
        Self {
            by_target: target.is_at_an_endpoint(),
        }
    }

    /// Declares the knob that names the mock of a slot that holds one at most,
    /// which only a contract slot has.
    fn declare_sole_knob(&self, parts: &mut HarnessParts, link_id: &str) -> Option<Ident> {
        if !self.by_target {
            return None;
        }
        let field = suffixed_rust_identifier(link_id, "target");
        let doc = format!(
            "The mock producer of the `{link_id}` dependency slot, written as a launcher \
             writes the target of a link: `<instance_id>/<slot>/<endpoint>`, or an instance \
             id alone. For nodes that read the name of an endpoint."
        );
        parts.config_fields.push(quote! {
            #[doc = #doc]
            pub #field: Option<String>
        });
        parts.config_defaults.push(quote!(#field: None));
        Some(field)
    }

    /// The knob that names the mocks of a slot that holds several, with its
    /// doc.
    fn set_knob(&self, link_id: &str, count_field: &Ident) -> (Ident, String) {
        if self.by_target {
            let doc = format!(
                "Explicit mock producers for the `{link_id}` dependency slot, overriding \
                 `{count_field}` when non-empty. Each is written as a launcher writes the \
                 target of a link: `<instance_id>/<slot>/<endpoint>`, or an instance id \
                 alone. For nodes that classify producers by name."
            );
            return (suffixed_rust_identifier(link_id, "targets"), doc);
        }
        let doc = format!(
            "Explicit instance ids for the `{link_id}` mock producers, \
             overriding `{count_field}` when non-empty. For nodes that \
             classify producers by instance name."
        );
        (suffixed_rust_identifier(link_id, "instance_ids"), doc)
    }
}

/// The harness parts of one dependency slot: its mock (one, an optional
/// one or a set, per the slot's cardinality), the binding seeded for it and
/// the readiness of every service and action the mock serves.
fn render_dep_harness_parts(
    link_id: &str,
    spec: &DepLinkSpec,
    parts: &mut HarnessParts,
    mocks: &mut MockGroup,
) {
    let field = Ident::new(&sanitize_rust_module_name(link_id), Span::call_site());
    let module = production_module("mock", &["deps", link_id]);
    let target = target_expr(&spec.target);
    let naming = MockNaming::of(&spec.target);
    // The wire identity of the mock that the `&str` expression `mock` names,
    // and the producer that the node's slot is seeded with for it.
    let producer_of = |mock: &TokenStream| {
        if naming.by_target {
            quote!(#module::producer_ref_for(#mock)?)
        } else {
            quote!(#module::producer_ref_for(#mock))
        }
    };
    let seeded_as = |mock: &TokenStream| {
        if naming.by_target {
            let producer = producer_of(mock);
            quote!(#producer.link_target())
        } else {
            quote!(#mock)
        }
    };

    // One ServiceReadiness entry per served interface per mock instance,
    // probed from the node's session before its setup runs; services first,
    // then actions, mirroring the mock's member layout.
    let service_entries = |mock: &TokenStream| -> Vec<TokenStream> {
        let producer = producer_of(mock);
        spec.services
            .iter()
            .map(|service| {
                (
                    service.name.as_str(),
                    quote!(peppylib::testing::ServiceReadinessKind::Service),
                )
            })
            .chain(spec.actions.iter().map(|action| {
                (
                    action.name.as_str(),
                    quote!(peppylib::testing::ServiceReadinessKind::Action),
                )
            }))
            .map(|(name, kind)| {
                quote! {
                    service_readiness.push(peppylib::testing::ServiceReadiness {
                        target: #target,
                        name: #name.to_string(),
                        producer: #producer,
                        kind: #kind,
                    });
                }
            })
            .collect()
    };
    let written = spec
        .commands
        .as_ref()
        .and_then(|commands| commands.written.as_ref());
    // One PublisherReadiness entry per command that the node sends, per mock
    // instance: the mock subscribes before the node exists.
    let command_entries = |mock: &TokenStream| -> Vec<TokenStream> {
        let device = producer_of(mock);
        written
            .iter()
            .flat_map(|written| &written.topics)
            .map(|topic| {
                let topic_name = topic.name.as_str();
                quote! {
                    publisher_readiness.push(peppylib::testing::PublisherReadiness {
                        target: #target,
                        link_id: None,
                        peer: None,
                        device: Some(#device),
                        topic: #topic_name.to_string(),
                    });
                }
            })
            .collect()
    };
    // Every readiness entry of one mock instance, inside what `wrap` puts
    // around the entries of its slot.
    let push_readiness = |parts: &mut HarnessParts,
                          mock: &TokenStream,
                          wrap: &dyn Fn(&[TokenStream]) -> TokenStream| {
        let services = service_entries(mock);
        if !services.is_empty() {
            parts.service_readiness.push(wrap(&services));
        }
        let commands = command_entries(mock);
        if !commands.is_empty() {
            parts.publisher_readiness.push(wrap(&commands));
        }
    };
    // The node's slot is linked to each mock that the node writes to, as the
    // daemon of the node does before its setup.
    let started = |start: TokenStream| {
        let Some(written) = written else {
            return start;
        };
        let access = write_access_tokens(written.access);
        quote! {{
            let mock = #start;
            let node = peppylib::messaging::ProducerRef::new(
                peppylib::testing::STANDALONE_CORE_NODE,
                &instance_id,
            );
            mock.device.link(&node, #link_id, #access).await?;
            mock
        }}
    };

    // The mock of a slot that holds one at most, which a test can name at a
    // contract slot.
    let sole_mock = |parts: &mut HarnessParts| -> TokenStream {
        let Some(name) = naming.declare_sole_knob(parts, link_id) else {
            return quote!(#module::MOCK_INSTANCE_ID);
        };
        parts.mock_starts.push(quote! {
            let #name = config.#name.as_deref().unwrap_or(#module::MOCK_INSTANCE_ID);
        });
        quote!(#name)
    };

    match spec.cardinality {
        Cardinality::One => {
            let mock = sole_mock(parts);
            push_readiness(parts, &mock, &|entries| quote! { #( #entries )* });
            mocks.fields.push(quote!(pub #field: #module::Mock));
            let start = started(quote!(#module::Mock::start_as(&router, #mock).await?));
            parts.mock_starts.push(quote!(let #field = #start;));
            let seeded = seeded_as(&mock);
            parts.seeding.push(quote! {
                standalone = standalone.with_bound_producer(
                    #link_id,
                    #module::MOCK_CORE_NODE,
                    #seeded,
                );
            });
            mocks.inits.push(field);
        }
        Cardinality::ZeroOrOne => {
            let vacant_doc = format!(
                "Leave the `{link_id}` dependency slot vacant (its cardinality admits \
                 an empty binding)."
            );
            let vacant_field = declare_vacant_knob(parts, link_id, &vacant_doc);
            let mock = sole_mock(parts);
            push_readiness(parts, &mock, &|entries| {
                quote! {
                    if !config.#vacant_field {
                        #( #entries )*
                    }
                }
            });
            mocks.fields.push(quote!(pub #field: Option<#module::Mock>));
            let start = started(quote!(#module::Mock::start_as(&router, #mock).await?));
            parts.mock_starts.push(quote! {
                let #field = if config.#vacant_field {
                    None
                } else {
                    Some(#start)
                };
            });
            let seeded = seeded_as(&mock);
            parts.seeding.push(quote! {
                if config.#vacant_field {
                    standalone = standalone.with_vacant_producer_slot(#link_id);
                } else {
                    standalone = standalone.with_bound_producer(
                        #link_id,
                        #module::MOCK_CORE_NODE,
                        #seeded,
                    );
                }
            });
            mocks.inits.push(field);
        }
        Cardinality::OneOrMore | Cardinality::ZeroOrMore => {
            let count_field = suffixed_rust_identifier(link_id, "instances");
            let default_count = default_instance_count(spec.cardinality);
            let count_doc = format!(
                "How many mock producer instances to start and bind for the \
                 `{link_id}` dependency slot."
            );
            let (names_field, names_doc) = naming.set_knob(link_id, &count_field);
            let names_local = suffixed_rust_identifier(link_id, "member_names");
            push_readiness(parts, &quote!(member), &|entries| {
                quote! {
                    for member in &#names_local {
                        let member = member.as_str();
                        #( #entries )*
                    }
                }
            });
            parts.config_fields.push(quote! {
                #[doc = #count_doc]
                pub #count_field: usize
            });
            parts.config_fields.push(quote! {
                #[doc = #names_doc]
                pub #names_field: Vec<String>
            });
            parts
                .config_defaults
                .push(quote!(#count_field: #default_count));
            parts.config_defaults.push(quote!(#names_field: Vec::new()));
            mocks.fields.push(quote!(pub #field: Vec<#module::Mock>));
            let start = started(quote!(#module::Mock::start_as(&router, member).await?));
            parts.mock_starts.push(quote! {
                let #names_local: Vec<String> = if config.#names_field.is_empty() {
                    (0..config.#count_field)
                        .map(|index| format!("{}-{}", #module::MOCK_INSTANCE_ID, index))
                        .collect()
                } else {
                    config.#names_field.clone()
                };
                let mut #field = Vec::new();
                for member in &#names_local {
                    #field.push(#start);
                }
            });
            let seeded = seeded_as(&quote!(member));
            parts.seeding.push(quote! {
                for member in &#names_local {
                    standalone = standalone.with_bound_producer(
                        #link_id,
                        #module::MOCK_CORE_NODE,
                        #seeded,
                    );
                }
            });
            mocks.inits.push(field);
        }
    }
}

/// The harness parts of one pairing slot: its mock peer (one, or one per
/// member of a multi slot), the peer pins seeded for it and the readiness
/// of every topic the node emits on the slot.
fn render_pairing_harness_parts(
    link_id: &str,
    spec: &PairingLinkSpec,
    parts: &mut HarnessParts,
    mocks: &mut MockGroup,
) {
    let field = Ident::new(&sanitize_rust_module_name(link_id), Span::call_site());
    let module = production_module("mock", &["pairings", link_id]);
    let pairing_target = target_expr(&TargetSpec::Pairing {
        name: spec.pairing_name.clone(),
        tag: spec.pairing_tag.clone(),
    });
    // The mock subscribes to every topic the node emits on this slot;
    // barrier on each, addressed to the mock's identity, so the node's
    // first publish routes.
    let readiness_of = |peer: TokenStream| -> Vec<TokenStream> {
        spec.node_emits
            .iter()
            .map(|topic| {
                let topic_name = topic.name.as_str();
                quote! {
                    publisher_readiness.push(peppylib::testing::PublisherReadiness {
                        target: #pairing_target,
                        link_id: Some(#link_id.to_string()),
                        peer: Some(#peer),
                        device: None,
                        topic: #topic_name.to_string(),
                    });
                }
            })
            .collect()
    };
    match spec.cardinality {
        Cardinality::One | Cardinality::ZeroOrOne => {
            mocks.fields.push(quote!(pub #field: #module::Mock));
            parts.mock_starts.push(quote! {
                let #field = #module::Mock::start(&router, &instance_id).await?;
            });
            mocks.inits.push(field);
            let seed_pin = quote! {
                standalone = standalone.with_peer_pin(
                    #link_id,
                    #module::MOCK_CORE_NODE,
                    #module::MOCK_INSTANCE_ID,
                    #module::PEER_LINK_ID,
                );
            };
            if spec.cardinality == Cardinality::ZeroOrOne {
                // The mock still starts when vacant: its pinned subscription is
                // what resolves the publisher-readiness barrier, and an unpaired
                // node's publishes on the slot are legal no-ops, so only the
                // pin seeding is withheld.
                let vacant_doc = format!(
                    "Boot with the `zero_or_one` pairing slot `{link_id}` unpaired: \
                     the peer pin is not seeded, so the node's `paired()` stays \
                     `None`, its publishes on this slot are no-ops, and the \
                     still-started mock's subscriptions stay silent."
                );
                let vacant_field = declare_vacant_knob(parts, link_id, &vacant_doc);
                parts.seeding.push(quote! {
                    if !config.#vacant_field {
                        #seed_pin
                    }
                });
            } else {
                parts.seeding.push(seed_pin);
            }
            parts
                .publisher_readiness
                .extend(readiness_of(quote!(#module::peer_info())));
        }
        Cardinality::OneOrMore | Cardinality::ZeroOrMore => {
            let count_field = suffixed_rust_identifier(link_id, "instances");
            let default_count = default_instance_count(spec.cardinality);
            let count_doc = format!(
                "How many mock peers to pair into the `{link_id}` pairing slot, \
                 each under its own instance id and outside any copy."
            );
            let members_field = suffixed_rust_identifier(link_id, "members");
            let members_doc = format!(
                "Explicit mock peers for the `{link_id}` pairing slot, each with \
                 the copy it belongs to, overriding `{count_field}` when non-empty. \
                 For nodes that group pairs by copy or classify peers by instance \
                 name."
            );
            let members_local = suffixed_rust_identifier(link_id, "member_specs");
            parts.config_fields.push(quote! {
                #[doc = #count_doc]
                pub #count_field: usize
            });
            parts.config_fields.push(quote! {
                #[doc = #members_doc]
                pub #members_field: Vec<PeerMemberSpec>
            });
            parts
                .config_defaults
                .push(quote!(#count_field: #default_count));
            parts
                .config_defaults
                .push(quote!(#members_field: Vec::new()));
            mocks.fields.push(quote!(pub #field: Vec<#module::Mock>));
            parts.mock_starts.push(quote! {
                let #members_local: Vec<PeerMemberSpec> = if config.#members_field.is_empty() {
                    (0..config.#count_field)
                        .map(|index| PeerMemberSpec {
                            instance_id: format!("{}-{}", #module::MOCK_INSTANCE_ID, index),
                            copy: None,
                        })
                        .collect()
                } else {
                    config.#members_field.clone()
                };
                let mut #field = Vec::new();
                for member in &#members_local {
                    #field.push(
                        #module::Mock::start_as(&router, &member.instance_id, &instance_id)
                            .await?,
                    );
                }
            });
            parts.seeding.push(quote! {
                for member in &#members_local {
                    standalone = match &member.copy {
                        Some(copy) => standalone.with_peer_pin_in_copy(
                            #link_id,
                            #module::MOCK_CORE_NODE,
                            member.instance_id.clone(),
                            #module::PEER_LINK_ID,
                            copy.clone(),
                        ),
                        None => standalone.with_peer_pin(
                            #link_id,
                            #module::MOCK_CORE_NODE,
                            member.instance_id.clone(),
                            #module::PEER_LINK_ID,
                        ),
                    };
                }
            });
            let per_member = readiness_of(quote!(#module::peer_info_for(&member.instance_id)));
            if !per_member.is_empty() {
                parts.publisher_readiness.push(quote! {
                    for member in &#members_local {
                        #( #per_member )*
                    }
                });
            }
            mocks.inits.push(field);
        }
    }
}

/// The harness parts of one observer slot: its mock sources (one, an
/// optional one or a set, per the slot's cardinality) and the observed
/// sources seeded for them.
fn render_observed_harness_parts(
    link_id: &str,
    spec: &ObservedLinkSpec,
    parts: &mut HarnessParts,
    mocks: &mut MockGroup,
) {
    let field = Ident::new(&sanitize_rust_module_name(link_id), Span::call_site());
    let module = production_module("mock", &["observed", link_id]);
    match spec.cardinality {
        Cardinality::One => {
            mocks.fields.push(quote!(pub #field: #module::Mock));
            parts.mock_starts.push(quote! {
                let #field = #module::Mock::start(&router).await?;
            });
            parts.seeding.push(quote! {
                standalone = standalone.with_observed_source(
                    #link_id,
                    #module::MOCK_CORE_NODE,
                    #module::MOCK_INSTANCE_ID,
                    #module::SOURCE_LINK_ID,
                );
            });
            mocks.inits.push(field);
        }
        Cardinality::ZeroOrOne => {
            let vacant_doc = format!(
                "Leave the `{link_id}` observer slot empty (its cardinality \
                 admits an empty set)."
            );
            let vacant_field = declare_vacant_knob(parts, link_id, &vacant_doc);
            mocks.fields.push(quote!(pub #field: Option<#module::Mock>));
            parts.mock_starts.push(quote! {
                let #field = if config.#vacant_field {
                    None
                } else {
                    Some(#module::Mock::start(&router).await?)
                };
            });
            parts.seeding.push(quote! {
                if !config.#vacant_field {
                    standalone = standalone.with_observed_source(
                        #link_id,
                        #module::MOCK_CORE_NODE,
                        #module::MOCK_INSTANCE_ID,
                        #module::SOURCE_LINK_ID,
                    );
                }
            });
            mocks.inits.push(field);
        }
        Cardinality::OneOrMore | Cardinality::ZeroOrMore => {
            let count_field = suffixed_rust_identifier(link_id, "instances");
            let default_count = default_instance_count(spec.cardinality);
            let count_doc =
                format!("How many mock sources to start for the `{link_id}` observer slot.");
            let ids_field = suffixed_rust_identifier(link_id, "instance_ids");
            let ids_doc = format!(
                "Explicit instance ids for the `{link_id}` mock sources, \
                 overriding `{count_field}` when non-empty. For nodes that \
                 classify sources by instance name."
            );
            let ids_local = suffixed_rust_identifier(link_id, "member_ids");
            parts.config_fields.push(quote! {
                #[doc = #count_doc]
                pub #count_field: usize
            });
            parts.config_fields.push(quote! {
                #[doc = #ids_doc]
                pub #ids_field: Vec<String>
            });
            parts
                .config_defaults
                .push(quote!(#count_field: #default_count));
            parts.config_defaults.push(quote!(#ids_field: Vec::new()));
            mocks.fields.push(quote!(pub #field: Vec<#module::Mock>));
            parts.mock_starts.push(quote! {
                let #ids_local: Vec<String> = if config.#ids_field.is_empty() {
                    (0..config.#count_field)
                        .map(|index| format!("{}-{}", #module::MOCK_INSTANCE_ID, index))
                        .collect()
                } else {
                    config.#ids_field.clone()
                };
                let mut #field = Vec::new();
                for member_instance_id in &#ids_local {
                    #field.push(
                        #module::Mock::start_as(&router, member_instance_id).await?,
                    );
                }
            });
            parts.seeding.push(quote! {
                for member_instance_id in &#ids_local {
                    standalone = standalone.with_observed_source(
                        #link_id,
                        #module::MOCK_CORE_NODE,
                        member_instance_id.clone(),
                        #module::SOURCE_LINK_ID,
                    );
                }
            });
            mocks.inits.push(field);
        }
    }
}

/// Declares the `<link_id>_vacant` knob of a slot whose cardinality admits an
/// empty set: a `Config` field documented by `doc`, false by default.
fn declare_vacant_knob(parts: &mut HarnessParts, link_id: &str, doc: &str) -> Ident {
    let vacant_field = suffixed_rust_identifier(link_id, "vacant");
    parts.config_fields.push(quote! {
        #[doc = #doc]
        pub #vacant_field: bool
    });
    parts.config_defaults.push(quote!(#vacant_field: false));
    vacant_field
}

/// How many mocks a multi-instance slot starts when the test names none:
/// one for a `one_or_more` slot, none for a `zero_or_more` slot.
fn default_instance_count(cardinality: Cardinality) -> usize {
    match cardinality {
        Cardinality::OneOrMore => 1,
        _ => 0,
    }
}
