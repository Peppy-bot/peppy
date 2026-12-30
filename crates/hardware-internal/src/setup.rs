use crate::host::{Host, HostError};
use crate::install::Installation;
use crate::inventory::{Endpoint, EndpointKey, Inventory, Kind, Unit};
use crate::matcher::{Matcher, NoMatcher};
use crate::rules::{DeviceRules, NamingRules, RulesFile, rules_path};
use crate::status::{DeviceStatus, check};
use daemon_config::hardware::{Connection, HardwareDevice, RobotHardware, RobotName, VideoMode};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The person who connects the devices.
pub trait Operator {
    fn tell(&mut self, text: &str);

    /// Shows `instruction` and returns when the person did it.
    fn wait_until_done(&mut self, instruction: &str) -> Result<(), NoAnswer>;

    fn confirm(&mut self, question: &str) -> Result<bool, NoAnswer>;

    /// The position of the option that the person selects.
    fn choose(&mut self, question: &str, options: &[String]) -> Result<usize, NoAnswer>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoAnswer {
    Cancelled,
    TerminalFailed(String),
}

/// Why a setup ended with no change to the computer, or with a device that is
/// not ready.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SetupError {
    #[error("The setup was cancelled. Nothing was changed on this computer.")]
    Cancelled,
    #[error("The terminal failed: {0}. Nothing was changed on this computer.")]
    Terminal(String),
    #[error(
        "{path}:{line} already gives the name `{name}`. Delete that rule, run `sudo udevadm \
         control --reload`, and run this setup again.",
        path = .path.display()
    )]
    NameTaken {
        name: String,
        path: PathBuf,
        line: usize,
    },
    #[error(
        "`{name}` is the name of {holder}, which is not a device of this setup. Disconnect it, \
         and run this setup again."
    )]
    NameHeld { name: String, holder: String },
    #[error(
        "The {label} is not connected any more. Connect each device that you set up, leave all \
         of them connected, and run this setup again."
    )]
    NotConnected { label: String },
    #[error(
        "The {label} is in use by {user}. Stop that program (`peppy stack reset` stops a \
         running robot), and run this setup again."
    )]
    Busy { label: String, user: String },
    #[error(
        "The {label} already has the name `{name}`, from {path}. Run the setup of that robot \
         again to give it another device, or delete the file, and run this setup again.",
        path = .path.display()
    )]
    AssignedElsewhere {
        label: String,
        name: String,
        path: PathBuf,
    },
    #[error(
        "The rule of `{kept}` recognizes the {label} too. Connect both, run this setup again, \
         and set up both."
    )]
    SharedIdentity { label: String, kept: String },
    #[error("The {label} cannot get a lasting name: {reason}.")]
    NoMatcher { label: String, reason: NoMatcher },
    #[error("{0}")]
    Host(#[from] HostError),
    #[error("The rules are installed, and these devices are not ready:\n{}", .0.join("\n"))]
    NotReady(Vec<String>),
}

