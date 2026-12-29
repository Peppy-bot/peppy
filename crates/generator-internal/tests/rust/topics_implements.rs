//! Reproduces the `realsense_d435` example from the implements spec: a node
//! that emits its own `video_stream` topic and also implements three
//! contracts (`depth_camera:v1`, `depth_camera:v2`, `uvc_camera:v1`), each
//! of which exposes a `video_stream` topic with a distinct shape.
//!
//! We feed the resolved `DeploymentInterface`s directly to
//! `generate_peppygen_lib` (the cache-loading side is exercised by the sync
//! unit tests in `core-node-internal`), and verify:
//!   1. The generated file layout nests contract-backed artifacts under
//!      `emitted_topics/{link_id}/{topic}.rs` while keeping the native
//!      artifact at `emitted_topics/{topic}.rs`.
//!   2. Each `mod.rs` declares the right children.
//!   3. The rendered `declare_publisher` inside each leaf publishes at its own
//!      address: the endpoint of the slot for a contract-backed leaf, and
//!      `SenderTarget::node("name", "tag")?` for the native one.

use crate::helpers::{generate_test_peppygen_lib, prepare_directories};
use crate::implements_fixtures::{contract_backed_topic, make_video_stream_topic};
use config::node::PeppygenLanguage;
use std::fs;
use tempfile::TempDir;

const NODE_CONFIG: &str = r#"{
  peppy_schema: "node/v1",
  manifest: {
    name: "realsense_d435",
    tag: "v1",
    description: ["A test node."],
  },
  execution: {
    language: "rust",
    run_cmd: ["./target/release/realsense_d435"]
  },
  interfaces: {
    topics: {
      emits: [
        {
          name: "video_stream",
          description: "A test topic.",
          qos_profile: "sensor_data",
          message_format: { native_marker: "u32" }
        }
      ]
    }
  }
}
"#;

