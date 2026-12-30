use daemon_config::hardware::CanFdTiming;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    SerialPort,
    CanInterface,
    VideoNode,
}

impl Kind {
    pub const fn udev_subsystem(self) -> &'static str {
        match self {
            Self::SerialPort => "tty",
            Self::CanInterface => "net",
            Self::VideoNode => "video4linux",
        }
    }

    /// The sysfs directory of the device `name`, which `udevadm trigger` takes.
    pub(crate) fn sysfs_class_path(self, name: &str) -> String {
        format!("/sys/class/{}/{name}", self.udev_subsystem())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UsbIds {
    pub vendor: String,
    pub product: String,
    pub serial: Option<String>,
}

/// The piece of hardware that carries one or more endpoints: a USB device, or
/// a controller built into the computer.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Unit {
    pub sysfs_path: String,
    pub description: String,
    pub usb: Option<UsbIds>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChannelAttribute {
    DevPort,
    DevId,
}

impl ChannelAttribute {
    pub const fn sysfs_name(self) -> &'static str {
        match self {
            Self::DevPort => "dev_port",
            Self::DevId => "dev_id",
        }
    }
}

/// The sysfs attribute whose value differs between the interfaces of one CAN
/// adapter, as the kernel writes it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CanChannel {
    pub attribute: ChannelAttribute,
    pub value: String,
    pub number: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanLink {
    pub up: bool,
    pub fd: Option<CanFdTiming>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VideoStream {
    Capture,
    Metadata,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detail {
    SerialPort,
    CanInterface {
        channel: Option<CanChannel>,
        link: CanLink,
    },
    VideoNode {
        index: u32,
        stream: VideoStream,
    },
}

/// One thing a robot's software opens: a serial device node, a network
/// interface or a video device node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// `/dev/ttyACM0`, `can0`, `/dev/video2`: the kernel's name, which can
    /// change at each connection.
    pub name: String,
    pub unit: Option<Unit>,
    /// udev's `ID_PATH`: the socket the unit is plugged into.
    pub port_path: Option<String>,
    pub usb_interface: Option<String>,
    /// The device links that resolve to this endpoint now. A CAN interface has
    /// none: the name of its rule replaces `name`.
    pub links: Vec<String>,
    pub detail: Detail,
}

/// What stays the same for an endpoint while it remains plugged in, and
/// differs from every other endpoint that is plugged in at the same time.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EndpointKey {
    kind: Kind,
    unit: Option<Unit>,
    port_path: Option<String>,
    usb_interface: Option<String>,
    selector: Option<String>,
}

impl Endpoint {
    pub const fn kind(&self) -> Kind {
        match self.detail {
            Detail::SerialPort => Kind::SerialPort,
            Detail::CanInterface { .. } => Kind::CanInterface,
            Detail::VideoNode { .. } => Kind::VideoNode,
        }
    }

    pub fn key(&self) -> EndpointKey {
        let selector = match &self.detail {
            Detail::SerialPort => None,
            Detail::CanInterface { channel, .. } => {
                channel.as_ref().map(|channel| channel.value.clone())
            }
            Detail::VideoNode { index, .. } => Some(index.to_string()),
        };
        EndpointKey {
            kind: self.kind(),
            unit: self.unit.clone(),
            port_path: self.port_path.clone(),
            usb_interface: self.usb_interface.clone(),
            selector,
        }
    }

    pub const fn can_channel(&self) -> Option<&CanChannel> {
        match &self.detail {
            Detail::CanInterface { channel, .. } => channel.as_ref(),
            Detail::SerialPort | Detail::VideoNode { .. } => None,
        }
    }

    pub const fn can_link(&self) -> Option<CanLink> {
        match self.detail {
            Detail::CanInterface { link, .. } => Some(link),
            Detail::SerialPort | Detail::VideoNode { .. } => None,
        }
    }

    pub(crate) fn sysfs_class_path(&self) -> String {
        self.kind()
            .sysfs_class_path(self.name.trim_start_matches("/dev/"))
    }

    /// Whether the endpoint answers to `name` now: a device link, or the name
    /// of a CAN interface.
    pub fn answers_to(&self, name: &str) -> bool {
        self.name == name || self.links.iter().any(|link| link == name)
    }

    pub const fn is_video_capture(&self) -> bool {
        matches!(
            self.detail,
            Detail::VideoNode {
                stream: VideoStream::Capture,
                ..
            }
        )
    }

    /// The hardware with its serial number, and the short name, on one line. A
    /// USB device chooses its own words, and they go into a rules file that
    /// root reads.
    pub fn description(&self) -> String {
        let hardware = self
            .unit
            .as_ref()
            .map_or("no hardware", |unit| unit.description.as_str());
        let serial = self
            .unit
            .as_ref()
            .and_then(|unit| unit.usb.as_ref()?.serial.as_ref())
            .map_or_default(|serial| format!(", serial number {serial}"));
        format!("{hardware}{serial}, {}", self.short_name()).replace(char::is_control, " ")
    }

