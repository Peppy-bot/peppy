//! Everything composition can refuse: bad `--with` words, copies that
//! select what their option does not declare, unreadable or unsafe fragment
//! paths, options that do not provide what their axis promises, adjustments
//! whose guard or target is out of reach, and joins that would change what
//! already runs.
//!
//! The selection refusals are launch refusals (the words and the copies are
//! caller input); the rest surface wherever the launcher or its fragments
//! are read, which for `repo index --check` is authoring time and for a
//! launch is before anything is pinned or started.

use thiserror::Error;

use super::super::types::EACH_TARGET_ONCE;
use super::select::WrittenWord;
use core_node_api::encoding::{LaunchWord, OptionChoice};

/// Payload for [`CompositionError::AdjustmentTargetAmbiguous`], boxed past
/// the `clippy::result_large_err` threshold as [`ClockDomainConflict`] and
/// [`UnresolvedCopyAxis`] are.
#[derive(Debug, Error)]
#[error(
    "adjustment on `{target}` in {origin} names an instance that option `{stack}` runs \
     in the stack and option `{copy_axis}.{copy_option}` runs as copies; write it under \
     option `{stack}` for the stack's instance{keeping}, or guard it `when: {{ {copy_axis}: \
     \"{copy_option}\" }}` for each copy's"
)]
pub struct AdjustmentTargetAmbiguous {
    pub target: String,
    pub origin: String,
    /// The option that fills once, as `axis.option`.
    pub stack: String,
    /// The guard that keeps the entry's own option's condition once it moves
    /// under `stack`, as `, guarded ... now`; empty for a top-level entry.
    pub keeping: String,
    pub copy_axis: String,
    pub copy_option: String,
}

/// Payload for [`CompositionError::CopyAdjustmentTargetUndefined`], boxed
/// past the `clippy::result_large_err` threshold as
/// [`AdjustmentTargetAmbiguous`] is.
#[derive(Debug, Error)]
#[error(
    "adjustment on `{target}` in {origin} runs in copies of `{copy_axis}` under {named}, \
     which define no `{target}`; {in_reach}{defining}"
)]
pub struct CopyAdjustmentTargetUndefined {
    pub target: String,
    pub origin: String,
    pub copy_axis: String,
    /// The options of `copy_axis` the entry runs under, quoted.
    pub named: String,
    pub in_reach: String,
    /// The guard reaching an option of `copy_axis` that defines the target,
    /// as `, or guard it ...`, or `; guard it ...` when nothing is in reach;
    /// empty when none does.
    pub defining: String,
}

/// Where a copy and its parts run, as the refusals of a placement written
/// in a launcher file or a fragment say it.
pub(crate) const COPY_PLACEMENT: &str = "a copy runs where it is named (`--join \
     OPTION:NAME@CORE_NODE` on `peppy stack launch`, `peppy stack join OPTION:NAME@CORE_NODE`, \
     or `--place NAME@CORE_NODE` for a copy the launcher file lists), and a part of it where \
     the word that selects it says (`--with NAME.option@CORE_NODE` on `peppy stack launch`, \
     `--with option@CORE_NODE` on `peppy stack join`)";

