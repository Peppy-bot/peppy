mod argument_variables;
mod bindings;
mod clocks;
mod compose;
mod composition;
mod daemon_scopes;
mod joinable;
mod launch_variables;
mod links;
mod observations;
mod pairings;
mod parse;
mod restart;
mod types;

// Defines the parsing of launcher documents (`peppy_schema: "launcher/v1"`).
// The conventional filename is `peppy_launcher.json5` for standalone projects,
// but the parser is filename-agnostic; repository discovery accepts any
// `.json5` file whose body declares the launcher schema.
pub use bindings::{BindingValidationItem, MemberAddressing, SETS_READ_WHOLE, validate_bindings};
pub use clocks::{
    ClockIncarnations, ResolvedClocks, mint_incarnation, resolve_clocks, validate_clock_connections,
};
pub use compose::{
    AppliedChange, ComposedJoin, ComposedLaunch, CompositionError, CompositionReport, CopyInstance,
    CopyMembership, CopyRecord, JoinRequest, PartMachines, PartRefusal, PreparedLauncher,
    RunningStack, SkipReason, SkippedAdjustment, TrialCopy, TrialStack, UnitSelection, WrittenWord,
    check_composition,
};
pub use composition::{AxisRole, ComponentAxis, LauncherFragmentParser, OptionSpec};
pub use daemon_scopes::{
    DaemonScopeError, DaemonScopeRefusals, DeploymentTargets, ScopeCheck, check_daemon_scopes,
};
pub use joinable::{Joinable, JoinableNode, JoinableNodes};
#[cfg(any(test, feature = "test-support"))]
pub use launch_variables::hosted_brain;
pub use launch_variables::{
    BrokenAnyOf, BrokenRequiredAndOptional, ChangeValues, ChoiceNeed, ForwardedEnv,
    KeptSetsHeldInPart, LaunchValues, LaunchVariable, LaunchVariables, LaunchVariablesKey,
    MissingLaunchVariables, RepeatedLaunchVariable, Starter, VariableChange,
    VariableGivenTwoValues, VariableNeed, VariableNeeds, VariableOutsideItsSet,
    VariablesGivenTwoValues, WrittenLaunchVariables, refuse_kept_sets_held_in_part,
    refuse_peer_placements, refuse_variables_outside_their_set,
};
pub use links::validate_link_plan;
pub use observations::PlannedObservation;
pub use pairings::{
    AlreadyPairedSlots, ExternallyCoveredSlots, PairingValidationItem, PlannedPairEndpoint,
    PlannedPairing, validate_pairings,
};
pub use parse::PeppyLauncherParser;
pub use restart::{instance_restart, resolve_restart, restart_request_of};
pub use types::{
    Deployment, DeploymentInstance, DeploymentSource, FrameworkOverrides, LinkTargets, LinkValue,
    PeppyLauncher, Placements, Selection, VacantReason, WALL_CLOCK, participant_vacancies,
    split_link_target,
};
