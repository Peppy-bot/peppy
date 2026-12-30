use crate::inventory::{Endpoint, Inventory, Kind};
use crate::matcher::Matcher;
use crate::rules::{RulesFile, rules_path};
use crate::status::link_problem;
use daemon_config::hardware::{HardwareDevice, RobotHardware, RobotName};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// What a setup changes on this computer: the rules file of the robot, and
/// the devices that have to take or give up a name now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installation {
    pub path: PathBuf,
    pub rules: String,
    /// CAN interfaces to take down, by their names now.
    down: Vec<String>,
    /// CAN interfaces that hold a name of the robot that is not theirs, each
    /// with the name it takes.
    released: Vec<(String, String)>,
    /// The sysfs directories of the devices whose rules udev has to run again.
    triggered: Vec<String>,
    ip: String,
}

impl Installation {
    /// `previous` holds the rules that the file has now.
    pub(crate) fn new(
        robot: (&RobotName, &RobotHardware),
        file: &RulesFile,
        previous: &RulesFile,
        inventory: &Inventory,
        ip: &str,
    ) -> Self {
        let (name, hardware) = robot;
        let mut installation = Self {
            path: rules_path(name),
            rules: file.render(name),
            down: Vec::new(),
            released: Vec::new(),
            triggered: Vec::new(),
            ip: ip.to_owned(),
        };
        let mut free_names = free_can_names(inventory);
        for endpoint in &inventory.endpoints {
            let wanted = file.name_for(endpoint);
            let held = hardware
                .devices
                .iter()
                .map(HardwareDevice::name)
                .chain(previous.devices.iter().map(|device| device.name.as_str()))
                .find(|name| endpoint.answers_to(name));
            if wanted.is_none() && held.is_none() {
                continue;
            }
            if endpoint.kind() != Kind::CanInterface {
                installation.triggered.push(endpoint.sysfs_class_path());
                continue;
            }
            if wanted == held && is_configured(endpoint, hardware) {
                continue;
            }
            installation.down.push(endpoint.name.clone());
            let released = held
                .filter(|_| wanted != held)
                .and_then(|_| free_names.next());
            if wanted.is_some() {
                let name = released.as_ref().unwrap_or(&endpoint.name);
                installation
                    .triggered
                    .push(Kind::CanInterface.sysfs_class_path(name));
            }
            installation
                .released
                .extend(released.map(|name| (endpoint.name.clone(), name)));
        }
        installation
    }

    /// Whether `file_now` and the devices are as the installation leaves them.
    pub(crate) fn is_in_place(&self, file_now: Option<&str>) -> bool {
        file_now == Some(self.rules.as_str()) && self.down.is_empty() && self.released.is_empty()
    }

    /// The shell commands of the installation, which root runs. `staged` is a
    /// file that holds [`Self::rules`].
    pub fn script(&self, staged: &Path) -> String {
        let ip = &self.ip;
        let mut script = format!(
            "set -e\ninstall -m 0644 {} {}\nudevadm control --reload\n",
            quoted(&staged.to_string_lossy()),
            quoted(&self.path.to_string_lossy())
        );
        for name in &self.down {
            let _ = writeln!(script, "{ip} link set {} down", quoted(name));
        }
        for (name, free) in &self.released {
            let _ = writeln!(script, "{ip} link set {} name {free}", quoted(name));
        }
        if !self.triggered.is_empty() {
            let paths: Vec<String> = self.triggered.iter().map(|path| quoted(path)).collect();
            let _ = writeln!(
                script,
                "udevadm trigger --action=add --settle {}",
                paths.join(" ")
            );
        }
        script
    }
}

impl RulesFile {
    /// The name that the rules of the file give `endpoint`.
    pub(crate) fn name_for(&self, endpoint: &Endpoint) -> Option<&str> {
        let candidates = Matcher::candidates(endpoint);
        self.devices
            .iter()
            .find(|device| device.recognize(&candidates))
            .map(|device| device.name.as_str())
    }
}

fn is_configured(endpoint: &Endpoint, hardware: &RobotHardware) -> bool {
    hardware
        .devices
        .iter()
        .find(|device| endpoint.answers_to(device.name()))
        .is_some_and(|device| link_problem(device, endpoint).is_none())
}

