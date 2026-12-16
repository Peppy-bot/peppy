//! A Python node that asks for the codec API (`execution.codec_api: true`)
//! gets `peppylib.codec` and the Cap'n Proto compiler of its platform: it
//! parses a contract that the node was not built with and lays out a
//! message of it at run time, with no compiler from the environment.

use config::consts::NODE_CONFIG_FILE;
use config::node::PeppygenLanguage;
use daemon_config::consts::PEPPYLIB_OUTPUT_PATH;
use std::fs;
use std::process::Command;
use tempfile::TempDir;

use crate::helpers;

const NODE_CONFIG: &str = r#"{
  peppy_schema: "node/v1",
  manifest: { name: "codec_node", tag: "v1", description: ["A test node."] },
  execution: {
    language: "python",
    run_cmd: ["uv", "run", "python", "main.py"],
    codec_api: true,
  },
}"#;

const SCRIPT: &str = r#"
from peppylib import codec

contract = codec.Contract.parse('''{
    peppy_schema: "contract/v1",
    manifest: { name: "arm", tag: "v1", description: ["An arm."] },
    interfaces: {
        services: [{
            name: "home",
            description: "Send the arm home.",
            request_message_format: {
                speed: "f32",
                item: { $type: "string", $marks: ["item_id"] },
            },
        }],
    },
}''')
assert contract.field_marks("service", "home", "request", ["item"]) == ["item_id"]
assert contract.member_description("service", "home") == "Send the arm home."
request = codec.MessageCodec("home_request", contract.message_format("service", "home", "request"))
value = {"speed": 0.5, "item": "cup"}
assert request.decode(request.encode(value)) == value
"#;

#[test]
fn a_python_node_that_asks_for_the_codec_api_lays_out_a_contract_at_run_time() {
    let temp_dir = TempDir::new_in(config_test_support::test_tmp_root())
        .expect("failed to create temp directory");
    let node_dir = temp_dir.path();
    let peppy_home = TempDir::new_in(config_test_support::test_tmp_root())
        .expect("failed to create temp directory");
    fs::write(node_dir.join(NODE_CONFIG_FILE), NODE_CONFIG).expect("writes peppy.json5");

    helpers::generate_test_peppygen_lib(PeppygenLanguage::Python, node_dir, Vec::new())
        .expect("the library generates");
    let package = node_dir.join(PEPPYLIB_OUTPUT_PATH).join("peppylib");
    assert!(package.join("codec.py").is_file());
    assert!(package.join("capnp_compiler").is_file());

    helpers::init_python_user_node(node_dir);
    helpers::init_python_project_venv(node_dir);
    let output = Command::new(node_dir.join(".venv/bin/python"))
        .args(["-c", SCRIPT])
        .current_dir(node_dir)
        .env_remove(peppy_codec::compiler::CAPNP_BINARY_PATH_ENV)
        .env(config::consts::PEPPY_HOME_ENV, peppy_home.path())
        .output()
        .expect("failed to run venv python");
    assert!(
        output.status.success(),
        "the codec API of the node failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let extracted: Vec<String> = fs::read_dir(peppy_home.path().join("bin"))
        .expect("the codec extracts the compiler into the bin directory of PEPPY_HOME")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        extracted
            .iter()
            .any(|name| name.starts_with("peppy_capnp_")),
        "{extracted:?}"
    );
}

/// A Python node that emits the optional-scalar fixture of the codec and
/// asks for the codec API.
fn optional_scalars_node_config() -> String {
    format!(
        r#"{{
  peppy_schema: "node/v1",
  manifest: {{ name: "optional_node", tag: "v1", description: ["A test node."] }},
  interfaces: {{
    topics: {{
      emits: [{{
        name: "optional_scalars",
        description: "A test topic.",
        message_format: {format},
      }}],
    }},
  }},
  execution: {{
    language: "python",
    run_cmd: ["uv", "run", "python", "main.py"],
    codec_api: true,
  }},
}}"#,
        format = helpers::OPTIONAL_SCALARS_FORMAT
    )
}

