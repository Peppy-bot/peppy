use std::path::PathBuf;

use config::{ConfigError, ParsingError};
use core_node_api::{InstanceState, duplicate_instance_id_message};
use thiserror::Error;

pub(crate) type Result<T> = core::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    // -- config
    #[error(transparent)]
    Config(#[from] ConfigError),

    // -- node stack errors
    #[error("Cannot modify the root node (it always has exactly one instance)")]
    CannotModifyRootNode,
    #[error("Cannot overwrite node `{node_name}`:{node_tag} because other nodes depend on it")]
    CannotOverwriteNodeWithDependents { node_name: String, node_tag: String },
    #[error("Cannot overwrite node `{node_name}`:{node_tag} because it still has live instances")]
    CannotOverwriteNodeWithLiveInstances { node_name: String, node_tag: String },
    #[error("{}", duplicate_instance_id_message(instance_id, node_name, node_tag, core_node, *state))]
    DuplicateInstanceId {
        instance_id: String,
        node_name: String,
        node_tag: String,
        core_node: String,
        state: InstanceState,
    },
    #[error("instance `{instance_id}` is no longer waiting for a restart")]
    RespawnTargetMissing { instance_id: String },
    #[error("the start of instance `{instance_id}` was ended by a stop before it spawned")]
    StartClaimed { instance_id: String },
    #[error(
        "the start of instance `{instance_id}` was cancelled while it waited for the end of the \
         last instance under this id"
    )]
    StartCancelled { instance_id: String },
    #[error("Cannot remove node `{node_name}`:{node_tag} because it still has instances")]
    CannotRemoveNodeWithInstances { node_name: String, node_tag: String },

    // -- lifecycle errors
    #[error("Invalid stage transition for `{node_name}`:{node_tag}: cannot go from {from} to {to}")]
    InvalidStageTransition {
        node_name: String,
        node_tag: String,
        from: &'static str,
        to: &'static str,
    },
    #[error("Failed to build node `{node_name}:{node_tag}`: {reason}")]
    BuildFailed {
        node_name: String,
        node_tag: String,
        reason: String,
    },
    #[error("Failed to start node `{node_name}:{node_tag}`: {reason}")]
    StartFailed {
        node_name: String,
        node_tag: String,
        reason: String,
    },

    // -- virtual deptree errors
    #[error("Virtual dependency tree contains a cycle involving: {nodes:?}")]
    VirtualDeptreeCycle { nodes: Vec<String> },
    #[error("Duplicate local node `{name}:{tag}` discovered at `{first}` and `{second}`")]
    DuplicateLocalNode {
        name: String,
        tag: String,
        first: PathBuf,
        second: PathBuf,
    },
}

impl From<ParsingError> for Error {
    fn from(err: ParsingError) -> Self {
        Self::Config(ConfigError::Parsing(err))
    }
}
