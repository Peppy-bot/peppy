//! Transient, in-memory dependency tree built from a set of locally-discovered
//! nodes (typically from a filesystem walk).
//!
//! Used by `peppy node sync -a` to determine the order in which nodes must be
//! synced so that each node's dependencies are already known by the time the
//! daemon tries to resolve their interfaces. Unlike the persistent
//! [`crate::NodeStack`], a `VirtualDeptree` is built from on-disk
//! `peppy.json5` files, lives only for the duration of the operation, and is
//! discarded immediately after; it never mutates the daemon's real node
//! stack.
//!
//! Edges in the underlying graph go from a *dependency* to its *dependant*, so
//! `petgraph::algo::toposort` returns a slice with all dependencies before any
//! of their dependants.

use std::collections::HashMap;
use std::path::PathBuf;

use config::node::NodeConfig;
use petgraph::algo::toposort;
use petgraph::stable_graph::{NodeIndex, StableDiGraph};

use crate::error::{Error, Result};

/// `(name, tag)` identifier used to address a node in the virtual dep tree.
pub type NodeKey = (String, String);

/// One node sitting in the virtual dependency tree.
#[derive(Debug, Clone)]
pub struct VirtualNodeInfo {
    pub root_dir: PathBuf,
    pub config: NodeConfig,
}

impl VirtualNodeInfo {
    pub fn key(&self) -> NodeKey {
        (
            self.config.manifest.name.as_str().to_owned(),
            self.config.manifest.tag.clone(),
        )
    }
}

/// Transient dependency graph for a batch of locally-discovered nodes.
///
/// Construction validates uniqueness (no two inputs may share the same
/// `name:tag`) and freedom from cycles. `depends_on` entries that don't match
/// any node in the input set are silently ignored; those are external
/// dependencies that the daemon will resolve via its persistent node stack.
#[derive(Debug)]
pub struct VirtualDeptree {
    infos: HashMap<NodeIndex, VirtualNodeInfo>,
    /// The nodes of `infos`, every dependency before its dependants.
    order: Vec<NodeIndex>,
}

impl VirtualDeptree {
    /// Builds a virtual dep tree from a list of `(root_dir, NodeConfig)` pairs.
    ///
    /// Returns:
    /// - [`Error::DuplicateLocalNode`] when two inputs share the same
    ///   `name:tag`.
    /// - [`Error::VirtualDeptreeCycle`] when the resulting graph is not a DAG.
    pub fn build(nodes: Vec<(PathBuf, NodeConfig)>) -> Result<Self> {
        let mut graph: StableDiGraph<NodeKey, ()> = StableDiGraph::new();
        let mut by_key: HashMap<NodeKey, NodeIndex> = HashMap::with_capacity(nodes.len());
        let mut infos: HashMap<NodeIndex, VirtualNodeInfo> = HashMap::with_capacity(nodes.len());

        // First pass: register every input node and detect duplicates.
        for (root_dir, config) in nodes {
            let info = VirtualNodeInfo { root_dir, config };
            let key = info.key();

            if let Some(first) = by_key.get(&key) {
                return Err(Error::DuplicateLocalNode {
                    name: key.0,
                    tag: key.1,
                    first: infos[first].root_dir.clone(),
                    second: info.root_dir,
                });
            }

            let idx = graph.add_node(key.clone());
            by_key.insert(key, idx);
            infos.insert(idx, info);
        }

        // Second pass: add edges from each declared dependency that is also
        // present in the input set. Unknown deps are skipped here; the daemon
        // will resolve them against its persistent node stack at sync time.
        for idx in graph.node_indices().collect::<Vec<_>>() {
            let info = &infos[&idx];
            let Some(depends_on) = info.config.manifest.depends_on.as_ref() else {
                continue;
            };
            for dep in &depends_on.nodes {
                let dep_key = (dep.name.as_str().to_owned(), dep.tag.clone());
                if let Some(dep_idx) = by_key.get(&dep_key) {
                    // Edge: dep -> dependant. Toposort returns a slice in
                    // dependency order (deps first).
                    graph.add_edge(*dep_idx, idx, ());
                }
            }
        }

        // The graph is a DAG exactly when it has a topological order.
        let order = match toposort(&graph, None) {
            Ok(order) => order,
            Err(cycle) => {
                let (name, tag) = &graph[cycle.node_id()];
                return Err(Error::VirtualDeptreeCycle {
                    nodes: vec![format!("{name}:{tag}")],
                });
            }
        };

        Ok(Self { infos, order })
    }

    /// Returns the dependency-ordered slice of node infos. Dependencies are
    /// guaranteed to appear before any of their dependants.
    pub fn topological_order(&self) -> Vec<&VirtualNodeInfo> {
        self.order.iter().map(|idx| &self.infos[idx]).collect()
    }
}

#[cfg(test)]
mod properties;

#[cfg(test)]
mod tests {
    use super::*;
    use config::node::NodeConfigParser;

    /// The node `name:v1`, which depends on each node of `dependencies`, an
    /// `(name, tag)` key.
    pub(super) fn node(name: &str, dependencies: &[(&str, &str)]) -> NodeConfig {
        let dependencies: String = dependencies
            .iter()
            .map(|(n, t)| format!(r#"{{ name: "{n}", tag: "{t}", link_id: "to_{n}_{t}" }},"#))
            .collect();
        config_of(
            name,
            &format!("depends_on: {{ nodes: [{dependencies}] }},"),
            "{}",
        )
    }

    fn config_of(name: &str, manifest: &str, interfaces: &str) -> NodeConfig {
        NodeConfigParser::from_content(&format!(
            r#"{{
                peppy_schema: "node/v1",
                manifest: {{
                    name: "{name}",
                    tag: "v1",
                    description: ["A test node."],
                    {manifest}
                }},
                interfaces: {interfaces},
                execution: {{ language: "rust", run_cmd: ["./bin"] }}
            }}"#
        ))
        .unwrap_or_else(|error| panic!("the manifest of `{name}` parses: {error}"))
    }

