use super::deserialization::build_deserialize_fn;
use super::endpoints::OwnMember;
use super::serialization::{MessageEncodingSpec, build_serialize_payload};
use super::services::{build_result_expr_from_values, deserialize_fields_from_format};
use crate::error::Result;
use crate::generator::types::{DocLanguage, SubscriptionTag, retention_doc};
use config::node::{Cardinality, ConsumedTopic, NativeEmittedTopic, QoSProfile, TopicRetention};
use encoding::{CapnpSchemaArtifacts, FunctionParam};
use proc_macro2::{Ident, Literal, TokenStream};
use quote::quote;

#[derive(Clone, Copy)]
pub(super) struct ConsumedTopicSubscriptionSpec<'a> {
    pub helper_fn_ident: &'a Ident,
    pub args_struct_ident: &'a Ident,
    pub params: &'a [FunctionParam],
    pub artifacts: &'a CapnpSchemaArtifacts,
    pub encoding: &'a MessageEncodingSpec,
    pub topic: &'a ConsumedTopic,
    /// The retention the topic's producer declares.
    pub retention: TopicRetention,
    pub struct_prefix: &'a str,
    pub dependency: &'a crate::generator::types::DependencyContext,
}

/// Specification for building an action-feedback emit-style method
/// (`publish_feedback`).
pub(super) struct EmitMethodSpec<'a> {
    pub method_name: &'a Ident,
    pub params: &'a [FunctionParam],
    pub encoding: &'a MessageEncodingSpec,
    /// Method receiver and leading params, e.g. `node_runner: &crate::NodeRunner` or `&self`.
    pub receiver: TokenStream,
    /// The code that publishes a serialized payload.
    pub publish_body: TokenStream,
}

