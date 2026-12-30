use crate::inventory::{
    CanChannel, CanLink, ChannelAttribute, Detail, Endpoint, Inventory, Unit, UsbIds, VideoStream,
};
use daemon_config::hardware::{
    CanFdTiming, HardwareDevice, RobotHardware, RobotHardwareParser, RobotName,
};
use std::num::NonZeroU32;

pub(crate) fn usb_unit(port: &str, vendor: &str, product: &str, serial: Option<&str>) -> Unit {
    Unit {
        sysfs_path: format!("/sys/devices/pci0000:00/0000:00:14.0/usb1/{port}"),
        description: format!("{vendor}:{product}"),
        usb: Some(UsbIds {
            vendor: vendor.to_owned(),
            product: product.to_owned(),
            serial: serial.map(str::to_owned),
        }),
    }
}

pub(crate) fn port_path(port: &str, interface: &str) -> String {
    let socket = port.split_once('-').map_or(port, |(_, socket)| socket);
    format!("pci-0000:00:14.0-usb-0:{socket}:1.{interface}")
}

pub(crate) fn serial_port(node: &str, unit: Unit, port: &str) -> Endpoint {
    Endpoint {
        name: format!("/dev/{node}"),
        unit: Some(unit),
        port_path: Some(port_path(port, "0")),
        usb_interface: Some("00".to_owned()),
        links: Vec::new(),
        detail: Detail::SerialPort,
    }
}

pub(crate) fn can_interface(name: &str, unit: Unit, port: &str, channel: u32) -> Endpoint {
    Endpoint {
        name: name.to_owned(),
        unit: Some(unit),
        port_path: Some(port_path(port, "0")),
        usb_interface: Some("00".to_owned()),
        links: Vec::new(),
        detail: Detail::CanInterface {
            channel: Some(CanChannel {
                attribute: ChannelAttribute::DevId,
                value: format!("{channel:#x}"),
                number: channel + 1,
            }),
            link: CanLink {
                up: false,
                fd: None,
            },
        },
    }
}

pub(crate) fn can_fd(bitrate: u32, data_bitrate: u32) -> CanFdTiming {
    let [bitrate, data_bitrate] =
        [bitrate, data_bitrate].map(|rate| NonZeroU32::new(rate).unwrap());
    CanFdTiming {
        bitrate,
        data_bitrate,
    }
}

/// `interface`, up with the timing that the motors of an OpenArm use.
pub(crate) fn configured(mut interface: Endpoint) -> Endpoint {
    if let Detail::CanInterface { link, .. } = &mut interface.detail {
        *link = CanLink {
            up: true,
            fd: Some(can_fd(1_000_000, 5_000_000)),
        };
    }
    interface
}

pub(crate) fn video_node(
    node: &str,
    unit: Unit,
    port: &str,
    usb_interface: u32,
    index: u32,
    stream: VideoStream,
) -> Endpoint {
    Endpoint {
        name: format!("/dev/{node}"),
        unit: Some(unit),
        port_path: Some(port_path(port, &usb_interface.to_string())),
        usb_interface: Some(format!("{usb_interface:02}")),
        links: Vec::new(),
        detail: Detail::VideoNode { index, stream },
    }
}

/// A camera with one capture node and its metadata node, the two nodes
/// that a UVC camera with one stream shows.
pub(crate) fn uvc_camera(first_node: u32, unit: &Unit, port: &str) -> [Endpoint; 2] {
    [
        video_node(
            &format!("video{first_node}"),
            unit.clone(),
            port,
            0,
            0,
            VideoStream::Capture,
        ),
        video_node(
            &format!("video{}", first_node + 1),
            unit.clone(),
            port,
            0,
            1,
            VideoStream::Metadata,
        ),
    ]
}

pub(crate) fn inventory(endpoints: impl IntoIterator<Item = Endpoint>) -> Inventory {
    Inventory {
        endpoints: endpoints.into_iter().collect(),
    }
}

pub(crate) fn robot_name(name: &str) -> RobotName {
    RobotName::try_from(name.to_owned()).unwrap()
}

fn robot(document: &str) -> RobotHardware {
    RobotHardwareParser::from_content(document).unwrap()
}

pub(crate) fn so101() -> RobotHardware {
    robot(include_str!("../fixtures/so101.json5"))
}

pub(crate) fn openarm_v1() -> RobotHardware {
    robot(include_str!("../fixtures/openarm_v1.json5"))
}

pub(crate) fn openarm_v2() -> RobotHardware {
    robot(include_str!("../fixtures/openarm_v2.json5"))
}

/// The device with this name in the first document that has it.
pub(crate) fn device(name: &str) -> HardwareDevice {
    [so101(), openarm_v2()]
        .into_iter()
        .flat_map(|robot| robot.devices)
        .find(|device| device.name() == name)
        .unwrap()
}
