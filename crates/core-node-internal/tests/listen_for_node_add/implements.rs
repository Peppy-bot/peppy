//! Tests for `node_add` with `manifest.implements`.
//!
//! `node_add` copies the source to a temp working dir and *regenerates*
//! peppygen there before handing off to `node_build`. That regeneration
//! resolves the produced-side contract entries of `manifest.implements` as
//! well as `depends_on`, so the staged peppygen nests each contract-backed
//! topic and service under its link
//! (`peppygen::emitted_topics::<link_id>::<topic>`), the layout node code
//! compiles against inside the container. Without those entries the
//! generator never sees the contract-backed topics/services and the peppygen
//! has a flat layout (`emitted_topics.rs` is empty). A sync followed by a
//! build on a developer's workstation does not go through this path, so it
//! cannot show such a gap.
//!
//! These tests assert against the daemon-staged working dir directly
//! (via `pending_working_dir`), so they check the add path on its own,
//! whatever `sync` does.
use super::*;
use common::TestPackagesCache;

const CONTRACT_BODY: &str = r#"{
    peppy_schema: "contract/v1",
    manifest: { name: "uvc_camera", tag: "v1", description: ["A test contract."] },
    interfaces: {
        topics: { emits: [
            { name: "video_stream", description: "A test topic.", qos_profile: "sensor_data" }
        ] },
        services: [
            { name: "video_stream_info", description: "A test service." }
        ]
    }
}"#;

const NODE_BODY: &str = r#"{
    peppy_schema: "node/v1",
    manifest: {
        name: "fake_uvc_camera", tag: "v1", description: ["A test node."],
        implements: [
            { name: "uvc_camera", tag: "v1", link_id: "cam" }
        ]
    },
    interfaces: {
        topics: {
            emits: [ { link_id: "cam", name: "video_stream" } ]
        },
        services: {
            exposes: [ { link_id: "cam", name: "video_stream_info" } ]
        }
    },
    execution: {
        language: "rust",
        run_cmd: ["sleep", "10"]
    }
}"#;

/// `node_add` must resolve the contract-backed entries and pass the
/// resolved topics/services to the generator so the staged peppygen nests
/// artifacts under `{category}/{link_id}/`. For a node whose only
/// contributions come through an implemented contract, the working dir's
/// `emitted_topics.rs` and `exposed_services.rs` are otherwise empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_add_generates_contract_backed_modules_in_working_dir() {
    let started = start_core_node_with_mock_messenger().await;
    let node_stack = started.node_stack.clone();
    let peppy_dirs = started.peppy_dirs.clone();

    // Stage the contract on disk plus an fs-backed cache entry so
    // `resolve_implements` can find it.
    let contract_dir = TempDir::new().expect("contract tempdir");
    let contract_path = contract_dir.path().join("uvc_camera.json5");
    std::fs::write(&contract_path, CONTRACT_BODY).expect("write contract");

    TestPackagesCache::new()
        .contract_fs_entry("uvc_camera", "v1", &contract_path, CONTRACT_BODY)
        .write(&peppy_dirs);

    let node_dir = TempDir::new().expect("node tempdir");
    write_peppy_json5(node_dir.path(), NODE_BODY);

    let add_result = send_node_add_and_wait(
        &started.caller_handle,
        &started.core_node_name,
        node_dir.path(),
        GOAL_TIMEOUT,
        RESULT_TIMEOUT,
        None,
    )
    .await
    .expect("node_add request should complete");

    add_result.completed();

    // The add path stashes its temp working dir on the entity so a
    // later `node_build` can reuse the prepared sources. Inspect that
    // staged copy; that's the directory apptainer will copy into the
    // container, so it's the one that must contain the nested
    // peppygen modules.
    let entity = node_stack
        .find("fake_uvc_camera", "v1")
        .expect("entity should be in the stack after add");
    let working_dir = entity
        .read()
        .pending_working_dir()
        .expect("add should have staged a working dir for the build phase")
        .path()
        .to_path_buf();

    let peppygen_src = working_dir.join(PEPPYGEN_OUTPUT_PATH).join("src");

    let emitted_topics = std::fs::read_to_string(peppygen_src.join("emitted_topics.rs"))
        .expect("emitted_topics.rs should exist in staged peppygen");
    assert!(
        emitted_topics.contains("pub mod cam;"),
        "emitted_topics.rs should declare the slot module `cam`; got:\n{emitted_topics}"
    );
    assert!(
        peppygen_src
            .join("emitted_topics/cam/video_stream.rs")
            .is_file(),
        "expected nested `emitted_topics/cam/video_stream.rs` \
         in staged peppygen at {}",
        peppygen_src.display(),
    );

    let exposed_services = std::fs::read_to_string(peppygen_src.join("exposed_services.rs"))
        .expect("exposed_services.rs should exist in staged peppygen");
    assert!(
        exposed_services.contains("pub mod cam;"),
        "exposed_services.rs should declare the slot module `cam`; got:\n{exposed_services}"
    );
    assert!(
        peppygen_src
            .join("exposed_services/cam/video_stream_info.rs")
            .is_file(),
        "expected nested `exposed_services/cam/video_stream_info.rs` \
         in staged peppygen at {}",
        peppygen_src.display(),
    );
}
