//! Properties of the virtual dependency tree of drawn graphs over drawn node
//! names.
//!
//! A batch whose dependencies form no cycle orders each of its nodes exactly
//! once, each node of the batch after every node of the batch that it depends
//! on, whatever order the batch comes in; a dependency on a node outside the
//! batch (another name, or a name of the batch at another tag) orders
//! nothing. A batch whose dependencies form a cycle (a drawn graph without
//! one, and one drawn dependency back along a path of it, or a node on
//! itself) is refused as a cycle, and the error names a node on a cycle.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use config::consts::ALLOWED_CONFIG_CHARS;
use config::node::NodeConfig;
use hegel::TestCase;
use hegel::generators::{self as gs, PrintableGenerator};

use super::{VirtualDeptree, VirtualNodeInfo};
use crate::error::Error;
use crate::service_action_cycle::test_support::NodeSpec;

/// The tag of each node of a batch, the one `NodeSpec` writes.
const TAG: &str = "v1";

/// A tag that no node of a batch has: a dependency on a name of the batch at
/// this tag is a dependency outside the batch.
const OTHER_TAG: &str = "v2";

/// The most nodes of a batch.
const MAX_NODES: usize = 8;

/// The most drawn names that no node of a batch has.
const MAX_OUTSIDE_NAMES: usize = 3;

/// Node names over the characters a name allows.
fn node_names() -> impl PrintableGenerator<String> {
    gs::text()
        .alphabet(ALLOWED_CONFIG_CHARS)
        .min_size(1)
        .max_size(2)
}

/// A drawn batch of nodes and their dependencies.
#[derive(Debug, Clone)]
struct Batch {
    /// The distinct names of the nodes of the batch, by rank.
    names: Vec<String>,
    /// The ranks of the nodes of the batch that the node of each rank depends
    /// on.
    dependencies: Vec<BTreeSet<usize>>,
    /// The `(name, tag)` keys outside the batch that the node of each rank
    /// depends on.
    outside: Vec<Vec<(String, String)>>,
}

impl Batch {
    fn ranks(&self) -> Vec<usize> {
        (0..self.names.len()).collect()
    }

    fn root_dir(rank: usize) -> PathBuf {
        PathBuf::from(format!("node_{rank}"))
    }

    /// The config of the node of `rank`, with each of its dependencies.
    fn config(&self, rank: usize) -> NodeConfig {
        let in_batch = self.dependencies[rank]
            .iter()
            .map(|&dependency| (self.names[dependency].as_str(), TAG));
        let outside = self.outside[rank]
            .iter()
            .map(|(name, tag)| (name.as_str(), tag.as_str()));
        in_batch
            .chain(outside)
            .fold(NodeSpec::new(&self.names[rank]), |spec, (name, tag)| {
                spec.node_dep(name, tag, &format!("to_{name}_{tag}"))
            })
            .build()
    }

    /// The input of [`VirtualDeptree::build`]: the nodes in `input_order`.
    fn inputs(&self, input_order: &[usize]) -> Vec<(PathBuf, NodeConfig)> {
        input_order
            .iter()
            .map(|&rank| (Self::root_dir(rank), self.config(rank)))
            .collect()
    }

    /// The rank of the node of the batch that `info` holds.
    fn rank_of(&self, info: &VirtualNodeInfo) -> usize {
        let (name, tag) = info.key();
        assert_eq!(tag, TAG);
        let rank = self
            .names
            .iter()
            .position(|known| *known == name)
            .unwrap_or_else(|| panic!("`{name}` is a node of the batch"));
        assert_eq!(
            info.root_dir,
            Self::root_dir(rank),
            "the root dir of `{name}`"
        );
        rank
    }

    /// Whether the node of rank `from` depends on the node of rank `to`
    /// through one dependency or more.
    fn depends_on(&self, from: usize, to: usize) -> bool {
        let mut reached = BTreeSet::new();
        let mut frontier: Vec<usize> = self.dependencies[from].iter().copied().collect();
        while let Some(rank) = frontier.pop() {
            if rank == to {
                return true;
            }
            if reached.insert(rank) {
                frontier.extend(&self.dependencies[rank]);
            }
        }
        false
    }

