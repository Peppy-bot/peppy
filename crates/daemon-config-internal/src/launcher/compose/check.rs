//! `repo index --check`'s view of a composed launcher: every legal
//! selection of its axes, and every copy it can run, held to the same
//! checks a launch would run.

use super::super::composition::{ArgumentOverrides, ComponentAxis, CopyEntry};
use super::super::types::{CoreNodeLink, PeppyLauncher};
use super::adjustments::Routed;
use super::constraints::{
    ConstraintInPlay, ConstraintScope, constraint_satisfied, constraints_in_play, render_constraint,
};
use super::copy::{ComposedCopy, CopyRequest, attach, combine, compose_copy, copy_over_stack};
use super::error::CompositionError;
use super::expand::Expanded;
use super::load::{LoadedComposition, LoadedOption, launcher_file_label};
use super::prepared::PreparedLauncher;
use super::select::{
    CopyOrigin, PartMachines, SelectionEntry, SelectionSource, UnitSelection, check_reach,
    resolve_copy,
};
use config::runtime::CopyName;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;

/// The ceiling on the selection space [`check_composition`] enumerates.
/// Above it the bare launch and the per-axis validation run (every fragment
/// exists, parses, provides, and guards cleanly), and the skipped
/// cross-combination checks are reported as a problem: a check that skips
/// combinations must fail or it looks like it checked them all.
const COMBINATION_CEILING: usize = 16384;

/// The name a checked copy runs under, numbered past a stack that
/// declares it as a core node link or prefixes an instance id with it.
const CHECK_COPY: &str = "composition_check";

/// The checked copy's name over `bare`: the first of `composition_check`,
/// `composition_check_2`, ... that the stack neither declares as a core
/// node link nor prefixes an instance id with. `repo index --check` and the
/// trial joins of a launch's scope checks compose under it.
#[expect(
    clippy::maybe_infinite_iter,
    reason = "the stack has a finite number of ids, so a numbered name is free"
)]
pub(super) fn pick_checked_copy_name(bare: &Expanded) -> CopyName {
    let ids: Vec<&str> = bare
        .deployments
        .iter()
        .flat_map(|deployment| &deployment.instances)
        .map(|instance| instance.instance_id.as_str())
        .collect();
    (1..)
        .map(|number| match number {
            1 => CHECK_COPY.to_owned(),
            _ => format!("{CHECK_COPY}_{number}"),
        })
        .find(|name| {
            let prefix = format!("{name}_");
            !bare.core_nodes.iter().any(|link| link.name() == name)
                && !ids.iter().any(|id| id.starts_with(&prefix))
        })
        .map(|name| CopyName::new(name).expect("a plain identifier of a copy name's length"))
        .expect("the numbered names are unbounded")
}

/// Where a trial join fails: composing the copy, or attaching it to the
/// running stack.
pub(super) enum TrialRefusal {
    Composed(Box<CompositionError>),
    Joined(Box<CompositionError>),
}

/// One copy of `axis.option` named `name`, joined onto the bare stack of
/// `stack` as `peppy stack join` composes it, under `settings`: composed,
/// combined with the stack, and attached to `existing`, the stack's flat
/// document. `repo index --check` tries every own-axis selection of every
/// copy option this way, and a launch's scope checks every feature set.
/// Returns the composed copy.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a distinct input, and a struct of them only moves the list"
)]
pub(super) fn compose_trial_join(
    prepared: &PreparedLauncher,
    stack: &UnitSelection,
    existing: &PeppyLauncher,
    bare: &Expanded,
    routed: &[Routed<'_>],
    axis: &str,
    loaded: &LoadedOption,
    name: &CopyName,
    settings: &super::super::composition::CopySettings<'_>,
) -> Result<ComposedCopy, TrialRefusal> {
    let copy = compose_copy(
        prepared,
        stack,
        bare,
        CopyRequest {
            axis,
            loaded,
            name,
            with: &settings.with,
            parts: &PartMachines::new(),
            arguments: &settings.arguments,
            adjustments: &settings.adjustments,
            routed,
            origin: CopyOrigin::Join,
        },
        &bare.core_nodes,
    )
    .map_err(|error| TrialRefusal::Composed(Box::new(error)))?;
    combine(
        &prepared.launcher,
        bare,
        &existing.framework,
        std::slice::from_ref(&copy),
    )
    .map_err(|error| TrialRefusal::Composed(Box::new(error)))?;
    attach(existing, bare, &copy).map_err(|error| TrialRefusal::Joined(Box::new(error)))?;
    Ok(copy)
}

/// One option of a repeatable axis, as the check enumerates copies of it.
struct Repeatable<'a> {
    axis: &'a ComponentAxis,
    option: &'a str,
    loaded: &'a LoadedOption,
}

