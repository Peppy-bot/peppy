//! Copies: one option of a copy axis composed under a name, its
//! ids minted under that name, and the way copies are folded into the
//! stack, at launch, at join and at removal.

use super::super::composition::{ArgumentOverrides, OriginatedAdjustment};
use super::super::types::{
    CoreNodeLink, Deployment, DeploymentInstance, DuplicateLinkTarget, LauncherFramework,
    LinkTargets, LinkValue, PeppyLauncher, Placements, Selection,
};
use super::adjustments::Routed;
use super::constraints::{self, ConstraintInPlay, ConstraintScope};
use super::error::CompositionError;
use super::expand::{
    Expanded, OriginatedDeployment, Unit, append_links, expand_unit, instance_named_mut,
    merge_deployment, refuse_fragment_restart,
};
use super::load::{LoadedFragment, LoadedOption, node_ids};
use super::prepared::PreparedLauncher;
use super::report::{
    AppliedAdjustment, AppliedChange, SkippedAdjustment, render, render_argument_change,
    render_option, transition,
};
use super::select::{CopyOrigin, PartMachines, UnitSelection, resolve_copy};
use config::runtime::{
    CopyName, CopyTag, CoreNodeName, EndpointRef, LinkTarget, Name, instance_id_in_copy,
};
use core_node_api::encoding::{ArgumentOverride, AxisSelection, SetMember};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// One instance a copy minted: the id the stack runs it under, the id the
/// copy's fragment wrote for it, and the own axis of the copied option
/// whose selected option brings it. The stack id is
/// [`instance_id_in_copy`] of the copy's name and the written one, so every
/// reader that needs the id inside the copy takes it from here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyInstance {
    pub instance_id: Name,
    pub in_copy: Name,
    /// The own axis that brings the instance, a part of the copy, or `None`
    /// for an instance of the copied option's own fragments, its base.
    pub own_axis: Option<Name>,
}

/// One copy on the stack: what it copies, how its axes were filled, and the
/// instances it minted.
#[derive(Debug, Clone)]
pub struct CopyRecord {
    pub name: CopyName,
    pub axis: String,
    pub option: String,
    pub selection: UnitSelection,
    pub instances: Vec<CopyInstance>,
    /// The members the copy added to stack instances' set slots, in the order
    /// it added them. Removing the copy takes out exactly these.
    pub set_members: Vec<SetMember>,
}

/// The copy each instance of a stack belongs to, over the copies the stack
/// holds; an instance the launcher deploys outside any copy has no entry.
/// Built from the copy records at launch, at join and at removal, and read
/// wherever a plan names an instance by its copy: the members the validator
/// stamps into a bound set, and the copy a spawned instance is told it is in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyMembership {
    by_instance: BTreeMap<String, CopyTag>,
}

impl CopyMembership {
    /// The membership `copies` establish.
    pub fn of<'a>(copies: impl IntoIterator<Item = &'a CopyRecord>) -> Self {
        Self {
            by_instance: copies
                .into_iter()
                .flat_map(|copy| {
                    copy.instances.iter().map(move |instance| {
                        (
                            instance.instance_id.as_str().to_string(),
                            CopyTag {
                                name: copy.name.as_name().clone(),
                                instance_id: instance.in_copy.clone(),
                            },
                        )
                    })
                })
                .collect(),
        }
    }

    /// The copy `instance_id` belongs to and the id it has inside it, or
    /// `None` for an instance the launcher deploys outside any copy.
    pub fn tag_of(&self, instance_id: &str) -> Option<&CopyTag> {
        self.by_instance.get(instance_id)
    }

    /// The name of the copy `instance_id` belongs to, for a reader that needs
    /// the copy alone.
    pub fn copy_of(&self, instance_id: &str) -> Option<&Name> {
        self.tag_of(instance_id).map(|tag| &tag.name)
    }
}

/// One write a copy makes to a stack instance: the field and the value the
/// copy needs there.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct StackWriteEntry {
    pub instance: String,
    pub write: AppliedChange,
}

/// One copy composed: the instances it owns, minted under its name, and
/// what it writes to the stack it joins.
#[derive(Debug, Clone)]
pub(super) struct ComposedCopy {
    pub name: CopyName,
    pub axis: String,
    pub option: String,
    /// The copy's own axes: the copied option and the option's axes.
    pub selection: UnitSelection,
    pub instances: Vec<CopyInstance>,
    /// The copy's deployments, ids minted, merged by source.
    pub deployments: Vec<Deployment>,
    /// The fields the copy's adjustments wrote on stack instances, as they
    /// must run for the copy to be what its fragments say.
    pub stack_writes: Vec<StackWriteEntry>,
    pub core_nodes: Vec<CoreNodeLink>,
    /// The machine of each part the copy's words place, by the own axis
    /// that brings it. The launch and the join turn it into the placements
    /// of the part's instances; the record keeps none of it.
    pub part_machines: PartMachines,
    pub applied: Vec<AppliedAdjustment>,
    pub skipped: Vec<SkippedAdjustment>,
}

/// Whether `target` belongs to the copy `name` that runs `instances`: it names
/// one of them, or an endpoint that another instance offers for the copy, as a
/// simulator does for a robot.
fn owns_target(name: &CopyName, instances: &[CopyInstance], target: &LinkTarget) -> bool {
    let offered_for = target.endpoint.as_ref().and_then(EndpointRef::copy);
    offered_for == Some(name.as_name())
        || instances
            .iter()
            .any(|owned| owned.instance_id == target.instance_id)
}

