//! Properties of the composition of drawn launchers, each read against the
//! launch files guide. A launcher is drawn from small sets of node, axis,
//! option and instance names: a base and axes that fill once, whose options
//! may declare own axes; or a stack beside one axis that runs as copies.
//!
//! - A launch selects what its words and the file deploy, a bare word looked
//!   up across every axis in reach, and runs the base, then the instances of
//!   each selected option in axis order, the deployments of one node merged.
//!   A word that names nothing in reach, a bare word that two axes in reach
//!   hold, two options on one axis, a `one` axis left unfilled and an own
//!   axis that two selected options declare are refused, each by its
//!   variant.
//! - A launch composes the same on every run, and a selection composes the
//!   same in every order of its words.
//! - A constraint of the launcher or of a selected option refuses exactly
//!   the selections its `when`, `requires` and `forbids` refuse, and the
//!   refusal names the first violated constraint of a document.
//! - Adjustments run in the documented order (a fragment's own, then the
//!   option's in axis order, then the top level), a later write winning; an
//!   adjustment whose guard fails or whose target the selection lacks is
//!   skipped and reported. A fragment's adjustment of an instance the
//!   fragment does not deploy, and a launcher adjustment whose target nothing
//!   in its reach defines, refuse the launcher.
//! - A launch composes exactly when every link of the instances it runs
//!   names an instance it runs: it runs the links as written, and its
//!   refusal names a link to an instance it does not run.
//! - A launcher loads exactly when every option defines the ids its axis
//!   provides, and its refusal names an id an option lacks.
//! - An option split across fragment files composes as the same option
//!   written inline.
//! - A copy runs the instances of its option under its name, its links to
//!   its own instances prefixed and its links to the stack kept, adds its
//!   members to the set slot of the stack, and releases the vacant slot of
//!   the stack it pairs into. A join of no copy option, a name already
//!   taken, an option that starts nothing, a change to a stack instance, a
//!   stack instance added to a set, a release of a vacant slot the copy pairs
//!   nothing into, and a `one_or_more` axis left empty are refused.
//! - Copies the file lists, copies joined at launch and copies joined one
//!   by one after the launch compose one stack, or are refused alike; the
//!   removal of the last joined copy gives back the stack before its join,
//!   a slot it released vacant again, and the removal of the last copy of a
//!   `one_or_more` axis is refused.
//! - A launch word scoped to a copy selects an own axis of that copy over the
//!   file's `with`, and places the part it brings. A stack word on the axis
//!   of copies or on an own axis of a copy, a scoped word for a copy the
//!   launch does not start or naming nothing of its option, two options or
//!   two machines on one own axis, a machine for a part that brings nothing,
//!   and a `one` own axis left unfilled are refused, each by its variant.

use config::runtime::LinkTarget;
use core_node_api::encoding::{CopyReference, LaunchWord};
use daemon_config::launcher::{
    AppliedChange, ComposedLaunch, CompositionError, CopyRecord, CoreNodeLink, DeploymentInstance,
    JoinRequest, PeppyLauncher, PeppyLauncherParser, PreparedLauncher, RunningStack, SkipReason,
};
use daemon_config::{DaemonConfigError, ParsingError};
use hegel::TestCase;
use hegel::generators as gs;
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::path::Path;

mod common;
use common::{copy_name, load, name, write};

/// How many nodes the drawn instances run: few, so instances share one.
const NODES: usize = 3;
/// The options of the launcher's axes: shared, so a bare word can name
/// options of several axes.
const OPTIONS: [&str; 4] = ["opt_0", "opt_1", "opt_2", "opt_3"];
/// The own axes an option declares: shared, so two options can declare one.
const OWN_AXES: [&str; 2] = ["own_0", "own_1"];
/// The options of the own axes: shared among them, and two of them with
/// [`OPTIONS`], so a bare word can name options of a launcher axis and of
/// an own axis.
const OWN_OPTIONS: [&str; 4] = ["opt_2", "opt_3", "sub_0", "sub_1"];
/// An axis that no launcher declares.
const UNKNOWN_AXIS: &str = "axis_9";
/// An option that no launcher declares.
const UNKNOWN_OPTION: &str = "opt_9";
/// An instance id that no launcher defines.
const GHOST: &str = "ghost";
/// The chance that a drawn reference strays from what a valid launcher
/// writes (an unknown word, a dead target, a broken promise): low, so most
/// drawn launchers load and launch.
const STRAY: f64 = 0.1;
/// The chance that a drawn instance holds a link on each of its two slots.
const LINKED: f64 = 0.3;
/// The chance that a launch word of a copy repeats the one before it, with
/// a machine of its own.
const REPEATED: f64 = 0.25;
/// The argument every drawn adjustment writes.
const ADJUSTED: &str = "level";
/// The axis that runs as copies.
const COPY_AXIS: &str = "fleet";
/// The names the copies take.
const COPY_NAMES: [&str; 3] = ["c0", "c1", "c2"];
/// The machines a launch word places a part of a copy on.
const MACHINES: [&str; 2] = ["m1", "m2"];
/// The set slot of the stack that the options of the copy axis add to.
const MEMBERS: &str = "members";
/// The vacant slot of the stack that the options of the copy axis release
/// and pair into.
const PEER: &str = "peer";

// -- drawn launchers ------------------------------------------------------

/// One instance of a drawn document: its id, the node it runs and its links
/// by slot.
#[derive(Debug, Clone)]
struct Instance {
    id: String,
    node: usize,
    links: BTreeMap<String, String>,
}

/// An adjustment that writes [`ADJUSTED`] to `value` on `target` when
/// `when` holds. Every drawn adjustment writes its own value.
#[derive(Debug, Clone)]
struct Adjustment {
    target: String,
    when: Option<Condition>,
    value: u32,
}

/// An `axis: options` map, as guards and constraints write it.
type Condition = BTreeMap<String, BTreeSet<String>>;

/// What selecting an option pulls in: its instances, its own axes, its
/// constraints, and the adjustments its fragment makes to the instances it
/// deploys.
#[derive(Debug, Clone, Default)]
struct Body {
    instances: Vec<Instance>,
    own_axes: Vec<Axis>,
    constraints: Vec<Constraint>,
    adjustments: Vec<Adjustment>,
}

impl Body {
    /// `self` with each instance, its own axes' included, rebuilt by
    /// `rebuild`.
    fn map_instances(self, rebuild: &impl Fn(Instance) -> Instance) -> Self {
        Self {
            instances: self.instances.into_iter().map(rebuild).collect(),
            own_axes: self
                .own_axes
                .into_iter()
                .map(|axis| Axis {
                    options: axis
                        .options
                        .into_iter()
                        .map(|option| AxisOption {
                            body: option.body.map_instances(rebuild),
                            ..option
                        })
                        .collect(),
                    ..axis
                })
                .collect(),
            ..self
        }
    }
}

/// One option of an axis that fills once: its body, and the adjustments
/// the launcher writes under it.
#[derive(Debug, Clone)]
struct AxisOption {
    name: String,
    body: Body,
    adjustments: Vec<Adjustment>,
}

impl AxisOption {
    /// The instances this option and the options of its own axes deploy.
    fn definable(&self) -> impl Iterator<Item = &Instance> {
        self.body.instances.iter().chain(
            self.body
                .own_axes
                .iter()
                .flat_map(|own| &own.options)
                .flat_map(|nested| &nested.body.instances),
        )
    }
}

/// One axis that fills once: `one`, or `zero_or_one` when `optional`. Its
/// options are in name order, as the document holds them.
#[derive(Debug, Clone)]
struct Axis {
    name: String,
    optional: bool,
    options: Vec<AxisOption>,
    deployed: Option<String>,
    provides: Vec<String>,
}

impl Axis {
    fn option(&self, name: &str) -> Option<&AxisOption> {
        self.options.iter().find(|option| option.name == name)
    }

    fn has(&self, option: &str) -> bool {
        self.option(option).is_some()
    }

    fn option_names(&self) -> Vec<String> {
        self.options
            .iter()
            .map(|option| option.name.clone())
            .collect()
    }
}

#[derive(Debug, Clone)]
struct Constraint {
    when: Option<Condition>,
    requires: Vec<Condition>,
    forbids: Vec<Condition>,
    reason: String,
}

/// A drawn launcher: its base instances, its axes, its top-level
/// adjustments and its constraints.
#[derive(Debug, Clone)]
struct Family {
    base: Vec<Instance>,
    axes: Vec<Axis>,
    adjustments: Vec<Adjustment>,
    constraints: Vec<Constraint>,
}

impl Family {
    /// Every instance id the base or an option defines.
    fn ids(&self) -> Vec<String> {
        self.base
            .iter()
            .chain(
                self.axes
                    .iter()
                    .flat_map(|axis| &axis.options)
                    .flat_map(AxisOption::definable),
            )
            .map(|instance| instance.id.clone())
            .collect()
    }

    /// Every instance id the document holds, with [`GHOST`], which it does
    /// not define.
    fn ids_and_ghost(&self) -> Vec<String> {
        let mut ids = self.ids();
        ids.push(GHOST.to_owned());
        ids
    }

    /// `self` with each option of each axis rebuilt by `rebuild`.
    fn map_options(&self, rebuild: impl Fn(&Axis, &AxisOption) -> AxisOption) -> Self {
        Self {
            axes: self
                .axes
                .iter()
                .map(|axis| Axis {
                    options: axis
                        .options
                        .iter()
                        .map(|option| rebuild(axis, option))
                        .collect(),
                    ..axis.clone()
                })
                .collect(),
            ..self.clone()
        }
    }
}

/// The ids `{prefix}_0` to `{prefix}_{size - 1}`.
fn pool(prefix: &str, size: usize) -> Vec<String> {
    (0..size).map(|k| format!("{prefix}_{k}")).collect()
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// The errors among `results`, in order.
fn errors<T, E: Clone>(results: &[Result<T, E>]) -> impl Iterator<Item = E> {
    results
        .iter()
        .filter_map(|result| result.as_ref().err().cloned())
}

/// `items` in order, each one after its first appearance left out.
fn first_seen<T: PartialEq>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    items.into_iter().fold(Vec::new(), |mut seen, item| {
        if !seen.contains(&item) {
            seen.push(item);
        }
        seen
    })
}

fn draw_node(tc: &TestCase) -> usize {
    tc.draw(gs::integers::<usize>().max_value(NODES - 1))
}

/// Up to two instances with ids of `ids`, in that order, each on a drawn
/// node, at least `min` of them.
fn draw_instances(tc: &TestCase, ids: &[String], min: usize) -> Vec<Instance> {
    tc.draw(gs::subsequences(ids.to_vec()).min_size(min).max_size(2))
        .into_iter()
        .map(|id| Instance {
            id,
            node: draw_node(tc),
            links: BTreeMap::new(),
        })
        .collect()
}

/// A part of a launcher that a property draws beside its base and axes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    OwnAxes,
    Links,
    Adjustments,
    Provides,
    Constraints,
}

