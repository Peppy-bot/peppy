#![forbid(unsafe_code)]

//! Parsing and validation of the daemon-side Peppy configuration documents.
//!
//! This crate owns the config formats only the peppy daemon and CLI read or
//! write: launcher documents (`peppy_schema: "launcher/v1"`) and their
//! deployment sources, MCP exposure documents (`mcp_exposure/v1`) and the
//! daemon interfaces they can name, the global daemon config
//! `peppy_config.json5` with its comment-preserving completion, the
//! owner-only file modes of [`fs_perms`], the [`local_host::is_local`] test,
//! and the [`consts::PeppyDirs`] filesystem-layout helper with the
//! process-global [`consts::set_app_env`] dev/prod root switch (a set-once
//! `OnceLock`), and the [`per_boot_root`] clears of the dev root.
//!
//! It builds on the shared `config` crate (`peppy-config-model`), which keeps
//! the wire-facing tier consumed by nodes and `peppylib`: the `peppy.json5`
//! node config model, runtime configs, fingerprints, workspace namespaces,
//! schema tags and the `atomic_write` staging helper; and on the shared
//! `peppy-codec` crate, which parses contract documents (`contract/v1`).
//! Types crossing that boundary (`config::runtime::Name`, `config::node`
//! manifest types, `config::peppy_config::SubscriberBufferConfig`,
//! `peppy_codec::contract::PeppyContract`) are used directly from their
//! crate so each has exactly one definition.

mod error;
mod parsing;

/// Private module that contains all implementation modules.
/// The `#[path = "."]` attribute tells Rust to resolve child modules from
/// `src/`, the same directory as this file, so existing file paths are
/// preserved.
#[path = "."]
mod internal {
    pub(crate) mod consts;
    pub(crate) mod daemon_interface;
    pub(crate) mod env;
    pub(crate) mod fs_perms;
    pub(crate) mod launcher;
    pub(crate) mod local_host;
    pub(crate) mod mcp_deployment;
    pub(crate) mod mcp_exposure;
    pub(crate) mod pairing;
    pub(crate) mod peppy_config;
    pub(crate) mod per_boot_root;
    pub(crate) mod repository;
    pub(crate) mod source;
}

// -- error --
pub use error::{
    BindingTargetMismatch, DuplicateInstanceIdAcrossStack, Error as DaemonConfigError,
    LinkUnknownSlot, ParsingError, SlotKind, format_bulleted, format_quoted_list,
};

// -- env --
pub mod env {
    pub use crate::internal::env::{
        InvalidEnvVar, NEVER_FORWARDED_ENV_KEYS, SAFE_ENV_VALUE_CHARACTERS, check_env_var,
        check_launch_variable_name, is_forbidden_env_name, is_never_forwarded_env_name,
        is_safe_env_value, is_valid_env_name,
    };
}

// -- fs_perms --
pub mod fs_perms {
    pub use crate::internal::fs_perms::{restrict_dir, restrict_file};
}

// -- local_host --
pub mod local_host {
    pub use crate::internal::local_host::is_local;
}

// -- consts --
pub mod consts {
    pub use crate::internal::consts::{
        AppEnv, CREDENTIALS_FILE, DEFAULT_ALPINE_BASE_IMAGE, DEFAULT_PYTHON_BASE_IMAGE,
        DEFAULT_RUST_BASE_IMAGE, HOST_ARTIFACT_PLATFORM, NoArtifactVersion,
        PEPPY_CODEC_OUTPUT_PATH, PEPPY_GIT_TAG, PEPPY_MESSAGING_PORT_VAR_NAME, PEPPY_OUTPUT_DIR,
        PEPPY_VERSION, PEPPYLIB_OUTPUT_PATH, PLATFORM_SELECTION_FILE, PeppyDirs, PeppyRoot,
        REPOSITORY_INDEX_FILE, RootLifetime, artifact_version, non_empty_env_path, peppy_build,
        peppy_root, peppy_root_dir, peppy_root_dir_of_user, set_app_env,
    };
}

// -- per_boot_root --
pub mod per_boot_root {
    pub use crate::internal::per_boot_root::{
        BootId, ClearOutcome, clear_if_new_boot, current_boot_id,
    };
}

// -- peppy_config --
pub mod peppy_config {
    pub use crate::internal::peppy_config::{
        DAEMON_HEARTBEAT_INTERVAL_SECS, DEFAULT_API_URL, ExternalHonezConfig, HonezConfig,
        LifecycleConfig, LocalNodesTopology, MachineCertificatePaths, ManagedHonezConfig,
        OtlpEndpoint, OtlpMinSeverity, PackagesBaseUrl, PeppyConfig, ResourceServers, Severity,
        config_source, load_or_create, load_or_create_file,
    };
}