impl CopyRecord {
    /// Whether `instance_id` is one of the copy's own instances.
    pub fn owns_instance(&self, instance_id: &str) -> bool {
        self.instances
            .iter()
            .any(|owned| owned.instance_id.as_str() == instance_id)
    }

    /// The ids the stack runs the copy's instances under, in the order the
    /// record holds them.
    pub fn instance_ids(&self) -> impl Iterator<Item = &Name> {
        self.instances.iter().map(|owned| &owned.instance_id)
    }

    /// Whether `target` names one of the copy's own instances, or an endpoint
    /// that another instance offers for the copy.
    pub fn owns_target(&self, target: &LinkTarget) -> bool {
        owns_target(&self.name, &self.instances, target)
    }

    /// Each filled own axis of the copy, in the order the copied option
    /// declares its axes, with the machine of the part it selects when
    /// `placements` run that part on another machine than `copy_machine`,
    /// the copy's. `peppy stack join OPTION:NAME@CORE_NODE` with these as
    /// its words adds the same copy on the same machines.
    pub fn axis_selections(
        &self,
        placements: &Placements,
        copy_machine: &CoreNodeName,
    ) -> Vec<AxisSelection> {
        self.selection
            .axis_selections(&self.axis)
            .into_iter()
            .map(|mut selection| {
                selection.core_node = self
                    .instances_of_own_axis(selection.axis.as_str())
                    .map(|instance| placements.core_node_of(instance.instance_id.as_str()))
                    .find(|machine| *machine != copy_machine)
                    .cloned();
                selection
            })
            .collect()
    }

    /// The instances the own axis `axis` brings: the part of the copy that
    /// its selected option defines.
    pub fn instances_of_own_axis<'a>(
        &'a self,
        axis: &'a str,
    ) -> impl Iterator<Item = &'a CopyInstance> {
        self.instances.iter().filter(move |instance| {
            instance
                .own_axis
                .as_ref()
                .is_some_and(|own| own.as_str() == axis)
        })
    }
}

impl ComposedCopy {
    /// Whether `target` names one of the copy's own instances, or an endpoint
    /// that another instance offers for the copy.
    fn owns_target(&self, target: &LinkTarget) -> bool {
        owns_target(&self.name, &self.instances, target)
    }

    pub(super) fn record(&self) -> CopyRecord {
        CopyRecord {
            name: self.name.clone(),
            axis: self.axis.clone(),
            option: self.option.clone(),
            selection: self.selection.clone(),
            instances: self.instances.clone(),
            set_members: self
                .stack_writes
                .iter()
                .filter_map(|entry| match &entry.write {
                    AppliedChange::LinkAdded { slot, target } => Some(SetMember {
                        instance_id: Name::new(&entry.instance).expect(
                            "a composed copy writes only to instances the stack runs, whose ids \
                             are names",
                        ),
                        link_id: slot.clone(),
                        target: target.clone(),
                    }),
                    _ => None,
                })
                .collect(),
        }
    }
}

/// What one copy is asked to be: the option to copy, the name to run
/// under, and the copy's own selection and overrides.
#[derive(Clone, Copy)]
pub(super) struct CopyRequest<'a> {
    pub axis: &'a str,
    pub loaded: &'a LoadedOption,
    pub name: &'a CopyName,
    pub with: &'a BTreeMap<String, String>,
    /// The machine of each part the copy's words place, by own axis.
    pub parts: &'a PartMachines,
    pub arguments: &'a ArgumentOverrides,
    /// The copy's own adjustments, run after the launcher's and before
    /// `arguments`.
    pub adjustments: &'a [OriginatedAdjustment<'a>],
    /// The launcher's adjustments, routed.
    pub routed: &'a [Routed<'a>],
    pub origin: CopyOrigin,
}

/// One copy's selection `own` laid over the stack `stack`: the whole
/// selection, the fragments the copy pulls in and the constraints that
/// judge it. A launch, a join and `repo index --check` all derive the
/// three the same way, so the verdict is the same whichever path asks.
pub(super) struct CopyOverStack<'a> {
    pub(super) selection: UnitSelection,
    pub(super) fragments: Vec<&'a LoadedFragment>,
    pub(super) in_play: Vec<ConstraintInPlay<'a>>,
}

pub(super) fn copy_over_stack<'a>(
    launcher: &'a PeppyLauncher,
    stack: &UnitSelection,
    loaded: &'a LoadedOption,
    axis: &str,
    own: &UnitSelection,
) -> CopyOverStack<'a> {
    let selection = UnitSelection {
        entries: stack
            .launcher_entries(launcher)
            .into_iter()
            .chain(own.entries.iter().cloned())
            .collect(),
    };
    let fragments = loaded.fragments_for(own);
    let in_play =
        constraints::constraints_in_play(launcher, &fragments, ConstraintScope::Copy { axis });
    CopyOverStack {
        selection,
        fragments,
        in_play,
    }
}

/// The first clock domain a copy's fragments declare, with the document it
/// is written in. A launch's domains are the launcher's own and its stack
/// fragments'; a copy binds them and declares none.
fn declared_clock<'a>(fragments: &[&'a LoadedFragment]) -> Option<(&'a str, &'a Name)> {
    fragments.iter().copied().find_map(|fragment| {
        let (domain, _) = fragment.body.framework.clocks.first_key_value()?;
        Some((fragment.origin.as_str(), domain))
    })
}