    fn key_of(info: &VirtualNodeInfo) -> NodeKey {
        info.key()
    }

    #[test]
    fn build_empty_returns_empty_order() {
        let tree = VirtualDeptree::build(vec![]).unwrap();
        assert!(tree.topological_order().is_empty());
    }

    #[test]
    fn build_two_independent_nodes_includes_both() {
        let a_dir = PathBuf::from("a");
        let b_dir = PathBuf::from("b");
        let a = node("a", &[]);
        let b = node("b", &[]);

        let tree = VirtualDeptree::build(vec![(a_dir, a), (b_dir, b)]).unwrap();
        assert_eq!(tree.topological_order().len(), 2);
        let order = tree.topological_order();
        assert_eq!(order.len(), 2);
        let names: Vec<String> = order.iter().map(|n| key_of(n).0).collect();
        assert!(names.contains(&"a".to_string()));
        assert!(names.contains(&"b".to_string()));
    }

    #[test]
    fn build_chain_a_b_c_orders_a_first() {
        let a_dir = PathBuf::from("a");
        let b_dir = PathBuf::from("b");
        let c_dir = PathBuf::from("c");
        let a = node("a", &[]);
        let b = node("b", &[("a", "v1")]);
        let c = node("c", &[("b", "v1")]);

        let tree = VirtualDeptree::build(vec![(c_dir, c), (a_dir, a), (b_dir, b)]).unwrap();
        let order: Vec<String> = tree
            .topological_order()
            .iter()
            .map(|n| key_of(n).0)
            .collect();
        assert_eq!(
            order,
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
    }

    #[test]
    fn build_diamond_orders_root_first_leaf_last() {
        let a = node("a", &[]);
        let b = node("b", &[("a", "v1")]);
        let c = node("c", &[("a", "v1")]);
        let d = node("d", &[("b", "v1"), ("c", "v1")]);

        let tree = VirtualDeptree::build(vec![
            (PathBuf::from("d"), d),
            (PathBuf::from("c"), c),
            (PathBuf::from("b"), b),
            (PathBuf::from("a"), a),
        ])
        .unwrap();
        let order: Vec<String> = tree
            .topological_order()
            .iter()
            .map(|n| key_of(n).0)
            .collect();
        assert_eq!(order.first().unwrap(), "a");
        assert_eq!(order.last().unwrap(), "d");
        // b and c can be in either order in between
        let middle: Vec<&String> = order.iter().skip(1).take(2).collect();
        assert!(middle.iter().any(|s| s.as_str() == "b"));
        assert!(middle.iter().any(|s| s.as_str() == "c"));
    }

    #[test]
    fn build_detects_two_node_cycle() {
        let a = node("a", &[("b", "v1")]);
        let b = node("b", &[("a", "v1")]);

        let result = VirtualDeptree::build(vec![(PathBuf::from("a"), a), (PathBuf::from("b"), b)]);
        match result {
            Err(Error::VirtualDeptreeCycle { .. }) => {}
            other => panic!("expected VirtualDeptreeCycle, got {other:?}"),
        }
    }

    #[test]
    fn build_ignores_external_dep() {
        let a_dir = PathBuf::from("a");
        let a = node("a", &[("external_x", "v999")]);

        let tree = VirtualDeptree::build(vec![(a_dir, a)]).unwrap();
        assert_eq!(tree.topological_order().len(), 1);
        let order = tree.topological_order();
        assert_eq!(order.len(), 1);
        assert_eq!(key_of(order[0]).0, "a");
    }

    #[test]
    fn build_rejects_duplicate_name_tag() {
        let first_dir = PathBuf::from("first");
        let second_dir = PathBuf::from("second");
        let a1 = node("shared", &[]);
        let a2 = node("shared", &[]);

        let result = VirtualDeptree::build(vec![(first_dir.clone(), a1), (second_dir.clone(), a2)]);
        match result {
            Err(Error::DuplicateLocalNode {
                name,
                tag,
                first,
                second,
            }) => {
                assert_eq!(name, "shared");
                assert_eq!(tag, "v1");
                assert_eq!(first, first_dir);
                assert_eq!(second, second_dir);
            }
            other => panic!("expected DuplicateLocalNode, got {other:?}"),
        }
    }

    /// Two nodes can each call the contract that the other implements: whether
    /// two instances call each other depends on their links.
    #[test]
    fn build_accepts_nodes_that_call_the_contracts_of_each_other() {
        let node = |name: &str, implements: &str, called: &str| {
            let manifest = format!(
                r#"implements: [{{ name: "{implements}", tag: "v1", link_id: "own" }}],
                   depends_on: {{ contracts: [{{ name: "{called}", tag: "v1", link_id: "peer" }}] }},"#
            );
            let interfaces = r#"{ services: { consumes: [{ link_id: "peer", name: "stop" }] } }"#;
            (PathBuf::from(name), config_of(name, &manifest, interfaces))
        };
        let tree =
            VirtualDeptree::build(vec![node("a", "left", "right"), node("b", "right", "left")])
                .expect("the two nodes have an order");
        assert_eq!(tree.topological_order().len(), 2);
    }
}
