use crate::host::HostError;
use crate::inventory::{
    CanChannel, CanLink, ChannelAttribute, Detail, Endpoint, Inventory, Unit, UsbIds, VideoStream,
};
use crate::matcher::CAN_INTERFACE_TYPE;
use daemon_config::hardware::CanFdTiming;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

/// Reads the USB serial ports, the CAN interfaces and the USB cameras of a
/// computer: `database` as `udevadm info --export-db` writes it, `links` as
/// `ip -details -json link show type can` writes it, and the attributes of
/// each device below `sysfs`.
pub(super) fn read(database: &str, links: &str, sysfs: &Path) -> Result<Inventory, HostError> {
    let links = can_links(links)?;
    let devices: Vec<Device<'_>> = database
        .split("\n\n")
        .filter_map(|record| Device::parse(record, sysfs))
        .collect();
    let endpoints = devices
        .iter()
        .filter_map(|device| device.endpoint(&devices, &links))
        .collect();
    Ok(Inventory { endpoints })
}

/// One record of udev's database.
struct Device<'a> {
    /// The directory of the device below `/sys`.
    path: &'a str,
    directory: PathBuf,
    sysfs: &'a Path,
    properties: BTreeMap<&'a str, &'a str>,
}

impl<'a> Device<'a> {
    fn parse(record: &'a str, sysfs: &'a Path) -> Option<Self> {
        let path = record.lines().find_map(|line| line.strip_prefix("P: "))?;
        let properties = record
            .lines()
            .filter_map(|line| line.strip_prefix("E: ")?.split_once('='))
            .collect();
        Some(Self {
            path,
            directory: sysfs.join(path.trim_start_matches('/')),
            sysfs,
            properties,
        })
    }

    fn property(&self, name: &str) -> Option<String> {
        self.properties.get(name).map(|value| (*value).to_owned())
    }

    fn attribute(&self, name: &str) -> Option<String> {
        attribute(&self.directory, name)
    }

