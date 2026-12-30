use crate::inventory::{Endpoint, Kind};
use crate::matcher::{Matcher, subsystem_keys};
use daemon_config::hardware::{Connection, HardwareDevice, RobotName};
use std::fmt::Write as _;
use std::path::PathBuf;

/// After `60-serial.rules` and `60-persistent-v4l.rules`, which read the
/// `ID_PATH` of a device, and before `73-seat-late.rules`, which reads its
/// `uaccess` tag.
const FILE_PREFIX: &str = "70-peppy-";

const DEVICE_MARKER: &str = "# Device ";

pub fn rules_path(robot: &RobotName) -> PathBuf {
    PathBuf::from(format!("/etc/udev/rules.d/{FILE_PREFIX}{robot}.rules"))
}

/// The rules that give one device its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRules {
    /// The name of the device, as [`HardwareDevice::name`] gives it.
    pub name: String,
    /// What was connected when the rules were written.
    pub hardware: String,
    pub lines: Vec<String>,
}

impl DeviceRules {
    /// The rules that give `endpoint`, which `matcher` recognizes, the name of
    /// `device`. `ip` is the absolute path of the `ip` program.
    pub(crate) fn new(
        device: &HardwareDevice,
        matcher: &Matcher,
        endpoint: &Endpoint,
        ip: &str,
    ) -> Self {
        let keys = matcher.rule_keys();
        let lines = match &device.connection {
            Connection::SerialPort { path } | Connection::Camera { path, .. } => vec![format!(
                "{keys}, SYMLINK+=\"{}\", TAG+=\"uaccess\"",
                path.below_dev()
            )],
            Connection::CanInterface { name, timing } => {
                let configure = format!(
                    "{ip} link set {name} up type can bitrate {} dbitrate {} fd on",
                    timing.bitrate, timing.data_bitrate
                );
                property_imports(matcher)
                    .into_iter()
                    .chain([format!("{keys}, NAME:=\"{name}\", RUN+=\"{configure}\"")])
                    .collect()
            }
        };
        Self {
            name: device.name().to_owned(),
            hardware: endpoint.description(),
            lines,
        }
    }

    /// Whether these rules recognize the endpoint that `candidates` are the
    /// matchers of.
    pub(crate) fn recognize(&self, candidates: &[Matcher]) -> bool {
        candidates.iter().any(|candidate| {
            let keys = candidate.rule_keys();
            self.lines.iter().any(|line| {
                line.strip_prefix(&keys).is_some_and(|assignments| {
                    [", SYMLINK+=", ", NAME:="]
                        .iter()
                        .any(|assignment| assignments.starts_with(assignment))
                })
            })
        })
    }
}

/// udev reads these properties of a network interface in rules that sort
/// after this file, so the file reads them itself.
fn property_imports(matcher: &Matcher) -> Vec<String> {
    let import = |builtin: &str| {
        format!(
            "{}, IMPORT{{builtin}}=\"{builtin}\"",
            subsystem_keys(Kind::CanInterface)
        )
    };
    [
        (matcher.reads_port_path(), "path_id"),
        (matcher.reads_usb_properties(), "usb_id"),
    ]
    .into_iter()
    .filter(|(is_read, _)| *is_read)
    .map(|(_, builtin)| import(builtin))
    .collect()
}

/// The rules file that a setup writes, which holds the devices of one robot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RulesFile {
    pub devices: Vec<DeviceRules>,
}

impl RulesFile {
    pub fn parse(text: &str) -> Self {
        let mut devices: Vec<DeviceRules> = Vec::new();
        for line in text.lines() {
            if let Some((name, hardware)) = line
                .strip_prefix(DEVICE_MARKER)
                .and_then(|marker| marker.split_once(": "))
            {
                devices.push(DeviceRules {
                    name: name.to_owned(),
                    hardware: hardware.to_owned(),
                    lines: Vec::new(),
                });
                continue;
            }
            let is_rule = !line.trim().is_empty() && !line.starts_with('#');
            if let Some(device) = devices.last_mut().filter(|_| is_rule) {
                device.lines.push(line.to_owned());
            }
        }
        Self { devices }
    }

    pub fn device(&self, name: &str) -> Option<&DeviceRules> {
        self.devices.iter().find(|device| device.name == name)
    }

