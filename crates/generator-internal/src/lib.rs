#![forbid(unsafe_code)]
//! Generates a node's `peppygen` interface library (Rust or Python) from its `peppy.json5`.
//!
//! # Entry point
//! [`generate_peppygen_lib`] is the single function consumers call. It reads the node config,
//! collects exposed + consumed interfaces, runs the selected [`LanguageGenerator`] backend, and
//! writes the library to `<node_dir>/.peppy/libs/peppygen` (vendoring peppylib + deps). See its
//! own docs for the full filesystem-effect surface.
//!
//! # Backends
//! [`RustGenerator`] and [`PythonGenerator`] implement [`LanguageGenerator`]. Construct via
//! `new()` / `Default`, optionally configure with `set_parameters` (both) / `set_container`
//! (Python) in any order, register interfaces, then `build()` (which consumes the generator).
//! Most callers never touch the backends directly; harnesses that build a node from
//! hand-picked interfaces do (the core-node latency harness, the peppy MCP full-stack test,
//! and this crate's own tests and example).
//!
//! # Value objects the caller builds
//! [`DeploymentInterface`] wraps an [`InterfaceVariant`]; consumed variants carry a
//! [`DependencyContext`] (`native` / `contract`, each carrying the consumer
//! manifest `link_id`). [`ContractOrigin`] tags contract-backed artifacts and carries the
//! failure kinds of their contract.
//! [`ConsumedActionMessage`] bundles an action's goal/feedback/result formats. [`DeviceSlot`] and
//! [`CommandSlot`] each carry every consumer-emitted topic of one contract slot, on the side of
//! the node that takes the commands and of a node that writes or reads them. These types form
//! the deliberate, semver-relevant assembly contract between this crate and its consumer: their
//! public fields are the construction protocol, so changes to them are breaking changes.
//!
//! # Misc
//! [`CrateDeployMode`] (`Symlink` default / `Copy` for containers) controls vendoring.
//! [`GeneratorError`] is the error type (re-exported for `#[from]`).
//!
//! The internal `generator` module is intentionally **private**, so any `pub` inside it stays
//! crate-internal; the crate's true external surface is exactly the re-exports below.

mod error;
mod generator;

pub use error::Error as GeneratorError;

pub use generator::common::CodecApi;
pub use generator::common::{CrateDeployMode, NodeTree};
pub use generator::generate_peppygen_lib;
pub use generator::python::{
    PythonGenerator, embeds_linux_peppylib, restage_peppylib_for_platform,
};
pub use generator::rust::RustGenerator;
pub use generator::types::{
    CommandSlot, CommandTopic, ConsumedActionMessage, ContractOrigin, DependencyContext,
    DeploymentInterface, DeviceSlot, InterfaceVariant, LanguageGenerator, PeerContext,
    WrittenCommands,
};