// -- launcher --
pub mod launcher {
    /// The `any_of` of a hosted brain that the tests of each crate share.
    #[cfg(any(test, feature = "test-support"))]
    pub use crate::internal::launcher::hosted_brain;
    pub use crate::internal::launcher::{
        AlreadyPairedSlots, AppliedChange, AxisRole, BindingValidationItem, BrokenAnyOf,
        ChangeValues, ChoiceNeed, ClockIncarnations, ComponentAxis, ComposedJoin, ComposedLaunch,
        CompositionError, CompositionReport, CopyInstance, CopyMembership, CopyRecord,
        DaemonScopeError, DaemonScopeRefusals, Deployment, DeploymentInstance, DeploymentSource,
        DeploymentTargets, ExternallyCoveredSlots, ForwardedEnv, FrameworkOverrides, JoinRequest,
        Joinable, JoinableNode, JoinableNodes, KeptSetsHeldInPart, LaunchValues, LaunchVariable,
        LaunchVariables, LaunchVariablesKey, LauncherFragmentParser, LinkTargets, LinkValue,
        MemberAddressing, MissingLaunchVariables, OptionSpec, PairingValidationItem, PartMachines,
        PartRefusal, PeppyLauncher, PeppyLauncherParser, Placements, PlannedObservation,
        PlannedPairEndpoint, PlannedPairing, PreparedLauncher, RepeatedLaunchVariable,
        ResolvedClocks, RunningStack, SETS_READ_WHOLE, ScopeCheck, Selection, SkipReason,
        SkippedAdjustment, Starter, TrialCopy, TrialStack, UnitSelection, VacantReason,
        VariableChange, VariableGivenTwoValues, VariableNeed, VariableNeeds, VariableOutsideItsSet,
        VariablesGivenTwoValues, WALL_CLOCK, WrittenLaunchVariables, WrittenWord,
        check_composition, check_daemon_scopes, instance_restart, mint_incarnation,
        participant_vacancies, refuse_kept_sets_held_in_part, refuse_peer_placements,
        refuse_variables_outside_their_set, resolve_clocks, resolve_restart, restart_request_of,
        split_link_target, validate_bindings, validate_clock_connections, validate_link_plan,
        validate_pairings,
    };
}

// -- daemon_interface --
//
// The daemon interfaces this peppy serves: each one's compiled-in document,
// scope type, schema narrowing and launch checks.
pub mod daemon_interface {
    pub use crate::internal::daemon_interface::{
        DaemonInterface, DaemonScope, Description, MAX_DESCRIPTION_CHARS, MAX_FEATURES,
        PlacedFeature, RobotMembershipMember, RobotMembershipScope, ScopedFeature, ScopedOption,
        TargetScope, UnservedInterface, served_interfaces, served_targets,
    };

    /// `robot_leases:v1`: its members, its scope and its messages.
    pub mod robot_leases {
        pub use crate::internal::daemon_interface::robot_leases::*;
    }
}

// -- mcp_exposure --
pub mod mcp_exposure {
    pub use crate::internal::mcp_exposure::{
        ActionExposure, ActionOperation, DaemonInterfaceRef, ExposureManifest, ExposureTarget,
        FreshnessPolicy, GoalBound, ImageCodec, ImageFieldMap, ImageRepresentation, JpegQuality,
        MaxHz, McpExposure, OversizePolicy, PeppyMcpExposureParser, PinnedContractRef, PublicName,
        RestrictBounds, ServerIdentity, ServiceExposure, ServiceOperation, TargetSource,
        TopicExposure, UpdatePolicy, declared_members,
    };
}

// -- mcp_deployment --
//
// The built-in MCP server as a deployment: the identity and manifest the
// daemon synthesizes from a set of exposures, the slot-merging rules and the
// spec file the daemon hands `peppy mcp serve`.
pub mod mcp_deployment {
    pub use crate::internal::mcp_deployment::{
        BUILT_IN_TAG, DEFAULT_PORT, ExposureViolations, McpDeploymentError, McpDeploymentPlan,
        McpServeSpec, PORT_PARAMETER, Pinned, PinnedContract, PinnedExposure, RUN_COMMAND,
        SPEC_ENV_VAR, SourceConflict, built_in_identity, endpoint_label, plan_deployment,
    };
}

// -- pairing --
pub mod pairing {
    pub use crate::internal::pairing::{PairingTopic, PeppyPairing, PeppyPairingParser};
}

// -- repository --
pub mod repository {
    pub use crate::internal::repository::{
        DeclaredItem, DeclaredPaths, DeploymentPins, DeploymentRoot, EntryOrigin, GitCommit,
        GitCommitError, IndexedItem, ItemName, ItemTag, ManifestFingerprint,
        ManifestFingerprintError, OciArtifact, PeppyRepositoryIndexParser, PinKind, PinnedDocument,
        PinnedItem, RepoItemKind, RepoPathError, RepoRelativePath, RepositoryIndex, TaggedSection,
        UniqueMap,
    };
}

// -- source --
pub mod source {
    pub use crate::internal::source::{DeploymentSource, ExposureRef};
}