/// The axis `name` over `options`, whose options take their instances from
/// the ids `{ids}_0` to `{ids}_2` and declare own axes when `own_axes`, and
/// which provides some of those ids when `provides`.
fn draw_axis(
    tc: &TestCase,
    name: String,
    options: &[&str],
    ids: &str,
    provides: bool,
    own_axes: bool,
) -> Axis {
    let pool = pool(ids, 3);
    let provided = if provides {
        tc.draw(gs::subsequences(pool.clone()).max_size(2))
    } else {
        Vec::new()
    };
    let options: Vec<AxisOption> = tc
        .draw(gs::subsequences(names(options)).min_size(1).max_size(3))
        .into_iter()
        .map(|option| {
            let own_axes = if own_axes {
                tc.draw(gs::subsequences(names(&OWN_AXES)).max_size(2))
                    .into_iter()
                    .map(|own| {
                        let own_ids = format!("{ids}_{option}_{own}");
                        draw_axis(tc, own, &OWN_OPTIONS, &own_ids, provides, false)
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let drawn = draw_instances(tc, &pool, 0);
            let instances = if provided.is_empty() || tc.draw(gs::weighted_booleans(STRAY)) {
                drawn
            } else {
                keep_promise(tc, &pool, &provided, &drawn)
            };
            AxisOption {
                body: Body {
                    instances,
                    own_axes,
                    ..Body::default()
                },
                name: option,
                adjustments: Vec::new(),
            }
        })
        .collect();
    let optional = tc.draw(gs::booleans());
    let option_names: Vec<String> = options.iter().map(|option| option.name.clone()).collect();
    let deployed = if optional || tc.draw(gs::weighted_booleans(STRAY)) {
        None
    } else {
        Some(tc.draw(gs::sampled_from(option_names)))
    };
    Axis {
        name,
        optional,
        options,
        deployed,
        provides: provided,
    }
}

/// The instances of `drawn` with one on a drawn node for each id of
/// `provides` that `drawn` lacks, in the order of `pool`.
fn keep_promise(
    tc: &TestCase,
    pool: &[String],
    provides: &[String],
    drawn: &[Instance],
) -> Vec<Instance> {
    pool.iter()
        .filter_map(|id| {
            drawn
                .iter()
                .find(|instance| instance.id == *id)
                .cloned()
                .or_else(|| {
                    provides.contains(id).then(|| Instance {
                        id: id.clone(),
                        node: draw_node(tc),
                        links: BTreeMap::new(),
                    })
                })
        })
        .collect()
}

/// A launcher with one more part drawn onto it.
type DrawPart = fn(&TestCase, &Family) -> Family;

/// A launcher of one to three axes `axis_0`, `axis_1` and `axis_2` over a
/// base of up to two instances, with `parts`.
#[hegel::composite]
fn families(tc: &TestCase, parts: &'static [Part]) -> Family {
    let base = draw_instances(tc, &pool("base", 3), 0);
    let count = tc.draw(gs::integers::<usize>().min_value(1).max_value(3));
    let axes = (0..count)
        .map(|i| {
            let name = format!("axis_{i}");
            draw_axis(
                tc,
                name.clone(),
                &OPTIONS,
                &name,
                parts.contains(&Part::Provides),
                parts.contains(&Part::OwnAxes),
            )
        })
        .collect();
    let family = Family {
        base,
        axes,
        adjustments: Vec::new(),
        constraints: Vec::new(),
    };
    let drawn_parts: [(Part, DrawPart); 3] = [
        (Part::Links, with_links),
        (Part::Adjustments, with_adjustments),
        (Part::Constraints, with_constraints),
    ];
    drawn_parts
        .into_iter()
        .filter(|(part, _)| parts.contains(part))
        .fold(family, |family, (_, with)| with(tc, &family))
}

/// `family` with links on some instances, each to an id of the document,
/// or, rarely, to [`GHOST`].
fn with_links(tc: &TestCase, family: &Family) -> Family {
    let ids = family.ids();
    let universe = family.ids_and_ghost();
    let link = |instance: Instance| Instance {
        links: draw_links(tc, &ids, &universe, &["port"]),
        ..instance
    };
    Family {
        base: family.base.iter().cloned().map(link).collect(),
        ..family.map_options(|_, option| AxisOption {
            body: option.body.clone().map_instances(&link),
            ..option.clone()
        })
    }
}

/// A link on each of the slots `slot_0` and `slot_1`, or none: to one of
/// `reach` or, rarely, of `universe`, alone or with one of `slots` after a
/// `/`.
fn draw_links(
    tc: &TestCase,
    reach: &[String],
    universe: &[String],
    slots: &[&str],
) -> BTreeMap<String, String> {
    names(&["slot_0", "slot_1"])
        .into_iter()
        .filter(|_| tc.draw(gs::weighted_booleans(LINKED)))
        .map(|link| {
            let id = draw_reference(tc, reach, universe);
            let target = match tc.draw(gs::optional(gs::sampled_from(slots))) {
                Some(slot) => format!("{id}/{slot}"),
                None => id,
            };
            (link, target)
        })
        .collect()
}

/// One of `reach`, or, rarely or when `reach` is empty, one of `universe`.
fn draw_reference(tc: &TestCase, reach: &[String], universe: &[String]) -> String {
    let from = if reach.is_empty() || tc.draw(gs::weighted_booleans(STRAY)) {
        universe
    } else {
        reach
    };
    tc.draw(gs::sampled_from(from.to_vec()))
}

/// A guard over one or two of `axes`, each with a non-empty set of its
/// options.
fn draw_condition(tc: &TestCase, axes: &[&Axis]) -> Condition {
    let indices: Vec<usize> = (0..axes.len()).collect();
    tc.draw(gs::subsequences(indices).min_size(1).max_size(2))
        .into_iter()
        .map(|index| {
            let axis = axes[index];
            let options = tc.draw(gs::subsequences(axis.option_names()).min_size(1));
            (axis.name.clone(), options.into_iter().collect())
        })
        .collect()
}

/// A guard over `axes`, or none.
fn draw_guard(tc: &TestCase, axes: &[&Axis]) -> Option<Condition> {
    (!axes.is_empty() && tc.draw(gs::booleans())).then(|| draw_condition(tc, axes))
}

/// Up to `max` adjustments of targets `target` draws, guarded over `axes`,
/// each writing the next value of `next`.
fn draw_adjustments(
    tc: &TestCase,
    max: usize,
    axes: &[&Axis],
    next: &Cell<u32>,
    target: impl Fn() -> String,
) -> Vec<Adjustment> {
    let count = tc.draw(gs::integers::<usize>().max_value(max));
    (0..count)
        .map(|_| {
            let value = next.get();
            next.set(value + 1);
            Adjustment {
                target: target(),
                when: draw_guard(tc, axes),
                value,
            }
        })
        .collect()
}

/// `family` with adjustments at every level: each option's fragment writes
/// an instance it deploys, or, rarely, any id of the document, guarded on
/// the launcher's axes and the option's own; the launcher writes an
/// instance in reach, or, rarely, any id of the document or one it does not
/// define, under each option, guarded on the other axes and the option's
/// own, and at the top level, guarded on its axes.
fn with_adjustments(tc: &TestCase, family: &Family) -> Family {
    let next = Cell::new(0);
    let universe = family.ids_and_ghost();
    let launcher_axes: Vec<&Axis> = family.axes.iter().collect();
    let ids = family.ids();
    Family {
        adjustments: draw_adjustments(tc, 2, &launcher_axes, &next, || {
            draw_reference(tc, &ids, &universe)
        }),
        ..family.map_options(|axis, option| {
            let own: Vec<&Axis> = option.body.own_axes.iter().collect();
            let deployed: Vec<String> = option
                .definable()
                .map(|instance| instance.id.clone())
                .collect();
            let fragment_guards: Vec<&Axis> = launcher_axes.iter().chain(&own).copied().collect();
            let option_guards: Vec<&Axis> = launcher_axes
                .iter()
                .filter(|other| other.name != axis.name)
                .chain(&own)
                .copied()
                .collect();
            let in_reach: Vec<String> = reach(family, Some((&axis.name, &option.name)))
                .into_iter()
                .map(str::to_owned)
                .collect();
            AxisOption {
                body: Body {
                    adjustments: draw_adjustments(tc, 1, &fragment_guards, &next, || {
                        draw_reference(tc, &deployed, &universe)
                    }),
                    ..option.body.clone()
                },
                adjustments: draw_adjustments(tc, 1, &option_guards, &next, || {
                    draw_reference(tc, &in_reach, &universe)
                }),
                ..option.clone()
            }
        })
    }
}

/// `family` with one to three constraints of the launcher, over its axes,
/// and up to one of each option, over the launcher's axes and the option's
/// own.
fn with_constraints(tc: &TestCase, family: &Family) -> Family {
    let launcher_axes: Vec<&Axis> = family.axes.iter().collect();
    Family {
        constraints: draw_constraints(tc, 1..=3, &launcher_axes, "the launcher"),
        ..family.map_options(|axis, option| {
            let in_reach: Vec<&Axis> = launcher_axes
                .iter()
                .copied()
                .chain(&option.body.own_axes)
                .collect();
            let document = format!("{}.{}", axis.name, option.name);
            AxisOption {
                body: Body {
                    constraints: draw_constraints(tc, 0..=1, &in_reach, &document),
                    ..option.body.clone()
                },
                ..option.clone()
            }
        })
    }
}

/// `count` constraints over `axes`, each with its own reason that names
/// `document`, shaped as a document may write them: an entry names no axis
/// the guard fixes to one option, and no entry is listed twice or under
/// both `requires` and `forbids`.
fn draw_constraints(
    tc: &TestCase,
    count: std::ops::RangeInclusive<usize>,
    axes: &[&Axis],
    document: &str,
) -> Vec<Constraint> {
    let count = tc.draw(
        gs::integers::<usize>()
            .min_value(*count.start())
            .max_value(*count.end()),
    );
    (0..count)
        .map(|index| {
            let when = draw_guard(tc, axes);
            let fixed = |axis: &Axis| {
                when.as_ref()
                    .and_then(|when| when.get(&axis.name))
                    .is_some_and(|options| options.len() == 1)
            };
            let open: Vec<&Axis> = axes.iter().copied().filter(|axis| !fixed(axis)).collect();
            let (when, open) = if open.is_empty() {
                (None, axes.to_vec())
            } else {
                (when, open)
            };
            let entries = |tc: &TestCase| -> Vec<Condition> {
                let count = tc.draw(gs::integers::<usize>().max_value(2));
                first_seen((0..count).map(|_| draw_condition(tc, &open)))
            };
            let requires = entries(tc);
            let forbids: Vec<Condition> = entries(tc)
                .into_iter()
                .filter(|entry| !requires.contains(entry))
                .collect();
            let forbids = if requires.is_empty() && forbids.is_empty() {
                vec![draw_condition(tc, &open)]
            } else {
                forbids
            };
            Constraint {
                when,
                requires,
                forbids,
                reason: format!("{document} {index}"),
            }
        })
        .collect()
}

// -- documents --------------------------------------------------------------

/// Where a drawn launcher writes the bodies of its options.
#[derive(Clone, Copy)]
enum Layout<'a> {
    /// Every body inline, under its option.
    Inline,
    /// Each option of a launcher axis in two fragment files under `dir`:
    /// the first holds its first `cut` instances, the second the rest, its
    /// own axes, its constraints and its fragment's adjustments.
    Files { dir: &'a Path, cut: usize },
}

/// A JSON object of the entries that hold a value.
fn object<'a>(entries: impl IntoIterator<Item = (&'a str, Option<Value>)>) -> Value {
    Value::Object(
        entries
            .into_iter()
            .filter_map(|(key, value)| Some((key.to_owned(), value?)))
            .collect(),
    )
}

/// `items` as an array, or none when there are none.
fn listed<T>(items: &[T], value: impl Fn(&T) -> Value) -> Option<Value> {
    (!items.is_empty()).then(|| Value::Array(items.iter().map(value).collect()))
}

fn source_label(node: usize) -> String {
    format!("node_{node}:v1")
}

fn instance_entry(instance: &Instance) -> Value {
    object([
        ("instance_id", Some(json!(instance.id))),
        (
            "links",
            (!instance.links.is_empty()).then(|| json!(instance.links)),
        ),
    ])
}

/// The `deployments` entry of the one instance `entry` on `node`.
fn node_entry(node: usize, entry: &Value) -> Value {
    json!({
        "source": { "name": format!("node_{node}"), "tag": "v1" },
        "instances": [entry],
    })
}

/// One `deployments` entry for each instance, on its node.
fn node_entries(instances: &[Instance]) -> Vec<Value> {
    instances
        .iter()
        .map(|instance| node_entry(instance.node, &instance_entry(instance)))
        .collect()
}

fn adjustment_entry(adjustment: &Adjustment) -> Value {
    object([
        ("target", Some(json!(adjustment.target))),
        ("when", adjustment.when.as_ref().map(|when| json!(when))),
        ("set_arguments", Some(json!({ ADJUSTED: adjustment.value }))),
    ])
}

/// The `deployments` entry `{ axis: option }` of the option the file
/// deploys on `axis`, if it deploys one.
fn deployed_entry(axis: &Axis) -> Option<Value> {
    let option = axis.deployed.as_ref()?;
    Some(object([(axis.name.as_str(), Some(json!(option)))]))
}

/// The `deployments`, `components` and `constraints` of a body of
/// `instances`, `own_axes` and `constraints`, the own axes' options inline.
fn body_entries(
    instances: &[Instance],
    own_axes: &[Axis],
    constraints: &[Constraint],
) -> [(&'static str, Option<Value>); 3] {
    let deployments: Vec<Value> = node_entries(instances)
        .into_iter()
        .chain(own_axes.iter().filter_map(deployed_entry))
        .collect();
    let components = listed(own_axes, |axis| {
        axis_entry(
            axis,
            axis.options.iter().map(|option| {
                (
                    option.name.as_str(),
                    object(body_entries(&option.body.instances, &[], &[])),
                )
            }),
        )
    });
    [
        ("deployments", listed(&deployments, Value::clone)),
        ("components", components),
        ("constraints", listed(constraints, constraint_entry)),
    ]
}

fn axis_entry<'a>(axis: &Axis, options: impl IntoIterator<Item = (&'a str, Value)>) -> Value {
    object([
        ("name", Some(json!(axis.name))),
        (
            "options",
            Some(object(
                options
                    .into_iter()
                    .map(|(name, option)| (name, Some(option))),
            )),
        ),
        ("cardinality", axis.optional.then(|| json!("zero_or_one"))),
        ("provides", listed(&axis.provides, |id| json!(id))),
    ])
}

