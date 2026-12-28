//! Enforcement tests for the method registry: wire-name pins, `(name, kind)`
//! uniqueness, `descriptor()` index math, schema-file coverage, and codec
//! spot-checks.

use std::collections::BTreeSet;
use std::path::Path;

use super::*;

/// Read a descriptor's Cap'n Proto display name, e.g. `"clock.capnp:ClockRequest"`.
fn display_name(pd: &PayloadDescriptor) -> String {
    let capnp::introspect::TypeVariant::Struct(raw) = (pd.introspect)().which() else {
        panic!("{} does not introspect to a struct", pd.rust_type);
    };
    let schema: capnp::schema::StructSchema = raw.into();
    schema
        .get_proto()
        .get_display_name()
        .expect("display name is present")
        .to_str()
        .expect("display name is UTF-8")
        .to_string()
}

/// Pinned copy of every service wire string. Exhaustive on purpose:
/// adding a service without pinning its wire string here is a compile
/// error, so this second copy of the strings cannot be forgotten; its
/// only failure mode is a deliberate rename, which is exactly what
/// [`wire_names_are_pinned`] must force a human to look at (the strings
/// are the compatibility contract between the daemon and every client;
/// publish and subscribe sides must agree byte-for-byte).
fn pinned_service_name(id: ServiceId) -> &'static str {
    match id {
        ServiceId::Clock => "clock",
        ServiceId::ClockList => "clock_list",
        ServiceId::Info => "info",
        ServiceId::Health => "health",
        ServiceId::DatastoreStore => "datastore_store",
        ServiceId::DatastoreGet => "datastore_get",
        ServiceId::DatastoreList => "datastore_list",
        ServiceId::DatastoreRemove => "datastore_remove",
        ServiceId::DatastoreStoreExclusive => "datastore_store_exclusive",
        ServiceId::StackReset => "stack_reset",
        ServiceId::StackLinks => "stack_links",
        ServiceId::CallLinks => "call_links",
        ServiceId::StackList => "stack_list",
        ServiceId::ParticipantReserve => "participant_reserve",
        ServiceId::ParticipantSliceBegin => "participant_slice_begin",
        ServiceId::ParticipantInstancesRemove => "participant_instances_remove",
        ServiceId::ParticipantSetsUpdate => "participant_sets_update",
        ServiceId::PairCommit => "pair_commit",
        ServiceId::ParticipantRelease => "participant_release",
        ServiceId::RelationshipNotify => "relationship_notify",
        ServiceId::NodeInit => "node_init",
        ServiceId::NodeRemove => "node_remove",
        ServiceId::NodeSync => "node_sync",
        ServiceId::NodeInfo => "node_info",
        ServiceId::InstanceDocuments => "instance_documents",
        ServiceId::NodeStop => "node_stop",
        ServiceId::RepoAdd => "repo_add",
        ServiceId::RepoExclude => "repo_exclude",
        ServiceId::RepoList => "repo_list",
        ServiceId::RepoRemove => "repo_remove",
        ServiceId::StackTopics => "stack_topics",
        ServiceId::InstanceClock => "instance_clock",
        ServiceId::NodeTopicStats => "node_topic_stats",
        ServiceId::ContractLink => "contract_link",
        ServiceId::ContractUnlink => "contract_unlink",
        ServiceId::WriteAcquire => "write_acquire",
        ServiceId::WriteRelease => "write_release",
        ServiceId::EndpointState => "endpoint_state",
        ServiceId::WriteFree => "write_free",
        ServiceId::EndpointOffer => "endpoint_offer",
        ServiceId::EndpointWithdraw => "endpoint_withdraw",
        ServiceId::ConsumerLinked => "consumer_linked",
        ServiceId::WriteAdmission => "write_admission",
        ServiceId::EndpointUpdate => "endpoint_update",
    }
}

