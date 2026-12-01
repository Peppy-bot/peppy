// The MockAdapter in-process backend is compiled into every build alongside the
// zenoh transport, but it is not a standalone zenoh-less build target: the mock
// uses tokio's `time` and multi-thread runtime, which this crate only obtains
// transitively through the `zenoh` dependency. A `--no-default-features` build
// (no zenoh) therefore does not compile. Every supported configuration enables
// `zenoh` (the default). See the `tokio` note in Cargo.toml.

// `deny` rather than `forbid` so exactly one scoped opt-out can exist: the
// `pre_exec` + `prctl(PR_SET_PDEATHSIG)` block in `zenohd::spawner` that lets
// the kernel end a managed router when its owner process dies without running
// any Drop. `pre_exec` is unsafe by signature; any other unsafe stays denied
// crate-wide (mirrors peppylib-rs's policy).
#![deny(unsafe_code)]

mod adapters;
mod call_proof;
mod declared;
mod error;
mod failure;
mod probe;
mod router_id;
mod subscription_buffer;
mod topic_stats;
mod types;
mod wire;
#[cfg(feature = "zenoh")]
mod zenoh_config;
#[cfg(feature = "zenoh")]
mod zenohd;

/// The validated project namespace applied to an application session.
/// Defined in `config::namespace`; re-exported here so
/// callers that drive pmi's session constructors (e.g. peppylib) can name it
/// through pmi alone.
pub use call_proof::{
    CallProof, CallProofDecodeError, CallReceiver, CallSigner, CallSigning, ClientCredential,
    ClientKey, ClientPublicKey, CredentialError, NONCE_LEN, PUBLIC_KEY_LEN, SIGNATURE_LEN,
    SignedCall, unix_millis,
};
pub use config::namespace::Namespace;
/// The full `(core_node, instance_id)` producer wire address taken by the
/// sender constructors. Defined in `config` (the serialized layer); re-exported
/// here so pmi's public API is nameable through pmi alone.
pub use config::runtime::ProducerRef;
pub use error::Error as PeppyMessagingInterfaceError;
pub use failure::{Failure, FailureDecodeError};
pub use probe::{MAX_PROBE_REPLY_SIZE, build_sized_probe_request};
/// The stable transport identity every peppy-rendered router config pins.
/// Ungated: it is pure lexical parsing, so a caller can mint and persist one
/// without pulling in the zenoh transport.
pub use router_id::RouterId;
/// What a session measures of its topics: the handle that reads it, and the
/// snapshot it gives.
pub use topic_stats::{
    DELIVERY_RING_CAPACITY, DeliverySamples, MAX_MEASURED_SOURCES, PublisherStats, REORDER_WINDOW,
    SourceStats, SubscriptionStats, TopicMeters, TopicStatsSnapshot,
};
// `ZenohResponseToken` / `MockResponseToken` are intentionally NOT re-exported:
// they are opaque, non-constructible payloads of the public `ResponseToken` enum
// (reached only through `ResponseToken`'s methods), so naming them directly is
// not part of the crate's public surface.
pub use types::{
    ClientPresence, CoreNodePresence, CoreNodePresenceList, FeedbackBound, FeedbackBuffer,
    FeedbackOverflow, IncomingRequest, LivelinessEvent, LivelinessProbe, LivelinessToken,
    LivelinessWatch, Messenger, MessengerAdapter, MessengerBackend, MessengerPublisher, Payload,
    PresenceScope, PublisherQoS, ReplyStream, ResponseToken, ServiceQueryable, ServiceReply,
    SubscriberBufferSizes, SubscriberQoS, Subscription, TopicBuffer, TopicMessage,
};
/// Channel-address template helpers (`pmi::templates`) that render the zenoh
/// key-expression grammar with caller-supplied identity slots. Consumed by
/// `platform-backend`'s AsyncAPI generator; pinned to the real wire builders.
pub use wire::templates;
pub use wire::{
    ActionWireReceiver, ActionWireSender, ContractIdentifier, DEFAULT_LINK_ID, NodeIdentifier,
    PairingIdentifier, PairingRecipient, Segment, SegmentError, SenderTarget, SenderTargetError,
    ServiceKind, ServiceQueryKind, ServiceReplyKind, ServiceWireReceiver, ServiceWireSender,
    TopicPublishKey, TopicWireReceiver, TopicWireSender, WirePeer,
};

pub use adapters::mock::{MockAdapter, MockInstance};

#[cfg(feature = "router")]
pub use adapters::zenoh::ZenohdInstance;
#[cfg(feature = "zenoh")]
pub use adapters::zenoh::{LinkEvent, LinkWatch, LinkedNode, NodeId, NodeRole, ZenohAdapter};
#[cfg(feature = "router")]
pub use zenohd::RouterHealthChecker;
#[cfg(feature = "router")]
pub use zenohd::RouterLinksProbe;
/// The environment variable naming an explicit `zenohd` binary, taking
/// precedence over every packaged/built candidate in router resolution.
#[cfg(feature = "router")]
pub use zenohd::ZENOHD_PATH_VAR;
/// Router-process facade; its [`ZenohdFacade::resolved_zenohd_binary`] lets
/// test tooling forward the resolved binary to child processes.
#[cfg(feature = "router")]
pub use zenohd::ZenohdFacade;
#[cfg(feature = "router")]
pub use zenohd::{PROBE_SESSION_CLOSE_TIMEOUT, ROUTER_START_BOUND};
#[cfg(feature = "zenoh")]
pub use zenohd::{ZenohEndpoint, ZenohNetProtocol};
// TLS material + the out-of-process router-config renderer. Available under the
// base `zenoh` feature (no zenohd binary needed) so a client/orchestrator that
// only renders configs and opens TLS sessions can use them.
#[cfg(feature = "zenoh")]
pub use zenoh_config::{
    ConnectIdentity, DropWait, HARNESS_DROP_WAIT, SESSION_RECONNECT_PERIOD_MAX_MS, TlsConfig,
    probe_tls_reachable, render_router_config,
};