impl From<NoAnswer> for SetupError {
    fn from(no_answer: NoAnswer) -> Self {
        match no_answer {
            NoAnswer::Cancelled => Self::Cancelled,
            NoAnswer::TerminalFailed(cause) => Self::Terminal(cause),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The rules and the devices were already as the person confirmed.
    AlreadySetUp,
    Installed,
}

/// Asks `operator` which connected device is which device of the robot, and
/// installs the udev rules that keep their names.
pub fn setup(
    name: &RobotName,
    robot: &RobotHardware,
    host: &dyn Host,
    operator: &mut dyn Operator,
) -> Result<Outcome, SetupError> {
    let path = rules_path(name);
    let (own, others): (Vec<NamingRules>, Vec<NamingRules>) = host
        .naming_rules()?
        .into_iter()
        .partition(|rules| rules.path == path);
    refuse_taken_names(robot, &others)?;

    let file_now = own.into_iter().next().map(|rules| rules.text);
    let mut setup = Setup {
        host,
        operator,
        previous: RulesFile::parse(file_now.as_deref().unwrap_or_default()),
        chosen: Vec::new(),
        motor_power_is_off: false,
    };
    setup.operator.tell(&describe_inventory(&host.inventory()?));
    for device in &robot.devices {
        setup.decide(device)?;
    }

    let inventory = host.inventory()?;
    let (file, summary) = setup.rules(&inventory, &others)?;
    let installation = Installation::new(
        (name, robot),
        &file,
        &setup.previous,
        &inventory,
        &host.ip_program()?,
    );
    if installation.is_in_place(file_now.as_deref()) {
        report_readiness(robot, &file, host)?;
        return Ok(Outcome::AlreadySetUp);
    }
    setup
        .operator
        .tell(&describe_installation(&summary, &installation));
    if !setup
        .operator
        .confirm("Make these changes? This asks for your sudo password.")?
    {
        return Err(SetupError::Cancelled);
    }
    host.install(&installation)?;
    report_readiness(robot, &file, host)?;
    Ok(Outcome::Installed)
}

/// The `--set-arguments` flags of `peppy stack launch` and `peppy stack join`
/// for a launcher that opens other names than those of the setup.
pub fn launch_arguments(robot: &RobotHardware) -> Vec<String> {
    robot
        .devices
        .iter()
        .flat_map(|device| {
            device
                .set_arguments
                .iter()
                .map(|argument| format!("--set-arguments '{argument}=\"{}\"'", device.name()))
        })
        .collect()
}

fn refuse_taken_names(robot: &RobotHardware, others: &[NamingRules]) -> Result<(), SetupError> {
    let taken = robot
        .devices
        .iter()
        .find_map(|device| Some((device, others.iter().find_map(|rules| rules.gives(device))?)));
    match taken {
        None => Ok(()),
        Some((device, taken)) => Err(SetupError::NameTaken {
            name: device.name().to_owned(),
            path: taken.path,
            line: taken.line,
        }),
    }
}

fn report_readiness(
    robot: &RobotHardware,
    file: &RulesFile,
    host: &dyn Host,
) -> Result<(), SetupError> {
    let failures: Vec<String> = check(robot, file, &host.inventory()?, |node| host.can_open(node))
        .into_iter()
        .filter(DeviceStatus::is_failure)
        .filter_map(|status| Some(format!("  {}: {}", status.name, status.problem?)))
        .collect();
    if failures.is_empty() {
        return Ok(());
    }
    Err(SetupError::NotReady(failures))
}

/// What the person decided for one device of the robot.
struct Chosen<'a> {
    device: &'a HardwareDevice,
    source: Source,
}

enum Source {
    Connected(EndpointKey),
    /// An optional device that is not connected, with the rules it has.
    Kept(DeviceRules),
}

struct Setup<'a> {
    host: &'a dyn Host,
    operator: &'a mut dyn Operator,
    previous: RulesFile,
    chosen: Vec<Chosen<'a>>,
    motor_power_is_off: bool,
}

enum Again {
    Keep(Source),
    SetUp,
    Remove,
}

impl<'a> Setup<'a> {
    fn decide(&mut self, device: &'a HardwareDevice) -> Result<(), SetupError> {
        let label = &device.label;
        let again = match self.previous.device(device.name()).cloned() {
            Some(rules) => self.decide_again(device, rules)?,
            None if device.optional => {
                let question = format!("Set up the {label}? The robot runs without it.");
                if self.operator.confirm(&question)? {
                    Again::SetUp
                } else {
                    Again::Remove
                }
            }
            None => Again::SetUp,
        };
        let source = match again {
            Again::Remove => return Ok(()),
            Again::Keep(source) => source,
            Again::SetUp => Source::Connected(self.identify(device)?),
        };
        self.chosen.push(Chosen { device, source });
        Ok(())
    }

    fn decide_again(
        &mut self,
        device: &HardwareDevice,
        rules: DeviceRules,
    ) -> Result<Again, SetupError> {
        let label = &device.label;
        let inventory = self.host.inventory()?;
        let recognized: Vec<&Endpoint> = inventory
            .endpoints
            .iter()
            .filter(|endpoint| rules.recognize(&Matcher::candidates(endpoint)))
            .collect();
        let (found, keep) = match recognized[..] {
            [endpoint] => (
                endpoint.description(),
                Some(("Keep it", Source::Connected(endpoint.key()))),
            ),
            [] if device.optional => (
                format!("{}. It is not connected now", rules.hardware),
                Some(("Keep it for its next connection", Source::Kept(rules))),
            ),
            _ => (
                format!("{}. That device is not found now", rules.hardware),
                None,
            ),
        };
        self.operator
            .tell(&format!("The {label} is set up: {found}."));
        let keep = keep.map(|(text, source)| (text.to_owned(), Again::Keep(source)));
        let set_up = ("Set it up again".to_owned(), Again::SetUp);
        let remove = device
            .optional
            .then(|| ("Remove its name".to_owned(), Again::Remove));
        let answers = keep.into_iter().chain([set_up]).chain(remove).collect();
        self.choose_one(&format!("The {label}"), answers)
    }