/// A `launcher_fragment/v1` file of `entries` at `path`.
fn write_fragment<'a>(path: &Path, entries: impl IntoIterator<Item = (&'a str, Option<Value>)>) {
    let document = object(
        [("peppy_schema", Some(json!("launcher_fragment/v1")))]
            .into_iter()
            .chain(entries),
    );
    write(path, &document.to_string());
}

/// The option `option` of `axis` as `layout` writes it, fragment files
/// included.
fn option_entry(axis: &Axis, option: &AxisOption, layout: Layout<'_>) -> Value {
    let body = &option.body;
    let adjustments = ("adjustments", listed(&option.adjustments, adjustment_entry));
    match layout {
        Layout::Inline => {
            assert!(
                body.adjustments.is_empty(),
                "an inline body makes no adjustments of its own"
            );
            object(
                body_entries(&body.instances, &body.own_axes, &body.constraints)
                    .into_iter()
                    .chain([adjustments]),
            )
        }
        Layout::Files { dir, cut } => {
            let (first, second) = body.instances.split_at(cut.min(body.instances.len()));
            let paths = [
                format!("{}/{}_first.json5", axis.name, option.name),
                format!("{}/{}_second.json5", axis.name, option.name),
            ];
            write_fragment(&dir.join(&paths[0]), body_entries(first, &[], &[]));
            write_fragment(
                &dir.join(&paths[1]),
                body_entries(second, &body.own_axes, &body.constraints)
                    .into_iter()
                    .chain([("adjustments", listed(&body.adjustments, adjustment_entry))]),
            );
            object([("fragments", Some(json!(paths))), adjustments])
        }
    }
}

fn constraint_entry(constraint: &Constraint) -> Value {
    object([
        ("when", constraint.when.as_ref().map(|when| json!(when))),
        (
            "requires",
            listed(&constraint.requires, |entry| json!(entry)),
        ),
        ("forbids", listed(&constraint.forbids, |entry| json!(entry))),
        ("reason", Some(json!(constraint.reason))),
    ])
}

/// The text of a launcher of `deployments`, `components`, `adjustments` and
/// `constraints`.
fn launcher_text(
    deployments: Vec<Value>,
    components: Vec<Value>,
    adjustments: Option<Value>,
    constraints: Option<Value>,
) -> String {
    object([
        ("peppy_schema", Some(json!("launcher/v1"))),
        ("description", Some(json!(["A drawn launcher."]))),
        ("deployments", Some(Value::Array(deployments))),
        ("components", Some(Value::Array(components))),
        ("adjustments", adjustments),
        ("constraints", constraints),
    ])
    .to_string()
}

impl Family {
    /// The launcher's text, its options written as `layout` says.
    fn document(&self, layout: Layout<'_>) -> String {
        let deployments = node_entries(&self.base)
            .into_iter()
            .chain(self.axes.iter().filter_map(deployed_entry))
            .collect();
        let components = self
            .axes
            .iter()
            .map(|axis| {
                axis_entry(
                    axis,
                    axis.options
                        .iter()
                        .map(|option| (option.name.as_str(), option_entry(axis, option, layout))),
                )
            })
            .collect();
        launcher_text(
            deployments,
            components,
            listed(&self.adjustments, adjustment_entry),
            listed(&self.constraints, constraint_entry),
        )
    }
}

/// `document` parsed and loaded as the launcher `fleet.json5` of
/// `directory`.
fn prepare(document: &str, directory: &Path) -> Result<PreparedLauncher, CompositionError> {
    let launcher = PeppyLauncherParser::from_content(document)
        .unwrap_or_else(|error| panic!("a drawn launcher parses: {error}\n{document}"));
    PreparedLauncher::load(&launcher, &directory.join("fleet.json5"))
}

/// A launch of `prepared` under `words`.
fn launch(prepared: &PreparedLauncher, words: &[Word]) -> Result<ComposedLaunch, CompositionError> {
    prepared.launch(&launch_words(words.iter().map(Word::text)), &[])
}

fn composed(launched: Result<ComposedLaunch, CompositionError>) -> ComposedLaunch {
    launched.unwrap_or_else(|error| panic!("the launch composes: {error}"))
}

/// Asserts that `launched` is refused, and that `refusal_of` reads its error
/// as one of `refusals`.
#[track_caller]
fn assert_refused_as_one_of<R: Debug + Ord>(
    launched: Result<ComposedLaunch, CompositionError>,
    refusal_of: fn(&CompositionError) -> Option<R>,
    refusals: &BTreeSet<R>,
) {
    let error = launched.expect_err("the launch is refused");
    let refusal = refusal_of(&error).unwrap_or_else(|| panic!("{error}"));
    assert!(
        refusals.contains(&refusal),
        "{refusal:?} is none of {refusals:?}"
    );
}

// -- words and the selection they make -------------------------------------

/// A `--with` word: an option alone, or `axis=option`.
#[derive(Debug, Clone)]
struct Word {
    axis: Option<String>,
    option: String,
}

impl Word {
    fn text(&self) -> String {
        match &self.axis {
            Some(axis) => format!("{axis}={}", self.option),
            None => self.option.clone(),
        }
    }

    /// The axes among `axes` this word names: the ones called `axis`, or
    /// the ones with its option for a bare word.
    fn holders<'a>(&self, axes: impl Iterator<Item = &'a Axis>) -> Vec<&'a Axis> {
        axes.filter(|axis| match &self.axis {
            Some(name) => axis.name == *name,
            None => axis.has(&self.option),
        })
        .collect()
    }

    /// Whether this word names `axis` and an option it holds.
    fn chooses_on(&self, axis: &Axis) -> bool {
        !self.holders(std::iter::once(axis)).is_empty() && axis.has(&self.option)
    }
}

/// The launch words `texts` write.
fn launch_words(texts: impl IntoIterator<Item = String>) -> Vec<LaunchWord> {
    texts
        .into_iter()
        .map(|text| text.parse().expect("a drawn word parses"))
        .collect()
}

/// Up to two words, each an option of an axis in any reach of `family`,
/// written bare or as `axis=option`; rarely an option `family` does not
/// declare, or another axis or one `family` does not declare.
fn draw_words(tc: &TestCase, family: &Family) -> Vec<Word> {
    let axes: Vec<&Axis> = family
        .axes
        .iter()
        .chain(
            family
                .axes
                .iter()
                .flat_map(|axis| &axis.options)
                .flat_map(|option| &option.body.own_axes),
        )
        .collect();
    let axis_names: Vec<String> = axes
        .iter()
        .map(|axis| axis.name.clone())
        .chain([UNKNOWN_AXIS.to_owned()])
        .collect();
    let count = tc.draw(gs::integers::<usize>().max_value(2));
    (0..count)
        .map(|_| {
            let axis = axes[tc.draw(gs::integers::<usize>().max_value(axes.len() - 1))];
            let option = draw_reference(tc, &axis.option_names(), &[UNKNOWN_OPTION.to_owned()]);
            let named = draw_reference(tc, std::slice::from_ref(&axis.name), &axis_names);
            Word {
                axis: tc.draw(gs::booleans()).then_some(named),
                option,
            }
        })
        .collect()
}

/// How a launch fills one axis, as its echo writes it.
#[derive(Debug, Clone, PartialEq)]
enum Fill {
    Word(String),
    File(String),
    Off,
}

impl Fill {
    fn option(&self) -> Option<&str> {
        match self {
            Self::Word(option) | Self::File(option) => Some(option.as_str()),
            Self::Off => None,
        }
    }

    /// `axis` filled by a word choosing `chosen`, else by the file's
    /// `deployed`, else off when the axis may be: none when it must be
    /// filled.
    fn of(axis: &Axis, chosen: Option<&String>, deployed: Option<&String>) -> Option<Self> {
        match (chosen, deployed) {
            (Some(option), _) => Some(Self::Word(option.clone())),
            (None, Some(option)) => Some(Self::File(option.clone())),
            (None, None) => axis.optional.then_some(Self::Off),
        }
    }

    /// `axis` filled this way, as the echo writes it.
    fn render(&self, axis: &str) -> String {
        match self {
            Self::Word(option) => format!("{axis}={option}"),
            Self::File(option) => format!("{axis}={option} (from file)"),
            Self::Off => format!("{axis}=(off)"),
        }
    }
}

/// The axes a launch fills: the launcher's in order, then the own axes of
/// the options they select, in the order they come into reach.
#[derive(Debug)]
struct Resolved<'a> {
    filled: Vec<(&'a Axis, Fill)>,
}

impl Resolved<'_> {
    fn option_of(&self, axis: &str) -> Option<&str> {
        self.filled
            .iter()
            .find(|(filled, _)| filled.name == axis)
            .and_then(|(_, fill)| fill.option())
    }

    /// Whether every axis of `condition` is filled with one of its options.
    fn holds(&self, condition: &Condition) -> bool {
        condition.iter().all(|(axis, options)| {
            self.option_of(axis)
                .is_some_and(|option| options.contains(option))
        })
    }

    /// The echo a launch prints of its selection.
    fn echo(&self) -> String {
        self.filled
            .iter()
            .map(|(axis, fill)| fill.render(&axis.name))
            .collect::<Vec<_>>()
            .join("  ")
    }
}

/// The option of `axis` that `resolved` selects.
fn selected<'a>(axis: &'a Axis, resolved: &Resolved<'_>) -> Option<&'a AxisOption> {
    axis.option(resolved.option_of(&axis.name)?)
}

/// A refusal of the words of a launch.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Refusal {
    Unknown(String),
    Ambiguous(String),
    Conflicting(String),
    Unresolved(String),
    InReachTwice(String),
}

fn refusal_of(error: &CompositionError) -> Option<Refusal> {
    Some(match error {
        CompositionError::UnknownSelection { word, .. } => Refusal::Unknown(word.to_string()),
        CompositionError::AmbiguousSelection { word, .. } => Refusal::Ambiguous(word.to_string()),
        CompositionError::ConflictingSelection { axis, .. } => Refusal::Conflicting(axis.clone()),
        CompositionError::UnresolvedAxis { axis, .. } => Refusal::Unresolved(axis.clone()),
        CompositionError::AxisInReachTwice { axis, .. } => Refusal::InReachTwice(axis.clone()),
        _ => return None,
    })
}

/// What the words of a launch make of a launcher, as the guide reads them:
/// the selection, or every refusal that applies.
enum Outcome<'a> {
    Composes(Resolved<'a>),
    Refused(BTreeSet<Refusal>),
}