/// See [`pinned_service_name`].
fn pinned_action_name(id: ActionId) -> &'static str {
    match id {
        ActionId::StackLaunch => "stack_launch",
        ActionId::StackBuild => "stack_build",
        ActionId::StackJoin => "stack_join",
        ActionId::StackRemove => "stack_remove",
        ActionId::StackBenchmark => "stack_benchmark",
        ActionId::NodeAdd => "node_add",
        ActionId::NodeBuild => "node_build",
        ActionId::NodeRun => "node_run",
        ActionId::RepoRefresh => "repo_refresh",
    }
}

/// See [`pinned_service_name`].
fn pinned_topic_name(id: TopicId) -> &'static str {
    match id {
        TopicId::Clock => "clock",
        TopicId::DaemonHeartbeat => "daemon_heartbeat",
        TopicId::EndpointStates => "endpoint_states",
    }
}

/// An accidental variant rename (or a typo in a `name:` field) must not
/// silently change the wire; see [`pinned_service_name`].
#[test]
fn wire_names_are_pinned() {
    for &id in ServiceId::ALL {
        assert_eq!(id.name(), pinned_service_name(id));
    }
    for &id in ActionId::ALL {
        assert_eq!(id.name(), pinned_action_name(id));
    }
    for &id in TopicId::ALL {
        assert_eq!(id.name(), pinned_topic_name(id));
    }
}

/// `(name, kind)` is the registry key (`clock` is deliberately both a
/// service and a topic); two methods of one kind sharing a wire string
/// would shadow each other on the wire.
#[test]
fn method_name_kind_pairs_are_unique() {
    let pairs: BTreeSet<(&str, MethodKind)> = METHODS.iter().map(|m| (m.name, m.kind())).collect();
    assert_eq!(pairs.len(), METHODS.len(), "duplicate (name, kind) pair");
}

/// `descriptor()` indexes `METHODS` on the declaration-order invariant
/// (services, then actions, then topics); prove every id lands on its own
/// entry with the kind and host it claims.
#[test]
fn ids_index_their_own_descriptors() {
    assert_eq!(
        METHODS.len(),
        ServiceId::ALL.len() + ActionId::ALL.len() + TopicId::ALL.len(),
    );
    for &id in ServiceId::ALL {
        let m = id.descriptor();
        assert_eq!((m.name, m.kind()), (id.name(), MethodKind::Service));
        assert_eq!(m.host, id.host());
    }
    for &id in ActionId::ALL {
        let m = id.descriptor();
        assert_eq!((m.name, m.kind()), (id.name(), MethodKind::Action));
    }
    for &id in TopicId::ALL {
        let m = id.descriptor();
        assert_eq!((m.name, m.kind()), (id.name(), MethodKind::Topic));
    }
}

/// Every payload descriptor must introspect to a Cap'n Proto struct whose
/// display name is prefixed with the schema file the descriptor claims. The
/// `.src_prefix("schemas")` in `build.rs` guarantees the display name is
/// `"{file}.capnp:{TypePath}"`, so this ties each registry root to the right
/// `.capnp` file even where the Rust type name and capnp struct name differ
/// (e.g. `StackListRequest` -> `node.capnp:StackListRequest`).
#[test]
fn payload_descriptors_resolve_and_point_at_their_schema_file() {
    for m in METHODS {
        for pd in m.payloads.descriptors() {
            let display = display_name(pd);
            let prefix = format!("{}:", pd.schema_file);
            assert!(
                display.starts_with(&prefix),
                "{} ({}) introspects to {:?}, expected prefix {:?}",
                pd.rust_type,
                m.name,
                display,
                prefix,
            );
        }
    }
}

