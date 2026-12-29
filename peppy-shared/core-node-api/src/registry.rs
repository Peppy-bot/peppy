//! Machine-readable registry of every core-node wire method.
//!
//! This is the single declaration point for the callable surface a federated
//! client sees over the honez wire: request/reply **services**, streaming
//! **actions**, and published **topics** (`clock` is both a service and a
//! topic, so entries are keyed by `(name, kind)`). Every method is declared
//! exactly once, in the `methods!` invocation below, which emits:
//!
//! * the [`ServiceId`] / [`ActionId`] / [`TopicId`] enums: the handles every
//!   consumer that must make a per-method decision (daemon registration,
//!   wire-name pinning, doc tagging) matches on **exhaustively**, so
//!   forgetting a new method is a compile error there;
//! * a [`ServiceRequest`] impl per routable service request codec and an
//!   [`ActionGoal`] impl per goal codec: the hooks `peppylib`'s generic
//!   `transport::poll` / `transport::send_goal` are bounded on, so a method
//!   declared here needs no per-method client wrapper anywhere;
//! * the [`METHODS`] descriptor slice, in declaration order, which the
//!   `platform-backend` AsyncAPI generator walks.
//!
//! Each entry hands out, per Cap'n Proto payload, three things:
//!
//! * a display name ([`PayloadDescriptor::rust_type`]),
//! * a [`TypeId`](core::any::TypeId) of the codec struct
//!   ([`PayloadDescriptor::rust_type_id`]), a stable identity handle,
//!   sanity-checked by this module's tests, and
//! * a runtime Cap'n Proto reflection handle ([`PayloadDescriptor::introspect`])
//!   plus the originating `.capnp` file, consumed by the `platform-backend`
//!   AsyncAPI generator, which walks the type into JSON Schema.
//!
//! The registry describes the Cap'n Proto payloads *only*. The wire framing
//! around them (query/reply attachments, the goal-id envelope, the action
//! result-status byte) is documented by the generator, not here.
//!
//! Because the raw `.capnp` sources carry the doc comments that the compiled
//! schema nodes drop, they are embedded verbatim in [`SCHEMA_SOURCES`] and
//! served alongside the generated document.
//!
//! The descriptor types and the macros that expand this manifest live in
//! `machinery`; the enforcement tests (wire-name pins, ordering, schema
//! coverage) live in `tests`. This file holds only the declarations.

mod machinery;
#[cfg(test)]
mod tests;

pub use machinery::{
    ActionGoal, Host, LaunchScoped, MethodDescriptor, MethodKind, PayloadDescriptor, Payloads,
    ServiceRequest,
};
use machinery::{launch_scoped_impl, methods, pd, service_request_impl};

