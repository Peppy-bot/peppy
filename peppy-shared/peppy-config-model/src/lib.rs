#![forbid(unsafe_code)]

//! Parsing and validation of the shared Peppy configuration documents.
//!
//! This crate owns the wire-facing config tier every peppy surface builds
//! on: the `peppy.json5` node config model, the runtime configs shipped to
//! spawned nodes, codegen fingerprints, workspace namespaces, the schema
//! tags identifying each document shape, the whole-unit counts of a
//! `Duration` that these documents and the wire formats hold, and, with the
//! `atomic_write` feature, the `atomic_write` staging helper. (The Cap'n
//! Proto schema of a [`node::MessageFormat`] and the parser of contract
//! documents live in the `peppy-codec` crate; the daemon-side documents,
//! launcher files, interface documents, `peppy_config.json5`, and the
//! `PeppyDirs` filesystem layout, live in the peppy `daemon-config` crate,
//! which builds on this one.)
//!
//! Boundaries: it performs no I/O beyond reading/writing config files,
//! fingerprints and the files that `atomic_write::publish_atomic` stages,
//! holds no process-global state, and requires no global init; every type
//! is built through an explicit parser/constructor.

mod common;
mod error;
mod macros;
mod parsing;

/// Private module that holds every implementation module. `#[path = "."]`
/// resolves its child modules from `src/`, the directory of this file, so
/// each module keeps its file directly under `src/`.
#[path = "."]
mod internal {
    #[cfg(feature = "atomic_write")]
    pub(crate) mod atomic_write;
    pub(crate) mod consts;
    pub(crate) mod contract_member;
    pub(crate) mod description;
    pub(crate) mod duration;
    pub(crate) mod failure_kind;
    pub(crate) mod fingerprint;
    pub(crate) mod mark;
    pub(crate) mod namespace;
    pub(crate) mod node;
    pub(crate) mod peppy_config;
    pub(crate) mod rate;
    pub(crate) mod repo_node_id;
    pub(crate) mod runtime;
    pub(crate) mod schema;
    pub(crate) mod word_name;
    pub(crate) mod write_access;
}

// -- common --
pub use common::{
    AnyType, DefaultValue, NodeArguments, NodeArgumentsError, ParameterSchema, ParameterSpec,
    TypeMismatch, apply_parameter_defaults, resolve_argument_path, type_token_name,
    validate_named_items, validate_node_arguments,
};

// -- error --
pub use error::{
    ConsumedInterfaceOnlyContractBacked, ContractCoverageMismatch, Error as ConfigError,
    MissingInterface, PairingCoverageMismatch, ParsingError, RefinementMismatch,
    deserialize_json5_with_structured_errors, structured_json5_error, write_joined,
};

// -- atomic_write --
#[cfg(feature = "atomic_write")]
pub mod atomic_write {
    pub use crate::internal::atomic_write::publish_atomic;
}

// -- consts --
pub mod consts {
    pub use crate::internal::consts::{
        ALLOWED_CONFIG_CHARS, DEFAULT_LINK_ID_SENTINEL, DEFAULT_MESSAGING_HOST,
        DEFAULT_MESSAGING_PORT, NODE_CONFIG_FILE, PEPPY_CONFIG_ENV, PEPPY_HOME_ENV,
        PEPPYGEN_OUTPUT_PATH, PYTHON_MAX_VERSION, PYTHON_MIN_VERSION, RUNTIME_CONFIG_VAR_NAME,
        WIRE_SEGMENT_RESERVED_CHARS, normalize_tag, wire_segment_reserved_char,
    };
}

// -- contract_member --
pub mod contract_member {
    pub use crate::internal::contract_member::{
        ContractAction, ContractMarks, ContractMembers, ContractService, ContractTopic,
        InvalidContractMembers, TopicEmitter,
    };
}

// -- description --
pub mod description {
    pub use crate::internal::description::{
        BlankDescription, Description, DocumentDescription, NoParagraph,
    };
}

// -- duration --
pub mod duration {
    pub use crate::internal::duration::{saturating_millis, saturating_nanos};
}

// -- failure_kind --
pub mod failure_kind {
    pub use crate::internal::failure_kind::{
        ContractFailureKinds, ContractKinds, FailureKindName, InvalidContractFailureKinds,
        InvalidFailureKindName, InvalidMemberKinds, MemberFailureKinds, MemberSection,
        PeppyFailureKind,
    };
}

// -- mark --
pub mod mark {
    pub use crate::internal::mark::{
        EnumValues, InvalidEnumValues, InvalidMarkName, InvalidMarks, MOVES_ROBOT, MarkName, Marks,
    };
}

// -- fingerprint --
pub mod fingerprint {
    pub use crate::internal::fingerprint::{
        ManifestFingerprint, ManifestFingerprintError, fingerprint_for_bytes,
        generate_node_config_fingerprint, read_codegen_fingerprint, verify_codegen_fingerprint,
    };