#[derive(Debug, Error)]
pub enum CompositionError {
    #[error(
        "`--with` was given but this launcher declares no `components`; it is a flat stack with \
         nothing to select"
    )]
    WithOnFlatLauncher,

    #[error("`--with {word}` names no axis or option in reach of this launch.{menu}")]
    UnknownSelection { word: OptionChoice, menu: String },

    #[error(
        "`--with {word}` matches an option of more than one axis ({axes}); say which you mean \
         with the `axis=option` form"
    )]
    AmbiguousSelection {
        word: Box<WrittenWord>,
        axes: String,
    },

    #[error(transparent)]
    ClockDomainConflict(Box<ClockDomainConflict>),

    #[error(
        "axis `{axis}` is selected twice with different options (`{first}`, `{second}`); an axis \
         takes one option, never two"
    )]
    ConflictingSelection {
        axis: String,
        first: Box<WrittenWord>,
        second: Box<WrittenWord>,
    },

    #[error(
        "the words `{first}` and `{second}` place axis `{axis}` of copy `{copy}` twice; write \
         one machine (`self` and the coordinator's name are two spellings of one machine)"
    )]
    PartPlacedTwice {
        copy: String,
        axis: String,
        first: Box<WrittenWord>,
        second: Box<WrittenWord>,
    },

    #[error(
        "`--with {word}` places a part of copy `{copy}` on `{machine}`, but option `{option}` of \
         axis `{axis}` brings no instance; drop `@{machine}`"
    )]
    PlacedPartBringsNothing {
        copy: String,
        word: Box<WrittenWord>,
        axis: String,
        option: String,
        machine: String,
    },

    #[error(
        "axis `{axis}`{origin} has cardinality `one` and nothing selects it; deploy one of its \
         options in `deployments` as `{{ {axis}: \"<option>\" }}`, or pass `--with <option>`. \
         Its options: {options}"
    )]
    UnresolvedAxis {
        axis: String,
        /// Empty for a launcher axis, ` of <option>` for a fragment's own.
        origin: String,
        options: String,
    },

    #[error(transparent)]
    UnresolvedCopyAxis(Box<UnresolvedCopyAxis>),

    #[error(
        "`--with {word}` selects axis `{axis}`, which runs as named copies; list them under \
         `deployments` as `{{ {axis}: \"{option}\", instances: [{{ instance_id: \"NAME\" }}] }}`, \
         or add one to the running stack with `peppy stack join {option}:NAME`"
    )]
    RepeatableAxisAtLaunch {
        word: OptionChoice,
        axis: String,
        option: String,
    },

    #[error(
        "`--with {word}` selects axis `{axis}` of the copies of `{parent}`; select it per copy \
         with `with: {{ {axis}: \"{option}\" }}` under `deployments`, or on `peppy stack join \
         {parent}:NAME --with {option}`"
    )]
    CopyAxisAtLaunch {
        word: Box<OptionChoice>,
        axis: String,
        parent: String,
        option: String,
    },

    #[error(
        "axis `{axis}` is declared by both {first} and {second}, which run together; give one \
         of them another name"
    )]
    AxisInReachTwice {
        axis: String,
        first: String,
        second: String,
    },

    #[error(
        "copy `{copy}` of `{option}` selects axis `{axis}`, which `{option}` does not declare. \
         Its axes: {axes}"
    )]
    CopySelectsUnknownAxis {
        copy: String,
        option: String,
        axis: String,
        axes: String,
    },

    #[error(
        "copy `{copy}` selects `{selection}`, which that axis of `{option}` does not declare. \
         Its options: {options}"
    )]
    CopySelectsUnknownOption {
        copy: String,
        option: String,
        /// `axis: option`, as the copy wrote it.
        selection: String,
        options: String,
    },

    #[error(
        "this launcher declares no axis that runs as copies (`zero_or_more` or `one_or_more`), \
         so its stack takes no copy, from `stack join` or from `--join OPTION:NAME`"
    )]
    NoRepeatableAxis,

    #[error(
        "`{option}` is not an option of an axis this launcher runs as copies; the copies it can \
         add:{menu}"
    )]
    JoinUnknownOption { option: String, menu: String },

    #[error(
        "copy `{copy}` of `{option}` starts no node; an option that runs as copies deploys at \
         least one"
    )]
    CopyStartsNothing { copy: String, option: String },

    #[error(
        "`{target}.{argument}` is overridden twice; pass one --set-arguments value per argument"
    )]
    DuplicateArgumentOverride { target: String, argument: String },

    #[error("`{target}` is not an instance of copy `{copy}`; override one of {available}")]
    ArgumentTargetAbsent {
        copy: String,
        target: String,
        available: String,
    },

    #[error(
        "joining `{name}` would change `{instance}`, which already runs: {changes}. Select \
         options compatible with the running stack, or reset and launch the complete \
         configuration"
    )]
    JoinChangesExisting {
        name: String,
        instance: String,
        changes: String,
    },

    #[error(
        "copies `{first}` and `{second}` write `{target}` differently ({difference}). Copies \
         that share a stack instance must agree on it"
    )]
    CopiesConflict {
        first: String,
        second: String,
        /// `instance.arguments.key` or `instance.links.slot`.
        target: String,
        /// `alpha writes "v1", bravo writes "v2"`.
        difference: String,
    },

    #[error(
        "copy `{copy}` cannot be removed while the stack links to it ({links}); remove the copy \
         holding the link first, or relaunch without `{copy}`"
    )]
    CopyStillLinked { copy: String, links: String },

    #[error(
        "copy `{copy}` is of `{option}` on axis `{axis}`, which this launcher does not run as \
         copies; remove it through the launcher that started it"
    )]
    CopyOfAnotherLauncher {
        copy: String,
        axis: String,
        option: String,
    },

    #[error(
        "copy `{copy}` is the last one on axis `{axis}`, which has cardinality `one_or_more`; \
         join its replacement first with `peppy stack join {option}:NAME` and then remove \
         `{copy}`, or take the stack down with `peppy stack reset`"
    )]
    CopyAxisEmptied {
        copy: String,
        axis: String,
        option: String,
    },

    #[error(
        "axis `{axis}` has cardinality `one_or_more`, and this launch deploys or joins no copy \
         of it; deploy one in `deployments` (`{{ {axis}: \"{option}\", instances: [{{ \
         instance_id: \"alpha\" }}] }}`) or name one on the command line with `--join \
         {option}:alpha`, choosing from:{menu}"
    )]
    CopyAxisUnfilled {
        axis: String,
        option: String,
        menu: String,
    },

    #[error(
        "constraint in {origin} names axis `{axis}`, which runs as copies; write it in the \
         launcher's `constraints`, or in a fragment of a `{axis}` option"
    )]
    ConstraintOnCopyAxis { origin: String, axis: String },

    #[error(
        "the launcher's `constraints` entry {position} names copy axes {axes}; a copy fills one \
         axis, so a constraint names one copy axis"
    )]
    ConstraintSpansCopyAxes { position: usize, axes: String },

    #[error(
        "adjustment on `{target}` in {origin} names copy axes {axes} through the option it \
         sits under or its guard; a copy fills one axis, so name one"
    )]
    AdjustmentSpansCopyAxes {
        target: String,
        origin: String,
        axes: String,
    },

    #[error(transparent)]
    AdjustmentTargetAmbiguous(Box<AdjustmentTargetAmbiguous>),

    #[error(
        "adjustment on `{target}` in {origin} runs in each copy of `{copy_axis}` and is \
         guarded on `{axis}`, an axis a copy's selection does not hold; guard it on the \
         launcher's axes, or write it under the option of `{copy_axis}` it is for"
    )]
    CopyAdjustmentReadsOptionAxis {
        target: String,
        origin: String,
        copy_axis: String,
        axis: String,
    },

    #[error(transparent)]
    CopyAdjustmentTargetUndefined(Box<CopyAdjustmentTargetUndefined>),

    #[error(
        "copy `{name}` releases the vacant slot `{instance}.links.{slot}` and pairs nothing into \
         it; link into it as `{instance}/{slot}` from the copy's own instance `links`"
    )]
    CopyReleasesUnpairedVacancy {
        name: String,
        instance: String,
        slot: String,
    },

    #[error(
        "joining `{name}` would add `{target}` to `{instance}.links.{slot}`, and `{target}` is \
         not one of `{name}`'s instances; a join adds only its own. In the option's `add_links` \
         name an id the option's fragments deploy (the join mints it as `{name}_<id>`), or list \
         `{name}` under the option's `instances` in the launcher, then `peppy stack reset` and \
         `peppy stack launch`"
    )]
    JoinAddsStackMember {
        name: String,
        instance: String,
        slot: String,
        target: String,
    },

    #[error(
        "core node link `{name}` is required in {required} and optional in {optional}. Declare it the same way in both documents"
    )]
    CoreNodeLinkConflict {
        name: String,
        required: String,
        optional: String,
    },

    #[error(
        "{origin} declares `core_nodes`, which a copy of `{axis}` cannot use; {COPY_PLACEMENT}"
    )]
    CopyFragmentCoreNodes { origin: String, axis: String },

    #[error(
        "{origin} declares clock domain `{domain}`, which copy `{copy}` cannot declare; a copy \
         mints its instance ids under its own name, and a domain names one publisher for the \
         whole launch. Declare `{domain}` in the launcher's `framework.clocks`, and bind the \
         copy's instances to it with `framework: {{ clock: \"{domain}\" }}`"
    )]
    CopyFragmentDeclaresClock {
        origin: String,
        copy: String,
        domain: String,
    },

    #[error(
        "copy `{copy}` of option `{option}` sets the scope of daemon target `{daemon_target}` on \
         instance `{instance}` ({origin}); the adjustments of a copy set no scope. Give the scope \
         of a stack instance in the launcher's top-level `adjustments`, in an option of an axis \
         that does not run as copies, or in the instance's own `daemon_scopes`, and the scope of \
         an instance of a copy in its own `daemon_scopes`, where its option deploys it"
    )]
    CopySetsDaemonScope {
        copy: String,
        option: String,
        instance: String,
        daemon_target: String,
        origin: String,
    },

    /// Instances that take a variable from the launch and also give it a
    /// value in their `env_vars`, after the adjustments, each with what
    /// wrote its `env_from_launch`.
    #[error("{0}")]
    VariablesGivenTwoValues(super::super::launch_variables::VariablesGivenTwoValues),

    /// A variable of a set of two variables or more of an `any_of` that
    /// another `env_from_launch` or `set_env_from_launch` of the launcher
    /// names in a list, or in another set.
    #[error("{0}")]
    VariableOutsideItsSet(Box<super::super::launch_variables::VariableOutsideItsSet>),

    #[error(
        "{origin} writes `framework.restart` at its root, which only the launcher's own root \
         takes; write `framework: {{ restart: ... }}` on its instance entries, or move it to the \
         launcher root"
    )]
    FragmentDeclaresRestart { origin: String },

    #[error(
        "`--with {word}` names no option of axis `{axis}`, which runs as copies; add one with \
         `peppy stack join OPTION:NAME`, choosing from:{menu}"
    )]
    RepeatableAxisUnknownOption {
        word: OptionChoice,
        axis: String,
        menu: String,
    },

    #[error("`--with {word}` names no option of the axes `{option}` declares.{menu}")]
    UnknownCopySelection {
        word: Box<WrittenWord>,
        option: String,
        menu: String,
    },

    #[error("`--with {word}` names copy `{copy}`, which the launch does not start; {copies}")]
    ScopedSelectionUnknownCopy {
        word: Box<LaunchWord>,
        copy: String,
        /// The launch's copies and where a copy comes from.
        copies: String,
    },

    #[error(
        "a guard in {origin} names axis `{axis}`, which runs as copies; a copy's adjustments \
         are guarded on the launcher's other axes and the copy's own"
    )]
    CopyAdjustmentOnCopyAxis { origin: String, axis: String },

    #[error("{detail}")]
    AdjustmentGuard { detail: String },

    #[error(
        "a write in {origin} targets `{target}`, which is not an instance of the copy \
         ({available}); a write to a stack instance belongs in the launcher's `adjustments`, \
         at the top level or under the option"
    )]
    CopyAdjustmentTarget {
        origin: String,
        target: String,
        available: String,
    },

    #[error(
        "copy `{copy}` mints `{id}`, an instance id the stack already runs; choose another name"
    )]
    PrefixedIdCollision { copy: String, id: String },

    #[error(
        "copy `{copy}` prefixes the link targets of `{instance}` onto one another: {reason}; \
         choose another name"
    )]
    PrefixedLinksCollide {
        copy: String,
        instance: String,
        reason: String,
    },

    #[error(
        "`{name}` is already a core node link, declared by the launcher or by a copy on the \
         stack; choose another name"
    )]
    NameIsCoreNodeLink { name: String },

    #[error(
        "instance `{instance}` of copy `{copy}` declares `core_node: {core_node}`, so drop it; \
         {COPY_PLACEMENT}"
    )]
    CopyInstancePlaced {
        copy: String,
        instance: String,
        core_node: String,
    },

    #[error(
        "the fragments of `{option}` define `{id}`, which the stack also defines; a copy's \
         instances are minted under its name, so give one of them another id"
    )]
    CopyReusesStackId { option: String, id: String },

    #[error(
        "{condition} requires {alternatives}, which this selection ({selection}) does not \
         satisfy. {reason}"
    )]
    ConstraintUnsatisfied {
        /// `selecting axis=option ...`, or the document, for an
        /// unconditional constraint: the offending choice leads the message.
        condition: String,
        /// The rendered `requires` alternatives.
        alternatives: String,
        /// The full resolved selection: the axes the operator did not name
        /// are usually the fix.
        selection: String,
        /// The author's `reason`, verbatim.
        reason: String,
    },

    #[error("{condition} forbids {matched}, which this selection ({selection}) has. {reason}")]
    ConstraintForbidden {
        condition: String,
        matched: String,
        selection: String,
        reason: String,
    },

    #[error(
        "fragment path `{path}` in {origin} is not usable: {reason}. A fragment path is \
         relative to the declaring document's directory and must stay inside its repository \
         root (or that directory for a standalone launcher); use a fragment inside that \
         repository"
    )]
    FragmentPath {
        path: String,
        origin: String,
        reason: String,
    },

    #[error("the launcher's directory cannot be used: {reason}")]
    LauncherDirectory { reason: String },

    #[error("fragment `{path}` referenced by {origin} cannot be read: {detail}")]
    FragmentUnreadable {
        path: String,
        origin: String,
        detail: String,
    },

    #[error("fragment `{path}` referenced by {origin} does not parse: {detail}")]
    FragmentInvalid {
        path: String,
        origin: String,
        detail: String,
    },

    #[error("fragment `{path}` of {origin}: {detail}")]
    FragmentReferencesUnknownAxis {
        path: String,
        origin: String,
        detail: String,
    },

    #[error(
        "fragment `{path}` referenced by {origin} declares `components`; a fragment two levels \
         below the launcher declares none"
    )]
    NestedComponents { path: String, origin: String },

    #[error(
        "option `{option}` declares axis `{axis}` in both {first} and {second}; an option's \
         fragments declare each axis once"
    )]
    AxisDeclaredTwice {
        option: String,
        axis: String,
        first: String,
        second: String,
    },

    #[error(
        "option `{option}` deploys axis `{axis}` in both {first} and {second}; an option's \
         fragments deploy each axis once"
    )]
    AxisDeployedTwice {
        option: String,
        axis: String,
        first: String,
        second: String,
    },

    #[error(
        "option `{option}` of axis `{axis}` does not define `{id}`, which the axis's `provides` \
         promises; every option defines the axis's interface ids"
    )]
    ProvidesUnmet {
        axis: String,
        option: String,
        id: String,
    },

    #[error(
        "adjustment on `{target}` in {origin} names a target nothing in its reach defines; \
         {in_reach}"
    )]
    TargetDefinedNowhere {
        target: String,
        origin: String,
        in_reach: String,
    },

    #[error(
        "adjustment on `{target}` in {origin} is guarded on axis `{axis}`, which runs as \
         copies; a fragment's guard names the stack's axes, and the writes a copy needs \
         belong in the launcher's `adjustments` under its option"
    )]
    GuardOnCopyAxis {
        target: String,
        origin: String,
        axis: String,
    },

    #[error(
        "instance `{id}` is defined by both {first} and {second}; each instance id belongs to \
         one origin"
    )]
    DuplicateInstanceId {
        id: String,
        first: String,
        second: String,
    },

    #[error(
        "adjustment in {origin} cannot append to slot `{slot}` on `{target}`: the slot holds \
         {holds}, and `add_links` appends only to a slot bound as an array. Bind `{slot}` as an \
         array in the launcher, or, where its node declares it `one` or `zero_or_one`, declare \
         it `one_or_more` or `zero_or_more` in the node's `depends_on` and run `peppy node sync`"
    )]
    AddLinksOnNonArray {
        origin: String,
        target: String,
        slot: String,
        holds: &'static str,
    },

    #[error(
        "adjustment in {origin} adds `{added}` to slot `{slot}` on `{target}`, which already \
         lists it: {}",
        EACH_TARGET_ONCE
    )]
    AddLinksDuplicateTarget {
        origin: String,
        target: String,
        slot: String,
        added: String,
    },

    #[error("the flattened launcher does not validate: {0}")]
    FlatValidation(#[from] crate::error::Error),
}

/// Payload for [`CompositionError::ClockDomainConflict`]. Boxed in the
/// variant so its five `String` fields do not inflate `CompositionError`
/// past the `clippy::result_large_err` threshold.
#[derive(Debug, Error)]
#[error(
    "clock domain `{domain}` is declared twice and differently: {first} in {first_origin}, \
     {second} in {second_origin}. One domain is one timeline, so the two documents must agree \
     or name different domains"
)]
pub struct ClockDomainConflict {
    pub domain: String,
    pub first_origin: String,
    pub first: String,
    pub second_origin: String,
    pub second: String,
}

/// Payload for [`CompositionError::UnresolvedCopyAxis`]. Boxed in the
/// variant for the same `clippy::result_large_err` reason as
/// [`ClockDomainConflict`].
#[derive(Debug, Error)]
#[error(
    "axis `{axis}` of `{option}` has cardinality `one` and copy `{copy}` selects nothing for \
     it; {fix}. Its options: {options}"
)]
pub struct UnresolvedCopyAxis {
    pub copy: String,
    pub option: String,
    pub axis: String,
    /// What fills the axis, in the words of whoever names the copy.
    pub fix: String,
    pub options: String,
}