/// Holds a composed launcher to the same checks a launch would run, across
/// every legal selection of its axes and every copy of its repeatable
/// options: the wholesale validation `repo index --check` performs per
/// launcher. All of it is launcher-local (no node manifests, no daemon),
/// which is what lets it run on a contributor's branch: the commit that
/// adds an option whose shape contradicts an existing adjustment is the
/// commit whose check fails.
///
/// A legal selection is one the constraints admit: refused selections are
/// refused by design and are not required to compose, but the constraints
/// themselves are held to leaving a usable family behind (no dead option,
/// no dead constraint, a bare launch that still starts).
///
/// Returns the rendered problems, each prefixed with the launcher's file
/// name; an empty vec means every legal selection composes and the
/// constraints refuse only what the author could mean to refuse. An axis
/// the file leaves for the command line, a `one` axis for `--with` or a
/// `one_or_more` axis for `--join`, is judged on the selections that fill
/// it.
pub fn check_composition(launcher: &PeppyLauncher, launcher_file: &Path) -> Vec<String> {
    let label = launcher_file_label(launcher_file);
    let prepared = match PreparedLauncher::load(launcher, launcher_file) {
        Ok(prepared) => prepared,
        Err(e) => return vec![format!("{label}: {e}")],
    };
    let mut problems = check_bare_launch(&prepared, &label);
    let repeatable: Vec<Repeatable<'_>> = launcher
        .repeatable_axes()
        .flat_map(|axis| {
            prepared
                .loaded
                .options_of(&axis.name)
                .map(move |(option, loaded)| Repeatable {
                    axis,
                    option,
                    loaded,
                })
        })
        .collect();
    if let Some(problem) = above_ceiling(&prepared, &repeatable, &label) {
        problems.push(problem);
        return problems;
    }
    let mut ledger = Ledger::new(&prepared);
    let stacks = legal_stacks(&prepared, &mut ledger, &label, &mut problems);
    problems.extend(check_file_copies_over(
        &prepared,
        &stacks,
        &mut ledger,
        &label,
    ));
    let legal_copies = check_copies_over(
        &prepared,
        &repeatable,
        &stacks,
        &mut ledger,
        &label,
        &mut problems,
    );
    problems.extend(ledger.dead_constraints(&label));
    problems.extend(dead_states(
        &prepared,
        &stacks,
        &repeatable,
        &legal_copies,
        &label,
    ));
    problems
}

/// The bare launch must stay a member of the family: what the file
/// deploys, with nothing selected on top, has to compose. A `one` axis the
/// file leaves for `--with`, on the launcher or on a file copy, has no bare
/// launch, and neither has a `one_or_more` axis the file leaves for
/// `--join`; both are the author's call.
fn check_bare_launch(prepared: &PreparedLauncher, label: &str) -> Vec<String> {
    match prepared.launch(&[], &[]) {
        Ok(_)
        | Err(
            CompositionError::UnresolvedAxis { .. }
            | CompositionError::CopyAxisUnfilled { .. }
            | CompositionError::UnresolvedCopyAxis(_),
        ) => Vec::new(),
        Err(e) => vec![format!(
            "{label}: the bare launch (no `--with`) fails: {e}. A launch of what the file \
             deploys must start"
        )],
    }
}