/// The words `words` over `family`, as the guide resolves them. Each word
/// is looked up across every axis in reach: the launcher's axes and the own
/// axes of the options the words and the file select. A word that names
/// nothing in reach, a bare word that two axes hold, two options on one
/// axis, a `one` axis no word or file fills, and an own axis two selected
/// options declare (an axis name is unique in a launch) are refused. The
/// guide orders none of them, so the refusals hold each one that applies to
/// some reading of the words: one for each option the words choose on each
/// launcher axis. The words compose when they make one reading and nothing
/// is refused.
fn resolve<'a>(family: &'a Family, words: &[Word]) -> Outcome<'a> {
    let (fills, axis_refusals): (Vec<_>, Vec<_>) = family
        .axes
        .iter()
        .map(|axis| launcher_axis_fills(axis, words))
        .unzip();
    let readings: Vec<Result<Resolved<'a>, Vec<Refusal>>> = fills
        .iter()
        .fold(
            vec![Vec::new()],
            |readings: Vec<Vec<(&Axis, Fill)>>, axis_fills| {
                readings
                    .iter()
                    .flat_map(|reading| {
                        axis_fills
                            .iter()
                            .map(move |fill| reading.iter().chain([fill]).cloned().collect())
                    })
                    .collect()
            },
        )
        .into_iter()
        .map(|launcher| resolve_reading(family, words, launcher))
        .collect();
    let refusals: BTreeSet<Refusal> = axis_refusals
        .into_iter()
        .flatten()
        .chain(errors(&readings).flatten())
        .collect();
    match <[_; 1]>::try_from(readings) {
        Ok([Ok(resolved)]) if refusals.is_empty() => Outcome::Composes(resolved),
        _ => Outcome::Refused(refusals),
    }
}

/// The fills of the launcher axis `axis` under `words`, one for each option
/// they choose on it, else the file's or off; and its refusal: two options
/// on it, or a `one` axis no word or file fills, which reads as off.
fn launcher_axis_fills<'a>(
    axis: &'a Axis,
    words: &[Word],
) -> (Vec<(&'a Axis, Fill)>, Option<Refusal>) {
    let chosen: BTreeSet<&String> = words
        .iter()
        .filter(|word| word.chooses_on(axis))
        .map(|word| &word.option)
        .collect();
    if chosen.is_empty() {
        let fill = Fill::of(axis, None, axis.deployed.as_ref());
        let unresolved = fill
            .is_none()
            .then(|| Refusal::Unresolved(axis.name.clone()));
        return (vec![(axis, fill.unwrap_or(Fill::Off))], unresolved);
    }
    let conflicting = (chosen.len() > 1).then(|| Refusal::Conflicting(axis.name.clone()));
    let fills = chosen
        .into_iter()
        .map(|option| (axis, Fill::Word(option.clone())))
        .collect();
    (fills, conflicting)
}

/// The axes one reading of `words` fills: the launcher axes as `launcher`
/// fills them, then each own axis of the options it selects, by the one
/// option the words choose on it, else the file's or off; or every refusal
/// of the reading.
fn resolve_reading<'a>(
    family: &'a Family,
    words: &[Word],
    launcher: Vec<(&'a Axis, Fill)>,
) -> Result<Resolved<'a>, Vec<Refusal>> {
    let own: Vec<&'a Axis> = launcher
        .iter()
        .filter_map(|(axis, fill)| axis.option(fill.option()?))
        .flat_map(|option| &option.body.own_axes)
        .collect();
    let in_reach_twice = own
        .iter()
        .enumerate()
        .filter(|(index, axis)| own[..*index].iter().any(|known| known.name == axis.name))
        .map(|(_, axis)| Refusal::InReachTwice(axis.name.clone()));
    let lookups: Vec<Result<(&str, &String), Refusal>> = words
        .iter()
        .filter_map(|word| {
            match word
                .holders(family.axes.iter().chain(own.iter().copied()))
                .as_slice()
            {
                [axis] if axis.has(&word.option) => Some(Ok((axis.name.as_str(), &word.option))),
                [] | [_] => Some(Err(Refusal::Unknown(word.text()))),
                _ if word.axis.is_none() => Some(Err(Refusal::Ambiguous(word.text()))),
                _ => None,
            }
        })
        .collect();
    let own_fills: Vec<Result<(&'a Axis, Fill), Refusal>> = own
        .iter()
        .map(|axis| {
            let options: BTreeSet<&String> = lookups
                .iter()
                .flatten()
                .filter(|(on, _)| *on == axis.name)
                .map(|(_, option)| *option)
                .collect();
            if options.len() > 1 {
                return Err(Refusal::Conflicting(axis.name.clone()));
            }
            Fill::of(axis, options.first().copied(), axis.deployed.as_ref())
                .map(|fill| (*axis, fill))
                .ok_or_else(|| Refusal::Unresolved(axis.name.clone()))
        })
        .collect();
    let refusals: Vec<Refusal> = in_reach_twice
        .chain(errors(&lookups))
        .chain(errors(&own_fills))
        .collect();
    match own_fills.into_iter().collect::<Result<Vec<_>, _>>() {
        Ok(own_filled) if refusals.is_empty() => Ok(Resolved {
            filled: launcher.into_iter().chain(own_filled).collect(),
        }),
        _ => Err(refusals),
    }
}

/// An `axis=option` word for `axis`, or none when the file fills the axis
/// or it may stay off.
fn draw_choice(tc: &TestCase, axis: &Axis) -> Option<Word> {
    let mut choices: Vec<Option<String>> = axis.option_names().into_iter().map(Some).collect();
    if axis.deployed.is_some() || axis.optional {
        choices.push(None);
    }
    tc.draw(gs::sampled_from(choices)).map(|option| Word {
        axis: Some(axis.name.clone()),
        option,
    })
}

/// Words that choose an option, or leave the axis to the file or off, on
/// each axis of the launcher and each own axis of the options they select.
fn draw_selection_words(tc: &TestCase, family: &Family) -> Vec<Word> {
    let launcher_words: Vec<Word> = family
        .axes
        .iter()
        .filter_map(|axis| draw_choice(tc, axis))
        .collect();
    let own: Vec<&Axis> = family
        .axes
        .iter()
        .filter_map(|axis| {
            let option = launcher_words
                .iter()
                .find(|word| word.axis.as_deref() == Some(axis.name.as_str()))
                .map(|word| &word.option)
                .or(axis.deployed.as_ref())?;
            axis.option(option)
        })
        .flat_map(|option| &option.body.own_axes)
        .collect();
    launcher_words
        .into_iter()
        .chain(own.into_iter().filter_map(|axis| draw_choice(tc, axis)))
        .collect()
}

/// The words of a selection, rarely one of them left out, with up to two
/// more words, in a drawn order.
fn draw_launch_words(tc: &TestCase, family: &Family) -> Vec<Word> {
    let words: Vec<Word> = draw_selection_words(tc, family)
        .into_iter()
        .filter(|_| !tc.draw(gs::weighted_booleans(STRAY)))
        .chain(draw_words(tc, family))
        .collect();
    tc.draw(gs::permutations(words))
}

/// Words that fill every axis in reach of `family`, and the selection they
/// make. A draw whose selected options declare one own axis twice has no
/// such words and is rejected.
fn draw_valid_selection<'a>(tc: &TestCase, family: &'a Family) -> (Vec<Word>, Resolved<'a>) {
    let words = draw_selection_words(tc, family);
    match resolve(family, &words) {
        Outcome::Composes(resolved) => (words, resolved),
        Outcome::Refused(refusals)
            if refusals
                .iter()
                .any(|refusal| matches!(refusal, Refusal::InReachTwice(_))) =>
        {
            tc.reject()
        }
        Outcome::Refused(refusals) => {
            panic!("the drawn words fill every axis in reach: {refusals:?}")
        }
    }
}

/// The instances a launch of `resolved` runs, in the order composition
/// collects them: the base, then for each axis of the launcher the
/// selected option's own and those of the options selected on its own
/// axes.
fn collected<'a>(family: &'a Family, resolved: &Resolved<'_>) -> Vec<&'a Instance> {
    family
        .base
        .iter()
        .chain(
            family
                .axes
                .iter()
                .filter_map(|axis| selected(axis, resolved))
                .flat_map(|option| {
                    option.body.instances.iter().chain(
                        option
                            .body
                            .own_axes
                            .iter()
                            .filter_map(move |own| selected(own, resolved))
                            .flat_map(|nested| nested.body.instances.iter()),
                    )
                }),
        )
        .collect()
}

/// `items` as composition merges deployments: one entry per node, in the
/// order each node first runs, each with its items in order.
fn merged<T>(items: impl IntoIterator<Item = (usize, T)>) -> Vec<(String, Vec<T>)> {
    items.into_iter().fold(
        Vec::new(),
        |mut merged: Vec<(String, Vec<T>)>, (node, item)| {
            let label = source_label(node);
            match merged.iter_mut().find(|(known, _)| *known == label) {
                Some((_, items)) => items.push(item),
                None => merged.push((label, vec![item])),
            }
            merged
        },
    )
}

/// The deployments of `flat`, each instance read by `read`.
fn deployments_of<T>(
    flat: &PeppyLauncher,
    read: impl Fn(&DeploymentInstance) -> T,
) -> Vec<(String, Vec<T>)> {
    flat.deployments
        .iter()
        .map(|deployment| {
            (
                deployment.source.label(),
                deployment.instances.iter().map(&read).collect(),
            )
        })
        .collect()
}

fn flat_value(flat: &PeppyLauncher) -> Value {
    serde_json::to_value(flat).expect("a flat launcher serializes")
}

fn instance_id(instance: &DeploymentInstance) -> String {
    instance.instance_id.to_string()
}

/// The instance and the slot that a target names, as the documents of this
/// file write them.
fn parts_of(target: &str) -> (&str, Option<&str>) {
    match target.split_once('/') {
        Some((instance, slot)) => (instance, Some(slot)),
        None => (target, None),
    }
}

/// The targets of each bound link of `instance`, by slot.
fn link_targets(instance: &DeploymentInstance) -> BTreeMap<String, Vec<String>> {
    instance
        .links
        .iter()
        .filter_map(|(slot, value)| {
            let targets = value.selection()?.targets();
            Some((
                slot.clone(),
                targets.iter().map(LinkTarget::to_string).collect(),
            ))
        })
        .collect()
}

// -- selection ---------------------------------------------------------------

#[hegel::test]
fn a_launch_selects_what_its_words_and_the_file_name(tc: TestCase) {
    let family = tc.draw(families(&[Part::OwnAxes]));
    let words = draw_launch_words(&tc, &family);
    let document = family.document(Layout::Inline);
    tc.note(&document);
    let launched = launch(&load(&document), &words);
    match resolve(&family, &words) {
        Outcome::Composes(resolved) => {
            let launch = composed(launched);
            assert_eq!(launch.report.selection.echo(), resolved.echo());
            assert_eq!(
                deployments_of(&launch.launcher, instance_id),
                merged(
                    collected(&family, &resolved)
                        .into_iter()
                        .map(|instance| (instance.node, instance.id.clone()))
                ),
            );
        }
        Outcome::Refused(refusals) => assert_refused_as_one_of(launched, refusal_of, &refusals),
    }
}

/// What a launch gives: its flat document and report, or its refusal.
fn outcome(launched: Result<ComposedLaunch, CompositionError>) -> Result<String, String> {
    launched
        .map(|launch| {
            format!(
                "{}\n{}",
                flat_value(&launch.launcher),
                launch.report.render_lines().join("\n")
            )
        })
        .map_err(|error| error.to_string())
}

