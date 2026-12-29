//! Nodes that call the contracts of each other in the node stack. The stack holds
//! nodes before any instance is linked, so it cannot tell whether two instances
//! call each other.

use crate::helpers::config_common::core_node_config;
use config::node::{NodeConfig, NodeConfigParser};
use node_stack::NodeStack;
use std::path::PathBuf;

/// A node that implements `implements` in two slots and uses `called` through
/// the entry `consumes` of its interfaces.
fn contract_node(name: &str, implements: &str, called: &str, consumes: &str) -> NodeConfig {
    NodeConfigParser::from_content(&format!(
        r#"{{
            peppy_schema: "node/v1",
            manifest: {{
                name: "{name}",
                tag: "v1",
                description: ["A test node."],
                implements: [
                    {{ name: "{implements}", tag: "v1", link_id: "left" }},
                    {{ name: "{implements}", tag: "v1", link_id: "right" }},
                ],
                depends_on: {{
                    contracts: [{{ name: "{called}", tag: "v1", link_id: "peer" }}]
                }},
            }},
            interfaces: {{ {consumes} }},
            execution: {{ language: "rust", run_cmd: ["{name}"] }},
        }}"#
    ))
    .unwrap_or_else(|error| panic!("node `{name}`: {error}"))
}

/// `node add` pushes with `allow_missing_dependencies`, and a launch without.
#[test]
fn nodes_that_use_the_contracts_of_each_other_or_their_own_are_added() {
    for allow_missing_dependencies in [false, true] {
        for consumes in [
            r#"services: { consumes: [{ link_id: "peer", name: "stop" }] }"#,
            r#"actions: { consumes: [{ link_id: "peer", name: "move" }] }"#,
            r#"topics: { consumes: [{ link_id: "peer", name: "states" }] }"#,
        ] {
            let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
            for (name, implements, called) in [
                ("a", "contract_a", "contract_b"),
                ("b", "contract_b", "contract_a"),
                ("relay", "contract_a", "contract_a"),
            ] {
                stack
                    .push_config(
                        contract_node(name, implements, called, consumes),
                        Vec::new(),
                        allow_missing_dependencies,
                        PathBuf::from("/tmp"),
                    )
                    .unwrap_or_else(|error| {
                        panic!(
                            "{name} is added ({allow_missing_dependencies}, {consumes}): {error}"
                        )
                    });
            }
            assert_eq!(stack.len(), 4, "the core node and the three nodes");
        }
    }
}
