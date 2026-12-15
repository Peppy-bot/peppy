//! Pins the fixture schemas the typed round-trip test compiles at build
//! time to what the schema renderer emits for the fixture formats today.
//!
//! `build.rs` compiles each `tests/fixtures/<name>.capnp` into typed
//! accessors; this test proves that the fixture directory holds one such
//! schema for each fixture format `tests/fixtures/<name>.json5`, and that
//! it is the renderer's output for that format, so the accessors the codec
//! is compared against are the ones a generated node gets. Regenerate the
//! schemas with
//! `UPDATE_CODEC_GOLDENS=1 cargo test -p peppy-codec --test schema_golden`.

use config::node::MessageFormat;
use peppy_codec::schema::MessageSchema;
use std::path::PathBuf;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

/// The name of each file under the fixture directory with `extension`, in
/// order.
fn fixtures_with(extension: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(fixtures_dir())
        .expect("the fixture directory is readable")
        .map(|entry| entry.expect("the fixture directory lists").path())
        .filter(|path| path.extension().is_some_and(|found| found == extension))
        .map(|path| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .expect("a fixture is named in UTF-8")
                .to_owned()
        })
        .collect();
    names.sort();
    names
}

#[test]
fn fixture_schemas_are_what_the_renderer_emits() {
    let update = std::env::var_os("UPDATE_CODEC_GOLDENS").is_some();
    let formats = fixtures_with("json5");
    for name in &formats {
        let format_path = fixtures_dir().join(format!("{name}.json5"));
        let schema_path = fixtures_dir().join(format!("{name}.capnp"));
        let format: MessageFormat = serde_json5::from_str(
            &std::fs::read_to_string(&format_path).expect("the fixture format is readable"),
        )
        .expect("the fixture format parses");
        let rendered = MessageSchema::render(name, &format)
            .expect("the fixture format renders")
            .text()
            .to_string();
        if update {
            std::fs::write(&schema_path, &rendered).expect("the golden is writable");
            continue;
        }
        let committed = std::fs::read_to_string(&schema_path).unwrap_or_else(|_| {
            panic!(
                "{} is missing; regenerate with UPDATE_CODEC_GOLDENS=1",
                schema_path.display()
            )
        });
        assert_eq!(
            committed,
            rendered,
            "{} differs from the renderer's output; regenerate with UPDATE_CODEC_GOLDENS=1",
            schema_path.display()
        );
    }
    assert_eq!(
        fixtures_with("capnp"),
        formats,
        "each fixture schema that build.rs compiles is the schema of a fixture format"
    );
}