#[hegel::test]
fn a_launch_composes_the_same_on_every_run_and_in_every_word_order(tc: TestCase) {
    let family = tc.draw(families(&[Part::OwnAxes, Part::Adjustments]));
    // The words of a selection, or of a selection with strays.
    let words = if tc.draw(gs::booleans()) {
        draw_selection_words(&tc, &family)
    } else {
        draw_launch_words(&tc, &family)
    };
    let reordered = tc.draw(gs::permutations(words.clone()));
    let dir = tempfile::tempdir().expect("a scratch directory");
    let document = family.document(Layout::Files {
        dir: dir.path(),
        cut: 0,
    });
    tc.note(&document);
    let run = |words: &[Word]| {
        outcome(prepare(&document, dir.path()).and_then(|prepared| launch(&prepared, words)))
    };
    let first = run(&words);
    assert_eq!(run(&words), first);
    match (first, run(&reordered)) {
        (Ok(first), Ok(reordered)) => assert_eq!(reordered, first),
        (Err(_), Err(_)) => {}
        (first, reordered) => panic!("{first:?} in one order, {reordered:?} in another"),
    }
}

// -- constraints -------------------------------------------------------------

/// Which half of a constraint a selection violates.
#[derive(Debug, PartialEq, Eq)]
enum Violation {
    Forbids,
    Requires,
}

/// How `resolved` violates `constraint`, as the guide reads one: a
/// selection the guard does not match is untouched; otherwise a matching
/// `forbids` entry refuses it, and so does a `requires` list none of whose
/// alternatives matches. An axis left off matches no entry.
fn violation(constraint: &Constraint, resolved: &Resolved<'_>) -> Option<Violation> {
    if constraint
        .when
        .as_ref()
        .is_some_and(|when| !resolved.holds(when))
    {
        return None;
    }
    if constraint.forbids.iter().any(|entry| resolved.holds(entry)) {
        return Some(Violation::Forbids);
    }
    let unmet = !constraint.requires.is_empty()
        && !constraint
            .requires
            .iter()
            .any(|entry| resolved.holds(entry));
    unmet.then_some(Violation::Requires)
}

#[hegel::test]
fn a_constraint_refuses_exactly_the_selections_its_rule_refuses(tc: TestCase) {
    let family = tc.draw(families(&[Part::OwnAxes, Part::Constraints]));
    let (words, resolved) = draw_valid_selection(&tc, &family);
    let document = family.document(Layout::Inline);
    tc.note(&document);
    let launched = launch(&load(&document), &words);
    // The constraints in play, one list for each document that declares
    // them: the launcher, and each selected option. The guide orders the
    // constraints of a document and no documents.
    let firsts: Vec<(Violation, String)> = std::iter::once(&family.constraints)
        .chain(
            family
                .axes
                .iter()
                .filter_map(|axis| selected(axis, &resolved))
                .map(|option| &option.body.constraints),
        )
        .filter_map(|constraints| {
            constraints.iter().find_map(|constraint| {
                violation(constraint, &resolved)
                    .map(|violation| (violation, constraint.reason.clone()))
            })
        })
        .collect();
    let actual = match launched {
        Ok(_) => None,
        Err(CompositionError::ConstraintForbidden { reason, .. }) => {
            Some((Violation::Forbids, reason))
        }
        Err(CompositionError::ConstraintUnsatisfied { reason, .. }) => {
            Some((Violation::Requires, reason))
        }
        Err(error) => panic!("the launch is refused by no constraint: {error}"),
    };
    match actual {
        None => assert!(firsts.is_empty(), "{firsts:?}"),
        Some(actual) => assert!(firsts.contains(&actual), "{actual:?} is none of {firsts:?}"),
    }
}

// -- adjustments -------------------------------------------------------------

/// The ids in reach of an adjustment under the option `under`, or at the
/// top level for none: the base and every option of every axis, the
/// siblings of `under` left out.
fn reach<'a>(family: &'a Family, under: Option<(&str, &str)>) -> BTreeSet<&'a str> {
    family
        .base
        .iter()
        .chain(family.axes.iter().flat_map(|axis| {
            axis.options
                .iter()
                .filter(move |option| {
                    under.is_none_or(|(axis_name, under)| {
                        axis.name != axis_name || option.name == under
                    })
                })
                .flat_map(AxisOption::definable)
        }))
        .map(|instance| instance.id.as_str())
        .collect()
}

/// A refusal of the adjustments of a launcher where it loads.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum AdjustmentRefusal {
    /// The fragment file at the path writes an instance it does not deploy.
    NotItsOwn(String),
    /// A launcher adjustment writes the target, which nothing in its reach
    /// defines.
    DefinedNowhere(String),
}

/// Every refusal of the adjustments of `family` written as
/// [`Layout::Files`] writes it: a fragment's adjustment of an instance that
/// fragment does not deploy, and a launcher adjustment whose target nothing
/// in its reach defines.
fn adjustment_refusals(family: &Family) -> BTreeSet<AdjustmentRefusal> {
    let options = family
        .axes
        .iter()
        .flat_map(|axis| axis.options.iter().map(move |option| (axis, option)));
    let not_its_own = options.clone().filter_map(|(axis, option)| {
        let deployed: BTreeSet<&str> = option
            .definable()
            .map(|instance| instance.id.as_str())
            .collect();
        option
            .body
            .adjustments
            .iter()
            .any(|adjustment| !deployed.contains(adjustment.target.as_str()))
            .then(|| {
                AdjustmentRefusal::NotItsOwn(format!("{}/{}_second.json5", axis.name, option.name))
            })
    });
    let defined_nowhere = options
        .flat_map(|(axis, option)| {
            let under = Some((axis.name.as_str(), option.name.as_str()));
            option
                .adjustments
                .iter()
                .map(move |adjustment| (under, adjustment))
        })
        .chain(
            family
                .adjustments
                .iter()
                .map(|adjustment| (None, adjustment)),
        )
        .filter(|(under, adjustment)| !reach(family, *under).contains(adjustment.target.as_str()))
        .map(|(_, adjustment)| AdjustmentRefusal::DefinedNowhere(adjustment.target.clone()));
    not_its_own.chain(defined_nowhere).collect()
}

/// Why a planned adjustment does not run.
#[derive(Debug, PartialEq, Eq)]
enum Skip {
    Guard,
    Absent,
}

/// The adjustments a launch runs, each with its target, in order: the
/// values they write, and the reasons of the ones it skips.
#[derive(Debug)]
struct Plan {
    applied: Vec<(String, Value)>,
    skipped: Vec<(String, Skip)>,
}

/// The adjustments a launch of `resolved` plans, in the order the guide
/// gives: each selected option's fragment's own, axes in order, then the
/// launcher's under each selected option, axes in order, then the top
/// level. Each one whose guard holds and whose target runs writes its
/// value, in order; the others are skipped, the guard first.
fn planned(family: &Family, resolved: &Resolved<'_>) -> Plan {
    let running: BTreeSet<&str> = collected(family, resolved)
        .into_iter()
        .map(|instance| instance.id.as_str())
        .collect();
    let options: Vec<&AxisOption> = family
        .axes
        .iter()
        .filter_map(|axis| selected(axis, resolved))
        .collect();
    let (applied, skipped): (Vec<_>, Vec<_>) = options
        .iter()
        .flat_map(|option| &option.body.adjustments)
        .chain(options.iter().flat_map(|option| &option.adjustments))
        .chain(&family.adjustments)
        .map(|adjustment| {
            let target = adjustment.target.clone();
            if adjustment
                .when
                .as_ref()
                .is_some_and(|when| !resolved.holds(when))
            {
                Err((target, Skip::Guard))
            } else if !running.contains(target.as_str()) {
                Err((target, Skip::Absent))
            } else {
                Ok((target, json!(adjustment.value)))
            }
        })
        .partition(Result::is_ok);
    Plan {
        applied: applied.into_iter().filter_map(Result::ok).collect(),
        skipped: skipped.into_iter().filter_map(Result::err).collect(),
    }
}

#[hegel::test]
fn adjustments_write_in_the_documented_order_and_skip_what_the_selection_lacks(tc: TestCase) {
    let family = tc.draw(families(&[Part::OwnAxes, Part::Adjustments]));
    let dir = tempfile::tempdir().expect("a scratch directory");
    let document = family.document(Layout::Files {
        dir: dir.path(),
        cut: 0,
    });
    tc.note(&document);
    let loaded = prepare(&document, dir.path());
    let refusals = adjustment_refusals(&family);
    if !refusals.is_empty() {
        let refusal = match loaded {
            Err(CompositionError::FragmentInvalid { path, .. }) => {
                AdjustmentRefusal::NotItsOwn(path)
            }
            Err(CompositionError::TargetDefinedNowhere { target, .. }) => {
                AdjustmentRefusal::DefinedNowhere(target)
            }
            other => panic!("the launcher is refused over one of {refusals:?}: {other:?}"),
        };
        assert!(
            refusals.contains(&refusal),
            "{refusal:?} is none of {refusals:?}"
        );
        return;
    }
    let (words, resolved) = draw_valid_selection(&tc, &family);
    let launch = composed(launch(&loaded.expect("the launcher loads"), &words));
    let plan = planned(&family, &resolved);
    let applied: Vec<(String, Value)> = launch
        .report
        .applied
        .iter()
        .map(|entry| match &entry.change {
            AppliedChange::Argument { key, new, .. } if key == ADJUSTED => (
                entry.target.clone(),
                serde_json::to_value(new).expect("an argument serializes"),
            ),
            other => panic!("a drawn adjustment writes `{ADJUSTED}`: {other:?}"),
        })
        .collect();
    assert_eq!(applied, plan.applied);
    let skipped: Vec<(String, Skip)> = launch
        .report
        .skipped
        .iter()
        .map(|entry| {
            let skip = match entry.reason {
                SkipReason::GuardNotMet(_) => Skip::Guard,
                SkipReason::TargetAbsent => Skip::Absent,
                SkipReason::RunsInCopies(_) => panic!("no drawn axis runs as copies"),
            };
            (entry.target.clone(), skip)
        })
        .collect();
    assert_eq!(skipped, plan.skipped);
    let last: BTreeMap<String, Value> = plan.applied.into_iter().collect();
    let written = deployments_of(&launch.launcher, |instance| {
        let value = instance.arguments.get(ADJUSTED);
        (
            instance_id(instance),
            value.map(|value| serde_json::to_value(value).expect("an argument serializes")),
        )
    });
    for (id, value) in written.into_iter().flat_map(|(_, instances)| instances) {
        assert_eq!(value.as_ref(), last.get(&id), "{id}");
    }
}

// -- links and provides -----------------------------------------------------

#[hegel::test]
fn a_launch_composes_exactly_when_its_links_name_instances_it_runs(tc: TestCase) {
    let family = tc.draw(families(&[Part::OwnAxes, Part::Links]));
    let (words, resolved) = draw_valid_selection(&tc, &family);
    let document = family.document(Layout::Inline);
    tc.note(&document);
    let launched = launch(&load(&document), &words);
    let running = collected(&family, &resolved);
    let ids: BTreeSet<&str> = running
        .iter()
        .map(|instance| instance.id.as_str())
        .collect();
    let dangling: Vec<(String, String, String)> = running
        .iter()
        .flat_map(|instance| {
            instance.links.iter().map(|(slot, target)| {
                let id = parts_of(target).0;
                (instance.id.clone(), slot.clone(), id.to_owned())
            })
        })
        .filter(|(_, _, id)| !ids.contains(id.as_str()))
        .collect();
    if dangling.is_empty() {
        assert_eq!(
            deployments_of(&composed(launched).launcher, link_targets),
            merged(running.iter().map(|instance| {
                let links = instance
                    .links
                    .iter()
                    .map(|(slot, target)| (slot.clone(), vec![target.clone()]))
                    .collect();
                (instance.node, links)
            })),
        );
        return;
    }
    match launched {
        Err(CompositionError::FlatValidation(DaemonConfigError::Parsing(
            ParsingError::UnknownInstanceId {
                owner_instance_id,
                link,
                instance_id,
            },
        ))) => {
            let named = (owner_instance_id, link, instance_id);
            assert!(
                dangling.contains(&named),
                "{named:?} is none of {dangling:?}"
            );
        }
        other => panic!("a link to an instance the launch does not run: {other:?}"),
    }
}