/// `SCHEMA_SOURCES` must key exactly the on-disk `schemas/*.capnp` files and
/// cover every `schema_file` referenced by a descriptor, with non-empty
/// contents.
#[test]
fn schema_sources_cover_the_schemas_dir() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/schemas");
    let on_disk: BTreeSet<String> = std::fs::read_dir(dir)
        .expect("schemas dir is readable")
        .map(|e| {
            e.expect("dir entry")
                .file_name()
                .into_string()
                .expect("UTF-8 name")
        })
        .filter(|n| {
            Path::new(n)
                .extension()
                .is_some_and(|extension| extension == "capnp")
        })
        .collect();

    let keys: BTreeSet<String> = SCHEMA_SOURCES.iter().map(|(k, _)| k.to_string()).collect();
    assert_eq!(
        keys, on_disk,
        "SCHEMA_SOURCES keys must equal schemas/*.capnp"
    );

    for (name, source) in SCHEMA_SOURCES {
        assert!(!source.is_empty(), "{name} source is empty");
    }

    for m in METHODS {
        for pd in m.payloads.descriptors() {
            assert!(
                keys.contains(pd.schema_file),
                "{} references schema {} which is not in SCHEMA_SOURCES",
                pd.rust_type,
                pd.schema_file,
            );
        }
    }
}

/// Spot-check six empty, trivially constructible codecs: each round-trips,
/// and the registry's introspected root of each is exactly the capnp struct
/// the codec name implies, so a codec silently repointing at another root
/// shows up here as a display-name mismatch.
/// [`payload_descriptors_resolve_and_point_at_their_schema_file`] checks every
/// payload at the file level.
#[test]
fn spot_check_codec_roundtrip_and_registry_root() {
    // Each is an empty unit-struct codec, so the bare type name is also a
    // value. `encode()` borrows, then `decode()` reconstructs from the bytes.
    macro_rules! roundtrip {
        ($ty:ident) => {{
            let value = crate::encoding::$ty;
            let payload = value.encode().expect("encode");
            let round = crate::encoding::$ty::decode(payload.as_ref()).expect("decode");
            assert_eq!(round, value, concat!(stringify!($ty), " round-trip"));
        }};
    }
    roundtrip!(HealthRequest);
    roundtrip!(InfoRequest);
    roundtrip!(RepoListRequest);
    roundtrip!(StackResetRequest);
    roundtrip!(StackTopicsRequest);
    roundtrip!(RepoRefreshGoal);

    // Registry root points at exactly the named capnp struct (file:Type).
    let expected: &[(&MethodDescriptor, &str)] = &[
        (ServiceId::Health.descriptor(), "health.capnp:HealthRequest"),
        (ServiceId::Info.descriptor(), "info.capnp:InfoRequest"),
        (
            ServiceId::RepoList.descriptor(),
            "repo.capnp:RepoListRequest",
        ),
        (
            ServiceId::StackReset.descriptor(),
            "node.capnp:StackResetRequest",
        ),
        (
            ServiceId::StackTopics.descriptor(),
            "topics.capnp:StackTopicsRequest",
        ),
        (
            ServiceId::InstanceClock.descriptor(),
            "topics.capnp:InstanceClockRequest",
        ),
        (
            ServiceId::NodeTopicStats.descriptor(),
            "topics.capnp:NodeTopicStatsRequest",
        ),
        (
            ActionId::RepoRefresh.descriptor(),
            "repo.capnp:RepoRefreshGoal",
        ),
    ];
    for (method, want) in expected {
        let pd = match &method.payloads {
            Payloads::Service { request, .. } => request,
            Payloads::Action { goal, .. } => goal,
            Payloads::Topic { message } => message,
        };
        assert_eq!(&display_name(pd), want, "{} root display name", method.name);
    }
}

/// `TypeId` handles are stable and distinct per codec struct (sanity check
/// that the `pd!` macro wired distinct types, not the same one twice).
#[test]
fn type_ids_are_distinct_per_payload() {
    let Payloads::Service { request, response } = &ServiceId::Clock.descriptor().payloads else {
        panic!("clock service payloads");
    };
    assert_ne!((request.rust_type_id)(), (response.rust_type_id)());
}