/// Composes one copy over the stack `bare`, whose selection is `stack`.
/// `taken` holds the core node links already in use, which the name must
/// not be.
pub(super) fn compose_copy(
    prepared: &PreparedLauncher,
    stack: &UnitSelection,
    bare: &Expanded,
    request: CopyRequest<'_>,
    taken: &[CoreNodeLink],
) -> Result<ComposedCopy, CompositionError> {
    let CopyRequest {
        axis,
        loaded,
        name,
        with,
        parts,
        arguments,
        adjustments,
        routed,
        origin,
    } = request;
    if taken.iter().any(|link| link.name() == name.as_str()) {
        return Err(CompositionError::NameIsCoreNodeLink {
            name: name.to_string(),
        });
    }
    let own = resolve_copy(loaded, axis, name.as_str(), with, origin)?;
    let own_axis_by_id = loaded.own_axis_by_id(&own);
    let launcher = &prepared.launcher;
    let CopyOverStack {
        selection,
        fragments,
        in_play,
    } = copy_over_stack(launcher, stack, loaded, axis, &own);
    if let Some((origin, domain)) = declared_clock(&fragments) {
        return Err(CompositionError::CopyFragmentDeclaresClock {
            origin: origin.to_owned(),
            copy: name.to_string(),
            domain: domain.to_string(),
        });
    }
    refuse_fragment_restart(&fragments)?;
    let owned: BTreeSet<&str> = node_ids(fragments.iter().copied()).collect();
    if owned.is_empty() {
        return Err(CompositionError::CopyStartsNothing {
            copy: name.to_string(),
            option: loaded.name.clone(),
        });
    }
    let stack_ids: HashSet<&str> = bare
        .deployments
        .iter()
        .flat_map(|d| &d.instances)
        .map(|instance| instance.instance_id.as_str())
        .collect();
    if let Some(reused) = owned.iter().find(|id| stack_ids.contains(*id)) {
        return Err(CompositionError::CopyReusesStackId {
            option: loaded.name.clone(),
            id: (*reused).to_owned(),
        });
    }

    constraints::check(&in_play, &selection)?;

    // An entry reaching an instance the option can define, running or
    // not, is the copy's: its skip is reported under the copy's name.
    let definable = loaded.definable_ids();
    let launcher_adjustments = routed
        .iter()
        .filter(|routed| {
            routed.entry.selected_in(&selection)
                && routed.entry.reaches_copy(
                    axis,
                    &definable,
                    &prepared.launcher,
                    &routed.stack_ids,
                )
        })
        .map(|routed| routed.entry.originated())
        .collect();
    let unit = Unit {
        base: bare
            .deployments
            .iter()
            .map(|deployment| OriginatedDeployment {
                deployment,
                origin: String::from("the stack"),
            })
            .collect(),
        fragments,
        launcher_adjustments,
        copy_adjustments: adjustments.to_vec(),
        selection,
    };
    let mut expanded = expand_unit(&unit, &prepared.label, &[])?;
    apply_overrides(name, &mut expanded, &owned, arguments)?;

    // Mint the owned ids under the name; every link naming one follows it.
    let mut minted: HashMap<String, Name> = HashMap::new();
    for &id in &owned {
        let name_for = instance_id_in_copy(name.as_name(), id);
        if stack_ids.contains(name_for.as_str()) {
            return Err(CompositionError::PrefixedIdCollision {
                copy: name.to_string(),
                id: name_for.to_string(),
            });
        }
        minted.insert(id.to_owned(), name_for);
    }
    let rewrite = Rewrite {
        copy: name,
        minted: &minted,
    };

    let mut deployments: Vec<Deployment> = Vec::new();
    let mut instances = Vec::new();
    for deployment in expanded.deployments {
        let mut owned_instances = Vec::new();
        for mut instance in deployment.instances {
            let Some(minted) = minted.get(instance.instance_id.as_str()) else {
                continue;
            };
            rewrite.links_of(&mut instance)?;
            if let Some(core_node) = &instance.core_node {
                return Err(CompositionError::CopyInstancePlaced {
                    copy: name.to_string(),
                    instance: instance.instance_id.to_string(),
                    core_node: core_node.clone(),
                });
            }
            let in_copy = instance.instance_id.clone();
            let own_axis = own_axis_by_id
                .get(in_copy.as_str())
                .copied()
                .flatten()
                .map(|axis| Name::new(axis).expect("an axis name is a name"));
            instance.instance_id = minted.clone();
            instance.core_node = Some(name.to_string());
            instances.push(CopyInstance {
                instance_id: minted.clone(),
                in_copy,
                own_axis,
            });
            owned_instances.push(instance);
        }
        if !owned_instances.is_empty() {
            deployments.push(Deployment {
                source: deployment.source,
                instances: owned_instances,
            });
        }
    }
    let mut core_nodes: Vec<CoreNodeLink> = expanded.core_nodes;
    core_nodes.push(CoreNodeLink::Required(name.to_string()));
    let owns = |target: &str| minted.values().any(|id| id.as_str() == target);
    let applied = rewrite.report(expanded.applied)?;
    refuse_daemon_scopes(name, &loaded.name, &applied)?;
    let stack_writes = applied
        .iter()
        .filter(|entry| !owns(&entry.target))
        .map(|entry| StackWriteEntry {
            instance: entry.target.clone(),
            write: entry.change.clone(),
        })
        .collect();
    // A skip about an instance only this copy can define reads under the
    // minted id; one about a stack instance keeps the id that runs there.
    let skipped = expanded
        .skipped
        .into_iter()
        .map(|mut entry| {
            let target = entry.target.as_str();
            if definable.contains(target) && !stack_ids.contains(target) {
                entry.target = instance_id_in_copy(name.as_name(), target).to_string();
            }
            entry
        })
        .collect();
    Ok(ComposedCopy {
        name: name.clone(),
        axis: axis.to_owned(),
        option: loaded.name.clone(),
        selection: own,
        instances,
        deployments,
        stack_writes,
        core_nodes,
        part_machines: parts.clone(),
        applied,
        skipped,
    })
}