    fn endpoint(
        &self,
        devices: &[Device<'_>],
        links: &BTreeMap<String, CanLink>,
    ) -> Option<Endpoint> {
        let unit = self.unit();
        let is_usb = unit.as_ref().is_some_and(|unit| unit.usb.is_some());
        let (name, detail) = match *self.properties.get("SUBSYSTEM")? {
            "tty" if is_usb => (self.property("DEVNAME")?, Detail::SerialPort),
            "video4linux" if is_usb => {
                let captures = self
                    .properties
                    .get("ID_V4L_CAPABILITIES")
                    .is_some_and(|capabilities| capabilities.contains(":capture:"));
                let stream = if captures {
                    VideoStream::Capture
                } else {
                    VideoStream::Metadata
                };
                let index = self.attribute("index")?.parse().ok()?;
                (
                    self.property("DEVNAME")?,
                    Detail::VideoNode { index, stream },
                )
            }
            "net" if self.is_can_interface() => {
                let name = self.property("INTERFACE")?;
                let link = links.get(&name).copied().unwrap_or(CanLink {
                    up: false,
                    fd: None,
                });
                let channel = self.can_channel(devices);
                (name, Detail::CanInterface { channel, link })
            }
            _ => return None,
        };
        Some(Endpoint {
            name,
            unit,
            port_path: self.property("ID_PATH"),
            usb_interface: self.property("ID_USB_INTERFACE_NUM"),
            links: self
                .property("DEVLINKS")
                .map_or_default(|links| links.split_whitespace().map(str::to_owned).collect()),
            detail,
        })
    }

    fn is_can_interface(&self) -> bool {
        self.attribute("type").as_deref() == Some(CAN_INTERFACE_TYPE)
    }

    /// The USB device that carries this device, or for a CAN interface inside
    /// the computer its controller.
    fn unit(&self) -> Option<Unit> {
        let usb = Path::new(self.path)
            .ancestors()
            .find_map(|path| self.usb_unit(path));
        usb.or_else(|| {
            let (controller, _) = self.path.split_once("/net/")?;
            (!controller.starts_with("/devices/virtual")).then(|| Unit {
                sysfs_path: controller.to_owned(),
                description: format!(
                    "CAN controller {}",
                    controller.rsplit('/').next().unwrap_or(controller)
                ),
                usb: None,
            })
        })
    }

    fn usb_unit(&self, path: &Path) -> Option<Unit> {
        let directory = self.sysfs.join(path.strip_prefix("/").ok()?);
        let vendor = attribute(&directory, "idVendor")?;
        let product = attribute(&directory, "idProduct")?;
        let words: Vec<String> = ["manufacturer", "product"]
            .into_iter()
            .filter_map(|name| attribute(&directory, name))
            .collect();
        let description = if words.is_empty() {
            format!("USB device {vendor}:{product}")
        } else {
            words.join(" ")
        };
        Some(Unit {
            sysfs_path: path.to_string_lossy().into_owned(),
            description,
            usb: Some(UsbIds {
                vendor,
                product,
                serial: attribute(&directory, "serial"),
            }),
        })
    }

    /// The channel of an adapter with more than one CAN interface. A driver
    /// numbers the channels in one of two attributes, and leaves the other
    /// one at 0 for each.
    fn can_channel(&self, devices: &[Device<'_>]) -> Option<CanChannel> {
        let (controller, _) = self.path.split_once("/net/")?;
        let siblings: Vec<&Device<'_>> = devices
            .iter()
            .filter(|other| {
                other
                    .path
                    .split_once("/net/")
                    .is_some_and(|(path, _)| path == controller)
                    && other.is_can_interface()
                    && other.path != self.path
            })
            .collect();
        if siblings.is_empty() {
            return None;
        }
        [ChannelAttribute::DevPort, ChannelAttribute::DevId]
            .into_iter()
            .find_map(|attribute| {
                let value = self.attribute(attribute.sysfs_name())?;
                let is_shared = siblings.iter().any(|sibling| {
                    sibling.attribute(attribute.sysfs_name()).as_deref() == Some(value.as_str())
                });
                let index = value.strip_prefix("0x").map_or_else(
                    || value.parse().ok(),
                    |digits| u32::from_str_radix(digits, 16).ok(),
                )?;
                (!is_shared).then_some(CanChannel {
                    attribute,
                    value,
                    number: index + 1,
                })
            })
    }
}

fn attribute(directory: &Path, name: &str) -> Option<String> {
    fs::read_to_string(directory.join(name))
        .ok()
        .map(|value| value.trim_end_matches('\n').to_owned())
}

/// `ip` writes an empty object for each interface of another type.
#[derive(Deserialize)]
struct WrittenLink {
    ifname: Option<String>,
    #[serde(default)]
    flags: Vec<String>,
    #[serde(default)]
    linkinfo: WrittenLinkInfo,
}

#[derive(Default, Deserialize)]
struct WrittenLinkInfo {
    #[serde(default)]
    info_data: WrittenCanData,
}

#[derive(Default, Deserialize)]
struct WrittenCanData {
    #[serde(default)]
    ctrlmode: Vec<String>,
    bittiming: Option<WrittenTiming>,
    data_bittiming: Option<WrittenTiming>,
}

#[derive(Deserialize)]
struct WrittenTiming {
    bitrate: NonZeroU32,
}

impl WrittenCanData {
    fn fd(self) -> Option<CanFdTiming> {
        let bitrate = self.bittiming?.bitrate;
        let data_bitrate = self.data_bittiming?.bitrate;
        self.ctrlmode
            .iter()
            .any(|mode| mode == "FD")
            .then_some(CanFdTiming {
                bitrate,
                data_bitrate,
            })
    }
}

fn can_links(json: &str) -> Result<BTreeMap<String, CanLink>, HostError> {
    // `ip` writes nothing at all when the computer has no CAN interface.
    if json.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let links: Vec<WrittenLink> = serde_json::from_str(json)
        .map_err(|error| HostError::new("read the CAN interfaces that `ip` lists", error))?;
    Ok(links
        .into_iter()
        .filter_map(|link| {
            let up = link.flags.iter().any(|flag| flag == "UP");
            let fd = link.linkinfo.info_data.fd();
            Some((link.ifname?, CanLink { up, fd }))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::read;
    use crate::fixtures::can_fd;
    use crate::inventory::{CanLink, ChannelAttribute, Inventory, Kind};
    use crate::matcher::Matcher;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    const USB: &str = "/devices/pci0000:80/0000:80:14.0/usb1";

    /// Writes the attributes of the device at `path`.
    fn attributes(sysfs: &Path, path: &str, values: &[(&str, &str)]) {
        let directory = sysfs.join(path.trim_start_matches('/'));
        fs::create_dir_all(&directory).unwrap();
        for (name, value) in values {
            fs::write(directory.join(name), format!("{value}\n")).unwrap();
        }
    }

    fn record(path: &str, properties: &[(&str, &str)]) -> String {
        let properties: String = properties
            .iter()
            .map(|(name, value)| format!("E: {name}={value}\n"))
            .collect();
        format!("P: {path}\nR: 0\n{properties}\n")
    }

    /// The webcam of a laptop, as its udev database and its sysfs show it.
    fn webcam(sysfs: &Path) -> String {
        attributes(
            sysfs,
            &format!("{USB}/1-6"),
            &[
                ("idVendor", "04f2"),
                ("idProduct", "b865"),
                ("serial", "200901010001"),
                ("manufacturer", "Generic"),
                ("product", "Chicony USB2.0 Camera"),
            ],
        );
        [
            (0, "0", ":capture:"),
            (1, "0", ":"),
            (2, "2", ":capture:"),
            (3, "2", ":"),
        ]
        .map(|(node, interface, capabilities)| {
            let path = format!("{USB}/1-6/1-6:1.{interface}/video4linux/video{node}");
            attributes(sysfs, &path, &[("index", &(node % 2).to_string())]);
            record(
                &path,
                &[
                    ("DEVNAME", &format!("/dev/video{node}")),
                    ("SUBSYSTEM", "video4linux"),
                    ("ID_V4L_CAPABILITIES", capabilities),
                    ("ID_USB_INTERFACE_NUM", &format!("0{interface}")),
                    (
                        "ID_PATH",
                        &format!("pci-0000:80:14.0-usb-0:6:1.{interface}"),
                    ),
                    (
                        "DEVLINKS",
                        &format!("/dev/v4l/by-id/webcam{node} /dev/cam{node}"),
                    ),
                ],
            )
        })
        .concat()
    }

    fn can_record(sysfs: &Path, path: &str, values: &[(&str, &str)]) -> String {
        attributes(sysfs, path, &[("type", "280")]);
        attributes(sysfs, path, values);
        record(
            path,
            &[
                ("SUBSYSTEM", "net"),
                ("INTERFACE", path.rsplit('/').next().unwrap()),
                ("ID_PATH", "pci-0000:80:14.0-usb-0:3:1.0"),
            ],
        )
    }

    fn names(inventory: &Inventory, kind: Kind) -> Vec<&str> {
        inventory
            .of_kind(kind)
            .map(|endpoint| endpoint.name.as_str())
            .collect()
    }

    #[test]
    fn the_nodes_of_a_webcam_are_one_camera_with_its_capture_nodes() {
        let sysfs = TempDir::new().unwrap();
        let database = webcam(sysfs.path());

        let inventory = read(&database, "[{},{}]", sysfs.path()).unwrap();

        let cameras = inventory.cameras();
        assert_eq!(cameras.len(), 1);
        assert_eq!(cameras[0].unit.description, "Generic Chicony USB2.0 Camera");
        let captures: Vec<&str> = cameras[0]
            .capture_nodes()
            .map(|node| node.name.as_str())
            .collect();
        assert_eq!(captures, ["/dev/video0", "/dev/video2"]);
        assert!(inventory.endpoints[2].answers_to("/dev/cam2"));
        let matcher = Matcher::for_endpoint(&inventory.endpoints[2], &inventory).unwrap();
        assert_eq!(matcher.usb_interface.as_deref(), Some("02"));
    }

    #[test]
    fn a_serial_port_is_listed_when_usb_carries_it() {
        let sysfs = TempDir::new().unwrap();
        attributes(
            sysfs.path(),
            &format!("{USB}/1-2"),
            &[("idVendor", "1a86"), ("idProduct", "55d3")],
        );
        let port =
            |path: &str, node: &str| record(path, &[("SUBSYSTEM", "tty"), ("DEVNAME", node)]);
        let database = [
            port(&format!("{USB}/1-2/1-2:1.0/tty/ttyACM0"), "/dev/ttyACM0"),
            port("/devices/platform/serial8250/tty/ttyS0", "/dev/ttyS0"),
            port("/devices/virtual/tty/tty1", "/dev/tty1"),
        ]
        .concat();

        let inventory = read(&database, "", sysfs.path()).unwrap();

        assert_eq!(names(&inventory, Kind::SerialPort), ["/dev/ttyACM0"]);
        let unit = inventory.endpoints[0].unit.as_ref().unwrap();
        assert_eq!(unit.description, "USB device 1a86:55d3");
        assert_eq!(unit.usb.as_ref().unwrap().serial, None);
    }

    #[test]
    fn the_channels_of_an_adapter_come_from_the_attribute_that_differs() {
        for (values, attribute, second) in [
            (
                [("dev_port", "0"), ("dev_id", "0x1")],
                ChannelAttribute::DevId,
                "0x1",
            ),
            (
                [("dev_port", "1"), ("dev_id", "0x0")],
                ChannelAttribute::DevPort,
                "1",
            ),
        ] {
            let sysfs = TempDir::new().unwrap();
            attributes(
                sysfs.path(),
                &format!("{USB}/1-3"),
                &[("idVendor", "0c72"), ("idProduct", "0011")],
            );
            let net = format!("{USB}/1-3/1-3:1.0/net");
            let database = [
                can_record(
                    sysfs.path(),
                    &format!("{net}/can0"),
                    &[("dev_port", "0"), ("dev_id", "0x0")],
                ),
                can_record(sysfs.path(), &format!("{net}/can1"), &values),
            ]
            .concat();

            let inventory = read(&database, "", sysfs.path()).unwrap();

            let channel = inventory.endpoints[1].can_channel().unwrap();
            assert_eq!(
                (channel.attribute, channel.value.as_str(), channel.number),
                (attribute, second, 2)
            );
        }
    }

    #[test]
    fn a_can_interface_is_told_from_the_other_network_interfaces() {
        let sysfs = TempDir::new().unwrap();
        let ethernet = "/devices/pci0000:80/0000:82:00.0/net/enp130s0";
        attributes(sysfs.path(), ethernet, &[("type", "1")]);
        let database = [
            record(ethernet, &[("SUBSYSTEM", "net"), ("INTERFACE", "enp130s0")]),
            can_record(
                sysfs.path(),
                "/devices/platform/bus@0/c310000.mttcan/net/can0",
                &[("dev_port", "0")],
            ),
            can_record(sysfs.path(), "/devices/virtual/net/vcan0", &[]),
        ]
        .concat();

        let inventory = read(&database, "", sysfs.path()).unwrap();

        assert_eq!(names(&inventory, Kind::CanInterface), ["can0", "vcan0"]);
        let built_in = inventory.endpoints[0].unit.as_ref().unwrap();
        assert_eq!(built_in.description, "CAN controller c310000.mttcan");
        assert_eq!(inventory.endpoints[0].can_channel(), None);
        assert_eq!(inventory.endpoints[1].unit, None);
    }

    #[test]
    fn the_state_of_a_can_link_comes_from_ip() {
        let sysfs = TempDir::new().unwrap();
        let net = format!("{USB}/1-3/1-3:1.0/net");
        let database = [
            can_record(sysfs.path(), &format!("{net}/left_arm"), &[]),
            can_record(sysfs.path(), &format!("{net}/can1"), &[]),
        ]
        .concat();
        let links = r#"[{}, {
            "ifname": "left_arm", "flags": ["NOARP", "UP", "LOWER_UP", "ECHO"],
            "linkinfo": { "info_kind": "can", "info_data": {
                "ctrlmode": ["FD"], "state": "ERROR-ACTIVE",
                "bittiming": { "bitrate": 1000000, "sample_point": "0.750" },
                "data_bittiming": { "bitrate": 5000000, "sample_point": "0.750" } } }
        }, {
            "ifname": "can1", "flags": ["NOARP", "ECHO"],
            "linkinfo": { "info_kind": "can", "info_data": { "state": "STOPPED" } }
        }]"#;

        let inventory = read(&database, links, sysfs.path()).unwrap();

        assert_eq!(
            inventory.endpoints[0].can_link(),
            Some(CanLink {
                up: true,
                fd: Some(can_fd(1_000_000, 5_000_000))
            })
        );
        assert_eq!(
            inventory.endpoints[1].can_link(),
            Some(CanLink {
                up: false,
                fd: None
            })
        );
        read(&database, "not json", sysfs.path()).unwrap_err();
    }
}
