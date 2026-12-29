//! How generated code gets the endpoint of an implementation slot that it
//! publishes, serves or takes commands at. Mirrors `rust/endpoints.rs`.

use super::code_builder::PythonCodeBuilder;
use super::services::sender_target_python_expr;
use crate::generator::types::ContractOrigin;

/// The endpoint that the generated functions of one implementation slot work
/// at: the one of a slot that offers one, which the node has as long as it
/// runs, or the one that the caller names of a slot that offers several.
pub(super) struct SlotEndpoint {
    /// The parameter after `node_runner`, or nothing.
    pub param: &'static str,
    /// What the docstring of the function says about `param`.
    pub doc: &'static [&'static str],
    /// The `peppylib.DeviceEndpoint`.
    pub expr: String,
}

impl SlotEndpoint {
    pub(super) fn of(origin: &ContractOrigin) -> Self {
        let link_id = origin.link_id.as_str();
        if !origin.offers_named_endpoints() {
            return Self {
                param: "",
                doc: &[],
                expr: format!("node_runner.device_endpoint({link_id:?})"),
            };
        }
        Self {
            param: ", endpoint: peppylib.DeviceEndpoint",
            doc: &[
                "`endpoint` is an endpoint of this slot that `NodeRunner.open_endpoints`",
                "opened. What it serves ends when it is withdrawn.",
            ],
            expr: format!("endpoint.at_slot({link_id:?})"),
        }
    }
}

/// How a generated function opens a topic, a service or an action of the node:
/// at an endpoint of the slot of its contract, or at the node itself.
pub(super) struct OwnMember {
    /// The parameter after `node_runner`, or nothing.
    pub param: &'static str,
    /// What the docstring of the function says about `param`.
    pub doc: &'static [&'static str],
    function: String,
    address: Vec<String>,
}

impl OwnMember {
    /// `at_endpoint` is the method of the `NodeRunner` that opens the member at
    /// an endpoint, and `at_node` the function that opens it at the node.
    pub(super) fn of(origin: Option<&ContractOrigin>, at_endpoint: &str, at_node: &str) -> Self {
        let Some(origin) = origin else {
            let target = sender_target_python_expr(
                None,
                "node_runner.node_name()",
                "node_runner.node_tag()",
            );
            return Self {
                param: "",
                doc: &[],
                function: at_node.to_string(),
                address: vec![
                    "node_runner.messenger(),".to_string(),
                    "node_runner.bound_core_node(),".to_string(),
                    "node_runner.bound_instance_id(),".to_string(),
                    format!("{target},"),
                ],
            };
        };
        let SlotEndpoint { param, doc, expr } = SlotEndpoint::of(origin);
        Self {
            param,
            doc,
            function: format!("node_runner.{at_endpoint}"),
            address: vec![format!("{expr},")],
        }
    }

    /// Emits the call that opens the member after `prefix`, which binds or
    /// returns it. `args` follow the address of the member.
    pub(super) fn emit_open(&self, builder: &mut PythonCodeBuilder, prefix: &str, args: &[&str]) {
        let args: Vec<&str> = self
            .address
            .iter()
            .map(String::as_str)
            .chain(args.iter().copied())
            .collect();
        builder.call(&format!("{prefix} await {}(", self.function), &args, ")");
    }
}