    #[cfg(feature = "fingerprint_test_helpers")]
    pub use crate::internal::fingerprint::{
        create_codegen_fingerprint, create_wrong_codegen_fingerprint,
    };
}

// -- node --
pub mod node {
    pub use crate::internal::node::{
        ActionInterfaces, ActionRefinement, ActionTopicEndpoint, ApptainerRunArgs, ArrayKind,
        ArraySchema, Cardinality, ConsumedAction, ConsumedService, ConsumedTopic, ContainerConfig,
        ContractDependency, ContractImplementationEdge, DaemonTargetDependency, DependencySpec,
        DependsOn, DocumentKind, DocumentReference, EmittedTopic, EndpointDeclaration,
        EndpointDeclarations, EndpointKind, EndpointLabel, Execution, ExposedAction,
        ExposedService, FieldRefinement, FormatRefinement, FormatRuleViolation,
        GoalServiceEndpoint, ImplementsEntry, InterfaceKind, Interfaces, InvalidRateParameter,
        LinkedAction, LinkedEntry, LinkedMember, LinkedService, LinkedTopic, MAX_RETENTION_DEPTH,
        Manifest, MaxRestartsWithNever, MessageFormat, MessageSizeEstimate,
        MissingDependencyPolicy, NativeEmittedTopic, NativeExposedAction, NativeExposedService,
        NodeConfig, NodeConfigParser, NodeDependency, NodeFramework, ObjectKind, ObjectSchema,
        PairingObserverDependency, PairingParticipantDependency, PeppygenLanguage, PrimitiveSchema,
        QoSProfile, RefinementProblem, RefinementProblemKind, Refines, ResolvedRestart,
        RestartDeclaration, RestartOrigin, RestartPolicy, RestartRequest, ResultServiceEndpoint,
        ResultServiceRefinement, RetentionDepth, RetentionDepthOutOfRange, SchemaType,
        ServiceInterfaces, ServiceRefinement, SetupTimeout, SetupTimeoutOutOfRange, Toolchain,
        TopicInterfaces, TopicRate, TopicRefinement, TopicRetention, TypeToken, WriteAccess,
        WriterSlot, collect_contract_implementation_edges, collect_dependency_specs,
        deserialize_present, device_slots, estimate_serialized_size, is_blocked_mount_source,
        load_standalone_node_config, node_implements, parse_max_restarts, refined, refined_ref,
        validate_dependency_specs, writer_slots,
    };
}

// -- rate --
pub mod rate {
    pub use crate::internal::rate::{
        DuplicateTopicRate, MeasuredHz, NotAMeasuredRate, RateHz, RateOutOfRange,
        TopicRateOverride, TopicRateOverrides,
    };
}

// -- runtime --
pub mod runtime {
    pub use crate::internal::runtime::{
        BoundMember, BoundProducers, ClockBinding, ClockDomainId, ClockIncarnation, ClockRole,
        CopyName, CopyNameError, CopyTag, CoreNodeName, CoreNodeNameError, CoreNodeTarget,
        DaemonScopes, DiscoveryConfig, EndpointMember, EndpointRef, InvalidIncarnation,
        LifecycleRuntimeConfig, LinkTarget, MAX_CORE_NODE_NAME_LEN, Name, NodeInstanceConfig,
        NodeInstancePlan, ObservationSeedMember, ObservationSeeds, ObservedPeer, PairedPeer,
        PairingSlots, ProducerRef, ResolvedFramework, RuntimeConfig, SELF_CORE_NODE, SlotBindings,
        first_duplicate, instance_id_in_copy,
    };
}

// -- namespace --
pub mod namespace {
    pub use crate::internal::namespace::{InvalidNamespace, LOCAL_NAMESPACE, Namespace};
}

// -- peppy_config --
pub mod peppy_config {
    pub use crate::internal::peppy_config::{
        DEFAULT_DAEMON_GRACE_SECS, DEFAULT_HIGH_THROUGHPUT_BUFFER_SIZE,
        DEFAULT_SHUTDOWN_GRACE_SECS, DEFAULT_STANDARD_BUFFER_SIZE, EVENT_LOOP_JOIN_BUDGET_SECS,
        RUNTIME_FINALIZE_MARGIN_SECS, SubscriberBufferConfig,
    };
}

// -- schema --
pub mod schema {
    pub use crate::internal::schema::PeppySchema;
}

// -- write access --
pub mod write_access {
    pub use crate::internal::write_access::{
        ConsumerRef, ContractEndpoint, ContractKey, EndpointState, LinkAccess, ProcessId, Standing,
        TurnId, WriteTurn, WriterRef,
    };
}

// -- repo node id --
pub mod repo_node_id {
    pub use crate::internal::repo_node_id::{validate_repo_node_name, validate_repo_node_tag};
}
