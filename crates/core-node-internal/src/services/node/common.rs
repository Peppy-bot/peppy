//! Small glue helpers shared by the node command handlers that don't fit
//! in one of the more specific submodules: panic payload decoding,
//! random id generation, hex encoding, node config file parsing,
//! response encoding, and the failure of a request left unanswered on a
//! manual time.

use config::node::{NodeConfig, NodeConfigParser};
use std::path::Path;

/// The failure of a request that `service_name` of `instance_id` (`None`
/// for a daemon's own service) did not answer before a manual time moved past
/// its bound, as the request's own deadline reports it on the host's time.
pub(crate) fn unanswered<'a, T>(
    instance_id: Option<&'a str>,
    service_name: &'a str,
) -> impl FnOnce() -> peppylib::PeppyResult<T> + 'a {
    move || {
        Err(peppylib::PeppyError::ServiceTimeout {
            instance_id: instance_id.map(str::to_owned),
            service_name: service_name.to_owned(),
        })
    }
}

/// Extract a human-readable message from a panic payload.
/// Used by spawned task handlers to convert panics into failure results.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// Parses the node config at `config_path`, naming the file in the error.
pub(crate) fn parse_node_config_file(config_path: &Path) -> Result<NodeConfig, String> {
    NodeConfigParser::from_path(config_path).map_err(|e| {
        format!(
            "Failed to parse node config at {}: {}",
            config_path.display(),
            e
        )
    })
}

/// Maps an encoding `Result` to a `PeppyResult`, wrapping the error as an
/// `InternalEncodingError` attributed to `identifier` so it can be returned
/// directly from a goal handler. Used in place of open-coding the same
/// `map_err` at every rejection and accepted-response encoding site of the
/// goal handlers.
pub(crate) fn encode_response_or_err(
    identifier: &'static str,
    result: core_node_api::Result<peppylib::types::Payload>,
) -> peppylib::PeppyResult<peppylib::types::Payload> {
    result.map_err(|e| peppylib::PeppyError::InternalEncodingError {
        identifier: identifier.to_string(),
        reason: format!("Failed to encode response: {e}"),
    })
}

pub(crate) fn generate_random_id() -> String {
    use rand::RngExt;
    let mut rng = rand::rng();
    let bytes: [u8; 6] = rng.random();
    encode_hex(&bytes)
}

/// Lowercase hexadecimal of `bytes`, two digits per byte.
pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