/// Every id an option does not define that its axis provides, as `(axis,
/// option, id)`: the options of the launcher's axes and of their own axes.
fn unmet_provides(family: &Family) -> BTreeSet<(String, String, String)> {
    let unmet = |axis: &Axis, option: &AxisOption| -> Vec<(String, String, String)> {
        axis.provides
            .iter()
            .filter(|id| {
                !option
                    .body
                    .instances
                    .iter()
                    .any(|instance| instance.id == **id)
            })
            .map(|id| (axis.name.clone(), option.name.clone(), id.clone()))
            .collect()
    };
    family
        .axes
        .iter()
        .flat_map(|axis| axis.options.iter().map(move |option| (axis, option)))
        .flat_map(|(axis, option)| {
            unmet(axis, option).into_iter().chain(
                option
                    .body
                    .own_axes
                    .iter()
                    .flat_map(|own| own.options.iter().flat_map(|nested| unmet(own, nested))),
            )
        })
        .collect()
}

#[hegel::test]
fn a_launcher_loads_exactly_when_every_option_defines_what_its_axis_provides(tc: TestCase) {
    let family = tc.draw(families(&[Part::OwnAxes, Part::Provides]));
    let document = family.document(Layout::Inline);
    tc.note(&document);
    let unmet = unmet_provides(&family);
    match prepare(&document, Path::new("")) {
        Ok(_) => assert!(unmet.is_empty(), "the launcher loads with {unmet:?} unmet"),
        Err(CompositionError::ProvidesUnmet { axis, option, id }) => {
            let named = (axis, option, id);
            assert!(unmet.contains(&named), "{named:?} is none of {unmet:?}");
        }
        Err(error) => panic!("the launcher is refused over a provided id: {error}"),
    }
}

// -- fragment files ----------------------------------------------------------

#[hegel::test]
fn an_option_split_across_fragment_files_composes_as_its_inline_body(tc: TestCase) {
    let family = tc.draw(families(&[Part::OwnAxes]));
    let cut = tc.draw(gs::integers::<usize>().max_value(2));
    let (words, _) = draw_valid_selection(&tc, &family);
    let inline = family.document(Layout::Inline);
    tc.note(&inline);
    let inline = composed(launch(&load(&inline), &words));
    let dir = tempfile::tempdir().expect("a scratch directory");
    let filed = family.document(Layout::Files {
        dir: dir.path(),
        cut,
    });
    let filed = composed(launch(
        &prepare(&filed, dir.path()).expect("the launcher loads"),
        &words,
    ));
    assert_eq!(flat_value(&filed.launcher), flat_value(&inline.launcher));
    assert_eq!(
        filed.report.selection.echo(),
        inline.report.selection.echo()
    );
}

// -- copies ------------------------------------------------------------------

/// An option of [`COPY_AXIS`]: its instances and own axes, the ones it
/// adds to the set slot of the stack, whether it releases the vacant slot
/// of the stack, and the value it sets on the stack's first instance.
#[derive(Debug, Clone)]
struct CopyOption {
    name: String,
    instances: Vec<Instance>,
    own_axes: Vec<Axis>,
    members: Vec<String>,
    releases: bool,
    sets: Option<u32>,
}

impl CopyOption {
    fn owns(&self, id: &str) -> bool {
        self.instances.iter().any(|instance| instance.id == id)
    }

    /// Whether an instance of the option links into the slot [`PEER`] of
    /// `holder`: as `holder/peer`, or as `holder` alone.
    fn pairs_into(&self, holder: &str) -> bool {
        self.instances
            .iter()
            .flat_map(|instance| instance.links.values())
            .any(|target| {
                let (id, slot) = parts_of(target);
                id == holder && slot.is_none_or(|slot| slot == PEER)
            })
    }
}

/// A stack of one or two instances beside [`COPY_AXIS`], `one_or_more`
/// when `at_least_one`. The first instance holds the set slot [`MEMBERS`],
/// written `[]` when `set_written`, and the slot [`PEER`], written vacant
/// when `vacant`.
#[derive(Debug, Clone)]
struct Fleet {
    stack: Vec<Instance>,
    set_written: bool,
    vacant: bool,
    at_least_one: bool,
    options: Vec<CopyOption>,
}

/// A copy a launch or a join names, `OPTION:NAME`, with the own axes the
/// file selects for it when it lists it.
#[derive(Debug, Clone)]
struct CopyRef {
    option: String,
    name: String,
    with: BTreeMap<String, String>,
}

impl CopyRef {
    fn reference(&self) -> CopyReference {
        format!("{}:{}", self.option, self.name)
            .parse()
            .expect("a drawn copy reference parses")
    }
}

/// A part of a fleet that a property draws beside its stack and its copy
/// options' instances.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FleetPart {
    /// Rarely, an option that starts nothing.
    Empty,
    /// Own axes of the options.
    OwnAxes,
    /// Options that release the vacant slot of the stack.
    Releases,
    /// Rarely, an option that sets a value on the stack, and, rarely, one
    /// that adds a stack instance to its set.
    StackWrites,
}

/// A fleet with `parts`: its copy options' instances link among themselves
/// and to the stack, the first of them, when drawn, pairing into the slot
/// [`PEER`] of the stack.
#[hegel::composite]
fn fleets(tc: &TestCase, parts: &'static [FleetPart]) -> Fleet {
    let stack = draw_instances(tc, &pool("base", 2), 1);
    let holder = stack[0].id.clone();
    let stray = |part: FleetPart| parts.contains(&part) && tc.draw(gs::weighted_booleans(STRAY));
    let options = tc
        .draw(gs::subsequences(names(&OPTIONS)).min_size(1).max_size(2))
        .into_iter()
        .map(|name| {
            let instances = if stray(FleetPart::Empty) {
                Vec::new()
            } else {
                draw_instances(tc, &pool("part", 3), 1)
            };
            let owned: Vec<String> = instances
                .iter()
                .map(|instance| instance.id.clone())
                .collect();
            let targets: Vec<String> = owned
                .iter()
                .chain(stack.iter().map(|instance| &instance.id))
                .cloned()
                .collect();
            let pairs = tc.draw(gs::booleans());
            let instances = instances
                .into_iter()
                .enumerate()
                .map(|(index, instance)| {
                    let mut links = draw_links(tc, &targets, &targets, &["port", PEER]);
                    if index == 0 && pairs {
                        links.insert(PEER.to_owned(), format!("{holder}/{PEER}"));
                    }
                    Instance { links, ..instance }
                })
                .collect();
            let own_axes = if parts.contains(&FleetPart::OwnAxes) {
                tc.draw(gs::subsequences(names(&OWN_AXES)).max_size(2))
                    .into_iter()
                    .map(|own| draw_axis(tc, own.clone(), &OWN_OPTIONS, &own, false, false))
                    .collect()
            } else {
                Vec::new()
            };
            let mut members = tc.draw(gs::subsequences(owned));
            if stray(FleetPart::StackWrites) {
                members.push(holder.clone());
            }
            CopyOption {
                name,
                instances,
                own_axes,
                members,
                releases: parts.contains(&FleetPart::Releases) && tc.draw(gs::booleans()),
                sets: stray(FleetPart::StackWrites).then_some(1),
            }
        })
        .collect();
    Fleet {
        stack,
        set_written: tc.draw(gs::booleans()),
        vacant: tc.draw(gs::booleans()),
        at_least_one: tc.draw(gs::booleans()),
        options,
    }
}

/// Why a launch with copies is refused.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum CopyRefusal {
    UnknownOption(String),
    NameTaken(String),
    StartsNothing(String),
    ChangesStack(String),
    AddsStackMember(String),
    Unpaired(String),
    Unfilled,
}

fn copy_refusal_of(error: &CompositionError) -> Option<CopyRefusal> {
    Some(match error {
        CompositionError::JoinUnknownOption { option, .. } => {
            CopyRefusal::UnknownOption(option.clone())
        }
        CompositionError::NameIsCoreNodeLink { name } => CopyRefusal::NameTaken(name.clone()),
        CompositionError::CopyStartsNothing { copy, .. } => {
            CopyRefusal::StartsNothing(copy.clone())
        }
        CompositionError::JoinChangesExisting { name, .. } => {
            CopyRefusal::ChangesStack(name.clone())
        }
        CompositionError::JoinAddsStackMember { name, .. } => {
            CopyRefusal::AddsStackMember(name.clone())
        }
        CompositionError::CopyReleasesUnpairedVacancy { name, .. } => {
            CopyRefusal::Unpaired(name.clone())
        }
        CompositionError::CopyAxisUnfilled { .. } => CopyRefusal::Unfilled,
        _ => return None,
    })
}

/// An instance of a flat launcher as the copy properties compare it: its
/// id, the targets of its bound slots, its vacant slots and its placement
/// link.
#[derive(Debug, Clone, PartialEq)]
struct Running {
    id: String,
    links: BTreeMap<String, Vec<String>>,
    vacant: BTreeSet<String>,
    core_node: Option<String>,
}

fn running_of(instance: &DeploymentInstance) -> Running {
    Running {
        id: instance_id(instance),
        links: link_targets(instance),
        vacant: instance
            .links
            .iter()
            .filter(|(_, value)| value.selection().is_none())
            .map(|(slot, _)| slot.clone())
            .collect(),
        core_node: instance.core_node.clone(),
    }
}

/// The core node links and the deployments of a flat launcher.
#[derive(Debug, PartialEq)]
struct Stack {
    core_nodes: Vec<CoreNodeLink>,
    deployments: Vec<(String, Vec<Running>)>,
}

fn stack_of(flat: &PeppyLauncher) -> Stack {
    Stack {
        core_nodes: flat.core_nodes.clone(),
        deployments: deployments_of(flat, running_of),
    }
}

/// `stack` with each set slot that holds no member left out: a set slot
/// with no member binds nothing, written `[]` or left out.
fn without_empty_sets(stack: Stack) -> Stack {
    Stack {
        deployments: stack
            .deployments
            .into_iter()
            .map(|(source, instances)| {
                let instances = instances
                    .into_iter()
                    .map(|instance| Running {
                        links: instance
                            .links
                            .into_iter()
                            .filter(|(_, targets)| !targets.is_empty())
                            .collect(),
                        ..instance
                    })
                    .collect();
                (source, instances)
            })
            .collect(),
        ..stack
    }
}

impl Fleet {
    fn option(&self, name: &str) -> Option<&CopyOption> {
        self.options.iter().find(|option| option.name == name)
    }

    fn option_names(&self) -> Vec<String> {
        self.options
            .iter()
            .map(|option| option.name.clone())
            .collect()
    }

    fn holder(&self) -> &str {
        &self.stack[0].id
    }

    /// The launcher's text, listing `listed` under the entry of their
    /// option.
    fn document(&self, listed: &[CopyRef]) -> String {
        let stack = self.stack.iter().enumerate().map(|(index, instance)| {
            let mut entry = instance_entry(instance);
            if index == 0 {
                entry["links"] = object([
                    (MEMBERS, self.set_written.then(|| json!([]))),
                    (
                        PEER,
                        self.vacant
                            .then(|| json!({ "vacant": "a copy pairs into it" })),
                    ),
                ]);
            }
            node_entry(instance.node, &entry)
        });
        let copies = options_in_order(listed).into_iter().map(|option| {
            let copies: Vec<Value> = listed
                .iter()
                .filter(|copy| copy.option == option)
                .map(|copy| {
                    object([
                        ("instance_id", Some(json!(copy.name))),
                        ("with", (!copy.with.is_empty()).then(|| json!(copy.with))),
                    ])
                })
                .collect();
            json!({ COPY_AXIS: option, "instances": copies })
        });
        let options = self.options.iter().map(|option| {
            let writes = [
                (
                    "set_arguments",
                    option.sets.map(|value| json!({ ADJUSTED: value })),
                ),
                (
                    "add_links",
                    (!option.members.is_empty()).then(|| json!({ MEMBERS: option.members })),
                ),
                ("unset_links", option.releases.then(|| json!([PEER]))),
            ];
            let adjustments = writes.iter().any(|(_, write)| write.is_some()).then(|| {
                json!([object(
                    [("target", Some(json!(self.holder())))]
                        .into_iter()
                        .chain(writes)
                )])
            });
            let entry = object(
                body_entries(&option.instances, &option.own_axes, &[])
                    .into_iter()
                    .chain([("adjustments", adjustments)]),
            );
            (option.name.as_str(), Some(entry))
        });
        let cardinality = if self.at_least_one {
            "one_or_more"
        } else {
            "zero_or_more"
        };
        let components = vec![json!({
            "name": COPY_AXIS,
            "cardinality": cardinality,
            "options": object(options),
        })];
        launcher_text(stack.chain(copies).collect(), components, None, None)
    }

