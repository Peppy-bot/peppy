use crate::install::Installation;
use crate::inventory::{Endpoint, Inventory};
use crate::rules::NamingRules;
use daemon_config::hardware::VideoMode;
use std::fmt;
use std::path::PathBuf;

/// The computer that the robot is wired to.
pub trait Host {
    /// The serial ports, CAN interfaces and cameras that are connected now.
    fn inventory(&self) -> Result<Inventory, HostError>;

    /// The udev rules files that are in use.
    fn naming_rules(&self) -> Result<Vec<NamingRules>, HostError>;

    /// The absolute path of the `ip` program, as a udev rule runs it.
    fn ip_program(&self) -> Result<String, HostError>;

    fn offers(&self, capture_node: &Endpoint, mode: &VideoMode) -> Result<bool, HostError>;

    /// Saves one picture from a camera and gives its file.
    fn take_picture(&self, capture_node: &Endpoint) -> Result<PathBuf, HostError>;

    /// The program that has the endpoint open.
    fn user_of(&self, endpoint: &Endpoint) -> Result<Option<String>, HostError>;

    /// Whether the user can open the device node of `endpoint`.
    fn can_open(&self, endpoint: &Endpoint) -> bool;

    fn install(&self, installation: &Installation) -> Result<(), HostError>;
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("could not {action}: {cause}")]
pub struct HostError {
    action: String,
    cause: String,
}

impl HostError {
    /// `action` completes "could not".
    pub fn new(action: impl Into<String>, cause: impl fmt::Display) -> Self {
        Self {
            action: action.into(),
            cause: cause.to_string(),
        }
    }
}