/// Builds each value of `argv[2]` with the generated `build_message` of the
/// `optional_scalars` topic and with the codec of the format `argv[1]`, and
/// requires the same bytes of both.
const OPTIONAL_SCALARS_SCRIPT: &str = r#"
import json
import sys

from peppylib import codec
from peppygen.emitted_topics import optional_scalars as topic

messages = codec.MessageCodec("optional_scalars_message", json.loads(sys.argv[1]))
SCALARS = (
    "flag", "tiny", "small", "medium", "big", "tiny_signed", "small_signed",
    "medium_signed", "big_signed", "ratio", "precise",
)
DECIMAL_STRINGS = ("big", "big_signed")


def scalar(value, name):
    if name not in value:
        return None
    return int(value[name]) if name in DECIMAL_STRINGS else value[name]


def arguments(value):
    pose = value["pose"]
    maybe_pose = value.get("maybe_pose")
    maybe_track = value.get("maybe_track")
    return dict(
        label=value["label"],
        **{name: scalar(value, name) for name in SCALARS},
        pose=topic.MessagePose(
            x_m=pose["x_m"], yaw=pose.get("yaw"), armed=pose.get("armed"),
            optional_bool=topic.MessagePoseOptionalBool(value=pose["optional_bool"]["value"]),
        ),
        samples=[
            topic.MessageSamplesItem(value=sample["value"], attempts=sample.get("attempts"))
            for sample in value["samples"]
        ],
        maybe_pose=None if maybe_pose is None else topic.MessageMaybePose(
            yaw=maybe_pose.get("yaw"), armed=maybe_pose.get("armed"),
        ),
        maybe_track=None if maybe_track is None else topic.MessageMaybeTrack(
            points=[
                topic.MessageMaybeTrackPointsItem(x_m=point["x_m"], attempts=point.get("attempts"))
                for point in maybe_track["points"]
            ]
        ),
        optional_float64=topic.MessageOptionalFloat64(value=value["optional_float64"]["value"]),
    )


for value in json.loads(sys.argv[2]):
    generated = topic.build_message(**arguments(value))
    assert generated == messages.encode(value), value["label"]
    assert messages.decode(generated) == value, value["label"]
    print(f"optional scalars {value['label']}: the generated bytes are the codec's bytes")
"#;

/// The generated Python writer of the optional-scalar fixture and the codec
/// write the same bytes for every optional scalar present, present at zero
/// and absent, and the codec reads the generated bytes back to each value.
#[test]
fn the_generated_python_writer_and_the_codec_write_the_same_optional_scalars() {
    let temp_dir = TempDir::new_in(config_test_support::test_tmp_root())
        .expect("failed to create temp directory");
    let node_dir = temp_dir.path();
    let peppy_home = TempDir::new_in(config_test_support::test_tmp_root())
        .expect("failed to create temp directory");
    fs::write(
        node_dir.join(NODE_CONFIG_FILE),
        optional_scalars_node_config(),
    )
    .expect("writes peppy.json5");
    helpers::generate_test_peppygen_lib(PeppygenLanguage::Python, node_dir, Vec::new())
        .expect("the library generates");
    helpers::init_python_user_node(node_dir);
    helpers::init_python_project_venv(node_dir);

    let format: config::node::MessageFormat =
        serde_json5::from_str(helpers::OPTIONAL_SCALARS_FORMAT).expect("the fixture parses");
    let format = serde_json::to_string(&format).expect("the format serializes");
    let values = format!("[{}]", helpers::OPTIONAL_SCALARS_VALUES.join(","));
    let output = Command::new(node_dir.join(".venv/bin/python"))
        .args(["-c", OPTIONAL_SCALARS_SCRIPT, &format, &values])
        .current_dir(node_dir)
        .env_remove(peppy_codec::compiler::CAPNP_BINARY_PATH_ENV)
        .env(config::consts::PEPPY_HOME_ENV, peppy_home.path())
        .output()
        .expect("failed to run venv python");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "the generated bytes and the codec's bytes differ\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for case in ["present", "zero", "absent"] {
        assert!(
            stdout.contains(&format!(
                "optional scalars {case}: the generated bytes are the codec's bytes"
            )),
            "{stdout}"
        );
    }
}