/// The adjustments of a copy set no scope: a copy's composition that sets
/// one, on the copy's own instances or on a stack instance, is refused, at
/// launch, at a join and at a removal alike, since each composes the copy
/// here. An instance of a copy declares its scope in its own
/// `daemon_scopes`.
fn refuse_daemon_scopes(
    copy: &CopyName,
    option: &str,
    applied: &[AppliedAdjustment],
) -> Result<(), CompositionError> {
    let Some((entry, daemon_target)) = applied.iter().find_map(|entry| match &entry.change {
        AppliedChange::DaemonScope { daemon_target, .. } => Some((entry, daemon_target)),
        _ => None,
    }) else {
        return Ok(());
    };
    Err(CompositionError::CopySetsDaemonScope {
        copy: copy.to_string(),
        option: option.to_owned(),
        instance: entry.target.clone(),
        daemon_target: daemon_target.clone(),
        origin: entry.origin.clone(),
    })
}

/// The `--set-arguments` flags of one join as a copy's overrides.
pub(super) fn argument_overrides(
    arguments: &[ArgumentOverride],
) -> Result<ArgumentOverrides, CompositionError> {
    let mut overrides = ArgumentOverrides::new();
    for argument in arguments {
        let previous = overrides
            .entry(argument.instance_id().to_string())
            .or_default()
            .insert(argument.argument().to_string(), argument.value().clone());
        if previous.is_some() {
            return Err(CompositionError::DuplicateArgumentOverride {
                target: argument.instance_id().to_string(),
                argument: argument.argument().to_string(),
            });
        }
    }
    Ok(overrides)
}

/// Lays a copy's `arguments` over its own instances, after every
/// adjustment, each override reported like an adjustment.
fn apply_overrides(
    name: &CopyName,
    expanded: &mut Expanded,
    owned: &BTreeSet<&str>,
    arguments: &ArgumentOverrides,
) -> Result<(), CompositionError> {
    let origin = format!("arguments of copy `{name}`");
    for (target, overrides) in arguments {
        if !owned.contains(target.as_str()) {
            return Err(CompositionError::ArgumentTargetAbsent {
                copy: name.to_string(),
                target: target.clone(),
                available: crate::error::format_quoted_list(owned.iter()),
            });
        }
        let instance = instance_named_mut(&mut expanded.deployments, target)
            .expect("an owned id is an instance of the expanded copy");
        for (argument, value) in overrides {
            expanded.applied.push(AppliedAdjustment {
                target: target.clone(),
                change: AppliedChange::Argument {
                    key: argument.clone(),
                    old: instance.arguments.get(argument).cloned(),
                    new: value.clone(),
                },
                origin: origin.clone(),
            });
            instance.arguments.insert(argument.clone(), value.clone());
        }
    }
    Ok(())
}

/// Turns what the documents of a copy write into what the stack runs. The ids
/// of the copy's own instances follow `minted`, and an endpoint that another
/// instance offers for the copy, which a fragment writes as a part, carries the
/// name of the copy.
struct Rewrite<'a> {
    copy: &'a CopyName,
    minted: &'a HashMap<String, Name>,
}

impl Rewrite<'_> {
    fn instance_id(&self, target: &LinkTarget) -> Name {
        self.minted
            .get(target.instance_id.as_str())
            .unwrap_or(&target.instance_id)
            .clone()
    }

    /// A target that the copy writes.
    fn written(&self, target: &LinkTarget) -> LinkTarget {
        target
            .clone()
            .in_copy(self.instance_id(target), self.copy.as_name())
    }

    /// A target that a stack instance held before the copy wrote to it. The
    /// name of an endpoint there is whole as it is.
    fn held(&self, target: &LinkTarget) -> LinkTarget {
        LinkTarget {
            instance_id: self.instance_id(target),
            endpoint: target.endpoint.clone(),
        }
    }

    fn links_of(&self, instance: &mut DeploymentInstance) -> Result<(), CompositionError> {
        let instance_id = &instance.instance_id;
        for value in instance.links.values_mut() {
            rewrite_link(value, |target| self.written(target))
                .map_err(|reason| self.collision(instance_id.as_str(), &reason))?;
        }
        Ok(())
    }

    /// Renames the targets and the link values of the report the way the plan
    /// was.
    fn report(
        &self,
        applied: Vec<AppliedAdjustment>,
    ) -> Result<Vec<AppliedAdjustment>, CompositionError> {
        applied
            .into_iter()
            .map(|mut entry| {
                let owned = self.minted.get(&entry.target);
                if let Some(minted) = owned {
                    entry.target = minted.to_string();
                }
                let before = |target: &LinkTarget| match owned {
                    Some(_) => self.written(target),
                    None => self.held(target),
                };
                let collide = |reason: DuplicateLinkTarget| self.collision(&entry.target, &reason);
                match &mut entry.change {
                    AppliedChange::Argument { .. }
                    | AppliedChange::Clock { .. }
                    | AppliedChange::DaemonScope { .. }
                    | AppliedChange::Restart { .. }
                    | AppliedChange::EnvFromLaunch { .. }
                    | AppliedChange::TopicRates { .. } => {}
                    AppliedChange::LinkSet { old, new, .. } => {
                        if let Some(old) = old {
                            rewrite_link(old, before).map_err(collide)?;
                        }
                        rewrite_link(new, |target| self.written(target)).map_err(collide)?;
                    }
                    AppliedChange::LinkAdded { target, .. } => *target = self.written(target),
                    AppliedChange::LinkRemoved { old, .. } => {
                        rewrite_link(old, before).map_err(collide)?;
                    }
                }
                Ok(entry)
            })
            .collect()
    }

    fn collision(&self, instance: &str, reason: &DuplicateLinkTarget) -> CompositionError {
        CompositionError::PrefixedLinksCollide {
            copy: self.copy.to_string(),
            instance: instance.to_owned(),
            reason: reason.to_string(),
        }
    }
}

