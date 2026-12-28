mod parse;

use peppy_codec::contract::PeppyContract;
use peppy_mcp_catalog::DeclaredMembers;

// The `mcp_exposure/v1` document model lives in the shared `peppy-mcp-catalog`
// crate beside the validation that derives a catalog from it, so the daemon,
// the built-in server and the hub check all read one definition. The types
// the daemon's crates name are re-exported here with the daemon's own parser,
// which maps a file to the daemon's error vocabulary the way the contract and
// pairing parsers do.
pub use parse::PeppyMcpExposureParser;
pub use peppy_mcp_catalog::{
    DaemonInterfaceRef, GoalBound, McpExposure, PinnedContractRef, TargetSource,
};

/// The members of `contract` as the MCP catalog validates an exposure
/// against them: their shapes, failure kinds and marks. Only the node that
/// implements the contract is a target of an exposure, so the topics that the
/// consumers emit are no members of it.
pub fn declared_members(contract: &PeppyContract) -> DeclaredMembers<'_> {
    DeclaredMembers {
        topics: &contract.interfaces.topics,
        services: &contract.interfaces.services,
        actions: &contract.interfaces.actions,
        failure_kinds: &contract.failure_kinds,
        marks: &contract.marks,
    }
}