    /// Shows a menu for two answers or more, and takes a single one.
    fn choose_one<T>(
        &mut self,
        question: &str,
        mut answers: Vec<(String, T)>,
    ) -> Result<T, SetupError> {
        let options: Vec<String> = answers.iter().map(|(text, _)| text.clone()).collect();
        let position = match options.len() {
            1 => 0,
            _ => self.operator.choose(question, &options)?,
        };
        Ok(answers.swap_remove(position).1)
    }

    /// Repeats the questions until the person confirms a device.
    fn identify(&mut self, device: &HardwareDevice) -> Result<EndpointKey, SetupError> {
        let label = &device.label;
        if device.drives_motors() && !self.motor_power_is_off {
            self.operator.wait_until_done(
                "Turn off the power of the motors, and leave it off until the setup ends.",
            )?;
            self.motor_power_is_off = true;
        }
        loop {
            let endpoints = self.endpoints_to_choose_from(device)?;
            let Some((description, endpoint)) = self.select(device, endpoints)? else {
                continue;
            };
            let question = format!("Found: {description}\nIs this the {label}?");
            if !self.operator.confirm(&question)? {
                continue;
            }
            return match self.host.user_of(&endpoint)? {
                None => Ok(endpoint.key()),
                Some(user) => Err(SetupError::Busy {
                    label: label.clone(),
                    user,
                }),
            };
        }
    }

    fn endpoints_to_choose_from(
        &mut self,
        device: &HardwareDevice,
    ) -> Result<Vec<Endpoint>, SetupError> {
        let label = &device.label;
        let inventory = self.host.inventory()?;
        let (staying, how) = match device.connection {
            Connection::SerialPort { .. } => (Vec::new(), ""),
            Connection::CanInterface { .. } => (
                self.interfaces_that_stay(&inventory),
                "Choose a CAN interface that stays connected",
            ),
            Connection::Camera { .. } => (
                self.free_endpoints(&inventory, Kind::VideoNode),
                "Choose it by its picture",
            ),
        };
        let connect = ("Disconnect it and connect it again".to_owned(), None);
        let stay = (!staying.is_empty()).then(|| (how.to_owned(), Some(staying)));
        let answers = [connect].into_iter().chain(stay).collect();
        match self.choose_one(&format!("How do you want to find the {label}?"), answers)? {
            Some(staying) => Ok(staying),
            None => self.connected_endpoints(device),
        }
    }

    /// The endpoints that a program can open and that have no role yet.
    fn free_endpoints(&self, inventory: &Inventory, kind: Kind) -> Vec<Endpoint> {
        inventory
            .of_kind(kind)
            .filter(|endpoint| endpoint.kind() != Kind::VideoNode || endpoint.is_video_capture())
            .filter(|endpoint| self.role_of(endpoint).is_none())
            .cloned()
            .collect()
    }

    fn role_of(&self, endpoint: &Endpoint) -> Option<&str> {
        self.chosen
            .iter()
            .find(|chosen| match &chosen.source {
                Source::Connected(key) => endpoint.key() == *key,
                Source::Kept(_) => false,
            })
            .map(|chosen| chosen.device.label.as_str())
    }

    /// The free CAN interfaces that connecting an adapter does not show: the
    /// other channels of an adapter with a role, and the interfaces inside
    /// the computer.
    fn interfaces_that_stay(&self, inventory: &Inventory) -> Vec<Endpoint> {
        let units_with_a_role: Vec<&Unit> = inventory
            .of_kind(Kind::CanInterface)
            .filter(|endpoint| self.role_of(endpoint).is_some())
            .filter_map(|endpoint| endpoint.unit.as_ref())
            .collect();
        self.free_endpoints(inventory, Kind::CanInterface)
            .into_iter()
            .filter(|endpoint| {
                endpoint
                    .unit
                    .as_ref()
                    .is_some_and(|unit| unit.usb.is_none() || units_with_a_role.contains(&unit))
            })
            .collect()
    }