/// Per-axis validation ran when the composition loaded; above the ceiling
/// the cross-axial combinations are what goes unchecked, and the check
/// says so.
fn above_ceiling(
    prepared: &PreparedLauncher,
    repeatable: &[Repeatable<'_>],
    label: &str,
) -> Option<String> {
    let copy_space: usize = repeatable
        .iter()
        .map(|item| copy_space_size(item.loaded))
        .fold(0usize, usize::saturating_add);
    let space = stack_space_size(&prepared.launcher, &prepared.loaded)
        .saturating_mul(copy_space.saturating_add(1));
    (space > COMBINATION_CEILING).then(|| {
        format!(
            "{label}: the selection space has {space} combinations, more than the \
             {COMBINATION_CEILING} this check enumerates, so the cross-combination checks \
             did not run (each axis was validated on its own). Split the launcher or \
             reduce its axes' options"
        )
    })
}

/// A stack selection the constraints admit, composed once for every pass
/// that checks something over it.
struct LegalStack {
    selection: UnitSelection,
    /// The flat stack and its expansion, or None when the stack does not
    /// compose: the stack pass reports that once, and the copy passes skip
    /// the stack.
    composed: Option<(PeppyLauncher, Expanded)>,
}

/// Every stack selection the constraints admit, each composed; a
/// selection that composes badly is reported and kept, since the copies
/// are checked over it as well.
fn legal_stacks(
    prepared: &PreparedLauncher,
    ledger: &mut Ledger<'_>,
    label: &str,
    problems: &mut Vec<String>,
) -> Vec<LegalStack> {
    let mut legal = Vec::new();
    for selection in enumerate_stack(&prepared.launcher, &prepared.loaded) {
        if let Err(e) = check_reach(&prepared.launcher, &prepared.loaded, &selection.entries) {
            problems.push(format!("{label} ({}): {e}", selection.echo()));
            continue;
        }
        let fragments = prepared.loaded.stack_fragments(&selection);
        let in_play = constraints_in_play(&prepared.launcher, &fragments, ConstraintScope::Stack);
        if ledger.judge(&in_play, &selection) {
            continue;
        }
        let composed = match prepared.flat_stack(&selection) {
            Ok(composed) => Some(composed),
            Err(e) => {
                problems.push(format!("{label} ({}): {e}", selection.echo()));
                None
            }
        };
        legal.push(LegalStack {
            selection,
            composed,
        });
    }
    legal
}

/// The copies the file deploys, with their settings, over every legal
/// stack: what `stack launch --with ...` composes for each selection. A
/// copy whose own constraints refuse it under a stack is refused by design
/// there, as a join of it would be, and is not required to compose; a copy
/// no admitted stack can start is a problem of its own, since what the
/// file deploys must have a way to launch.
fn check_file_copies_over(
    prepared: &PreparedLauncher,
    stacks: &[LegalStack],
    ledger: &mut Ledger<'_>,
    label: &str,
) -> Vec<String> {
    let launcher = &prepared.launcher;
    let routed = prepared.routed();
    let mut problems = Vec::new();
    // Each copy the file deploys, and whether some legal stack admits it.
    let mut admitted: BTreeMap<String, bool> = BTreeMap::new();
    for LegalStack {
        selection: stack,
        composed,
    } in stacks
    {
        let Some((flat, bare)) = composed else {
            // Reported once, by the stack pass.
            continue;
        };
        let mut taken = bare.core_nodes.clone();
        let mut copies = Vec::new();
        // A copy whose `one` axes the file leaves for launch words, once
        // per combination of options the words may name; each runs beside
        // the file's other copies.
        let mut variants: Vec<(String, ComposedCopy)> = Vec::new();
        for entry in &launcher.option_deployments {
            let loaded = prepared.loaded.option(&entry.axis, &entry.option);
            // An entry of a repeatable axis listing no copy is composed once
            // under the option's own name, since every copy of the option
            // starts from it.
            let repeatable = launcher
                .repeatable_axes()
                .any(|axis| axis.name == entry.axis);
            let launch_joined = (repeatable && entry.instances.is_empty()).then(|| CopyEntry {
                instance_id: CopyName::new(&entry.option)
                    .unwrap_or_else(|_| pick_checked_copy_name(bare)),
                with: BTreeMap::new(),
                arguments: ArgumentOverrides::default(),
                adjustments: Vec::new(),
            });
            let origin = if launch_joined.is_some() {
                CopyOrigin::LaunchJoin
            } else {
                CopyOrigin::File
            };
            for instance in entry.instances.iter().chain(launch_joined.iter()) {
                let settings = entry.settings_for(instance);
                let file_copy = if launch_joined.is_some() {
                    format!(
                        "{} + launch --join {}:{}",
                        stack.echo(),
                        entry.option,
                        instance.instance_id
                    )
                } else {
                    format!("{} + file copy `{}`", stack.echo(), instance.instance_id)
                };
                let attempts = match launch_word_completions(
                    loaded,
                    &entry.axis,
                    instance.instance_id.as_str(),
                    &settings.with,
                    origin,
                    &file_copy,
                ) {
                    Ok(attempts) => attempts,
                    Err(e) => {
                        problems.push(format!("{label} ({file_copy}): {e}"));
                        continue;
                    }
                };
                // Every variant of one copy carries the copy's name, so each
                // composes against the links taken before it.
                let filled = attempts.len() == 1;
                let taken_before = taken.clone();
                let mut links: Option<Vec<CoreNodeLink>> = None;
                let admitted_here = admitted
                    .entry(instance.instance_id.to_string())
                    .or_insert(false);
                for LaunchWordCompletion { echo, with, own } in &attempts {
                    // The copy's constraints, judged over the stack as the
                    // join path judges them: a refused selection is refused
                    // by design and composes nothing.
                    let over = copy_over_stack(launcher, stack, loaded, &entry.axis, own);
                    if ledger.judge(&over.in_play, &over.selection) {
                        continue;
                    }
                    *admitted_here = true;
                    match compose_copy(
                        prepared,
                        stack,
                        bare,
                        CopyRequest {
                            axis: &entry.axis,
                            loaded,
                            name: &instance.instance_id,
                            with,
                            parts: &PartMachines::new(),
                            arguments: &settings.arguments,
                            adjustments: &settings.adjustments,
                            routed: &routed,
                            origin: CopyOrigin::File,
                        },
                        &taken_before,
                    ) {
                        Ok(copy) => {
                            links.get_or_insert_with(|| copy.core_nodes.clone());
                            if filled {
                                copies.push(copy);
                            } else {
                                variants.push((echo.clone(), copy));
                            }
                        }
                        Err(e) => problems.push(format!("{label} ({echo}): {e}")),
                    }
                }
                taken.extend(links.into_iter().flatten());
            }
        }
        if let Err(e) = combine(launcher, bare, &flat.framework, &copies) {
            problems.push(format!("{label} ({}): {e}", stack.echo()));
        }
        for (echo, variant) in variants {
            let mut together = copies.clone();
            together.push(variant);
            if let Err(e) = combine(launcher, bare, &flat.framework, &together) {
                problems.push(format!("{label} ({echo}): {e}"));
            }
        }
    }
    for (copy, legal) in admitted {
        if !legal {
            problems.push(format!(
                "{label}: the file's copy `{copy}` is refused under every selection the \
                 `constraints` admit, so what the file deploys can never start. Loosen a \
                 constraint or change the copy's `with`"
            ));
        }
    }
    problems
}

/// One way a launch fills a file copy: the `with` map the copy composes
/// under, the copy's selection under it, and the label its problems carry.
struct LaunchWordCompletion {
    echo: String,
    with: BTreeMap<String, String>,
    own: UnitSelection,
}

/// Every `with` map under which a file copy resolves: the copy's own
/// `with` when it fills every `one` axis, else one completion per
/// combination of options of the `one` axes it leaves for launch words.
/// Every unfilled axis is expanded in turn, as a launch fills each of them
/// with a word of its own.
fn launch_word_completions(
    loaded: &LoadedOption,
    axis: &str,
    copy: &str,
    with: &BTreeMap<String, String>,
    origin: CopyOrigin,
    echo: &str,
) -> Result<Vec<LaunchWordCompletion>, CompositionError> {
    let mut completions = Vec::new();
    // Each `with` map still to resolve, with the label its problems carry.
    let mut pending = VecDeque::from([(echo.to_owned(), with.clone())]);
    while let Some((echo, with)) = pending.pop_front() {
        let unfilled = match resolve_copy(loaded, axis, copy, &with, origin) {
            Ok(own) => {
                completions.push(LaunchWordCompletion { echo, with, own });
                continue;
            }
            Err(CompositionError::UnresolvedCopyAxis(unresolved)) => unresolved.axis,
            Err(e) => return Err(e),
        };
        let options = loaded
            .axis(&unfilled)
            .into_iter()
            .flat_map(|left| left.options.keys());
        for option in options {
            let mut filled = with.clone();
            filled.insert(unfilled.clone(), option.clone());
            pending.push_back((format!("{echo} ({unfilled}={option})"), filled));
        }
    }
    Ok(completions)
}

/// Every copy every legal stack can run: as a launch of one copy, and as a
/// join onto the bare stack, each under the settings of the launcher's
/// entry for its option. A copy that writes to a stack instance, or adds a
/// stack instance to a running set, is launch-only, which the join refuses
/// by name at the time. Returns the
/// copy selections some stack admits, by option.
fn check_copies_over(
    prepared: &PreparedLauncher,
    repeatable: &[Repeatable<'_>],
    stacks: &[LegalStack],
    ledger: &mut Ledger<'_>,
    label: &str,
    problems: &mut Vec<String>,
) -> Vec<(String, UnitSelection)> {
    let launcher = &prepared.launcher;
    let routed = prepared.routed();
    let mut legal_copies: Vec<(String, UnitSelection)> = Vec::new();
    for item in repeatable {
        for copy_selection in enumerate_copy(item.loaded, &item.axis.name) {
            let mut legal_somewhere = false;
            for LegalStack {
                selection: stack,
                composed,
            } in stacks
            {
                let over = copy_over_stack(
                    launcher,
                    stack,
                    item.loaded,
                    &item.axis.name,
                    &copy_selection,
                );
                if ledger.judge(&over.in_play, &over.selection) {
                    continue;
                }
                legal_somewhere = true;
                let Some((existing, bare)) = composed else {
                    // Reported once, by the stack pass.
                    continue;
                };
                let name = pick_checked_copy_name(bare);
                let chosen = copy_selection.own_choices(&item.axis.name);
                // The copy as a join composes it: the option entry's
                // settings under the selection's own choices.
                let settings = prepared.joined_copy_settings(
                    &item.axis.name,
                    item.option,
                    &chosen,
                    &BTreeMap::new(),
                );
                // An axis the entry fills is filled in every copy of the
                // option, so no copy runs under a selection that leaves it
                // unfilled and there is nothing to compose.
                let runs_under_the_entry = settings
                    .with
                    .keys()
                    .all(|axis| copy_selection.option_of(axis).is_some());
                if !runs_under_the_entry {
                    continue;
                }
                let echo = format!(
                    "{} + copy of {}: {}",
                    stack.echo(),
                    item.option,
                    copy_selection.echo()
                );
                match compose_trial_join(
                    prepared,
                    stack,
                    existing,
                    bare,
                    &routed,
                    &item.axis.name,
                    item.loaded,
                    &name,
                    &settings,
                ) {
                    Ok(_) => {}
                    Err(TrialRefusal::Joined(e))
                        if matches!(
                            *e,
                            CompositionError::JoinChangesExisting { .. }
                                | CompositionError::JoinAddsStackMember { .. }
                        ) => {}
                    Err(TrialRefusal::Composed(e)) => {
                        problems.push(format!("{label} ({echo}): {e}"));
                    }
                    Err(TrialRefusal::Joined(e)) => {
                        problems.push(format!("{label} ({echo}, joined): {e}"));
                    }
                }
            }
            if legal_somewhere {
                legal_copies.push((item.option.to_owned(), copy_selection));
            }
        }
    }
    legal_copies
}

/// Every state of every axis must survive the constraints somewhere: an
/// option no legal selection can pick is dead weight behind a refusal,
/// and an axis that can never stay off may stay unfilled in name only.
fn dead_states(
    prepared: &PreparedLauncher,
    stacks: &[LegalStack],
    repeatable: &[Repeatable<'_>],
    legal_copies: &[(String, UnitSelection)],
    label: &str,
) -> Vec<String> {
    let launcher = &prepared.launcher;
    let mut problems = Vec::new();
    for axis in launcher.stack_axes() {
        for state in axis_state_names(axis) {
            let reachable = stacks
                .iter()
                .any(|stack| selection_holds_state(&stack.selection, &axis.name, state));
            if !reachable {
                problems.push(dead_state(label, &axis.name, state));
            }
        }
        for (option, loaded) in prepared.loaded.options_of(&axis.name) {
            for own in &loaded.axes {
                for state in axis_state_names(own) {
                    let reachable = stacks.iter().any(|stack| {
                        stack.selection.option_of(&axis.name) == Some(option.as_str())
                            && selection_holds_state(&stack.selection, &own.name, state)
                    });
                    if !reachable {
                        problems.push(dead_state(label, &own.name, state));
                    }
                }
            }
        }
    }
    for item in repeatable {
        if !legal_copies.iter().any(|(legal, _)| legal == item.option) {
            problems.push(dead_state(label, &item.axis.name, Some(item.option)));
            continue;
        }
        for own in &item.loaded.axes {
            for state in axis_state_names(own) {
                let reachable = legal_copies.iter().any(|(legal, selection)| {
                    legal == item.option && selection_holds_state(selection, &own.name, state)
                });
                if !reachable {
                    problems.push(dead_state(label, &own.name, state));
                }
            }
        }
    }
    problems
}

/// Every state of one axis by name, in a fixed order: its options in name
/// order (`options` is a sorted map), unfilled last where the cardinality
/// allows it.
fn axis_state_names(axis: &ComponentAxis) -> Vec<Option<&str>> {
    let mut states: Vec<Option<&str>> = axis
        .options
        .keys()
        .map(|option| Some(option.as_str()))
        .collect();
    if axis.cardinality.allows_empty() {
        states.push(None);
    }
    states
}

fn selection_holds_state(selection: &UnitSelection, axis: &str, state: Option<&str>) -> bool {
    match state {
        Some(option) => selection.options_on(axis).any(|value| value == option),
        None => {
            selection.entries.iter().any(|entry| entry.axis == axis)
                && selection.option_of(axis).is_none()
        }
    }
}

fn dead_state(label: &str, axis: &str, state: Option<&str>) -> String {
    match state {
        Some(option) => format!(
            "{label}: no selection may fill axis `{axis}` with `{option}`: the `constraints` \
             refuse every selection that picks it, so the option can never launch. Loosen a \
             constraint or drop the option"
        ),
        None => format!(
            "{label}: no selection may leave axis `{axis}` unfilled: the `constraints` refuse \
             every selection without it, so its cardinality is a promise nothing keeps. Make \
             the axis required or loosen a constraint"
        ),
    }
}

/// Every state of one axis as a selection entry, in the order of
/// [`axis_state_names`], so the enumeration and the dead-state report
/// agree on what the states are.
fn axis_states(axis: &ComponentAxis) -> Vec<SelectionEntry> {
    axis_state_names(axis)
        .into_iter()
        .map(|state| {
            let source = match state {
                Some(_) => SelectionSource::Explicit,
                None => SelectionSource::Unfilled,
            };
            SelectionEntry {
                axis: axis.name.clone(),
                option: state.map(str::to_owned),
                source,
            }
        })
        .collect()
}

/// Every combination of the states of `axes`, prefixed by `head`.
fn product<'a>(
    head: Vec<SelectionEntry>,
    axes: impl Iterator<Item = &'a ComponentAxis>,
) -> Vec<Vec<SelectionEntry>> {
    axes.fold(vec![head], |selections, axis| {
        let states = axis_states(axis);
        selections
            .iter()
            .flat_map(|selection| {
                states.iter().map(|state| {
                    selection
                        .iter()
                        .cloned()
                        .chain(std::iter::once(state.clone()))
                        .collect()
                })
            })
            .collect()
    })
}

/// Every selection of the stack by shape: the launcher's own axes, then
/// the axes of whichever options each combination selects.
fn enumerate_stack(launcher: &PeppyLauncher, loaded: &LoadedComposition) -> Vec<UnitSelection> {
    product(Vec::new(), launcher.stack_axes())
        .into_iter()
        .flat_map(|entries| {
            let nested: Vec<&ComponentAxis> = entries
                .iter()
                .filter_map(|entry| {
                    let option = entry.option.as_ref()?;
                    Some(loaded.option(&entry.axis, option))
                })
                .flat_map(|loaded_option| loaded_option.axes.iter())
                .collect();
            product(entries, nested.into_iter())
        })
        .map(|entries| UnitSelection { entries })
        .collect()
}

/// Every selection of one copied option's own axes.
fn enumerate_copy(loaded: &LoadedOption, parent_axis: &str) -> Vec<UnitSelection> {
    let head = vec![SelectionEntry {
        axis: parent_axis.to_owned(),
        option: Some(loaded.name.clone()),
        source: SelectionSource::Explicit,
    }];
    product(head, loaded.axes.iter())
        .into_iter()
        .map(|entries| UnitSelection { entries })
        .collect()
}

fn axis_state_count(axis: &ComponentAxis) -> usize {
    axis.options
        .len()
        .saturating_add(usize::from(axis.cardinality.allows_empty()))
}

/// The size of [`enumerate_copy`]'s result, computed before anything is
/// allocated so an oversized family is refused cheaply.
fn copy_space_size(loaded: &LoadedOption) -> usize {
    loaded
        .axes
        .iter()
        .map(axis_state_count)
        .fold(1usize, usize::saturating_mul)
}

/// The size of [`enumerate_stack`]'s result.
fn stack_space_size(launcher: &PeppyLauncher, loaded: &LoadedComposition) -> usize {
    launcher
        .stack_axes()
        .map(|axis| {
            axis.options
                .keys()
                .map(|option| copy_space_size(loaded.option(&axis.name, option)))
                .fold(0usize, usize::saturating_add)
                .saturating_add(usize::from(axis.cardinality.allows_empty()))
        })
        .fold(1usize, usize::saturating_mul)
}

/// Which constraints refused something, and which never do. A constraint is
/// identified by the document declaring it and its position there; a
/// fragment file shared by several options is one document.
struct Ledger<'a> {
    /// Every constraint of the launcher and of every fragment, each once.
    constraints: Vec<ConstraintInPlay<'a>>,
    /// The ledger position of each constraint's key.
    positions: HashMap<(Option<usize>, usize), usize>,
    refused: Vec<usize>,
    /// For each constraint, the first constraint seen refusing a selection
    /// it also speaks about: itself when it is the first violation, an
    /// earlier one when something in front of it refuses that selection
    /// first. A constraint that refuses nothing while this names an earlier
    /// constraint is dead because that constraint shadows it; None means no
    /// selection ever spoke about it at all.
    first_refuser: Vec<Option<usize>>,
}

impl<'a> Ledger<'a> {
    fn new(prepared: &'a PreparedLauncher) -> Self {
        let mut constraints: Vec<ConstraintInPlay<'a>> = Vec::new();
        let mut positions: HashMap<(Option<usize>, usize), usize> = HashMap::new();
        for (position, constraint) in prepared.launcher.constraints.iter().enumerate() {
            let in_play = ConstraintInPlay::of_launcher(position, constraint);
            positions.insert(in_play.key, constraints.len());
            constraints.push(in_play);
        }
        for axis in &prepared.launcher.components {
            for (_, loaded) in prepared.loaded.options_of(&axis.name) {
                for fragment in loaded.all_fragments() {
                    for (position, constraint) in fragment.body.constraints.iter().enumerate() {
                        let in_play = ConstraintInPlay::of_fragment(fragment, position, constraint);
                        positions.entry(in_play.key).or_insert_with(|| {
                            constraints.push(in_play);
                            constraints.len() - 1
                        });
                    }
                }
            }
        }
        let count = constraints.len();
        Self {
            constraints,
            positions,
            refused: vec![0; count],
            first_refuser: vec![None; count],
        }
    }

    /// Records who refuses `selection`, if anyone. Returns whether it was
    /// refused.
    fn judge(&mut self, in_play: &[ConstraintInPlay<'_>], selection: &UnitSelection) -> bool {
        let violated: Vec<usize> = in_play
            .iter()
            .map(|constraint| self.positions[&constraint.key])
            .filter(|index| !constraint_satisfied(selection, self.constraints[*index].constraint))
            .collect();
        let Some(&first) = violated.first() else {
            return false;
        };
        self.refused[first] += 1;
        for index in violated {
            self.first_refuser[index].get_or_insert(first);
        }
        true
    }

    /// A constraint that refuses nothing is dead: every selection it speaks
    /// about already satisfies it, or an earlier constraint refuses those
    /// selections first. Either way its reason is never read, and a dead
    /// rule reads as protection it does not give.
    fn dead_constraints(&self, label: &str) -> Vec<String> {
        self.refused
            .iter()
            .enumerate()
            .filter(|(_, refused)| **refused == 0)
            .map(|(index, _)| {
                let why = match self.first_refuser[index].filter(|first| *first != index) {
                    Some(first) => format!(
                        "the selections it would refuse are already refused by earlier \
                         constraints ({} refuses them first)",
                        render_constraint(self.constraints[first])
                    ),
                    None => String::from(
                        "it is already guaranteed by the axes or by an earlier constraint",
                    ),
                };
                format!(
                    "{label}: constraint `{}` refuses no selection: {why}. Tighten it or drop it",
                    render_constraint(self.constraints[index]),
                )
            })
            .collect()
    }
}