/// The names that the kernel gives CAN interfaces, without those in use.
fn free_can_names(inventory: &Inventory) -> impl Iterator<Item = String> + '_ {
    (0..)
        .map(|number: u32| format!("can{number}"))
        .filter(|name| {
            inventory
                .of_kind(Kind::CanInterface)
                .all(|endpoint| endpoint.name != *name)
        })
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::Installation;
    use crate::fixtures::{
        can_interface, configured, device, inventory, openarm_v2, robot_name, usb_unit,
    };
    use crate::inventory::{Endpoint, Inventory, Unit};
    use crate::matcher::Matcher;
    use crate::rules::{DeviceRules, RulesFile};
    use std::path::Path;

    const IP: &str = "/usr/sbin/ip";

    fn first_adapter() -> Unit {
        usb_unit("1-3", "1d50", "606f", Some("AAAA"))
    }

    fn second_adapter() -> Unit {
        usb_unit("1-4", "1d50", "606f", Some("BBBB"))
    }

    /// The rules that give `left` and `right` their names.
    fn arms(left: &Endpoint, right: &Endpoint, all: &Inventory) -> RulesFile {
        let rules = |name, endpoint: &Endpoint| {
            let matcher = Matcher::for_endpoint(endpoint, all).unwrap();
            DeviceRules::new(&device(name), &matcher, endpoint, IP)
        };
        RulesFile {
            devices: vec![rules("left_arm", left), rules("right_arm", right)],
        }
    }

    fn installation(file: &RulesFile, previous: &RulesFile, all: &Inventory) -> Installation {
        Installation::new(
            (&robot_name("openarm_v2"), &openarm_v2()),
            file,
            previous,
            all,
            IP,
        )
    }

    fn commands(installation: &Installation) -> Vec<String> {
        installation
            .script(Path::new("/tmp/staged.rules"))
            .lines()
            .skip(3)
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn a_first_installation_takes_the_confirmed_interfaces_down_and_runs_their_rules() {
        let first = can_interface("can0", first_adapter(), "1-3", 0);
        let second = can_interface("can1", second_adapter(), "1-4", 0);
        let unrelated = can_interface("can2", usb_unit("1-5", "1d50", "606f", None), "1-5", 0);
        let all = inventory([first.clone(), second.clone(), unrelated]);
        let file = arms(&second, &first, &all);

        let installation = installation(&file, &RulesFile::default(), &all);

        assert_eq!(
            installation.script(Path::new("/tmp/staged.rules")),
            "set -e\n\
             install -m 0644 '/tmp/staged.rules' '/etc/udev/rules.d/70-peppy-openarm_v2.rules'\n\
             udevadm control --reload\n\
             /usr/sbin/ip link set 'can0' down\n\
             /usr/sbin/ip link set 'can1' down\n\
             udevadm trigger --action=add --settle '/sys/class/net/can0' '/sys/class/net/can1'\n"
        );
        assert!(!installation.is_in_place(None));
    }

    #[test]
    fn arms_that_change_sides_free_their_names_before_they_take_them() {
        let left = configured(can_interface("left_arm", first_adapter(), "1-3", 0));
        let right = configured(can_interface("right_arm", second_adapter(), "1-4", 0));
        let unrelated = can_interface("can0", usb_unit("1-5", "1d50", "606f", None), "1-5", 0);
        let all = inventory([left.clone(), unrelated, right.clone()]);
        let previous = arms(&left, &right, &all);
        let swapped = arms(&right, &left, &all);

        assert_eq!(
            commands(&installation(&swapped, &previous, &all)),
            [
                "/usr/sbin/ip link set 'left_arm' down",
                "/usr/sbin/ip link set 'right_arm' down",
                "/usr/sbin/ip link set 'left_arm' name can1",
                "/usr/sbin/ip link set 'right_arm' name can2",
                "udevadm trigger --action=add --settle '/sys/class/net/can1' \
                 '/sys/class/net/can2'",
            ]
        );
    }

    #[test]
    fn an_adapter_that_was_replaced_gives_its_name_up() {
        let old = configured(can_interface("left_arm", first_adapter(), "1-3", 0));
        let right = configured(can_interface("right_arm", second_adapter(), "1-4", 0));
        let new = can_interface(
            "can0",
            usb_unit("1-5", "1d50", "606f", Some("CCCC")),
            "1-5",
            0,
        );
        let all = inventory([old.clone(), right.clone(), new.clone()]);
        let previous = arms(&old, &right, &all);
        let replaced = arms(&new, &right, &all);

        assert_eq!(
            commands(&installation(&replaced, &previous, &all)),
            [
                "/usr/sbin/ip link set 'left_arm' down",
                "/usr/sbin/ip link set 'can0' down",
                "/usr/sbin/ip link set 'left_arm' name can1",
                "udevadm trigger --action=add --settle '/sys/class/net/can0'",
            ]
        );
    }

    #[test]
    fn a_repeated_installation_is_in_place() {
        let left = configured(can_interface("left_arm", first_adapter(), "1-3", 0));
        let right = configured(can_interface("right_arm", second_adapter(), "1-4", 0));
        let all = inventory([left.clone(), right.clone()]);
        let file = arms(&left, &right, &all);
        let installation = installation(&file, &file, &all);

        assert!(installation.is_in_place(Some(&installation.rules)));
        assert!(!installation.is_in_place(Some("")));
    }

    #[test]
    fn a_named_interface_that_is_down_is_configured_again() {
        let left = can_interface("left_arm", first_adapter(), "1-3", 0);
        let right = configured(can_interface("right_arm", second_adapter(), "1-4", 0));
        let all = inventory([left.clone(), right.clone()]);
        let file = arms(&left, &right, &all);
        let installation = installation(&file, &file, &all);

        assert!(!installation.is_in_place(Some(&installation.rules)));
        assert_eq!(
            commands(&installation),
            [
                "/usr/sbin/ip link set 'left_arm' down",
                "udevadm trigger --action=add --settle '/sys/class/net/left_arm'",
            ]
        );
    }
}