fn rewrite_link(
    value: &mut LinkValue,
    rewrite: impl Fn(&LinkTarget) -> LinkTarget,
) -> Result<(), DuplicateLinkTarget> {
    match value {
        LinkValue::Bound(Selection::Scalar(target)) => *target = rewrite(target),
        LinkValue::Bound(Selection::Array(targets) | Selection::Flags(targets)) => {
            *targets = LinkTargets::new(targets.as_slice().iter().map(rewrite).collect())?;
        }
        LinkValue::Vacant(_) => {}
    }
    Ok(())
}

/// Who wrote a stack field so far, for the copies-must-agree rule.
enum Claim {
    Value { copy: CopyName, rendered: String },
    Appended { copy: CopyName },
}

/// The stack with its copies folded in: each copy's writes to a stack
/// instance must agree with every other copy's, appended links are the
/// union, a vacant slot is released only by a copy that pairs into it, and
/// its deployments merge in after the stack's own.
pub(super) fn combine(
    launcher: &PeppyLauncher,
    bare: &Expanded,
    framework: &LauncherFramework,
    copies: &[ComposedCopy],
) -> Result<PeppyLauncher, CompositionError> {
    let mut flat = flat_document(
        launcher,
        bare.deployments.clone(),
        bare.core_nodes.clone(),
        framework.clone(),
    );
    let mut claims: HashMap<(String, String), Claim> = HashMap::new();
    for copy in copies {
        for entry in &copy.stack_writes {
            let key = (entry.instance.clone(), entry.write.field());
            let conflict =
                |first: &CopyName, first_value: String| CompositionError::CopiesConflict {
                    first: first.to_string(),
                    second: copy.name.to_string(),
                    target: format!("{}.{}", entry.instance, entry.write.field()),
                    difference: format!(
                        "{first} writes {first_value}, {} writes {}",
                        copy.name,
                        entry.write.written()
                    ),
                };
            match (claims.get(&key), &entry.write) {
                (
                    Some(Claim::Value {
                        copy: first,
                        rendered,
                    }),
                    write,
                ) => {
                    if *rendered != write.written() {
                        return Err(conflict(first, rendered.clone()));
                    }
                }
                (Some(Claim::Appended { .. }), AppliedChange::LinkAdded { .. }) | (None, _) => {}
                (Some(Claim::Appended { copy: first }), _) => {
                    return Err(conflict(first, String::from("appended producers")));
                }
            }
            if let AppliedChange::LinkRemoved { slot, .. } = &entry.write {
                refuse_unpaired_release(copy, &bare.deployments, &entry.instance, slot)?;
            }
            let instance = instance_named_mut(&mut flat.deployments, &entry.instance)
                .expect("a copy writes only instances of the stack it composed over");
            let origin = format!("copy `{}`", copy.name);
            apply_write(instance, &entry.write, &origin)?;
            claims.insert(
                key,
                match &entry.write {
                    AppliedChange::LinkAdded { .. } => Claim::Appended {
                        copy: copy.name.clone(),
                    },
                    write => Claim::Value {
                        copy: copy.name.clone(),
                        rendered: write.written(),
                    },
                },
            );
        }
        add_copy(&mut flat, copy)?;
    }
    validate_flat(&flat)
}

/// Writes one field of a stack instance the way a copy needs it.
fn apply_write(
    instance: &mut DeploymentInstance,
    write: &AppliedChange,
    origin: &str,
) -> Result<(), CompositionError> {
    match write {
        AppliedChange::Argument { key, new, .. } => {
            instance.arguments.insert(key.clone(), new.clone());
        }
        AppliedChange::LinkSet { slot, new, .. } => {
            instance.links.insert(slot.clone(), new.clone());
        }
        AppliedChange::LinkRemoved { slot, .. } => {
            instance.links.remove(slot);
        }
        AppliedChange::LinkAdded { slot, target } => {
            let bound = append_links(
                instance,
                slot,
                std::slice::from_ref(target),
                instance.instance_id.as_str(),
                origin,
            )?;
            instance
                .links
                .insert(slot.clone(), LinkValue::Bound(Selection::Array(bound)));
        }
        AppliedChange::Clock { new, .. } => {
            instance.framework.clock = Some(new.clone());
        }
        AppliedChange::DaemonScope {
            daemon_target, new, ..
        } => {
            instance
                .daemon_scopes
                .insert(daemon_target.clone(), new.clone());
        }
        AppliedChange::Restart { new, .. } => {
            instance.framework.restart = Some(*new);
        }
        AppliedChange::EnvFromLaunch { new, .. } => {
            instance.env_from_launch = new.clone();
        }
        AppliedChange::TopicRates { new, .. } => {
            instance.framework.topic_rates = Some(new.clone());
        }
    }
    Ok(())
}