    /// The kernel's name, after the channel for an adapter with several.
    pub fn short_name(&self) -> String {
        self.can_channel().map_or_else(
            || self.name.clone(),
            |channel| format!("channel {} ({})", channel.number, self.name),
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    pub endpoints: Vec<Endpoint>,
}

/// The video nodes of one physical camera.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Camera<'a> {
    pub unit: &'a Unit,
    pub nodes: Vec<&'a Endpoint>,
}

impl<'a> Camera<'a> {
    pub(crate) fn capture_nodes(&self) -> impl Iterator<Item = &'a Endpoint> + '_ {
        self.nodes
            .iter()
            .copied()
            .filter(|node| node.is_video_capture())
    }
}

impl Inventory {
    pub fn of_kind(&self, kind: Kind) -> impl Iterator<Item = &Endpoint> {
        self.endpoints
            .iter()
            .filter(move |endpoint| endpoint.kind() == kind)
    }

    /// The video nodes grouped by the unit that carries them, in the order
    /// the units first appear. A node with no unit belongs to no camera.
    pub(crate) fn cameras(&self) -> Vec<Camera<'_>> {
        let mut cameras: Vec<Camera<'_>> = Vec::new();
        for node in self.of_kind(Kind::VideoNode) {
            let Some(unit) = node.unit.as_ref() else {
                continue;
            };
            match cameras.iter_mut().find(|camera| camera.unit == unit) {
                Some(camera) => camera.nodes.push(node),
                None => cameras.push(Camera {
                    unit,
                    nodes: vec![node],
                }),
            }
        }
        cameras
    }

    /// The endpoints of `self` that `earlier` does not hold: what was plugged
    /// in between the two readings.
    pub(crate) fn appeared_since<'a>(&'a self, earlier: &Self) -> Vec<&'a Endpoint> {
        let known: Vec<EndpointKey> = earlier.endpoints.iter().map(Endpoint::key).collect();
        self.endpoints
            .iter()
            .filter(|endpoint| !known.contains(&endpoint.key()))
            .collect()
    }

    pub(crate) fn find(&self, key: &EndpointKey) -> Option<&Endpoint> {
        self.endpoints
            .iter()
            .find(|endpoint| endpoint.key() == *key)
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, VideoStream};
    use crate::fixtures::{inventory, serial_port, usb_unit, uvc_camera, video_node};

    #[test]
    fn a_camera_groups_the_nodes_of_one_unit() {
        let webcam = usb_unit("1-6", "04f2", "b865", Some("200901010001"));
        let wrist = usb_unit("1-2.3", "04b4", "4950", Some("Arducam_0001"));
        let [wrist_capture, wrist_metadata] = uvc_camera(4, &wrist, "1-2.3");
        let inventory = inventory([
            video_node("video0", webcam.clone(), "1-6", 0, 0, VideoStream::Capture),
            video_node("video1", webcam.clone(), "1-6", 0, 1, VideoStream::Metadata),
            wrist_capture,
            video_node("video2", webcam.clone(), "1-6", 2, 0, VideoStream::Capture),
            video_node("video3", webcam.clone(), "1-6", 2, 1, VideoStream::Metadata),
            wrist_metadata,
        ]);

        let cameras = inventory.cameras();

        assert_eq!(cameras.len(), 2);
        assert_eq!(cameras[0].unit, &webcam);
        assert_eq!(cameras[0].nodes.len(), 4);
        let captures: Vec<&str> = cameras[0]
            .capture_nodes()
            .map(|node| node.name.as_str())
            .collect();
        assert_eq!(captures, ["/dev/video0", "/dev/video2"]);
        assert_eq!(cameras[1].unit, &wrist);
    }

    #[test]
    fn a_description_is_one_line_whatever_the_device_says() {
        let mut unit = usb_unit("1-2.1", "1a86", "55d3", Some("1\u{1b}[2J"));
        unit.description = "Port\nRUN+=\"/bin/sh\"".to_owned();

        let description = serial_port("ttyACM0", unit, "1-2.1").description();

        assert_eq!(
            description,
            "Port RUN+=\"/bin/sh\", serial number 1 [2J, /dev/ttyACM0"
        );
    }

    #[test]
    fn an_endpoint_that_takes_a_freed_kernel_name_still_appears() {
        let follower = usb_unit("1-2.1", "1a86", "55d3", Some("5B8E114745"));
        let leader = usb_unit("1-2.2", "1a86", "55d3", Some("5B79016883"));
        let before = inventory([serial_port("ttyACM0", follower, "1-2.1")]);
        let after = inventory([serial_port("ttyACM0", leader.clone(), "1-2.2")]);

        let appeared = after.appeared_since(&before);

        assert_eq!(appeared.len(), 1);
        assert_eq!(appeared[0].unit.as_ref(), Some(&leader));
        assert_eq!(appeared[0].kind(), Kind::SerialPort);
    }

    #[test]
    fn a_renumbered_endpoint_does_not_appear() {
        let follower = usb_unit("1-2.1", "1a86", "55d3", Some("5B8E114745"));
        let before = inventory([serial_port("ttyACM0", follower.clone(), "1-2.1")]);
        let after = inventory([serial_port("ttyACM3", follower, "1-2.1")]);

        assert!(after.appeared_since(&before).is_empty());
    }
}