    pub fn render(&self, robot: &RobotName) -> String {
        let mut text = format!(
            "# Written by `peppy hardware setup {robot}`, which replaces this file.\n\
             # Run it again to change a device.\n"
        );
        for device in &self.devices {
            let _ = write!(
                text,
                "\n{DEVICE_MARKER}{}: {}\n",
                device.name, device.hardware
            );
            for line in &device.lines {
                let _ = writeln!(text, "{line}");
            }
        }
        text
    }
}

/// A rules file of this computer, as udev reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamingRules {
    pub path: PathBuf,
    pub text: String,
}

/// A rule that gives a name which a setup is about to give.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NameTaken {
    pub path: PathBuf,
    pub line: usize,
}

impl NamingRules {
    /// The devices of the file when a setup wrote it, for any robot.
    pub(crate) fn setup_devices(&self) -> Option<RulesFile> {
        self.path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(FILE_PREFIX))
            .then(|| RulesFile::parse(&self.text))
    }

    /// The first rule of the file that gives the name of `device`.
    pub(crate) fn gives(&self, device: &HardwareDevice) -> Option<NameTaken> {
        let (key, name) = match &device.connection {
            Connection::SerialPort { path } | Connection::Camera { path, .. } => {
                ("SYMLINK", path.below_dev())
            }
            Connection::CanInterface { name, .. } => ("NAME", name.as_str()),
        };
        rules_of(&self.text)
            .find(|(_, rule)| {
                assigned_values(rule, key).any(|value| value.split_whitespace().any(|n| n == name))
            })
            .map(|(line, _)| NameTaken {
                path: self.path.clone(),
                line,
            })
    }
}

/// The rules of a file with the number of the line each one starts on. A
/// backslash at the end of a line continues the rule on the next one.
fn rules_of(text: &str) -> impl Iterator<Item = (usize, String)> {
    let mut rules: Vec<(usize, String)> = Vec::new();
    let mut continues = false;
    for (index, line) in text.lines().enumerate() {
        let (part, continued) = line
            .strip_suffix('\\')
            .map_or((line, false), |part| (part, true));
        match rules.last_mut().filter(|_| continues) {
            Some((_, rule)) => rule.push_str(part),
            None => rules.push((index + 1, part.to_owned())),
        }
        continues = continued;
    }
    rules
        .into_iter()
        .filter(|(_, rule)| !rule.trim_start().starts_with('#'))
}

/// The values that `rule` assigns to `key`. `==` and `!=` compare, and `-=`
/// takes a value away.
fn assigned_values<'a>(rule: &'a str, key: &'a str) -> impl Iterator<Item = &'a str> {
    split_outside_quotes(rule)
        .into_iter()
        .filter_map(move |pair| {
            let assignment = pair.trim().strip_prefix(key)?.trim_start();
            let value = ["+=", ":=", "="]
                .into_iter()
                .find_map(|operator| assignment.strip_prefix(operator))?;
            value.trim().strip_prefix('"')?.strip_suffix('"')
        })
}