/// The running stack with one more copy: every field the copy writes on
/// a stack instance already holds that value, except a slot `bare`, the
/// stack the launch composed, declares vacant, which the copy releases to
/// pair into it, and a set slot the copy's own instances join.
pub(super) fn attach(
    existing: &PeppyLauncher,
    bare: &Expanded,
    copy: &ComposedCopy,
) -> Result<PeppyLauncher, CompositionError> {
    let mut flat = existing.clone();
    for entry in &copy.stack_writes {
        let refusal = |changes: String| CompositionError::JoinChangesExisting {
            name: copy.name.to_string(),
            instance: entry.instance.clone(),
            changes,
        };
        let Some(running) = instance_named_mut(&mut flat.deployments, &entry.instance) else {
            return Err(refusal(String::from("the instance is not running")));
        };
        let field = entry.write.field();
        match &entry.write {
            AppliedChange::Argument {
                key, new: value, ..
            } => {
                let old = running.arguments.get(key);
                if old != Some(value) {
                    return Err(refusal(format!(
                        "{field}: {}",
                        render_argument_change(old, value)
                    )));
                }
            }
            AppliedChange::LinkSet {
                slot, new: value, ..
            } => {
                let old = running.links.get(slot);
                if old != Some(value) {
                    return Err(refusal(match old {
                        Some(LinkValue::Vacant(_)) => format!(
                            "{field} is vacant; pair into it from the copy's own instance \
                             `links` and release it with `unset_links`"
                        ),
                        _ => format!("{field}: {} -> {}", render_option(old), render(value)),
                    }));
                }
            }
            AppliedChange::LinkRemoved { slot, .. } => {
                refuse_unpaired_release(copy, &bare.deployments, &entry.instance, slot)?;
                match running.links.get(slot) {
                    None => {}
                    Some(LinkValue::Vacant(_)) => {
                        running.links.remove(slot);
                    }
                    Some(bound) => {
                        return Err(refusal(format!("{field}: {} -> (absent)", render(bound))));
                    }
                }
            }
            AppliedChange::LinkAdded { slot, target } => {
                if !copy.owns_target(target) {
                    return Err(CompositionError::JoinAddsStackMember {
                        name: copy.name.to_string(),
                        instance: entry.instance.clone(),
                        slot: slot.clone(),
                        target: Box::new(target.clone()),
                    });
                }
                apply_write(running, &entry.write, &format!("copy `{}`", copy.name))?;
            }
            AppliedChange::Clock { new, .. } => {
                let old = running.framework.clock.as_ref();
                if old != Some(new) {
                    return Err(refusal(format!(
                        "{field}: {}",
                        transition(old.map(Name::to_string), new.as_ref())
                    )));
                }
            }
            AppliedChange::Restart { new, .. } => {
                let old = running.framework.restart;
                if old != Some(*new) {
                    return Err(refusal(format!(
                        "{field}: {}",
                        transition(
                            old.as_ref()
                                .map(config::node::RestartDeclaration::launcher_spelling),
                            &new.launcher_spelling()
                        )
                    )));
                }
            }
            AppliedChange::EnvFromLaunch { new, .. } => {
                let old = &running.env_from_launch;
                if old != new {
                    return Err(refusal(format!(
                        "{field}: {} -> {}",
                        render(old),
                        render(new)
                    )));
                }
            }
            // An instance with no list and one with an empty list both
            // state no rate, so a copy that writes either on the other
            // changes nothing.
            AppliedChange::TopicRates { new, .. } => {
                let old = running.framework.topic_rates.as_ref();
                let states_the_same = match old {
                    Some(old) => old == new,
                    None => new.is_empty(),
                };
                if !states_the_same {
                    return Err(refusal(format!(
                        "{field}: {} -> {}",
                        render_option(old),
                        render(new)
                    )));
                }
            }
            // A copy's composition that sets a scope is refused before it
            // writes anything (`refuse_daemon_scopes`), so a composed copy
            // carries none: the arm holds the copy to what runs, as every
            // value write is.
            AppliedChange::DaemonScope {
                daemon_target, new, ..
            } => {
                let old = running.daemon_scopes.get(daemon_target);
                if old != Some(new) {
                    return Err(refusal(format!(
                        "{field}: {} -> {}",
                        render_option(old),
                        render(new)
                    )));
                }
            }
        }
    }
    add_copy(&mut flat, copy)?;
    validate_flat(&flat)
}