    /// This batch, with the node of rank `dependant` depending on the node of
    /// rank `dependency`.
    fn with_dependency(mut self, dependant: usize, dependency: usize) -> Self {
        self.dependencies[dependant].insert(dependency);
        self
    }
}

/// A batch of at least one node whose dependencies form no cycle:
/// the node of each rank depends on drawn nodes of lower rank alone, and on
/// drawn keys outside the batch.
#[hegel::composite]
fn acyclic_batches(tc: &TestCase) -> Batch {
    let names: Vec<String> = tc.draw(
        gs::vecs(node_names())
            .unique(true)
            .min_size(1)
            .max_size(MAX_NODES + MAX_OUTSIDE_NAMES),
    );
    let node_count = tc.draw(
        gs::integers::<usize>()
            .min_value(1)
            .max_value(names.len().min(MAX_NODES)),
    );
    let (in_batch, outside_names) = names.split_at(node_count);
    let outside_keys: Vec<(String, String)> = outside_names
        .iter()
        .map(|name| (name.clone(), TAG.to_owned()))
        .chain(
            in_batch
                .iter()
                .map(|name| (name.clone(), OTHER_TAG.to_owned())),
        )
        .collect();
    let dependencies = (0..node_count)
        .map(|rank| (0..rank).filter(|_| tc.draw(gs::booleans())).collect())
        .collect();
    let outside = (0..node_count)
        .map(|_| {
            outside_keys
                .iter()
                .filter(|_| tc.draw(gs::booleans()))
                .cloned()
                .collect()
        })
        .collect();
    Batch {
        names: in_batch.to_vec(),
        dependencies,
        outside,
    }
}

#[hegel::test]
fn a_batch_without_a_cycle_orders_each_node_once_after_its_dependencies(tc: TestCase) {
    let batch = tc.draw(acyclic_batches());
    let input_order = tc.draw(gs::permutations(batch.ranks()));

    let tree = VirtualDeptree::build(batch.inputs(&input_order))
        .unwrap_or_else(|error| panic!("a batch without a cycle builds: {error}"));

    let order: Vec<usize> = tree
        .topological_order()
        .into_iter()
        .map(|info| batch.rank_of(info))
        .collect();
    assert_eq!(order.len(), batch.names.len(), "{order:?}");
    assert_eq!(
        order.iter().copied().collect::<BTreeSet<_>>(),
        batch.ranks().into_iter().collect::<BTreeSet<_>>(),
        "each node once: {order:?}"
    );
    let position: BTreeMap<usize, usize> = order
        .iter()
        .enumerate()
        .map(|(position, &rank)| (rank, position))
        .collect();
    for (rank, dependencies) in batch.dependencies.iter().enumerate() {
        for dependency in dependencies {
            assert!(
                position[dependency] < position[&rank],
                "`{}` comes after its dependency `{}`: {order:?}",
                batch.names[rank],
                batch.names[*dependency]
            );
        }
    }
}

#[hegel::test]
fn a_batch_with_a_dependency_back_along_a_path_is_refused_as_a_cycle(tc: TestCase) {
    let acyclic = tc.draw(acyclic_batches());
    let node_count = acyclic.names.len();
    let low = tc.draw(gs::integers::<usize>().max_value(node_count - 1));
    let high = tc.draw(
        gs::integers::<usize>()
            .min_value(low)
            .max_value(node_count - 1),
    );
    // The node of rank `high` depends on the node of rank `low`, through a
    // path of the drawn batch or else directly, and the dependency back
    // closes the cycle. When `high` is `low`, the node depends on itself.
    let with_path = if acyclic.depends_on(high, low) {
        acyclic
    } else {
        acyclic.with_dependency(high, low)
    };
    let batch = with_path.with_dependency(low, high);
    let input_order = tc.draw(gs::permutations(batch.ranks()));

    match VirtualDeptree::build(batch.inputs(&input_order)) {
        Err(Error::VirtualDeptreeCycle { nodes }) => {
            let [named] = nodes.as_slice() else {
                panic!("the error names one node: {nodes:?}")
            };
            let rank = batch
                .names
                .iter()
                .position(|name| format!("{name}:{TAG}") == *named)
                .unwrap_or_else(|| panic!("`{named}` is a node of the batch"));
            assert!(batch.depends_on(rank, rank), "`{named}` lies on a cycle");
        }
        other => panic!("expected a cycle, got {other:?}"),
    }
}
