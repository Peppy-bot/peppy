//! How generated code gets the endpoint of an implementation slot that it
//! publishes, serves or takes commands at.

use super::doc_attrs;
use super::topics::own_target_expression;
use crate::generator::types::ContractOrigin;
use proc_macro2::TokenStream;
use quote::quote;

/// The endpoint that the generated functions of one implementation slot work
/// at: the one of a slot that offers one, which the node has as long as it
/// runs, or the one that the caller names of a slot that offers several.
pub(super) struct SlotEndpoint {
    /// The parameter after `node_runner`, or nothing.
    pub param: TokenStream,
    /// The doc lines of `param`, after the ones of the function.
    pub doc: TokenStream,
    /// The `&DeviceEndpoint`, in a function that returns a `crate::Result`.
    pub expr: TokenStream,
}

impl SlotEndpoint {
    pub(super) fn of(origin: &ContractOrigin) -> Self {
        let link_id = origin.link_id.as_str();
        if !origin.offers_named_endpoints() {
            return Self {
                param: TokenStream::new(),
                doc: TokenStream::new(),
                expr: quote!(&node_runner.device_endpoint(#link_id)?),
            };
        }
        let doc = doc_attrs(&[
            "",
            "`endpoint` is an endpoint of this slot that `NodeRunner::open_endpoints`",
            "opened. What it serves ends when it is withdrawn.",
        ]);
        Self {
            param: quote!(endpoint: &peppylib::write_access::DeviceEndpoint,),
            doc: quote!(#(#doc)*),
            expr: quote!(endpoint.at_slot(#link_id)?),
        }
    }
}

/// How a generated function opens a topic, a service or an action of the node:
/// at an endpoint of the slot of its contract, or at the node itself.
pub(super) struct OwnMember {
    /// The parameter after `node_runner`, or nothing.
    pub param: TokenStream,
    /// The doc lines of `param`, after the ones of the function.
    pub doc: TokenStream,
    /// The call that opens the member, in a function that returns a
    /// `crate::Result`.
    pub open: TokenStream,
}

impl OwnMember {
    /// `at_endpoint` opens the member at the `&DeviceEndpoint` that it gets, and
    /// `at_node` under the `SenderTarget` of the node.
    pub(super) fn of(
        origin: Option<&ContractOrigin>,
        at_endpoint: impl FnOnce(TokenStream) -> TokenStream,
        at_node: impl FnOnce(TokenStream) -> TokenStream,
    ) -> Self {
        let Some(origin) = origin else {
            return Self {
                param: TokenStream::new(),
                doc: TokenStream::new(),
                open: at_node(own_target_expression()),
            };
        };
        let SlotEndpoint { param, doc, expr } = SlotEndpoint::of(origin);
        Self {
            param,
            doc,
            open: at_endpoint(expr),
        }
    }
}