/// The applied changes with each `old` read off the running stack, for a
/// join's report: the copy composes over the bare stack and joins what
/// runs. A release of a slot the running instance no longer has wrote
/// nothing and is left out.
pub(super) fn against_running(
    existing: &PeppyLauncher,
    applied: Vec<AppliedAdjustment>,
) -> Vec<AppliedAdjustment> {
    applied
        .into_iter()
        .filter_map(|mut entry| {
            let running = existing
                .deployments
                .iter()
                .flat_map(|deployment| &deployment.instances)
                .find(|instance| instance.instance_id.as_str() == entry.target);
            let Some(running) = running else {
                return Some(entry);
            };
            match &mut entry.change {
                AppliedChange::Argument { key, old, .. } => {
                    *old = running.arguments.get(key).cloned();
                }
                AppliedChange::LinkSet { slot, old, .. } => {
                    *old = running.links.get(slot).cloned();
                }
                AppliedChange::LinkRemoved { slot, old } => match running.links.get(slot) {
                    Some(value) => *old = value.clone(),
                    None => return None,
                },
                AppliedChange::Clock { old, .. } => {
                    old.clone_from(&running.framework.clock);
                }
                AppliedChange::DaemonScope {
                    daemon_target, old, ..
                } => {
                    *old = running.daemon_scopes.get(daemon_target).cloned();
                }
                AppliedChange::Restart { old, .. } => {
                    *old = running.framework.restart;
                }
                AppliedChange::EnvFromLaunch { old, .. } => {
                    *old = running.env_from_launch.clone();
                }
                AppliedChange::TopicRates { old, .. } => {
                    old.clone_from(&running.framework.topic_rates);
                }
                AppliedChange::LinkAdded { .. } => {}
            }
            Some(entry)
        })
        .collect()
}

/// Writes back the vacancies the stack declares, except on the slots the
/// copies that remain have released.
///
/// Releasing a vacancy is the one write that changes a stack instance
/// ([`attach`] verifies every other write against what already runs), so a
/// copy's instances leaving is undone by taking the slot's value from the
/// stack the launch composed: the same reason a bare stack boots with, which
/// [`super::super::pairings`] reads as the slot's cover. A slot another copy
/// released stays as that copy needs it.
fn restore_vacancies(
    remaining: &mut PeppyLauncher,
    bare: &PeppyLauncher,
    released: &HashSet<(String, String)>,
) {
    let vacancies: Vec<(String, String, LinkValue)> = bare
        .deployments
        .iter()
        .flat_map(|deployment| &deployment.instances)
        .flat_map(|instance| {
            instance.links.iter().filter_map(|(slot, value)| {
                value.vacancy()?;
                Some((
                    instance.instance_id.to_string(),
                    slot.clone(),
                    value.clone(),
                ))
            })
        })
        .filter(|(instance, slot, _)| !released.contains(&(instance.clone(), slot.clone())))
        .collect();
    for (instance, slot, value) in vacancies {
        if let Some(running) = instance_named_mut(&mut remaining.deployments, &instance) {
            running.links.entry(slot).or_insert(value);
        }
    }
}

/// The stack slots a composed copy releases to pair into them itself.
pub(super) fn released_vacancies(copy: &ComposedCopy) -> impl Iterator<Item = (String, String)> {
    copy.stack_writes
        .iter()
        .filter_map(|entry| match &entry.write {
            AppliedChange::LinkRemoved { slot, .. } => Some((entry.instance.clone(), slot.clone())),
            _ => None,
        })
}

/// Refuses the release of `slot` on the stack instance `instance` by
/// `copy` when `stack`, the stack the launch composed, declares the slot
/// vacant and no instance of the copy pairs into it: each copy releases a
/// vacancy to pair into it, whether the file lists it or a join adds it,
/// and whatever the copies before it released.
fn refuse_unpaired_release(
    copy: &ComposedCopy,
    stack: &[Deployment],
    instance: &str,
    slot: &str,
) -> Result<(), CompositionError> {
    let declared_vacant = stack
        .iter()
        .flat_map(|deployment| &deployment.instances)
        .find(|declared| declared.instance_id.as_str() == instance)
        .and_then(|declared| declared.links.get(slot))
        .is_some_and(|value| value.vacancy().is_some());
    if declared_vacant && !pairs_into(copy, instance, slot) {
        return Err(CompositionError::CopyReleasesUnpairedVacancy {
            name: copy.name.to_string(),
            instance: instance.to_owned(),
            slot: slot.to_owned(),
        });
    }
    Ok(())
}

/// Whether one of the copy's instances links into `slot` of `instance`,
/// by `instance/slot` or by the instance alone.
fn pairs_into(copy: &ComposedCopy, instance: &str, slot: &str) -> bool {
    copy.deployments
        .iter()
        .flat_map(|deployment| &deployment.instances)
        .flat_map(|owned| owned.links.values())
        .filter_map(LinkValue::selection)
        .flat_map(Selection::targets)
        .any(|target| {
            target.instance_id.as_str() == instance
                && target
                    .endpoint
                    .as_ref()
                    .is_none_or(|named| named.slot().as_str() == slot)
        })
}

