//! Shared helpers for the `tests/*.rs` integration tests: where the example
//! node configs shipped inside this crate live, and how to find them.

use peppy_config_model::consts::NODE_CONFIG_FILE;
use std::path::{Path, PathBuf};

/// The directory of the example node configs (`examples/nodes_example_1/`).
pub(crate) fn examples_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("nodes_example_1")
}

/// Walk `root` recursively and collect every file named `peppy.json5`, in
/// path order.
pub(crate) fn find_node_configs(root: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|name| name == NODE_CONFIG_FILE)
        })
        .map(walkdir::DirEntry::into_path)
        .collect()
}