methods! {
    services {
        Clock {
            name: "clock",
            host: CoreNodeDaemon,
            summary: "Read the daemon's current wall-clock time snapshot.",
            request: ClockRequest,
            response: ClockResponse,
            schema: "clock.capnp",
        }
        Info {
            name: "info",
            host: CoreNodeDaemon,
            summary: "Report daemon build/runtime info and its container inventory.",
            request: InfoRequest,
            response: InfoResponse,
            schema: "info.capnp",
        }
        /// Liveness service the core node exposes for an external prober (the
        /// platform backend polls it over the federated honez link). Distinct
        /// from the per-node echo `node_health` in peppylib, which the
        /// daemon's watchdog uses to check spawned nodes.
        Health {
            name: "health",
            host: CoreNodeDaemon,
            summary: "Liveness probe: a well-formed reply is itself the health signal.",
            request: HealthRequest,
            response: HealthResponse,
            schema: "health.capnp",
        }
        DatastoreStore {
            name: "datastore_store",
            host: CoreNodeDaemon,
            summary: "Store a value under a datastore key.",
            request: DatastoreStoreRequest,
            response: DatastoreStoreResponse,
            schema: "datastore.capnp",
        }
        DatastoreGet {
            name: "datastore_get",
            host: CoreNodeDaemon,
            summary: "Fetch a value by datastore key.",
            request: DatastoreGetRequest,
            response: DatastoreGetResponse,
            schema: "datastore.capnp",
        }
        DatastoreList {
            name: "datastore_list",
            host: CoreNodeDaemon,
            summary: "List every datastore key with its metadata.",
            request: DatastoreListRequest,
            response: DatastoreListResponse,
            schema: "datastore.capnp",
        }
        DatastoreRemove {
            name: "datastore_remove",
            host: CoreNodeDaemon,
            summary: "Remove a datastore entry by key.",
            request: DatastoreRemoveRequest,
            response: DatastoreRemoveResponse,
            schema: "datastore.capnp",
        }
        DatastoreStoreExclusive {
            name: "datastore_store_exclusive",
            host: CoreNodeDaemon,
            summary: "Store a value under a datastore key and make the caller its only writer.",
            request: DatastoreStoreExclusiveRequest,
            response: DatastoreStoreExclusiveResponse,
            schema: "datastore.capnp",
        }
        StackReset {
            name: "stack_reset",
            host: CoreNodeDaemon,
            summary: "Tear down the whole node stack back to an empty state.",
            request: StackResetRequest,
            response: StackResetResponse,
            schema: "node.capnp",
        }
        StackLinks {
            name: "stack_links",
            host: CoreNodeDaemon,
            summary: "List the topic, service and action bindings of this daemon's running consumers.",
            request: StackLinksRequest,
            response: StackLinksResponse,
            schema: "node.capnp",
        }
        /// The daemon that starts an instance asks the daemons of the instances
        /// that it calls, and theirs, so that no instances call each other in a
        /// circle.
        CallLinks {
            name: "call_links",
            host: CoreNodeDaemon,
            summary: "List the instances whose services and actions each instance of this daemon calls.",
            request: CallLinksRequest,
            response: CallLinksResponse,
            schema: "node.capnp",
        }
        StackList {
            name: "stack_list",
            host: CoreNodeDaemon,
            summary: "List every node in the stack with its lifecycle stage.",
            request: StackListRequest,
            response: StackListResponse,
            schema: "node.capnp",
        }
        /// Preflight step of a federated launch, called daemon-to-daemon.
        /// The coordinator holds a reservation on EVERY participant before
        /// anything is torn down, so two coordinators racing the same
        /// machines are refused before either has replaced a stack. The
        /// participant answers with what the coordinator cannot know: its
        /// version, its root identity, and the manifests for its own slice.
        ParticipantReserve {
            name: "participant_reserve",
            host: CoreNodeDaemon,
            summary: "Reserve this daemon for a federated launch and resolve its slice's manifests.",
            request: ParticipantReserveRequest,
            response: ParticipantReserveResponse,
            schema: "federation.capnp",
        }
        /// Commit point of a federated launch: the coordinator tells a
        /// reserved participant to tear down its stack, prepare the container
        /// bind sources its slice will need, and record that its new slice
        /// belongs to this launch. Split from the reservation because
        /// reserving must stay non-destructive until every participant has
        /// accepted.
        ParticipantSliceBegin {
            name: "participant_slice_begin",
            host: CoreNodeDaemon,
            summary: "Replace this daemon's stack slice on behalf of a reserved federated launch.",
            request: ParticipantSliceBeginRequest,
            response: ParticipantSliceBeginResponse,
            schema: "federation.capnp",
        }
        ParticipantInstancesRemove {
            name: "participant_instances_remove",
            host: CoreNodeDaemon,
            summary: "Remove selected instances from a reserved launch's slice.",
            request: ParticipantInstancesRemoveRequest,
            response: FederationAck,
            schema: "federation.capnp",
        }
        /// Replaces set slots of instances the receiving daemon runs, after a
        /// join grew them or a removal shrank them. The receiver delivers each
        /// slot's whole set to its own instance.
        ParticipantSetsUpdate {
            name: "participant_sets_update",
            host: CoreNodeDaemon,
            summary: "Replace set slots of instances in a reserved launch's slice.",
            request: ParticipantSetsUpdateRequest,
            response: FederationAck,
            schema: "federation.capnp",
        }
        /// Records the second half of a CROSS-DAEMON pair on the daemon
        /// hosting the other endpoint, and delivers that endpoint its pin.
        /// A same-daemon pair never needs it: one registry holds both
        /// halves and one daemon delivers both pins.
        PairCommit {
            name: "pair_commit",
            host: CoreNodeDaemon,
            summary: "Record this daemon's half of a cross-daemon pair and pin its endpoint.",
            request: PairCommitRequest,
            response: FederationAck,
            schema: "federation.capnp",
        }
        /// Releases a reservation, whether because a later participant
        /// refused or because the launch finished. Idempotent.
        ParticipantRelease {
            name: "participant_release",
            host: CoreNodeDaemon,
            summary: "Release a federated-launch reservation held for a launch id.",
            request: ParticipantReleaseRequest,
            response: FederationAck,
            schema: "federation.capnp",
        }
        /// Runtime notification from the daemon that owns an instance to a
        /// daemon holding a relationship with it: a fresh incarnation for an
        /// observer to follow, or a death for a peer to dissolve against.
        /// Best-effort and idempotent by construction; the owning daemon
        /// stays authoritative, so a lost notification leaves the receiver
        /// stale rather than in disagreement.
        RelationshipNotify {
            name: "relationship_notify",
            host: CoreNodeDaemon,
            summary: "Notify a peer daemon that a related instance started a new incarnation or stopped.",
            request: RelationshipNotification,
            response: RelationshipNotificationAck,
            schema: "federation.capnp",
        }
        NodeInit {
            name: "node_init",
            host: CoreNodeDaemon,
            summary: "Initialize a node config entry in the stack.",
            request: NodeInitRequest,
            response: NodeInitResponse,
            schema: "node.capnp",
        }
        NodeRemove {
            name: "node_remove",
            host: CoreNodeDaemon,
            scope: launch,
            summary: "Remove a node entry from the stack.",
            request: NodeRemoveRequest,
            response: NodeRemoveResponse,
            schema: "node.capnp",
        }
        NodeSync {
            name: "node_sync",
            host: CoreNodeDaemon,
            summary: "Reconcile a node's config against its resolved repo sources.",
            request: NodeSyncRequest,
            response: NodeSyncResponse,
            schema: "node.capnp",
        }
        NodeInfo {
            name: "node_info",
            host: CoreNodeDaemon,
            summary: "Inspect a single node: config, stage, and tracked instances.",
            request: NodeInfoRequest,
            response: NodeInfoResponse,
            schema: "node.capnp",
        }
        InstanceDocuments {
            name: "instance_documents",
            host: CoreNodeDaemon,
            summary: "Give the pinned manifest, contract and pairing documents of one instance.",
            request: InstanceDocumentsRequest,
            response: InstanceDocuments,
            schema: "node.capnp",
        }
        /// The one service whose listener may be hosted by a per-instance
        /// node rather than the daemon: user node names are not unique
        /// across daemons, so daemon-root discovery alone cannot pin the
        /// route and `routing: bespoke` opts it out of the generated
        /// [`ServiceRequest`] impl. peppylib hosts its hand-written wrapper
        /// (`poll_node_stop`), which scopes discovery to the hosting core
        /// node.
        NodeStop {
            name: "node_stop",
            host: CoreNodeDaemon,
            routing: bespoke,
            summary: "Stop a node instance, or clear one that is restarting, finished or failed.",
            request: NodeStopRequest,
            response: NodeStopResponse,
            schema: "node.capnp",
        }
        RepoAdd {
            name: "repo_add",
            host: CoreNodeDaemon,
            summary: "Register a repository source with the daemon.",
            request: RepoAddRequest,
            response: RepoAddResponse,
            schema: "repo.capnp",
        }
        RepoExclude {
            name: "repo_exclude",
            host: CoreNodeDaemon,
            summary: "Mark a repository as excluded from discovery.",
            request: RepoExcludeRequest,
            response: RepoExcludeResponse,
            schema: "repo.capnp",
        }
        RepoList {
            name: "repo_list",
            host: CoreNodeDaemon,
            summary: "List registered repositories and their discovered node entries.",
            request: RepoListRequest,
            response: RepoListResponse,
            schema: "repo.capnp",
        }
        RepoRemove {
            name: "repo_remove",
            host: CoreNodeDaemon,
            summary: "Remove a repository source.",
            request: RepoRemoveRequest,
            response: RepoRemoveResponse,
            schema: "repo.capnp",
        }
        /// Lists the clock domains this daemon hosts and the instances on it
        /// that read one, so `peppy clock list` can show every managed domain
        /// across a federation and a `--clock` reference can be resolved.
        ClockList {
            name: "clock_list",
            host: CoreNodeDaemon,
            summary: "List the clock domains this daemon hosts and its instances that read one.",
            request: ClockListRequest,
            response: ClockListResponse,
            schema: "clock.capnp",
        }
        /// What this daemon measured of the topics of the instances it runs:
        /// the rate, the losses and the delivery latency of each one, and
        /// each topic below its declared rate. `peppy stack topics` asks
        /// every live daemon and joins the answers.
        StackTopics {
            name: "stack_topics",
            host: CoreNodeDaemon,
            summary: "Report the rate, the losses and the delivery latency of each topic of this daemon's instances.",
            request: StackTopicsRequest,
            response: StackTopicsResponse,
            schema: "topics.capnp",
        }
        /// How the clock that stamps the messages of one instance of this
        /// daemon compares with the clock of the daemon. The daemon of a
        /// subscriber on another core node asks it to correct the delivery
        /// times of the messages of that instance.
        InstanceClock {
            name: "instance_clock",
            host: CoreNodeDaemon,
            summary: "Tell how the clock of one instance of this daemon compares with the clock of the daemon.",
            request: InstanceClockRequest,
            response: InstanceClockResponse,
            schema: "topics.capnp",
        }
        /// Framework service every spawned node exposes. The daemon polls it
        /// on a fixed cadence to check the rate of each topic, and when it
        /// answers `stack_topics`.
        NodeTopicStats {
            name: "node_topic_stats",
            host: SpawnedNode,
            summary: "Framework service every spawned node exposes; the daemon polls it \
                      for what the node measured of the topics it publishes and subscribes to.",
            request: NodeTopicStatsRequest,
            response: NodeTopicStatsResponse,
            schema: "topics.capnp",
        }
        /// The daemon that runs the device of an endpoint is the only authority on
        /// the links to it and on who writes to it. The daemon of a consumer calls
        /// `contract_link` and `contract_unlink`, a writer itself calls
        /// `write_acquire` and `write_release`, and the device itself calls
        /// `endpoint_offer` and `endpoint_withdraw`.
        ContractLink {
            name: "contract_link",
            host: CoreNodeDaemon,
            summary: "Link a consumer to a contract endpoint of an instance of this daemon.",
            request: ContractLinkRequest,
            response: LinkAck,
            schema: "write_access.capnp",
        }
        ContractUnlink {
            name: "contract_unlink",
            host: CoreNodeDaemon,
            summary: "Remove the link of a consumer to a contract endpoint and end its turn.",
            request: ContractUnlinkRequest,
            response: LinkAck,
            schema: "write_access.capnp",
        }
        WriteAcquire {
            name: "write_acquire",
            host: CoreNodeDaemon,
            summary: "Give a linked writer the exclusive turn on a contract endpoint, or refuse it at once.",
            request: WriteAcquireRequest,
            response: WriteAcquireResponse,
            schema: "write_access.capnp",
        }
        WriteRelease {
            name: "write_release",
            host: CoreNodeDaemon,
            summary: "End the turn of an attempt of a writer and of every attempt before it.",
            request: WriteReleaseRequest,
            response: LinkAck,
            schema: "write_access.capnp",
        }
        EndpointState {
            name: "endpoint_state",
            host: CoreNodeDaemon,
            summary: "Tell whether an instance of this daemon offers a contract endpoint, whether it is linked, and which writer holds it.",
            request: EndpointStateRequest,
            response: EndpointStateResponse,
            schema: "write_access.capnp",
        }
        WriteFree {
            name: "write_free",
            host: CoreNodeDaemon,
            summary: "Remove the holder and the unreachable writers of the contract endpoints of an instance.",
            request: WriteFreeRequest,
            response: WriteFreeResponse,
            schema: "write_access.capnp",
        }
        EndpointOffer {
            name: "endpoint_offer",
            host: CoreNodeDaemon,
            summary: "Offer the contract endpoints of one robot copy, or of none, on the calling instance of this daemon.",
            request: EndpointOfferRequest,
            response: LinkAck,
            schema: "write_access.capnp",
        }
        EndpointWithdraw {
            name: "endpoint_withdraw",
            host: CoreNodeDaemon,
            summary: "Withdraw the contract endpoints that the calling instance of this daemon offers for a robot copy.",
            request: EndpointWithdrawRequest,
            response: LinkAck,
            schema: "write_access.capnp",
        }
        /// The daemon that runs a consumer is the only authority on its process, so
        /// the daemon of the device asks it before it takes the consumer for gone.
        ConsumerLinked {
            name: "consumer_linked",
            host: CoreNodeDaemon,
            summary: "Tell whether a consumer process of this daemon runs and is bound to an endpoint.",
            request: ConsumerLinkedRequest,
            response: ConsumerLinkedResponse,
            schema: "write_access.capnp",
        }
        WriteAdmission {
            name: "write_admission",
            host: SpawnedNode,
            summary: "Framework service of a spawned node that takes the commands of a contract; \
                      its daemon asks it whether the node takes a writer.",
            request: WriteAdmissionRequest,
            response: WriteAdmissionResponse,
            schema: "write_access.capnp",
        }
        EndpointUpdate {
            name: "endpoint_update",
            host: SpawnedNode,
            summary: "Framework service of a spawned node that implements a contract; its daemon \
                      installs the state of an endpoint through it.",
            request: EndpointUpdateRequest,
            response: LinkAck,
            schema: "write_access.capnp",
        }
    }
    actions {
        StackLaunch {
            name: "stack_launch",
            summary: "Launch a stack from a launcher manifest, streaming per-node progress.",
            goal: LaunchGoal,
            goal_response: LaunchGoalResponse,
            feedback: LaunchFeedback,
            result: LaunchResult,
            schema: "launch.capnp",
        }
        StackBuild {
            name: "stack_build",
            summary: "Build every node a launch would run and start none of them, streaming \
                      per-node progress.",
            goal: StackBuildGoal,
            goal_response: LaunchGoalResponse,
            feedback: LaunchFeedback,
            result: LaunchResult,
            schema: "launch.capnp",
        }
        StackJoin {
            name: "stack_join",
            summary: "Add a copy of one of the running launcher's options to the stack.",
            goal: StackJoinGoal,
            goal_response: LaunchGoalResponse,
            feedback: LaunchFeedback,
            result: LaunchResult,
            schema: "launch.capnp",
        }
        StackRemove {
            name: "stack_remove",
            summary: "Stop and remove the instances belonging to one copy.",
            goal: StackRemoveGoal,
            goal_response: LaunchGoalResponse,
            feedback: LaunchFeedback,
            result: LaunchResult,
            schema: "launch.capnp",
        }
        StackBenchmark {
            name: "stack_benchmark",
            summary: "Benchmark interface latencies across the running stack.",
            goal: StackBenchmarkGoal,
            goal_response: StackBenchmarkGoalResponse,
            feedback: StackBenchmarkFeedback,
            result: StackBenchmarkResult,
            schema: "benchmark.capnp",
        }
        NodeAdd {
            name: "node_add",
            scope: launch,
            summary: "Add a node to the stack, streaming resolution and fetch progress.",
            goal: NodeAddGoal,
            goal_response: NodeAddGoalResponse,
            feedback: NodeAddFeedback,
            result: NodeAddResult,
            schema: "node.capnp",
        }
        NodeBuild {
            name: "node_build",
            scope: launch,
            summary: "Build a node's container image, streaming build log lines.",
            goal: NodeBuildGoal,
            goal_response: NodeBuildGoalResponse,
            feedback: NodeBuildFeedback,
            result: NodeBuildResult,
            schema: "node.capnp",
        }
        NodeRun {
            name: "node_run",
            scope: launch,
            summary: "Run a node instance, streaming startup progress.",
            goal: NodeRunGoal,
            goal_response: NodeRunGoalResponse,
            feedback: NodeRunFeedback,
            result: NodeRunResult,
            schema: "node.capnp",
        }
        RepoRefresh {
            name: "repo_refresh",
            summary: "Rescan repositories, streaming each discovered/excluded item.",
            goal: RepoRefreshGoal,
            goal_response: RepoRefreshGoalResponse,
            feedback: RepoRefreshFeedback,
            result: RepoRefreshResult,
            schema: "repo.capnp",
        }
    }
    topics {
        Clock {
            name: "clock",
            summary: "Periodic wall-clock snapshot published for time-sync consumers.",
            message: ClockTick,
            schema: "clock.capnp",
        }
        /// Topic the daemon publishes a periodic liveness beat on. Each
        /// spawned node subscribes via its daemon-liveness watchdog and shuts
        /// itself down if the beat goes silent past the configured grace
        /// period (uncatchable-death safety net). Keyed by the core-node name
        /// (derived deterministically per machine unless the operator
        /// overrides it via `core_node_name` in
        /// `~/.peppy/conf/peppy_config.json5` or `--core-node-name`) and by
        /// the per-boot instance id of the daemon process, which the runtime
        /// config of each spawned node names. Only the beats of that daemon
        /// keep the node alive, and the node shuts itself down at the first
        /// beat of another daemon of its core node once the presence token of
        /// its own daemon is gone: a restarted daemon starts with an empty
        /// stack, which does not hold the node.
        DaemonHeartbeat {
            name: "daemon_heartbeat",
            summary: "Daemon liveness beacon; the payload is a constant clock tick and only arrival matters.",
            message: ClockTick,
            schema: "clock.capnp",
        }
        /// Each change of the state of a contract endpoint of an instance of the
        /// daemon: whether it is offered, whether it is linked, and who writes
        /// to it. A subscriber that may have missed a change asks
        /// `endpoint_state`.
        EndpointStates {
            name: "endpoint_states",
            summary: "Each change of the state of a contract endpoint of this daemon's instances.",
            message: EndpointStateChange,
            schema: "write_access.capnp",
        }
    }
}