    /// The free endpoints of the one device that appears when the person
    /// connects it.
    fn connected_endpoints(
        &mut self,
        device: &HardwareDevice,
    ) -> Result<Vec<Endpoint>, SetupError> {
        let label = &device.label;
        let (kind, noun) = match device.connection {
            Connection::SerialPort { .. } => (Kind::SerialPort, "serial port"),
            Connection::CanInterface { .. } => (Kind::CanInterface, "CAN interface"),
            Connection::Camera { .. } => (Kind::VideoNode, "camera"),
        };
        self.operator.wait_until_done(&format!(
            "Follow the cable of the {label} to its USB plug, and disconnect that plug."
        ))?;
        let before = self.host.inventory()?;
        self.operator.wait_until_done(&format!(
            "Connect the {label} again, and nothing else. Wait until its lights are on."
        ))?;
        let after = self.host.inventory()?;
        let appeared = Inventory {
            endpoints: after.appeared_since(&before).into_iter().cloned().collect(),
        };
        let roles: Vec<&str> = appeared
            .endpoints
            .iter()
            .filter_map(|endpoint| self.role_of(endpoint))
            .collect();
        let free = self.free_endpoints(&appeared, kind);
        let is_one_device = free
            .first()
            .is_some_and(|first| free.iter().all(|endpoint| endpoint.unit == first.unit));
        if is_one_device {
            return Ok(free);
        }
        let trouble = match (free.is_empty(), roles.first()) {
            (true, Some(role)) => format!("That is the {role}, which already has its role."),
            (true, None) => format!(
                "No {noun} appeared. Disconnect the plug, wait for the next step, and connect it \
                 then. Check that the cable carries data and fits firmly."
            ),
            (false, _) => format!(
                "More than one {noun} appeared, so this cannot tell which one is the {label}:\n{}",
                bullets(free.iter().map(Endpoint::description))
            ),
        };
        self.operator.tell(&trouble);
        Ok(Vec::new())
    }

    /// The endpoint that the person points at, with the words that describe
    /// it, or `None` when none of `endpoints` fits the device.
    fn select(
        &mut self,
        device: &HardwareDevice,
        endpoints: Vec<Endpoint>,
    ) -> Result<Option<(String, Endpoint)>, SetupError> {
        let label = &device.label;
        let (advice, described) = match &device.connection {
            Connection::SerialPort { .. } => ("", describe(endpoints)),
            Connection::CanInterface { .. } => (
                " Read the label of the socket that its cable is in. Channel 1 is the first \
                 socket of an adapter.",
                describe(endpoints),
            ),
            Connection::Camera { video, .. } => (
                " Open the pictures, and find the one that it took.",
                self.with_pictures(endpoints, video.as_ref())?,
            ),
        };
        if described.is_empty() {
            return Ok(None);
        }
        if described.len() > 1 {
            self.operator.tell(&format!(
                "One of these is the {label}.{advice}\n{}",
                bullets(described.iter().map(|(description, _)| description.clone()))
            ));
        }
        let answers = described
            .into_iter()
            .map(|(description, endpoint)| (endpoint.short_name(), (description, endpoint)))
            .collect();
        self.choose_one(&format!("Which one is the {label}?"), answers)
            .map(Some)
    }

    fn with_pictures(
        &mut self,
        nodes: Vec<Endpoint>,
        mode: Option<&VideoMode>,
    ) -> Result<Vec<(String, Endpoint)>, SetupError> {
        let mut fitting = Vec::new();
        for node in nodes {
            let description = node.description();
            if let Some(mode) = mode
                && !self.host.offers(&node, mode)?
            {
                self.operator.tell(&format!(
                    "{description} does not offer {mode}, which the launcher asks for."
                ));
                continue;
            }
            let picture = match self.host.take_picture(&node) {
                Ok(path) => format!("picture: {}", path.display()),
                Err(error) => format!("no picture: {error}"),
            };
            fitting.push((format!("{description}\n    {picture}"), node));
        }
        Ok(fitting)
    }

