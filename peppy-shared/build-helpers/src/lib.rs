//! Generic build-script helpers shared across peppy crates.
//!
//! This crate lives in `peppy-shared` so it sits at the bottom of the
//! dependency graph: both the `peppy` workspace crates and the
//! `peppy-shared` crates depend on it, never the other way around. Helpers
//! that are specific to a single `peppy` crate (for example the peppylib
//! native-extension rebuild policy) live in their own crate next to that
//! consumer instead, so this crate stays free of reverse paths into `peppy`.
//!
//! Functionality is grouped into focused submodules and re-exported flat so
//! build scripts call `build_helpers::<fn>`.

#![forbid(unsafe_code)]

mod cargo;
mod command;
mod download;
mod fs;
mod hash;
mod progress;

pub use cargo::{
    CrateSource, GitCommit, LockedCommitsError, LockedSourceError, Lockfile,
    UnsupportedCapnpTarget, agreed_locked_git_commit, build_target_triple,
    bundled_capnp_for_embedding, cargo_install_binary, embed_git_tag, host_capnp_for_execution,
    locked_git_commit, lockfiles_building_path_package, peppy_shared_dir,
};
pub use command::{CommandOutput, run_command, run_command_streaming, run_command_with_timeout};
pub use download::{CURL_DOWNLOAD_OPTIONS, download_file};
pub use fs::{
    acquire_file_lock, cache_dir, copy_if_changed, move_file, set_executable, write_if_changed,
};
pub use hash::verify_sha256;
pub use progress::report_progress;