/// The raw `.capnp` sources, embedded so the compiled-away doc comments remain
/// downloadable. Keys are the bare file names (e.g. `"clock.capnp"`); the
/// [`PayloadDescriptor::schema_file`] fields index into this table. Kept in
/// sync with the on-disk `schemas/` directory by this module's tests.
pub const SCHEMA_SOURCES: &[(&str, &str)] = &[
    (
        "benchmark.capnp",
        include_str!("../schemas/benchmark.capnp"),
    ),
    ("clock.capnp", include_str!("../schemas/clock.capnp")),
    (
        "datastore.capnp",
        include_str!("../schemas/datastore.capnp"),
    ),
    (
        "federation.capnp",
        include_str!("../schemas/federation.capnp"),
    ),
    ("health.capnp", include_str!("../schemas/health.capnp")),
    ("info.capnp", include_str!("../schemas/info.capnp")),
    ("launch.capnp", include_str!("../schemas/launch.capnp")),
    ("node.capnp", include_str!("../schemas/node.capnp")),
    ("repo.capnp", include_str!("../schemas/repo.capnp")),
    ("topics.capnp", include_str!("../schemas/topics.capnp")),
    (
        "write_access.capnp",
        include_str!("../schemas/write_access.capnp"),
    ),
];

/// Version of the wire protocol described by this registry. Feeds the AsyncAPI
/// document's description. Bump the minor on additive methods/fields, the
/// major on breaking wire changes.
pub const WIRE_API_VERSION: &str = "3.0.0";

/// Version of this crate, for provenance only (not the wire version).
pub const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");