/// Builds an emit-style async method that serializes params and publishes.
///
/// The encoding is not optional: an endpoint built through this path always
/// declares a message format, which the config parser guarantees is present
/// and non-empty.
pub(super) fn build_emit_method(spec: EmitMethodSpec<'_>) -> TokenStream {
    let EmitMethodSpec {
        method_name,
        params,
        encoding,
        receiver,
        publish_body,
    } = spec;

    let mut method_param_tokens = Vec::new();
    let instance_id_ident = Ident::new("instance_id", proc_macro2::Span::call_site());
    for param in params {
        if param.ident == instance_id_ident {
            continue;
        }
        let ident = &param.ident;
        let ty = &param.ty;
        method_param_tokens.push(quote!(#ident: #ty));
    }

    let method_signature = if method_param_tokens.is_empty() {
        receiver
    } else {
        quote!(#receiver, #(#method_param_tokens),*)
    };

    let serialize_block =
        build_serialize_payload(&encoding.builder_type, &[], &encoding.assignments);

    quote! {
        #[allow(clippy::too_many_arguments)]
        pub async fn #method_name(#method_signature) -> crate::Result<()> {
            let payload = #serialize_block;
            #publish_body
            Ok(())
        }
    }
}

/// Generates the publish-side API for an emitted topic: a pure `build_message`
/// that serializes the message fields to a wire `peppylib::Payload`, and an
/// async `declare_publisher` that takes the central messenger lock once and
/// returns a lock-free `peppylib::TopicPublisher`. A publish loop declares the
/// publisher once and then calls `publisher.publish(build_message(...)?)`, so
/// per-message serialization never re-takes the messenger lock. This is the
/// only topic-publish path.
pub(super) fn build_topic_publisher(
    params: &[FunctionParam],
    encoding: Option<&MessageEncodingSpec>,
    topic: &NativeEmittedTopic,
    label: &str,
    origin: Option<&crate::generator::types::ContractOrigin>,
) -> TokenStream {
    let topic_literal = Literal::string(topic.name.as_str());
    let qos_tokens = qos_profile_tokens(&topic.qos_profile);
    let retention_tokens = retention_tokens(topic.retention);
    let retention_doc = retention_doc_lines(topic.retention);
    let label_literal = Literal::string(label);

    let build_message = build_topic_build_message(params, encoding, &label_literal);

    let OwnMember {
        param: endpoint_param,
        doc: endpoint_doc,
        open: declare,
    } = OwnMember::of(
        origin,
        |endpoint| {
            quote! {
                peppylib::runtime::declare_endpoint_publisher(
                    node_runner,
                    #endpoint,
                    as_topic,
                    qos,
                    retention,
                )
            }
        },
        |target| {
            quote! {
                peppylib::TopicMessenger::declare_publisher(
                    node_runner.messenger(),
                    node_runner.processor().bound_core_node(),
                    node_runner.processor().bound_instance_id(),
                    #target,
                    None,
                    as_topic,
                    qos,
                    retention,
                )
            }
        },
    );

    quote! {
        #build_message

        /// Declares the topic publisher: takes the central messenger lock once
        /// and returns a lock-free `peppylib::TopicPublisher`. Declare once,
        /// then call `publisher.publish(build_message(...)?)` per message.
        #(#[doc = #retention_doc])*
        #endpoint_doc
        pub async fn declare_publisher(
            node_runner: &crate::NodeRunner,
            #endpoint_param
        ) -> crate::Result<peppylib::TopicPublisher> {
            let qos = #qos_tokens;
            let retention = #retention_tokens;
            let as_topic = #topic_literal;
            #declare.await
        }
    }
}

/// `build_message(fields…)` for an emitted topic: serializes the message fields
/// to a wire `peppylib::Payload` with no messenger access, so a publish loop can
/// build the payload off any lock and hand the finished bytes to
/// `peppylib::TopicPublisher::publish`. Filters the reserved `instance_id`
/// from the params and returns `MessageFormatUnavailable` when the topic has no
/// serializable message format.
pub(super) fn build_topic_build_message(
    params: &[FunctionParam],
    encoding: Option<&MessageEncodingSpec>,
    label_literal: &Literal,
) -> TokenStream {
    let instance_id_ident = Ident::new("instance_id", proc_macro2::Span::call_site());
    let kept_params: Vec<&FunctionParam> = params
        .iter()
        .filter(|param| param.ident != instance_id_ident)
        .collect();
    let method_param_tokens: Vec<TokenStream> = kept_params
        .iter()
        .map(|param| {
            let ident = &param.ident;
            let ty = &param.ty;
            quote!(#ident: #ty)
        })
        .collect();

    if let Some(spec) = encoding {
        let serialize_block = build_serialize_payload(&spec.builder_type, &[], &spec.assignments);

        quote! {
            #[allow(clippy::too_many_arguments)]
            pub fn build_message(#(#method_param_tokens),*) -> crate::Result<peppylib::Payload> {
                let payload = #serialize_block;
                Ok(payload)
            }
        }
    } else {
        let ignore_params: Vec<TokenStream> = kept_params
            .iter()
            .map(|param| {
                let ident = &param.ident;
                quote!(let _ = #ident;)
            })
            .collect();

        quote! {
            #[allow(clippy::too_many_arguments)]
            pub fn build_message(#(#method_param_tokens),*) -> crate::Result<peppylib::Payload> {
                #(#ignore_params)*
                Err(crate::Error::MessageFormatUnavailable {
                    context: String::from(#label_literal),
                })
            }
        }
    }
}

impl SubscriptionTag {
    /// The tag's Rust type, spliced into `next()`'s return type.
    fn ty(self) -> TokenStream {
        match self {
            Self::Producer | Self::Device => quote!(peppylib::messaging::ProducerRef),
            Self::Turn => quote!(peppylib::write_access::Turn),
        }
    }

    fn binding_ident(self) -> Ident {
        Ident::new(self.binding(), proc_macro2::Span::call_site())
    }
}

/// The held-`Subscription` struct plus its `next()` impl, shared by the
/// bound-set and the command modules: same decode contract and
/// same receive step (every inner subscription yields a `(tag, message)`
/// pair), differing in the inner subscription type, the identity tag `next()`
/// yields (`tag`, which fixes the tag's type and binding name), and the doc
/// text (passed as `quote!`d `///` blocks so the generated docs stay
/// per-module).
pub(super) fn build_subscription_struct(
    struct_doc: &TokenStream,
    inner_type: &TokenStream,
    next_doc: &TokenStream,
    tag: SubscriptionTag,
    helper_fn_ident: &Ident,
    args_struct_ident: &Ident,
) -> TokenStream {
    let tag_ty = tag.ty();
    let tag_binding = tag.binding_ident();
    quote! {
        #struct_doc
        pub struct Subscription {
            inner: #inner_type,
        }

        impl Subscription {
            #next_doc
            // An async `next` returning `Result<Option<_>>` is intentionally not
            // `Iterator::next`; silence clippy's lookalike heuristic.
            #[allow(clippy::should_implement_trait)]
            pub async fn next(
                &mut self,
            ) -> crate::Result<Option<(#tag_ty, #args_struct_ident)>> {
                let Some((#tag_binding, message)) = self.inner.on_next_message().await else {
                    return Ok(None);
                };

                let payload = message.payload_bytes();
                let message = #helper_fn_ident(payload.as_ref())?;
                Ok(Some((#tag_binding, message)))
            }
        }
    }
}

/// The `SenderTarget` that the node publishes and serves its own members
/// under, spliced into a generated function that returns a `Result`.
pub(super) fn own_target_expression() -> TokenStream {
    quote!(peppylib::messaging::SenderTarget::node(
        node_runner.processor().node_name(),
        node_runner.processor().node_tag(),
    )?)
}

pub(super) fn build_consumed_topic_subscription(
    spec: ConsumedTopicSubscriptionSpec<'_>,
) -> Result<TokenStream> {
    let ConsumedTopicSubscriptionSpec {
        helper_fn_ident,
        args_struct_ident,
        params,
        artifacts,
        encoding,
        topic,
        retention,
        struct_prefix,
        dependency,
    } = spec;
    let topic_literal = Literal::string(&topic.name);
    let retention_tokens = retention_tokens(retention);
    let retention_doc = retention_doc_lines(retention);
    let node_name_literal = Literal::string(&dependency.producer_name);
    let helper_fn_tokens = build_topic_deserialize_helper(
        helper_fn_ident,
        args_struct_ident,
        params,
        artifacts,
        encoding,
        struct_prefix,
    )?;

    let from_target_expr = consumed_to_target_expression(dependency);
    let link_id_literal = Literal::string(&dependency.link_id);
    let bound_producer_accessor_fn = build_bound_producer_accessor_fn(dependency);

    // A scalar slot's producer is the one its deployment bound; only a set slot
    // follows a join or a removal.
    let follows_the_set = follows_the_set_attrs(dependency.cardinality);
    let subscription_tokens = build_subscription_struct(
        &quote! {
            /// A held subscription covering every producer bound to this slot: one
            /// producer-pinned wire subscription per member of the slot's bound
            /// set, merged client-side. Message order is preserved independently
            /// per producer (no total ordering across producers), and ready
            /// producers are merged fairly. To follow a single producer, filter on
            /// the yielded producer identity.
            #( #follows_the_set )*
        },
        &quote!(peppylib::runtime::BoundSetSubscription),
        &quote! {
            /// Awaits the next message from any producer bound to this slot.
            ///
            /// Returns `Ok(Some((producer, message)))` for each message (the
            /// producer that published it always rides along), `Ok(None)` once the
            /// node is shutting down and no queued message remains, and `Err(..)`
            /// if a received payload fails to deserialize; a decode error does not
            /// tear down the subscription or shrink the bound set. On an empty
            /// set (a `zero_or_more` slot bound to nothing, or a vacant
            /// `zero_or_one` slot) this pends until shutdown, then returns
            /// `Ok(None)`.
        },
        SubscriptionTag::Producer,
        helper_fn_ident,
        args_struct_ident,
    );

    Ok(quote! {
        #bound_producer_accessor_fn

        #subscription_tokens

        /// Subscribes to this topic across the slot's complete bound producer
        /// set and returns a held `Subscription` yielding `(producer, message)`.
        ///
        /// The shape is identical for every cardinality; only the size of the
        /// bound set changes. Call this once, then loop on `Subscription::next`;
        /// each underlying subscription's buffer retains messages published
        /// between calls, so nothing is lost to a re-subscribe gap.
        #(#[doc = #retention_doc])*
        pub async fn subscribe(
            node_runner: &crate::NodeRunner,
        ) -> crate::Result<Subscription> {
            let topic_name = #topic_literal;
            let node_name = #node_name_literal;
            let qos = peppylib::config::QoSProfile::Standard;
            let retention = #retention_tokens;

            let inner = peppylib::runtime::subscribe_bound_set(
                node_runner,
                #link_id_literal,
                #from_target_expr,
                topic_name,
                qos,
                retention,
            )
            .await
            .map_err(|source| crate::Error::TopicSubscribe {
                topic_name: topic_name.to_string(),
                node_name: node_name.to_string(),
                source_msg: source.to_string(),
            })?;

            Ok(Subscription { inner })
        }

        #helper_fn_tokens
    })
}

/// The module-level bound-producer accessor every consumed topic, service,
/// and action module exposes. Its name and return type encode the slot's
/// launch-validated cardinality instead of restating it in comments: `one`
/// generates `bound_producer()` returning the sole producer directly,
/// `zero_or_one` generates `bound_producer()` returning an `Option`,
/// `one_or_more` generates `bound_producers()` returning a never-empty
/// `NonEmptyProducers` whose `first()` is infallible, and `zero_or_more`
/// generates `bound_producers()` returning a plain, possibly empty list,
/// so the empty branch is forced by the type and is never dead code. Every
/// module sharing this slot's `link_id` returns the same set in the same
/// plan order, and flipping a slot's cardinality
/// surfaces every call site that relied on the old guarantee at compile
/// time. The accessor doc comes from
/// [`DependencyContext::bound_producers_doc`] so both language generators
/// state the same guarantees, in Rust's API terms.
///
/// [`DependencyContext::bound_producers_doc`]: crate::generator::types::DependencyContext::bound_producers_doc
pub(super) fn build_bound_producer_accessor_fn(
    dependency: &crate::generator::types::DependencyContext,
) -> TokenStream {
    let link_id_literal = Literal::string(&dependency.link_id);
    let accessor = match dependency.cardinality {
        Cardinality::One => quote! {
            pub fn bound_producer(
                node_runner: &crate::NodeRunner,
            ) -> &peppylib::messaging::ProducerRef {
                node_runner.processor().sole_bound_producer(#link_id_literal)
            }
        },
        Cardinality::ZeroOrOne => quote! {
            pub fn bound_producer(
                node_runner: &crate::NodeRunner,
            ) -> Option<&peppylib::messaging::ProducerRef> {
                node_runner.processor().optional_bound_producer(#link_id_literal)
            }
        },
        Cardinality::OneOrMore => quote! {
            pub fn bound_producers(
                node_runner: &crate::NodeRunner,
            ) -> peppylib::messaging::NonEmptyProducers {
                node_runner.processor().non_empty_bound_producers(#link_id_literal)
            }
        },
        Cardinality::ZeroOrMore => quote! {
            pub fn bound_producers(
                node_runner: &crate::NodeRunner,
            ) -> Vec<peppylib::messaging::ProducerRef> {
                node_runner.processor().bound_producers(#link_id_literal)
            }
        },
    };
    let producers_doc = dependency.bound_producers_doc(DocLanguage::Rust);
    let doc = super::doc_attrs(&producers_doc.lines().collect::<Vec<_>>());
    let members_accessor = build_bound_members_accessor_fn(dependency);
    quote! {
        #(#doc)*
        #accessor
        #members_accessor
    }
}

/// The doc attributes of the set-following sentence, empty on a scalar slot.
pub(super) fn follows_the_set_attrs(cardinality: Cardinality) -> Vec<TokenStream> {
    let lines: Vec<&str> = crate::generator::types::follows_the_set_doc(cardinality)
        .into_iter()
        .collect();
    super::doc_attrs(&lines)
}

/// The `bound_members()` accessor a set slot carries beside its
/// `bound_producers()`: the same set with the copy each member belongs to,
/// typed as the plural accessor is (`NonEmptyMembers` on a `one_or_more` slot,
/// `Vec<BoundMember>` on a `zero_or_more` one). Empty for a scalar slot. The
/// docstring prose comes from [`DependencyContext::bound_members_doc`].
///
/// [`DependencyContext::bound_members_doc`]: crate::generator::types::DependencyContext::bound_members_doc
fn build_bound_members_accessor_fn(
    dependency: &crate::generator::types::DependencyContext,
) -> TokenStream {
    let Some(members_doc) = dependency.bound_members_doc(DocLanguage::Rust) else {
        return TokenStream::new();
    };
    let link_id_literal = Literal::string(&dependency.link_id);
    let accessor = match dependency.cardinality {
        Cardinality::OneOrMore => quote! {
            pub fn bound_members(
                node_runner: &crate::NodeRunner,
            ) -> peppylib::messaging::NonEmptyMembers {
                node_runner.processor().non_empty_bound_members(#link_id_literal)
            }
        },
        Cardinality::ZeroOrMore => quote! {
            pub fn bound_members(
                node_runner: &crate::NodeRunner,
            ) -> Vec<peppylib::messaging::BoundMember> {
                node_runner.processor().bound_members(#link_id_literal)
            }
        },
        Cardinality::One | Cardinality::ZeroOrOne => {
            unreachable!("a scalar slot has no members doc")
        }
    };
    let doc = super::doc_attrs(&members_doc.lines().collect::<Vec<_>>());
    quote! {
        #(#doc)*
        #accessor
    }
}

/// Returns the `SenderTarget` expression spliced into a generated
/// `TopicMessenger::subscribe` / `ServiceMessenger::poll` /
/// `ActionMessenger::send_goal` call. When the dependency emits via
/// a contract, the consumer matches on `Contract(name, tag)`; otherwise
/// on `Node(node_name, node_tag)`.
pub(super) fn consumed_to_target_expression(
    dependency: &crate::generator::types::DependencyContext,
) -> TokenStream {
    if let Some(origin) = &dependency.origin {
        let name = Literal::string(&origin.contract_name);
        let tag = Literal::string(&origin.contract_tag);
        quote!(peppylib::messaging::SenderTarget::contract(#name, #tag)?)
    } else {
        let node_name = Literal::string(&dependency.producer_name);
        let node_tag = Literal::string(&dependency.producer_tag);
        quote!(peppylib::messaging::SenderTarget::node(#node_name, #node_tag)?)
    }
}

pub(super) fn build_topic_deserialize_helper(
    helper_fn_ident: &Ident,
    args_struct_ident: &Ident,
    params: &[FunctionParam],
    artifacts: &CapnpSchemaArtifacts,
    encoding: &MessageEncodingSpec,
    struct_prefix: &str,
) -> Result<TokenStream> {
    let reader_type = &encoding.reader_type;
    let context_literal = Literal::string(struct_prefix);
    let context_expr = quote!(String::from(#context_literal));

    let (field_statements, value_idents) = deserialize_fields_from_format(
        artifacts.message_format(),
        params,
        struct_prefix,
        &context_expr,
    )?;
    let message_expr =
        build_result_expr_from_values(params, &value_idents, Some(args_struct_ident));

    Ok(build_deserialize_fn(
        helper_fn_ident,
        artifacts.message_format(),
        reader_type,
        &context_expr,
        &quote!(#args_struct_ident),
        &field_statements,
        &message_expr,
    ))
}

/// The `peppylib::config::QoSProfile` value generated code states for a
/// topic's QoS profile.
pub(super) fn qos_profile_tokens(profile: &QoSProfile) -> TokenStream {
    match profile {
        QoSProfile::Standard => quote!(peppylib::config::QoSProfile::Standard),
        QoSProfile::Reliable => quote!(peppylib::config::QoSProfile::Reliable),
        QoSProfile::SensorData => quote!(peppylib::config::QoSProfile::SensorData),
        QoSProfile::Critical => quote!(peppylib::config::QoSProfile::Critical),
    }
}

/// The doc lines a retaining topic's generated API adds: a paragraph break and
/// the sentence of [`retention_doc`].
fn retention_doc_lines(retention: TopicRetention) -> Vec<String> {
    retention_doc(retention).map_or_else(Vec::new, |sentence| vec![String::new(), sentence])
}

/// The `TopicRetention` value generated code states for a topic. A retaining
/// topic's depth is checked when the generated crate compiles.
pub(super) fn retention_tokens(retention: TopicRetention) -> TokenStream {
    let TopicRetention::Latest { depth } = retention else {
        return quote!(peppylib::config::TopicRetention::LiveOnly);
    };
    let depth = Literal::usize_unsuffixed(depth.get());
    quote! {
        {
            const RETENTION: peppylib::config::TopicRetention =
                match peppylib::config::TopicRetention::latest(#depth) {
                    Ok(retention) => retention,
                    Err(_) => panic!("the topic's manifest states a retention depth in range"),
                };
            RETENTION
        }
    }
}
