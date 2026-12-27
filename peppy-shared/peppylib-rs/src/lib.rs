// Denies `unsafe` crate-wide. Two scoped `#[expect(unsafe_code)]` opt out:
// - the segment allocator of `encoding::wire_message`, which writes a message
//   straight into its wire buffer: `capnp::message::Allocator` is an `unsafe`
//   trait. It is the only `unsafe` in production code.
// - the fd-limit helper of the `testing` module, whose FFI has no safe
//   equivalent. The `testing` feature is enabled via dev-dependencies only, so
//   no production build compiles it.
#![deny(unsafe_code)]

mod error;

pub mod core_node;
pub mod encoding;
pub mod lost_output;
pub mod messaging;
pub mod runtime;
pub mod services;
pub use error::{Error as PeppyError, ParameterDeserializationError, Result as PeppyResult};
pub use messaging::{
    ActionMessenger, CoreNodePresence, CoreNodePresenceMessenger, LivelinessEvent, LivelinessToken,
    LivelinessWatch, MessengerHandle, ServiceMessenger, SessionScope, TopicMessenger,
    TopicPublisher,
};
pub mod config;
pub mod types;
pub mod write_access;

// Core node helpers, namespaced by subsystem: `peppylib::datastore::store`,
// `peppylib::clock::subscribe`, `peppylib::stack::list`, and their types. Each
// is a crate-root module so there is a single public path per subsystem (the
// raw wire transport stays under `peppylib::core_node::transport`). `info` is a
// single verb-less call, so it stays flat as a function rather than a module.
pub mod clock;
pub mod datastore;
mod info;
pub mod stack;
pub use info::info;

// Node-invariant test machinery (ephemeral router, mock cores, harness core)
// for generated per-node test code and this workspace's own suites. Gated so
// none of it can reach a production binary: node crates enable the feature
// via `[dev-dependencies]`, which `cargo build` never resolves.
#[cfg(feature = "testing")]
pub mod testing;

pub use types::{Message, Payload};

mod capnp_generated;

// capnpc writes paths that start at the crate root (`crate::<name>_capnp`), so
// the generated modules are in scope here.
use capnp_generated::{
    action_cancel_capnp, binding_update_capnp, endpoints_capnp, health_capnp,
    observation_update_capnp, peer_update_capnp, slot_update_capnp,
};