/// The running stack without one copy: its instances, the members it added
/// to stack sets, and its placement link gone. A stack instance linking to
/// one of the copy's instances through any other link keeps the copy. A link
/// to an endpoint that a stack instance offers for the copy keeps nothing: it
/// waits for the next copy of that name.
pub(super) fn detach(
    existing: &PeppyLauncher,
    copy: &CopyRecord,
    bare: &PeppyLauncher,
    released: &HashSet<(String, String)>,
) -> Result<PeppyLauncher, CompositionError> {
    let removed: HashSet<&str> = copy.instance_ids().map(Name::as_str).collect();
    let mut remaining = existing.clone();
    for deployment in &mut remaining.deployments {
        deployment
            .instances
            .retain(|instance| !removed.contains(instance.instance_id.as_str()));
    }
    remaining
        .deployments
        .retain(|deployment| !deployment.instances.is_empty());
    remaining
        .core_nodes
        .retain(|link| link.name() != copy.name.as_str());
    for member in &copy.set_members {
        // A copy composes over the bare stack, and a removal drops only the
        // copy's own instances, so the instance a member joined is still here.
        let running = instance_named_mut(&mut remaining.deployments, member.instance_id.as_str())
            .expect("a copy's members join bare-stack instances, which a removal never drops");
        drop_member(running, member);
    }
    let mut linked: Vec<String> = Vec::new();
    for instance in remaining
        .deployments
        .iter()
        .flat_map(|deployment| &deployment.instances)
    {
        for (slot, value) in &instance.links {
            let Some(selection) = value.selection() else {
                continue;
            };
            for target in selection.targets() {
                if removed.contains(target.instance_id.as_str()) {
                    linked.push(format!("{}.{slot} -> {target}", instance.instance_id));
                }
            }
        }
    }
    if !linked.is_empty() {
        return Err(CompositionError::CopyStillLinked {
            copy: copy.name.to_string(),
            links: linked.join(", "),
        });
    }
    restore_vacancies(&mut remaining, bare, released);
    validate_flat(&remaining)
}

/// Takes one member a copy added out of the set slot it joined. Panics when
/// the slot is not bound as an array; a slot without the member is left as it
/// is.
fn drop_member(instance: &mut DeploymentInstance, member: &SetMember) {
    let Some(LinkValue::Bound(Selection::Array(targets))) = instance.links.get(&member.link_id)
    else {
        panic!(
            "`{}.links.{}` holds a member of a copy, so it holds an array",
            instance.instance_id, member.link_id
        );
    };
    let kept = LinkTargets::new(
        targets
            .as_slice()
            .iter()
            .filter(|target| **target != member.target)
            .cloned()
            .collect(),
    )
    .expect("a subset of a duplicate-free target list is duplicate-free");
    instance.links.insert(
        member.link_id.clone(),
        LinkValue::Bound(Selection::Array(kept)),
    );
}

fn add_copy(flat: &mut PeppyLauncher, copy: &ComposedCopy) -> Result<(), CompositionError> {
    let present: HashSet<String> = flat
        .deployments
        .iter()
        .flat_map(|d| &d.instances)
        .map(|instance| instance.instance_id.to_string())
        .collect();
    for owned in &copy.instances {
        if present.contains(owned.instance_id.as_str()) {
            return Err(CompositionError::PrefixedIdCollision {
                copy: copy.name.to_string(),
                id: owned.instance_id.to_string(),
            });
        }
    }
    for deployment in &copy.deployments {
        merge_deployment(&mut flat.deployments, deployment);
    }
    flat.core_nodes.extend_from_slice(&copy.core_nodes);
    Ok(())
}

/// The flat document a composition produces: the launcher's schema, the
/// deployments and links given, nothing left to select.
pub(super) fn flat_document(
    launcher: &PeppyLauncher,
    deployments: Vec<Deployment>,
    core_nodes: Vec<CoreNodeLink>,
    framework: LauncherFramework,
) -> PeppyLauncher {
    PeppyLauncher {
        peppy_schema: launcher.peppy_schema,
        description: launcher.description.clone(),
        core_nodes,
        deployments,
        option_deployments: Vec::new(),
        components: Vec::new(),
        adjustments: Vec::new(),
        constraints: Vec::new(),
        framework,
    }
}

/// The flattened document goes back through the flat launcher's own
/// validation (serialize, re-parse), so every whole-document check a
/// hand-written file gets runs on the composed result too.
pub(super) fn validate_flat(flat: &PeppyLauncher) -> Result<PeppyLauncher, CompositionError> {
    let text = json5::to_string(flat).map_err(|e| {
        CompositionError::FlatValidation(crate::error::Error::Serialize(e.to_string()))
    })?;
    Ok(super::super::parse::PeppyLauncherParser::from_content(
        &text,
    )?)
}

#[cfg(test)]
mod membership_tests {
    use super::*;

    /// A copy of `name` owning the instances its fragment wrote as
    /// `in_copy`, each minted the way composition mints it.
    fn copy(name: &str, in_copy: &[&str]) -> CopyRecord {
        let name = CopyName::new(name).unwrap();
        CopyRecord {
            instances: in_copy
                .iter()
                .map(|id| CopyInstance {
                    instance_id: instance_id_in_copy(name.as_name(), id),
                    in_copy: Name::new(*id).unwrap(),
                    own_axis: None,
                })
                .collect(),
            name,
            axis: "robot".into(),
            option: "real".into(),
            selection: UnitSelection::default(),
            set_members: Vec::new(),
        }
    }

    /// Every instance a copy minted answers that copy and the id its fragment
    /// wrote; an instance outside every copy answers none.
    #[test]
    fn each_minted_instance_answers_its_copy() {
        let membership = CopyMembership::of(&[
            copy("alpha", &["arm_inst", "leader_inst"]),
            copy("bravo", &["arm_inst"]),
        ]);
        let tag = |instance_id: &str| {
            membership
                .tag_of(instance_id)
                .map(|tag| (tag.name.as_str(), tag.instance_id.as_str()))
        };
        assert_eq!(tag("alpha_leader_inst"), Some(("alpha", "leader_inst")));
        assert_eq!(tag("bravo_arm_inst"), Some(("bravo", "arm_inst")));
        assert_eq!(tag("hub_inst"), None);
        assert_eq!(membership.copy_of("hub_inst"), None);
        assert_eq!(CopyMembership::default().copy_of("alpha_arm_inst"), None);
    }
}
