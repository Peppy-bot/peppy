//! Test-support fixtures shared across the Peppy workspaces. They live in a
//! crate of their own so that a release build of `config` never carries them.
//!
//! The pure-`std` helpers ([`assert_contains_all`], [`test_tmp_root`],
//! [`seed_workspace_lockfile`]) are always available. The git-repo and node-config-template fixtures need
//! libgit2 + askama and so live behind the `git_fixtures` feature, so consumers
//! that only need a scratch dir (e.g. `containers`, `generator`) don't link
//! libgit2. The generators of message formats for property tests need
//! `hegeltest` and live behind the `generators` feature. The held loopback
//! port needs a tokio socket and lives behind the `loopback_port` feature.

#![forbid(unsafe_code)]

mod assertions;
mod offline_build;
mod scratch;
mod wire;

pub use assertions::*;
pub use offline_build::*;
pub use scratch::*;
pub use wire::*;

#[cfg(feature = "git_fixtures")]
mod fixtures;
#[cfg(feature = "git_fixtures")]
pub use fixtures::*;

#[cfg(feature = "generators")]
mod generators;
#[cfg(feature = "generators")]
pub use generators::*;

#[cfg(feature = "loopback_port")]
mod loopback_port;
#[cfg(feature = "loopback_port")]
pub use loopback_port::*;