    /// The copies `joins` start, or the refusals of the first join refused,
    /// joins composing one by one: a join of no copy option, of a name an
    /// earlier copy holds, of an option that starts nothing, that sets a
    /// value on a stack instance, that adds a stack instance to a set, or
    /// that releases the slot [`PEER`] the stack declares vacant and pairs
    /// nothing into it; and no copy on a `one_or_more` axis.
    fn joined<'a>(
        &'a self,
        joins: &'a [CopyRef],
    ) -> Result<Vec<(&'a CopyOption, &'a str)>, BTreeSet<CopyRefusal>> {
        let mut copies: Vec<(&CopyOption, &str)> = Vec::new();
        for join in joins {
            let name = || join.name.clone();
            let option = self.option(&join.option);
            let unpaired = option.is_some_and(|option| {
                option.releases && self.vacant && !option.pairs_into(self.holder())
            });
            let refusals: BTreeSet<CopyRefusal> = [
                option
                    .is_none()
                    .then(|| CopyRefusal::UnknownOption(join.option.clone())),
                copies
                    .iter()
                    .any(|(_, taken)| *taken == join.name)
                    .then(|| CopyRefusal::NameTaken(name())),
                option
                    .is_some_and(|option| option.instances.is_empty())
                    .then(|| CopyRefusal::StartsNothing(name())),
                option
                    .is_some_and(|option| option.sets.is_some())
                    .then(|| CopyRefusal::ChangesStack(name())),
                option
                    .is_some_and(|option| option.members.iter().any(|id| !option.owns(id)))
                    .then(|| CopyRefusal::AddsStackMember(name())),
                unpaired.then(|| CopyRefusal::Unpaired(name())),
            ]
            .into_iter()
            .flatten()
            .collect();
            let Some(option) = option.filter(|_| refusals.is_empty()) else {
                return Err(refusals);
            };
            copies.push((option, join.name.as_str()));
        }
        if self.at_least_one && copies.is_empty() {
            return Err(BTreeSet::from([CopyRefusal::Unfilled]));
        }
        Ok(copies)
    }

    /// The stack with `copies`: each runs its option's instances as
    /// `{name}_{id}` on its own placement link, a link to its own instance
    /// follows that id and a link to the stack keeps it, its members join
    /// the set slot in order, and a release leaves the slot [`PEER`] vacant
    /// no more; deployments of one node merge.
    fn expected(&self, copies: &[(&CopyOption, &str)]) -> Stack {
        let vacant = self.vacant && !copies.iter().any(|(option, _)| option.releases);
        let members: Vec<String> = copies
            .iter()
            .flat_map(|(option, name)| option.members.iter().map(move |id| format!("{name}_{id}")))
            .collect();
        let stack = self.stack.iter().enumerate().map(|(index, instance)| {
            let holds = |written: bool| index == 0 && written;
            (
                instance.node,
                Running {
                    id: instance.id.clone(),
                    links: holds(self.set_written || !members.is_empty())
                        .then(|| (MEMBERS.to_owned(), members.clone()))
                        .into_iter()
                        .collect(),
                    vacant: holds(vacant).then(|| PEER.to_owned()).into_iter().collect(),
                    core_node: None,
                },
            )
        });
        let copied = copies.iter().flat_map(|(option, name)| {
            option.instances.iter().map(move |instance| {
                let rewrite = |target: &String| {
                    let (id, port) = parts_of(target);
                    match (option.owns(id), port) {
                        (true, Some(port)) => format!("{name}_{id}/{port}"),
                        (true, None) => format!("{name}_{id}"),
                        (false, _) => target.clone(),
                    }
                };
                (
                    instance.node,
                    Running {
                        id: format!("{name}_{}", instance.id),
                        links: instance
                            .links
                            .iter()
                            .map(|(slot, target)| (slot.clone(), vec![rewrite(target)]))
                            .collect(),
                        vacant: BTreeSet::new(),
                        core_node: Some((*name).to_owned()),
                    },
                )
            })
        });
        Stack {
            core_nodes: copies
                .iter()
                .map(|(_, name)| CoreNodeLink::Required((*name).to_owned()))
                .collect(),
            deployments: merged(stack.chain(copied)),
        }
    }
}

/// The options of `copies`, in the order each first appears.
fn options_in_order(copies: &[CopyRef]) -> Vec<&str> {
    first_seen(copies.iter().map(|copy| copy.option.as_str()))
}

/// Copies of the options of `fleet` under distinct names of
/// [`COPY_NAMES`], `count` of them, with the ones of each option together,
/// options in the order they first appear: the order a file that lists
/// them starts them in.
fn draw_copies(
    tc: &TestCase,
    fleet: &Fleet,
    count: std::ops::RangeInclusive<usize>,
) -> Vec<CopyRef> {
    let copies: Vec<CopyRef> = tc
        .draw(
            gs::subsequences(names(&COPY_NAMES))
                .min_size(*count.start())
                .max_size(*count.end()),
        )
        .into_iter()
        .map(|name| CopyRef {
            option: tc.draw(gs::sampled_from(fleet.option_names())),
            name,
            with: BTreeMap::new(),
        })
        .collect();
    options_in_order(&copies)
        .into_iter()
        .flat_map(|option| copies.iter().filter(move |copy| copy.option == option))
        .cloned()
        .collect()
}

#[hegel::test]
fn a_copy_runs_its_options_instances_under_its_name(tc: TestCase) {
    let fleet = tc.draw(fleets(&[
        FleetPart::Empty,
        FleetPart::Releases,
        FleetPart::StackWrites,
    ]));
    // Distinct names, rarely one the join before it took, of drawn options,
    // rarely one no axis declares.
    let order = tc.draw(gs::permutations(names(&COPY_NAMES)));
    let count = tc.draw(gs::integers::<usize>().min_value(1).max_value(3));
    let joins: Vec<CopyRef> = (0..count)
        .map(|index| CopyRef {
            option: draw_reference(&tc, &fleet.option_names(), &[UNKNOWN_OPTION.to_owned()]),
            name: order[index.saturating_sub(usize::from(tc.draw(gs::weighted_booleans(STRAY))))]
                .clone(),
            with: BTreeMap::new(),
        })
        .collect();
    let document = fleet.document(&[]);
    tc.note(&document);
    let references: Vec<CopyReference> = joins.iter().map(CopyRef::reference).collect();
    let launched = load(&document).launch(&[], &references);
    match fleet.joined(&joins) {
        Ok(copies) => assert_eq!(
            stack_of(&composed(launched).launcher),
            fleet.expected(&copies)
        ),
        Err(refusals) => assert_refused_as_one_of(launched, copy_refusal_of, &refusals),
    }
}

#[hegel::test]
fn listed_launch_joined_and_live_joined_copies_compose_one_stack(tc: TestCase) {
    let fleet = tc.draw(fleets(&[FleetPart::Releases]));
    let copies = draw_copies(&tc, &fleet, usize::from(fleet.at_least_one)..=3);
    let references: Vec<CopyReference> = copies.iter().map(CopyRef::reference).collect();
    let launch = |listed: &[CopyRef], joins: &[CopyReference]| {
        let document = fleet.document(listed);
        tc.note(&document);
        let prepared = load(&document);
        let launched = prepared.launch(&[], joins);
        (prepared, launched)
    };
    let (_, listed) = launch(&copies, &[]);
    let (_, joined_at_launch) = launch(&[], &references);
    if let Err(refusals) = fleet.joined(&copies) {
        for launched in [listed, joined_at_launch] {
            assert_refused_as_one_of(launched, copy_refusal_of, &refusals);
        }
        return;
    }
    let listed = composed(listed);
    assert_eq!(
        flat_value(&composed(joined_at_launch).launcher),
        flat_value(&listed.launcher)
    );

    // The first copy joined at launch, so a `one_or_more` axis launches,
    // and each other joined to the stack as it runs.
    let (prepared, live) = launch(&[], &references[..references.len().min(1)]);
    let live = composed(live);
    let mut states: Vec<PeppyLauncher> = vec![live.launcher.clone()];
    let mut records: Vec<CopyRecord> = live.report.copies.clone();
    for copy in copies.iter().skip(1) {
        let joined = prepared
            .join(
                JoinRequest {
                    option: &name(&copy.option),
                    name: &copy_name(&copy.name),
                    words: &[],
                    arguments: &[],
                },
                RunningStack {
                    selection: &live.selection,
                    launcher: states.last().expect("the launch is the first state"),
                },
            )
            .unwrap_or_else(|error| panic!("the join composes: {error}"));
        states.push(joined.launcher);
        records.push(joined.copy);
    }
    let running = states.last().expect("the launch is the first state");
    assert_eq!(flat_value(running), flat_value(&listed.launcher));

    let Some((last, remaining)) = records.split_last() else {
        return;
    };
    let removed = prepared.remove(running, last, &live.selection, remaining);
    let before = match states.len() {
        1 if fleet.at_least_one => {
            assert!(
                matches!(removed, Err(CompositionError::CopyAxisEmptied { .. })),
                "{removed:?}"
            );
            return;
        }
        1 => composed(prepared.launch(&[], &[])).launcher,
        count => states[count - 2].clone(),
    };
    let removed = removed.unwrap_or_else(|error| panic!("the removal composes: {error}"));
    assert_eq!(
        without_empty_sets(stack_of(&removed)),
        without_empty_sets(stack_of(&before))
    );
}

// -- words of copies ---------------------------------------------------------

/// A launch word: a stack word, or a word scoped to the copy `copy`,
/// `NAME.word`, with the machine of the part it selects.
#[derive(Debug, Clone)]
struct CopyWord {
    copy: Option<String>,
    word: Word,
    machine: Option<String>,
}

impl CopyWord {
    fn text(&self) -> String {
        let copy = self
            .copy
            .as_ref()
            .map_or_else(String::new, |copy| format!("{copy}."));
        let machine = self
            .machine
            .as_ref()
            .map_or_else(String::new, |machine| format!("@{machine}"));
        format!("{copy}{}{machine}", self.word.text())
    }
}

/// A refusal of the words of a launch with copies.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum CopyWordRefusal {
    /// A stack word that names no axis.
    StackUnknown(String),
    /// A stack word on the axis that runs as copies.
    OnCopyAxis(String),
    /// A stack word on an own axis of a copy option.
    OnOwnAxisOfCopy(String),
    /// A word scoped to a copy the launch does not start.
    UnknownCopy(String),
    /// A word scoped to a copy that names nothing of its option.
    UnknownInCopy(String),
    /// A word scoped to a copy that two own axes hold.
    Ambiguous(String),
    /// Two options on one own axis.
    Conflicting(String),
    /// Two machines for one part of a copy, as `(copy, axis)`.
    PlacedTwice(String, String),
    /// A machine for a part that brings nothing, of the copy.
    PlacedEmpty(String),
    /// A `one` own axis left unfilled, as `(copy, axis)`.
    Unresolved(String, String),
}

