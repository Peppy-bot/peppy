use crate::inventory::{Endpoint, Inventory, Kind};
use crate::matcher::Matcher;
use crate::rules::RulesFile;
use daemon_config::hardware::{CanFdTiming, Connection, HardwareDevice, RobotHardware};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Problem {
    #[error("not set up")]
    NotSetUp,
    #[error("not connected: connect it to the socket it was set up in, or set it up again")]
    NotConnected,
    #[error("its rule recognizes more than one device ({}): set it up again", .0.join("; "))]
    Ambiguous(Vec<String>),
    #[error("the name leads to {0}, which is not the device that was set up")]
    HeldByAnother(String),
    #[error("{0} is connected without its name: disconnect it and connect it again")]
    NotNamed(String),
    #[error("the interface is down: disconnect it and connect it again")]
    LinkDown,
    #[error("the interface runs {}, and the motors need {expected}", describe_timing(*.found))]
    WrongTiming {
        found: Option<CanFdTiming>,
        expected: CanFdTiming,
    },
    #[error(
        "your user cannot open it: run `sudo usermod -aG {group} $USER`, log out and log in again"
    )]
    NoAccess { group: &'static str },
}

fn describe_timing(timing: Option<CanFdTiming>) -> String {
    timing.map_or_else(|| "without CAN FD".to_owned(), |timing| timing.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceStatus {
    pub label: String,
    pub name: String,
    pub optional: bool,
    /// The hardware that the name leads to now.
    pub hardware: Option<String>,
    pub problem: Option<Problem>,
}

impl DeviceStatus {
    /// Whether the robot's launcher fails on the device. A robot runs without
    /// an optional device.
    pub const fn is_failure(&self) -> bool {
        match self.problem {
            None => false,
            Some(Problem::NotSetUp | Problem::NotConnected) => !self.optional,
            Some(_) => true,
        }
    }
}

/// Checks that each device name of the robot leads to the hardware that the
/// rules in `file` recognize, and that the device is ready to open.
/// `can_open` tells whether the user can open a device node.
pub fn check(
    robot: &RobotHardware,
    file: &RulesFile,
    inventory: &Inventory,
    can_open: impl Fn(&Endpoint) -> bool,
) -> Vec<DeviceStatus> {
    robot
        .devices
        .iter()
        .map(|device| {
            let holder = inventory
                .endpoints
                .iter()
                .find(|endpoint| endpoint.answers_to(device.name()));
            DeviceStatus {
                label: device.label.clone(),
                name: device.name().to_owned(),
                optional: device.optional,
                hardware: holder.map(Endpoint::description),
                problem: problem(device, holder, file, inventory, &can_open),
            }
        })
        .collect()
}

fn problem(
    device: &HardwareDevice,
    holder: Option<&Endpoint>,
    file: &RulesFile,
    inventory: &Inventory,
    can_open: &impl Fn(&Endpoint) -> bool,
) -> Option<Problem> {
    let Some(rules) = file.device(device.name()) else {
        return Some(Problem::NotSetUp);
    };
    let recognized: Vec<&Endpoint> = inventory
        .endpoints
        .iter()
        .filter(|endpoint| rules.recognize(&Matcher::candidates(endpoint)))
        .collect();
    let endpoint = match recognized[..] {
        [] => return Some(Problem::NotConnected),
        [endpoint] => endpoint,
        _ => {
            let names = recognized.iter().map(|endpoint| endpoint.description());
            return Some(Problem::Ambiguous(names.collect()));
        }
    };
    match holder {
        None => return Some(Problem::NotNamed(endpoint.description())),
        Some(holder) if holder.key() != endpoint.key() => {
            return Some(Problem::HeldByAnother(holder.description()));
        }
        Some(_) => {}
    }
    link_problem(device, endpoint).or_else(|| {
        let group = match endpoint.kind() {
            Kind::CanInterface => return None,
            Kind::SerialPort => "dialout",
            Kind::VideoNode => "video",
        };
        (!can_open(endpoint)).then_some(Problem::NoAccess { group })
    })
}

/// Whether the CAN interface runs as the motors of `device` need. A device
/// node has no link to run.
pub(crate) fn link_problem(device: &HardwareDevice, endpoint: &Endpoint) -> Option<Problem> {
    let Connection::CanInterface { timing, .. } = &device.connection else {
        return None;
    };
    let link = endpoint.can_link()?;
    if !link.up {
        return Some(Problem::LinkDown);
    }
    (link.fd != Some(*timing)).then_some(Problem::WrongTiming {
        found: link.fd,
        expected: *timing,
    })
}

#[cfg(test)]
mod tests {
    use super::{Problem, check};
    use crate::fixtures::{
        can_fd, can_interface, configured, device, inventory, openarm_v2, serial_port, so101,
        usb_unit,
    };
    use crate::inventory::{CanLink, Detail, Endpoint, Inventory};
    use crate::matcher::Matcher;
    use crate::rules::{DeviceRules, RulesFile};
    use daemon_config::hardware::RobotHardware;

    fn follower() -> Endpoint {
        let unit = usb_unit("1-2.1", "1a86", "55d3", Some("5B8E114745"));
        let mut port = serial_port("ttyACM0", unit, "1-2.1");
        port.links = vec!["/dev/so101_follower".to_owned()];
        port
    }

    fn file(name: &str, endpoint: &Endpoint) -> RulesFile {
        let matcher = Matcher::for_endpoint(endpoint, &inventory([endpoint.clone()])).unwrap();
        RulesFile {
            devices: vec![DeviceRules::new(
                &device(name),
                &matcher,
                endpoint,
                "/usr/sbin/ip",
            )],
        }
    }

    fn first_problem(
        robot: &RobotHardware,
        file: &RulesFile,
        inventory: &Inventory,
        can_open: bool,
    ) -> Option<Problem> {
        check(robot, file, inventory, |_| can_open)
            .remove(0)
            .problem
    }

    #[test]
    fn a_connected_device_with_its_name_passes_and_an_optional_one_may_be_absent() {
        let statuses = check(
            &so101(),
            &file("/dev/so101_follower", &follower()),
            &inventory([follower()]),
            |_| true,
        );

        assert_eq!(statuses[0].problem, None);
        assert_eq!(statuses[0].hardware, Some(follower().description()));
        assert_eq!(statuses[1].problem, Some(Problem::NotSetUp));
        assert!(statuses.iter().all(|status| !status.is_failure()));
    }

    #[test]
    fn a_required_device_that_is_absent_fails() {
        let statuses = check(
            &so101(),
            &file("/dev/so101_follower", &follower()),
            &inventory([]),
            |_| true,
        );

        assert_eq!(statuses[0].problem, Some(Problem::NotConnected));
        assert!(statuses[0].is_failure());
    }

    #[test]
    fn a_name_that_leads_elsewhere_or_nowhere_fails() {
        let mut without_name = follower();
        without_name.links = Vec::new();
        let other_unit = usb_unit("1-2.2", "1a86", "55d3", Some("5B79016883"));
        let mut other = serial_port("ttyACM1", other_unit, "1-2.2");
        other.links = vec!["/dev/so101_follower".to_owned()];
        let file = file("/dev/so101_follower", &follower());

        assert_eq!(
            first_problem(&so101(), &file, &inventory([without_name.clone()]), true),
            Some(Problem::NotNamed(without_name.description()))
        );
        assert_eq!(
            first_problem(
                &so101(),
                &file,
                &inventory([without_name, other.clone()]),
                true
            ),
            Some(Problem::HeldByAnother(other.description()))
        );
    }

    #[test]
    fn a_device_that_the_user_cannot_open_names_the_group_that_can() {
        assert_eq!(
            first_problem(
                &so101(),
                &file("/dev/so101_follower", &follower()),
                &inventory([follower()]),
                false
            ),
            Some(Problem::NoAccess { group: "dialout" })
        );
    }

    #[test]
    fn a_can_interface_has_to_be_up_with_the_timing_of_the_motors() {
        let adapter = usb_unit("1-3", "1d50", "606f", Some("AAAA"));
        let down = can_interface("left_arm", adapter, "1-3", 0);
        let file = file("left_arm", &down);
        let slow = can_fd(1_000_000, 2_000_000);
        let mut wrong = down.clone();
        if let Detail::CanInterface { link, .. } = &mut wrong.detail {
            *link = CanLink {
                up: true,
                fd: Some(slow),
            };
        }
        let problem = |endpoint: &Endpoint| {
            first_problem(&openarm_v2(), &file, &inventory([endpoint.clone()]), true)
        };

        assert_eq!(problem(&down), Some(Problem::LinkDown));
        assert!(matches!(
            problem(&wrong),
            Some(Problem::WrongTiming { found: Some(found), .. }) if found == slow
        ));
        assert_eq!(problem(&configured(down)), None);
    }
}
