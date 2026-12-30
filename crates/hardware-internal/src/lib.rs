//! Gives the arms and cameras of a robot the names that its launcher opens,
//! on the Linux computer that the robot is wired to.

#![forbid(unsafe_code)]

mod host;
mod install;
mod inventory;
#[cfg(target_os = "linux")]
mod linux;
mod matcher;
mod rules;
mod setup;
mod status;

#[cfg(test)]
mod fixtures;

pub use host::{Host, HostError};
pub use install::Installation;
pub use inventory::{
    CanChannel, CanLink, ChannelAttribute, Detail, Endpoint, EndpointKey, Inventory, Kind, Unit,
    UsbIds, VideoStream,
};
#[cfg(target_os = "linux")]
pub use linux::LinuxHost;
pub use matcher::NoMatcher;
pub use rules::{DeviceRules, NamingRules, RulesFile, rules_path};
pub use setup::{NoAnswer, Operator, Outcome, SetupError, launch_arguments, setup};
pub use status::{DeviceStatus, Problem, check};