fn copy_word_refusal_of(error: &CompositionError) -> Option<CopyWordRefusal> {
    Some(match error {
        CompositionError::UnknownSelection { word, .. } => {
            CopyWordRefusal::StackUnknown(word.to_string())
        }
        CompositionError::RepeatableAxisAtLaunch { word, .. }
        | CompositionError::RepeatableAxisUnknownOption { word, .. } => {
            CopyWordRefusal::OnCopyAxis(word.to_string())
        }
        CompositionError::CopyAxisAtLaunch { word, .. } => {
            CopyWordRefusal::OnOwnAxisOfCopy(word.to_string())
        }
        CompositionError::ScopedSelectionUnknownCopy { copy, .. } => {
            CopyWordRefusal::UnknownCopy(copy.clone())
        }
        CompositionError::UnknownCopySelection { word, .. } => {
            CopyWordRefusal::UnknownInCopy(word.to_string())
        }
        CompositionError::AmbiguousSelection { word, .. } => {
            CopyWordRefusal::Ambiguous(word.to_string())
        }
        CompositionError::ConflictingSelection { axis, .. } => {
            CopyWordRefusal::Conflicting(axis.clone())
        }
        CompositionError::PartPlacedTwice { copy, axis, .. } => {
            CopyWordRefusal::PlacedTwice(copy.clone(), axis.clone())
        }
        CompositionError::PlacedPartBringsNothing { copy, .. } => {
            CopyWordRefusal::PlacedEmpty(copy.clone())
        }
        CompositionError::UnresolvedCopyAxis(unresolved) => {
            CopyWordRefusal::Unresolved(unresolved.copy.clone(), unresolved.axis.clone())
        }
        _ => return None,
    })
}

/// Up to three launch words: rarely a stack word, else a word scoped to a
/// copy the launch starts, or, rarely, to one it does not, each naming an
/// own option of that copy, or, rarely, another, and some with a machine;
/// and, now and then, the scoped word before it again with a drawn machine.
fn draw_copy_words(tc: &TestCase, fleet: &Fleet, copies: &[CopyRef]) -> Vec<CopyWord> {
    let started: Vec<String> = copies.iter().map(|copy| copy.name.clone()).collect();
    let own_options: Vec<String> = names(&OWN_OPTIONS)
        .into_iter()
        .chain([UNKNOWN_OPTION.to_owned()])
        .collect();
    let count = tc.draw(gs::integers::<usize>().max_value(3));
    let machine = || tc.draw(gs::optional(gs::sampled_from(names(&MACHINES))));
    let words = (0..count).map(|_| {
        if tc.draw(gs::weighted_booleans(STRAY)) {
            let options: Vec<String> = fleet
                .option_names()
                .into_iter()
                .chain(own_options.clone())
                .collect();
            return CopyWord {
                copy: None,
                word: Word {
                    axis: tc.draw(gs::optional(gs::sampled_from(names(&[
                        COPY_AXIS,
                        OWN_AXES[0],
                    ])))),
                    option: tc.draw(gs::sampled_from(options)),
                },
                machine: None,
            };
        }
        let copy = draw_reference(tc, &started, &names(&COPY_NAMES));
        let own: Vec<&Axis> = copies
            .iter()
            .find(|started| started.name == copy)
            .and_then(|started| fleet.option(&started.option))
            .map_or_else(Vec::new, |option| option.own_axes.iter().collect());
        let word = match own.as_slice() {
            [] => Word {
                axis: None,
                option: tc.draw(gs::sampled_from(own_options.clone())),
            },
            own => {
                let axis = own[tc.draw(gs::integers::<usize>().max_value(own.len() - 1))];
                Word {
                    axis: tc.draw(gs::booleans()).then(|| axis.name.clone()),
                    option: draw_reference(tc, &axis.option_names(), &own_options),
                }
            }
        };
        CopyWord {
            copy: Some(copy),
            word,
            machine: machine(),
        }
    });
    words.fold(Vec::new(), |mut words, word| {
        let again = words
            .last()
            .filter(|last: &&CopyWord| last.copy.is_some())
            .filter(|_| tc.draw(gs::weighted_booleans(REPEATED)))
            .map(|last: &CopyWord| CopyWord {
                machine: machine(),
                ..last.clone()
            });
        words.push(again.unwrap_or(word));
        words
    })
}

/// The selection line of each copy that a launch of `copies` under `words`
/// starts, or every refusal that applies, as the guide reads them: a stack
/// word names an axis of the stack, and a word scoped to a copy names an
/// own axis of its option, over the file's `with`; a placed part brings an
/// instance; and a `one` own axis is filled. The guide orders no two of
/// the refusals.
fn copy_word_outcome(
    fleet: &Fleet,
    copies: &[CopyRef],
    words: &[CopyWord],
) -> Result<Vec<String>, BTreeSet<CopyWordRefusal>> {
    let lines: Vec<Result<String, Vec<CopyWordRefusal>>> = copies
        .iter()
        .map(|copy| copy_selection_line(fleet, copy, words))
        .collect();
    let refusals: BTreeSet<CopyWordRefusal> = words
        .iter()
        .flat_map(|word| scope_refusals(fleet, copies, word))
        .chain(errors(&lines).flatten())
        .collect();
    match lines.into_iter().collect::<Result<Vec<_>, _>>() {
        Ok(lines) if refusals.is_empty() => Ok(lines),
        _ => Err(refusals),
    }
}

/// The refusals of the scope of `word` in a launch of `copies`: a stack
/// word on the axis of copies, on an own axis of a copy option, or on no
/// axis; and a word scoped to a copy the launch does not start.
fn scope_refusals(fleet: &Fleet, copies: &[CopyRef], word: &CopyWord) -> Vec<CopyWordRefusal> {
    match &word.copy {
        None => {
            let text = word.text();
            let on_copy_axis = match &word.word.axis {
                Some(axis) => axis == COPY_AXIS,
                None => fleet.option(&word.word.option).is_some(),
            };
            let on_own_axis = fleet
                .options
                .iter()
                .flat_map(|option| &option.own_axes)
                .any(|axis| word.word.chooses_on(axis));
            [
                on_copy_axis.then(|| CopyWordRefusal::OnCopyAxis(text.clone())),
                on_own_axis.then(|| CopyWordRefusal::OnOwnAxisOfCopy(text.clone())),
                (!on_copy_axis && !on_own_axis)
                    .then(|| CopyWordRefusal::StackUnknown(text.clone())),
            ]
            .into_iter()
            .flatten()
            .collect()
        }
        Some(copy) if !copies.iter().any(|started| started.name == *copy) => {
            vec![CopyWordRefusal::UnknownCopy(copy.clone())]
        }
        Some(_) => Vec::new(),
    }
}

/// The selection line of `copy`: its option, then each own axis of it as
/// the words scoped to it fill the axis over the file's `with`; or its
/// refusals: a scoped word that names nothing of its option or that two own
/// axes hold, a machine for a part that brings nothing, and the refusals of
/// each own axis.
fn copy_selection_line(
    fleet: &Fleet,
    copy: &CopyRef,
    words: &[CopyWord],
) -> Result<String, Vec<CopyWordRefusal>> {
    let option = fleet.option(&copy.option).expect("a drawn copy's option");
    let lookups: Vec<Result<(&Axis, &CopyWord), CopyWordRefusal>> = words
        .iter()
        .filter(|word| word.copy.as_ref() == Some(&copy.name))
        .map(
            |word| match word.word.holders(option.own_axes.iter()).as_slice() {
                [axis] if axis.has(&word.word.option) => Ok((*axis, word)),
                [] | [_] => Err(CopyWordRefusal::UnknownInCopy(word.text())),
                _ => Err(CopyWordRefusal::Ambiguous(word.text())),
            },
        )
        .collect();
    let chosen: Vec<(&Axis, &CopyWord)> = lookups.iter().flatten().copied().collect();
    let placed_empty = chosen
        .iter()
        .filter(|(axis, word)| {
            let brings = axis
                .option(&word.word.option)
                .is_some_and(|own| !own.body.instances.is_empty());
            word.machine.is_some() && !brings
        })
        .map(|_| CopyWordRefusal::PlacedEmpty(copy.name.clone()));
    let parts: Vec<Result<String, Vec<CopyWordRefusal>>> = option
        .own_axes
        .iter()
        .map(|axis| own_axis_part(copy, axis, &chosen))
        .collect();
    let refusals: Vec<CopyWordRefusal> = errors(&lookups)
        .chain(placed_empty)
        .chain(errors(&parts).flatten())
        .collect();
    let header = format!("copy {}: {COPY_AXIS}={}", copy.name, copy.option);
    match parts.into_iter().collect::<Result<Vec<_>, _>>() {
        Ok(parts) if refusals.is_empty() => Ok([vec![header], parts].concat().join("  ")),
        _ => Err(refusals),
    }
}

/// The part of the selection line of `copy` for its own axis `axis`, as the
/// scoped words of `chosen` on it fill it: the first with its machine, else
/// the file's `with`, else the option `axis` deploys, else off; or its
/// refusals: two options, two machines for one option, and a `one` axis
/// left unfilled.
fn own_axis_part(
    copy: &CopyRef,
    axis: &Axis,
    chosen: &[(&Axis, &CopyWord)],
) -> Result<String, Vec<CopyWordRefusal>> {
    let picks: Vec<&CopyWord> = chosen
        .iter()
        .filter(|(on, _)| on.name == axis.name)
        .map(|(_, word)| *word)
        .collect();
    let options: BTreeSet<&String> = picks.iter().map(|word| &word.word.option).collect();
    let placed_twice = options.iter().any(|option| {
        let machines: BTreeSet<&Option<String>> = picks
            .iter()
            .filter(|word| word.word.option == **option)
            .map(|word| &word.machine)
            .collect();
        machines.len() > 1
    });
    let first = picks.first();
    let option = first
        .map(|word| &word.word.option)
        .or(copy.with.get(&axis.name));
    let fill = Fill::of(axis, option, axis.deployed.as_ref());
    let refusals: Vec<CopyWordRefusal> = [
        (options.len() > 1).then(|| CopyWordRefusal::Conflicting(axis.name.clone())),
        placed_twice.then(|| CopyWordRefusal::PlacedTwice(copy.name.clone(), axis.name.clone())),
        fill.is_none()
            .then(|| CopyWordRefusal::Unresolved(copy.name.clone(), axis.name.clone())),
    ]
    .into_iter()
    .flatten()
    .collect();
    match fill {
        Some(fill) if refusals.is_empty() => {
            let placed = first
                .and_then(|word| word.machine.as_ref())
                .map_or_else(String::new, |machine| format!("@{machine}"));
            Ok(format!("{}{placed}", fill.render(&axis.name)))
        }
        _ => Err(refusals),
    }
}

#[hegel::test]
fn a_word_scoped_to_a_copy_selects_its_own_axis(tc: TestCase) {
    let fleet = tc.draw(fleets(&[FleetPart::OwnAxes]));
    let listed: Vec<CopyRef> = draw_copies(&tc, &fleet, usize::from(fleet.at_least_one)..=2)
        .into_iter()
        .map(|copy| {
            let own_axes = &fleet.option(&copy.option).expect("a drawn option").own_axes;
            let with = own_axes
                .iter()
                .filter_map(|axis| draw_choice(&tc, axis))
                .filter_map(|word| Some((word.axis?, word.option)))
                .collect();
            CopyRef { with, ..copy }
        })
        .collect();
    let joined: Vec<CopyRef> = names(&COPY_NAMES)
        .into_iter()
        .filter(|name| !listed.iter().any(|copy| copy.name == *name))
        .take(usize::from(tc.draw(gs::booleans())))
        .map(|name| CopyRef {
            option: tc.draw(gs::sampled_from(fleet.option_names())),
            name,
            with: BTreeMap::new(),
        })
        .collect();
    let copies: Vec<CopyRef> = listed.iter().chain(&joined).cloned().collect();
    let words = draw_copy_words(&tc, &fleet, &copies);
    let document = fleet.document(&listed);
    tc.note(&document);
    let references: Vec<CopyReference> = joined.iter().map(CopyRef::reference).collect();
    let launched =
        load(&document).launch(&launch_words(words.iter().map(CopyWord::text)), &references);
    match copy_word_outcome(&fleet, &copies, &words) {
        Ok(lines) => assert_eq!(composed(launched).report.selection_lines(), lines),
        Err(refusals) => assert_refused_as_one_of(launched, copy_word_refusal_of, &refusals),
    }
}
