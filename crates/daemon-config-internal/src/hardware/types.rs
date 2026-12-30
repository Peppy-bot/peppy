use config::{description::DocumentDescription, schema::PeppySchema};
use serde::{Deserialize, Deserializer};
use std::{collections::BTreeSet, fmt, num::NonZeroU32};

/// Reads a string into a type that states its own rules, so a value of the
/// type is one that a udev rule and a shell command can hold as it is.
macro_rules! checked_text {
    ($(#[$doc:meta])* $ty:ident, $check:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
        #[serde(try_from = "String")]
        pub struct $ty(String);

        impl $ty {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $ty {
            type Error = String;

            fn try_from(text: String) -> Result<Self, String> {
                $check(&text)?;
                Ok(Self(text))
            }
        }

        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

checked_text!(
    /// The device link that a launcher opens, such as `/dev/so101_follower`.
    DevicePath,
    check_device_path
);
checked_text!(
    /// The name of a CAN interface that a launcher opens, such as `left_arm`.
    CanInterfaceName,
    check_interface_name
);
checked_text!(
    /// An argument of a launch, written `<instance>.<argument>` as
    /// `--set-arguments` takes it.
    LaunchArgument,
    check_launch_argument
);

checked_text!(
    /// The name of a hardware document, which names the udev rules file that a
    /// setup writes for the robot.
    RobotName,
    check_robot_name
);

impl DevicePath {
    /// The path below `/dev`, which is what a udev `SYMLINK` holds.
    pub fn below_dev(&self) -> &str {
        self.0.trim_start_matches("/dev/")
    }
}

fn is_word(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn check_device_path(path: &str) -> Result<(), String> {
    let below_dev = path
        .strip_prefix("/dev/")
        .ok_or_else(|| format!("`{path}` is not under `/dev/`: write `/dev/<name>`"))?;
    if below_dev.split('/').all(is_word) {
        return Ok(());
    }
    Err(format!(
        "`{path}` holds a character that a device link cannot have: use letters, digits, `_` \
         and `-` in each part"
    ))
}

fn check_robot_name(name: &str) -> Result<(), String> {
    if is_word(name) {
        return Ok(());
    }
    Err(format!(
        "`{name}` cannot name a robot: name its hardware document with letters, digits, `_` and \
         `-`, such as `so101.json5`"
    ))
}

/// `IFNAMSIZ` less its closing NUL.
const MAX_INTERFACE_NAME: usize = 15;

fn check_interface_name(name: &str) -> Result<(), String> {
    if !is_word(name) || name.len() > MAX_INTERFACE_NAME {
        return Err(format!(
            "`{name}` cannot name a network interface: use at most {MAX_INTERFACE_NAME} letters, \
             digits, `_` and `-`"
        ));
    }
    let number = name.strip_prefix("can");
    if number.is_some_and(|number| number.chars().all(|c| c.is_ascii_digit())) {
        return Err(format!(
            "the kernel gives `{name}` to interfaces in the order they appear: use a name that \
             says what the interface connects to, such as `left_arm`"
        ));
    }
    Ok(())
}

fn check_launch_argument(argument: &str) -> Result<(), String> {
    match argument.split_once('.') {
        Some((instance, path)) if is_word(instance) && path.split('.').all(is_word) => Ok(()),
        _ => Err(format!(
            "`{argument}` is not a launch argument: write `<instance>.<argument>`, such as \
             `left_arm_inst.can_interface`"
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanFdTiming {
    pub bitrate: NonZeroU32,
    pub data_bitrate: NonZeroU32,
}

impl fmt::Display for CanFdTiming {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CAN FD at {} bit/s, data at {} bit/s",
            self.bitrate, self.data_bitrate
        )
    }
}

/// The camera encodings that a launcher asks a camera node for and that a
/// V4L2 device offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CameraEncoding {
    Mjpeg,
    Yuyv,
}

impl CameraEncoding {
    pub const ALL: [Self; 2] = [Self::Mjpeg, Self::Yuyv];

    pub const fn fourcc(self) -> [u8; 4] {
        match self {
            Self::Mjpeg => *b"MJPG",
            Self::Yuyv => *b"YUYV",
        }
    }
}

impl fmt::Display for CameraEncoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Mjpeg => "mjpeg",
            Self::Yuyv => "yuyv",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resolution {
    pub width: NonZeroU32,
    pub height: NonZeroU32,
}

/// What a camera node reads from its device, in the words of its `video`
/// argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoMode {
    pub camera_encoding: CameraEncoding,
    pub resolution: Resolution,
    pub frame_rate: NonZeroU32,
}

impl fmt::Display for VideoMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}x{} at {} frames per second",
            self.camera_encoding, self.resolution.width, self.resolution.height, self.frame_rate
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    SerialPort {
        path: DevicePath,
    },
    CanInterface {
        name: CanInterfaceName,
        timing: CanFdTiming,
    },
    Camera {
        path: DevicePath,
        video: Option<VideoMode>,
    },
}

/// One device of a robot: what it is to the person who connects it, and the
/// name that the robot's launcher opens it by.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "WrittenDevice")]
pub struct HardwareDevice {
    pub label: String,
    pub optional: bool,
    /// The launch arguments that take the name of this device, for a launcher
    /// that does not open the device by that name itself.
    pub set_arguments: Vec<LaunchArgument>,
    pub connection: Connection,
}

impl HardwareDevice {
    /// The name that the launcher opens: a device path, or the name of a CAN
    /// interface.
    pub fn name(&self) -> &str {
        match &self.connection {
            Connection::SerialPort { path } | Connection::Camera { path, .. } => path.as_str(),
            Connection::CanInterface { name, .. } => name.as_str(),
        }
    }

    /// Whether motors are on the other end of the connection.
    pub const fn drives_motors(&self) -> bool {
        match self.connection {
            Connection::SerialPort { .. } | Connection::CanInterface { .. } => true,
            Connection::Camera { .. } => false,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WrittenDevice {
    label: String,
    #[serde(default)]
    optional: bool,
    #[serde(default)]
    set_arguments: Vec<LaunchArgument>,
    serial_port: Option<WrittenSerialPort>,
    can_interface: Option<WrittenCanInterface>,
    camera: Option<WrittenCamera>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WrittenSerialPort {
    path: DevicePath,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WrittenCanInterface {
    name: CanInterfaceName,
    bitrate: NonZeroU32,
    data_bitrate: NonZeroU32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WrittenCamera {
    path: DevicePath,
    video: Option<VideoMode>,
}

impl TryFrom<WrittenDevice> for HardwareDevice {
    type Error = String;

    fn try_from(written: WrittenDevice) -> Result<Self, String> {
        let label = written.label;
        if label.trim().is_empty() || label.chars().any(char::is_control) {
            return Err(
                "the `label` of a device is one line that names it to the person who connects \
                 it, such as `left wrist camera`"
                    .to_owned(),
            );
        }
        let connection = match (written.serial_port, written.can_interface, written.camera) {
            (Some(serial_port), None, None) => Connection::SerialPort {
                path: serial_port.path,
            },
            (None, Some(can), None) => Connection::CanInterface {
                name: can.name,
                timing: CanFdTiming {
                    bitrate: can.bitrate,
                    data_bitrate: can.data_bitrate,
                },
            },
            (None, None, Some(camera)) => Connection::Camera {
                path: camera.path,
                video: camera.video,
            },
            _ => {
                return Err(format!(
                    "`{label}` has to state one of `serial_port`, `can_interface` and `camera`"
                ));
            }
        };
        Ok(Self {
            label,
            optional: written.optional,
            set_arguments: written.set_arguments,
            connection,
        })
    }
}

/// The devices that a robot's launcher opens on the computer that the robot
/// is wired to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RobotHardware {
    #[serde(deserialize_with = "deserialize_hardware_v1_schema")]
    pub peppy_schema: PeppySchema,
    pub description: DocumentDescription,
    #[serde(deserialize_with = "deserialize_devices")]
    pub devices: Vec<HardwareDevice>,
}

fn deserialize_hardware_v1_schema<'de, D>(deserializer: D) -> Result<PeppySchema, D::Error>
where
    D: Deserializer<'de>,
{
    PeppySchema::deserialize_expecting(deserializer, PeppySchema::HardwareV1)
}

fn deserialize_devices<'de, D>(deserializer: D) -> Result<Vec<HardwareDevice>, D::Error>
where
    D: Deserializer<'de>,
{
    let devices = Vec::<HardwareDevice>::deserialize(deserializer)?;
    if devices.is_empty() {
        return Err(serde::de::Error::custom("`devices` lists no device"));
    }
    let mut names = BTreeSet::new();
    let mut labels = BTreeSet::new();
    for device in &devices {
        if !names.insert(device.name()) {
            return Err(serde::de::Error::custom(format!(
                "two devices have the name `{}`",
                device.name()
            )));
        }
        if !labels.insert(device.label.as_str()) {
            return Err(serde::de::Error::custom(format!(
                "two devices have the label `{}`",
                device.label
            )));
        }
    }
    Ok(devices)
}
