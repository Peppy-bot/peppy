pub mod clock;
pub mod parameters;

pub mod capnp;
pub mod emitted_topics;
pub mod consumed_topics;
pub mod exposed_actions;
pub mod exposed_services;
pub mod consumed_actions;
pub mod consumed_services;
pub mod write_access;

// Test-only surfaces, compiled only under the `testing` feature (enabled
// from the node's dev-dependencies; never in production builds).
#[cfg(feature = "testing")]
pub mod fixtures;
#[cfg(feature = "testing")]
pub mod mock;

pub use parameters::Parameters;
pub use peppylib::messaging::{
    CancelCause, ClientPresence, DEFAULT_FEEDBACK_BOUND, EndpointRef, FeedbackBound,
    ProducerRef,
};
pub use peppylib::runtime::{
    EndpointBinding, GrantedPublisher, LinkedPublisher, NodeBuilder, NodeRunner,
    StandaloneConfig,
};
pub use peppylib::write_access::{
    DeviceEndpoint, EndpointGroup, LinkWatch, Turn, TurnPermit, WriteAccess, WriteGrant,
    WriterRef, WriterWatch,
};
pub use peppylib::{
    MessengerHandle, PeppyError as Error, PeppyResult as Result, ServiceMessenger,
};