fn split_outside_quotes(rule: &str) -> Vec<&str> {
    let mut in_quotes = false;
    rule.split(|c| {
        if c == '"' {
            in_quotes = !in_quotes;
        }
        c == ',' && !in_quotes
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::{DeviceRules, NamingRules, RulesFile, rules_path};
    use crate::fixtures::{can_interface, device, inventory, robot_name, serial_port, usb_unit};
    use crate::matcher::Matcher;
    use std::path::PathBuf;

    const IP: &str = "/usr/sbin/ip";

    fn left_arm_rules() -> DeviceRules {
        let adapter = usb_unit("1-3", "0c72", "0011", None);
        let left = can_interface("can0", adapter.clone(), "1-3", 0);
        let right = can_interface("can1", adapter, "1-3", 1);
        let matcher = Matcher::for_endpoint(&left, &inventory([left.clone(), right])).unwrap();
        DeviceRules::new(&device("left_arm"), &matcher, &left, IP)
    }

    fn follower_rules() -> DeviceRules {
        let unit = usb_unit("1-2.1", "1a86", "55d3", Some("5B8E114745"));
        let port = serial_port("ttyACM0", unit, "1-2.1");
        let matcher = Matcher::for_endpoint(&port, &inventory([port.clone()])).unwrap();
        DeviceRules::new(&device("/dev/so101_follower"), &matcher, &port, IP)
    }

    #[test]
    fn a_can_rule_reads_the_port_path_then_names_and_configures_the_interface() {
        assert_eq!(
            left_arm_rules().lines,
            [
                "SUBSYSTEM==\"net\", ACTION==\"add\", ATTR{type}==\"280\", \
                 IMPORT{builtin}=\"path_id\"",
                "SUBSYSTEM==\"net\", ACTION==\"add\", ATTR{type}==\"280\", \
                 ENV{ID_PATH}==\"pci-0000:00:14.0-usb-0:3:1.0\", ATTR{dev_id}==\"0x0\", \
                 NAME:=\"left_arm\", RUN+=\"/usr/sbin/ip link set left_arm up type can bitrate \
                 1000000 dbitrate 5000000 fd on\"",
            ]
        );
    }

    #[test]
    fn a_serial_port_rule_links_and_opens_the_device_to_the_user_of_the_seat() {
        assert_eq!(
            follower_rules().lines,
            [
                "SUBSYSTEM==\"tty\", ATTRS{idVendor}==\"1a86\", ATTRS{idProduct}==\"55d3\", \
                 ATTRS{serial}==\"5B8E114745\", SYMLINK+=\"so101_follower\", TAG+=\"uaccess\""
            ]
        );
    }

    #[test]
    fn a_rendered_file_reads_back_as_itself() {
        let file = RulesFile {
            devices: vec![left_arm_rules(), follower_rules()],
        };
        let robot = robot_name("openarm_v2");
        let text = file.render(&robot);

        assert_eq!(RulesFile::parse(&text), file);
        assert_eq!(RulesFile::parse(&text).render(&robot), text);
        assert_eq!(
            rules_path(&robot),
            PathBuf::from("/etc/udev/rules.d/70-peppy-openarm_v2.rules")
        );
    }

    #[test]
    fn rules_recognize_the_endpoint_they_were_written_for() {
        let unit = usb_unit("1-2.1", "1a86", "55d3", Some("5B8E114745"));
        let same = serial_port("ttyACM4", unit, "1-2.1");
        let other_unit = usb_unit("1-2.2", "1a86", "55d3", Some("5B79016883"));
        let other = serial_port("ttyACM0", other_unit, "1-2.2");

        assert!(follower_rules().recognize(&Matcher::candidates(&same)));
        assert!(!follower_rules().recognize(&Matcher::candidates(&other)));
    }

    #[test]
    fn a_rule_for_one_port_of_an_adapter_leaves_its_other_port_alone() {
        let unit = usb_unit("1-2", "0403", "6010", Some("FT1"));
        let first = serial_port("ttyUSB0", unit.clone(), "1-2");
        let mut second = serial_port("ttyUSB1", unit, "1-2");
        second.usb_interface = Some("01".to_owned());
        let both = inventory([first.clone(), second.clone()]);
        let matcher = Matcher::for_endpoint(&second, &both).unwrap();
        let rules = DeviceRules::new(&device("/dev/so101_follower"), &matcher, &second, IP);

        assert!(rules.recognize(&Matcher::candidates(&second)));
        assert!(!rules.recognize(&Matcher::candidates(&first)));
    }

    #[test]
    fn a_name_that_another_file_gives_is_found_with_its_line() {
        let rules = NamingRules {
            path: PathBuf::from("/etc/udev/rules.d/80-openarm-can.rules"),
            text: "# SUBSYSTEM==\"net\", NAME=\"left_arm\"\n\
                   SUBSYSTEM==\"net\", NAME==\"left_arm\", ENV{X}=\"a, NAME=left_arm\"\n\
                   SUBSYSTEM==\"net\", ATTR{dev_id}==\"0x0\", \\\n  NAME=\"left_arm\"\n\
                   SUBSYSTEM==\"tty\", SYMLINK+=\"serial/x so101_follower\"\n\
                   SUBSYSTEM==\"tty\", SYMLINK-=\"so101_leader\"\n"
                .to_owned(),
        };

        assert_eq!(rules.gives(&device("left_arm")).unwrap().line, 3);
        assert_eq!(rules.gives(&device("/dev/so101_follower")).unwrap().line, 5);
        assert_eq!(rules.gives(&device("right_arm")), None);
        assert_eq!(rules.gives(&device("/dev/so101_leader")), None);
    }
}