    /// The rules of the chosen devices, recognized against everything that is
    /// connected, and what the person reads about each one.
    fn rules(
        &self,
        inventory: &Inventory,
        others: &[NamingRules],
    ) -> Result<(RulesFile, String), SetupError> {
        self.refuse_held_names(inventory)?;
        let ip = self.host.ip_program()?;
        let mut file = RulesFile::default();
        let mut summary = String::new();
        for Chosen { device, source } in &self.chosen {
            let label = &device.label;
            let (rules, validity) = match source {
                Source::Kept(rules) => (rules.clone(), "Not connected now."),
                Source::Connected(key) => {
                    let endpoint = inventory
                        .find(key)
                        .ok_or_else(|| SetupError::NotConnected {
                            label: label.clone(),
                        })?;
                    self.refuse_shared_identity(device, endpoint, others)?;
                    let matcher = Matcher::for_endpoint(endpoint, inventory).map_err(|reason| {
                        SetupError::NoMatcher {
                            label: label.clone(),
                            reason,
                        }
                    })?;
                    let rules = DeviceRules::new(device, &matcher, endpoint, &ip);
                    (rules, matcher.stays_valid_while())
                }
            };
            let _ = write!(
                summary,
                "\n{label}: {}\n  {}\n  {validity}\n",
                rules.name, rules.hardware
            );
            file.devices.push(rules);
        }
        Ok((file, summary))
    }

    /// A name of the robot that a connected device has from elsewhere.
    fn refuse_held_names(&self, inventory: &Inventory) -> Result<(), SetupError> {
        let held = self.chosen.iter().find_map(|chosen| {
            let name = chosen.device.name();
            let holder = inventory
                .endpoints
                .iter()
                .find(|endpoint| endpoint.answers_to(name))?;
            let is_of_this_setup =
                self.role_of(holder).is_some() || self.previous.name_for(holder) == Some(name);
            (!is_of_this_setup).then(|| SetupError::NameHeld {
                name: name.to_owned(),
                holder: holder.description(),
            })
        });
        held.map_or(Ok(()), Err)
    }

    fn refuse_shared_identity(
        &self,
        device: &HardwareDevice,
        endpoint: &Endpoint,
        others: &[NamingRules],
    ) -> Result<(), SetupError> {
        let candidates = Matcher::candidates(endpoint);
        let kept = self.chosen.iter().find_map(|chosen| match &chosen.source {
            Source::Kept(rules) if rules.recognize(&candidates) => Some(rules),
            Source::Kept(_) | Source::Connected(_) => None,
        });
        if let Some(kept) = kept {
            return Err(SetupError::SharedIdentity {
                label: device.label.clone(),
                kept: kept.name.clone(),
            });
        }
        let elsewhere = others.iter().find_map(|rules| {
            let file = rules.setup_devices()?;
            Some((file.name_for(endpoint)?.to_owned(), rules.path.clone()))
        });
        match elsewhere {
            None => Ok(()),
            Some((name, path)) => Err(SetupError::AssignedElsewhere {
                label: device.label.clone(),
                name,
                path,
            }),
        }
    }
}

fn describe(endpoints: Vec<Endpoint>) -> Vec<(String, Endpoint)> {
    endpoints
        .into_iter()
        .map(|endpoint| (endpoint.description(), endpoint))
        .collect()
}

fn bullets(lines: impl IntoIterator<Item = String>) -> String {
    lines
        .into_iter()
        .map(|line| format!("  - {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn describe_inventory(inventory: &Inventory) -> String {
    let of_kind = |kind| bullets(inventory.of_kind(kind).map(Endpoint::description));
    let cameras = bullets(inventory.cameras().into_iter().map(|camera| {
        let nodes: Vec<&str> = camera
            .capture_nodes()
            .map(|node| node.name.as_str())
            .collect();
        format!("{} ({})", camera.unit.description, nodes.join(", "))
    }));
    let section = |title: &str, lines: String| {
        let lines = if lines.is_empty() {
            "  none".to_owned()
        } else {
            lines
        };
        format!("{title}:\n{lines}")
    };
    [
        section("USB serial ports", of_kind(Kind::SerialPort)),
        section("CAN interfaces", of_kind(Kind::CanInterface)),
        section("USB cameras", cameras),
    ]
    .join("\n")
}

fn describe_installation(summary: &str, installation: &Installation) -> String {
    let staged = installation.path.file_name().unwrap_or_default();
    format!(
        "{summary}\nThis writes {}:\n\n{}\nand runs as root:\n\n{}",
        installation.path.display(),
        installation.rules,
        installation.script(Path::new(staged))
    )
}

#[cfg(test)]
mod tests;