/// `Realsense_d435` scenario for the Rust generator: one native `video_stream`
/// publisher plus three resolved contract-backed interfaces (`depth_camera:v1`,
/// `depth_camera:v2`, `uvc_camera:v1`) each shaped as `video_stream` with a
/// distinguishing marker field. Verifies that:
///   1. Conformed artifacts nest under `emitted_topics/{link_id}/{topic}.rs`
///      while the native artifact stays flat at `emitted_topics/{topic}.rs`.
///   2. Each container `mod.rs` declares its direct child modules, and the
///      top-level `emitted_topics.rs` lists the native leaf plus one entry per
///      implemented contract directory.
///   3. Each contract-backed leaf publishes at the endpoint of its slot, and
///      the native leaf as `SenderTarget::node("name", "tag")?`.
///   4. The per-interface marker fields land in their own files, proof the
///      four artifacts weren't cross-wired during generation.
#[test]
fn nests_contract_backed_topics_under_link_id() {
    let temp_dir = TempDir::new_in(config_test_support::test_tmp_root()).expect("temp dir");
    let (_output_dir, user_node, peppy_node_config) = prepare_directories(&temp_dir);
    fs::write(&peppy_node_config, NODE_CONFIG).expect("write node config");

    let extras = vec![
        contract_backed_topic(
            "depth_v1",
            "depth_camera",
            "v1",
            make_video_stream_topic("depth_v1_marker"),
        ),
        contract_backed_topic(
            "depth_v2",
            "depth_camera",
            "v2",
            make_video_stream_topic("depth_v2_marker"),
        ),
        contract_backed_topic(
            "uvc_v1",
            "uvc_camera",
            "v1",
            make_video_stream_topic("uvc_v1_marker"),
        ),
    ];

    generate_test_peppygen_lib(PeppygenLanguage::Rust, &user_node, extras)
        .expect("generation should succeed");

    let src = user_node
        .join(config::consts::PEPPYGEN_OUTPUT_PATH)
        .join("src");
    let emit_dir = src.join("emitted_topics");

    // Native artifact lives flat under `emitted_topics/`.
    let native_path = emit_dir.join("video_stream.rs");
    assert!(
        native_path.exists(),
        "native video_stream.rs should exist at {native_path:?}",
    );

    // Conformed artifacts nest under `<link_id>/`.
    let depth_v1 = emit_dir.join("depth_v1/video_stream.rs");
    let depth_v2 = emit_dir.join("depth_v2/video_stream.rs");
    let uvc_v1 = emit_dir.join("uvc_v1/video_stream.rs");
    for path in [&depth_v1, &depth_v2, &uvc_v1] {
        assert!(path.exists(), "expected contract-backed topic at {path:?}");
    }

    // Each slot's `mod.rs` declares its leaf module.
    let depth_v1_mod =
        fs::read_to_string(emit_dir.join("depth_v1/mod.rs")).expect("depth_v1/mod.rs should exist");
    assert!(
        depth_v1_mod.contains("pub mod video_stream;"),
        "depth_v1/mod.rs missing video_stream: {depth_v1_mod}",
    );
    let depth_v2_mod =
        fs::read_to_string(emit_dir.join("depth_v2/mod.rs")).expect("depth_v2/mod.rs should exist");
    assert!(
        depth_v2_mod.contains("pub mod video_stream;"),
        "depth_v2/mod.rs missing video_stream: {depth_v2_mod}",
    );

    // The category file at `src/emitted_topics.rs` lists the four entries:
    // the native leaf and the three slot directories.
    let category_mod =
        fs::read_to_string(src.join("emitted_topics.rs")).expect("emitted_topics.rs should exist");
    for expected in [
        "pub mod video_stream;",
        "pub mod depth_v1;",
        "pub mod depth_v2;",
        "pub mod uvc_v1;",
    ] {
        assert!(
            category_mod.contains(expected),
            "emitted_topics.rs missing `{expected}`:\n{category_mod}",
        );
    }

    // The native leaf publishes as the node, `SenderTarget::node("name", "tag")?`,
    // and each conformed leaf at the endpoint of its slot, which holds the
    // contract.
    let native_src = fs::read_to_string(&native_path).expect("read native");
    assert!(
        native_src.contains("TopicMessenger::declare_publisher"),
        "native source should call TopicMessenger::declare_publisher:\n{native_src}",
    );
    assert!(
        native_src.contains("SenderTarget::node("),
        "native leaf should pass `SenderTarget::node(...)`:\n{native_src}",
    );

    let depth_v1_src = fs::read_to_string(&depth_v1).expect("read depth v1");
    assert!(
        depth_v1_src.contains("declare_endpoint_publisher")
            && depth_v1_src.contains("device_endpoint(\"depth_v1\")"),
        "depth_v1 leaf should publish at the endpoint of its slot:\n{depth_v1_src}",
    );

    let depth_v2_src = fs::read_to_string(&depth_v2).expect("read depth v2");
    assert!(
        depth_v2_src.contains("declare_endpoint_publisher")
            && depth_v2_src.contains("device_endpoint(\"depth_v2\")"),
        "depth_v2 leaf should publish at the endpoint of its slot:\n{depth_v2_src}",
    );

    let uvc_v1_src = fs::read_to_string(&uvc_v1).expect("read uvc v1");
    assert!(
        uvc_v1_src.contains("declare_endpoint_publisher")
            && uvc_v1_src.contains("device_endpoint(\"uvc_v1\")"),
        "uvc_v1 leaf should publish at the endpoint of its slot:\n{uvc_v1_src}",
    );

    // Distinguishing fields preserve per-leaf message format identity, a
    // belt-and-suspenders check that we didn't accidentally cross-wire the
    // four artifacts.
    assert!(
        native_src.contains("native_marker"),
        "native source should carry its distinguishing field:\n{native_src}",
    );
    assert!(
        depth_v1_src.contains("depth_v1_marker"),
        "depth_v1 source should carry its distinguishing field",
    );
    assert!(
        depth_v2_src.contains("depth_v2_marker"),
        "depth_v2 source should carry its distinguishing field",
    );
    assert!(
        uvc_v1_src.contains("uvc_v1_marker"),
        "uvc_v1 source should carry its distinguishing field",
    );
}

/// Exercises hyphen-to-underscore normalization of the slot `link_id` for the
/// Rust generator: a `link_id` `depth-beta` becomes the directory `depth_beta`
/// (Rust module names can't carry hyphens) while `declare_publisher` names the
/// slot by its literal `link_id`.
#[test]
fn hyphenated_link_id_lands_in_underscore_directory() {
    let temp_dir = TempDir::new_in(config_test_support::test_tmp_root()).expect("temp dir");
    let (_output_dir, user_node, peppy_node_config) = prepare_directories(&temp_dir);
    fs::write(&peppy_node_config, NODE_CONFIG).expect("write node config");

    let extras = vec![contract_backed_topic(
        "depth-beta",
        "depth_camera",
        "v1-beta",
        make_video_stream_topic("hyphen_marker"),
    )];

    generate_test_peppygen_lib(PeppygenLanguage::Rust, &user_node, extras)
        .expect("generation should succeed");

    let emit_dir = user_node
        .join(config::consts::PEPPYGEN_OUTPUT_PATH)
        .join("src")
        .join("emitted_topics");
    let leaf = emit_dir.join("depth_beta/video_stream.rs");
    assert!(
        leaf.exists(),
        "hyphenated link_id should land in an underscored dir at {leaf:?}",
    );
    let src = fs::read_to_string(&leaf).expect("read leaf");
    assert!(
        src.contains("device_endpoint(\"depth-beta\")"),
        "the generated code names the slot by its raw link_id:\n{src}",
    );
}
