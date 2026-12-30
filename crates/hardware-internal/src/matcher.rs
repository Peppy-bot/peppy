use crate::inventory::{CanChannel, Detail, Endpoint, Inventory, Kind, UsbIds};

/// What a udev rule recognizes a unit by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Identity {
    /// The serial number the unit reports, with its vendor and product.
    UsbSerial {
        vendor: String,
        product: String,
        serial: String,
    },
    /// The socket the unit is plugged into.
    PortPath(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Selector {
    CanChannel(CanChannel),
    VideoIndex(u32),
}

/// The match keys of one udev rule, and the same test on an [`Endpoint`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Matcher {
    pub kind: Kind,
    pub identity: Identity,
    pub usb_interface: Option<String>,
    pub selector: Option<Selector>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NoMatcher {
    #[error("{name} has no hardware behind it, so nothing identifies it after a reconnection")]
    NoHardware { name: String },
    #[error(
        "{name} reports no serial number that only it has, and this computer gives no port \
         path for the socket it is plugged into"
    )]
    NothingStable { name: String },
}

impl Matcher {
    /// The matcher that recognizes `endpoint` and no other endpoint of
    /// `inventory`: by serial number when only its unit reports that serial,
    /// by serial number and USB interface next, and by port path last.
    pub(crate) fn for_endpoint(
        endpoint: &Endpoint,
        inventory: &Inventory,
    ) -> Result<Self, NoMatcher> {
        if endpoint.unit.is_none() {
            return Err(NoMatcher::NoHardware {
                name: endpoint.name.clone(),
            });
        }
        Self::candidates(endpoint)
            .into_iter()
            .find(|matcher| matcher.matched_in(inventory).count() == 1)
            .ok_or_else(|| NoMatcher::NothingStable {
                name: endpoint.name.clone(),
            })
    }

    /// Each matcher that recognizes `endpoint`, the preferred one first,
    /// whether or not it recognizes another endpoint too.
    pub(crate) fn candidates(endpoint: &Endpoint) -> Vec<Self> {
        let selector = match &endpoint.detail {
            Detail::SerialPort => None,
            Detail::CanInterface { channel, .. } => channel.clone().map(Selector::CanChannel),
            Detail::VideoNode { index, .. } => Some(Selector::VideoIndex(*index)),
        };
        let with = |identity: Identity, usb_interface: Option<String>| Self {
            kind: endpoint.kind(),
            identity,
            usb_interface,
            selector: selector.clone(),
        };
        let serial = endpoint
            .unit
            .as_ref()
            .and_then(|unit| unit.usb.as_ref())
            .and_then(serial_identity);
        let by_serial = serial.clone().map(|identity| with(identity, None));
        let by_serial_and_interface = serial
            .zip(endpoint.usb_interface.clone())
            .map(|(identity, interface)| with(identity, Some(interface)));
        let by_port = endpoint
            .port_path
            .clone()
            .filter(|path| is_rule_value(path))
            .map(|path| with(Identity::PortPath(path), None));

        [by_serial, by_serial_and_interface, by_port]
            .into_iter()
            .flatten()
            .collect()
    }

    pub(crate) fn matches(&self, endpoint: &Endpoint) -> bool {
        let identity_matches = match &self.identity {
            Identity::UsbSerial {
                vendor,
                product,
                serial,
            } => endpoint
                .unit
                .as_ref()
                .and_then(|unit| unit.usb.as_ref())
                .is_some_and(|usb| {
                    usb.vendor == *vendor
                        && usb.product == *product
                        && usb.serial.as_deref() == Some(serial)
                }),
            Identity::PortPath(path) => endpoint.port_path.as_deref() == Some(path),
        };
        let interface_matches = self
            .usb_interface
            .as_ref()
            .is_none_or(|interface| endpoint.usb_interface.as_ref() == Some(interface));
        let selector_matches = match (&self.selector, &endpoint.detail) {
            (None, _) => true,
            (Some(Selector::CanChannel(expected)), Detail::CanInterface { channel, .. }) => {
                channel.as_ref() == Some(expected)
            }
            (Some(Selector::VideoIndex(expected)), Detail::VideoNode { index, .. }) => {
                index == expected
            }
            (Some(_), _) => false,
        };
        endpoint.kind() == self.kind && identity_matches && interface_matches && selector_matches
    }

    pub(crate) fn matched_in<'a>(
        &self,
        inventory: &'a Inventory,
    ) -> impl Iterator<Item = &'a Endpoint> {
        inventory
            .endpoints
            .iter()
            .filter(|endpoint| self.matches(endpoint))
    }

    /// Whether the rule reads udev's `ID_PATH` property.
    pub(crate) const fn reads_port_path(&self) -> bool {
        matches!(self.identity, Identity::PortPath(_))
    }

    /// Whether the rule reads the properties udev's `usb_id` gives.
    pub(crate) const fn reads_usb_properties(&self) -> bool {
        self.usb_interface.is_some()
    }

    /// The match keys as a udev rule writes them, the subsystem first.
    pub(crate) fn rule_keys(&self) -> String {
        let mut keys = vec![subsystem_keys(self.kind)];
        match &self.identity {
            Identity::UsbSerial {
                vendor,
                product,
                serial,
            } => keys.extend([
                format!("ATTRS{{idVendor}}==\"{vendor}\""),
                format!("ATTRS{{idProduct}}==\"{product}\""),
                format!("ATTRS{{serial}}==\"{serial}\""),
            ]),
            Identity::PortPath(path) => keys.push(format!("ENV{{ID_PATH}}==\"{path}\"")),
        }
        if let Some(interface) = &self.usb_interface {
            keys.push(format!("ENV{{ID_USB_INTERFACE_NUM}}==\"{interface}\""));
        }
        match &self.selector {
            Some(Selector::CanChannel(channel)) => keys.push(format!(
                "ATTR{{{}}}==\"{}\"",
                channel.attribute.sysfs_name(),
                channel.value
            )),
            Some(Selector::VideoIndex(index)) => keys.push(format!("ATTR{{index}}==\"{index}\"")),
            None => {}
        }
        keys.join(", ")
    }

    /// How long the name stays with this device, for the person who plugs it.
    pub(crate) const fn stays_valid_while(&self) -> &'static str {
        match self.identity {
            Identity::UsbSerial { .. } => {
                "Recognized by its serial number: it can move to any socket. Run this setup again \
                 after you add another device of the same model."
            }
            Identity::PortPath(_) => {
                "Recognized by its socket, because its serial number is missing or another \
                 device has it too: keep it, and each hub between it and this computer, in the \
                 same socket. A device plugged into that socket in its place takes its name. Run this \
                 setup again after you change sockets."
            }
        }
    }
}

/// The keys that narrow a rule to the devices of `kind`. The network
/// interfaces of a computer are mostly not CAN interfaces.
pub(crate) fn subsystem_keys(kind: Kind) -> String {
    let subsystem = format!("SUBSYSTEM==\"{}\"", kind.udev_subsystem());
    match kind {
        Kind::CanInterface => {
            format!("{subsystem}, ACTION==\"add\", ATTR{{type}}==\"{CAN_INTERFACE_TYPE}\"")
        }
        Kind::SerialPort | Kind::VideoNode => subsystem,
    }
}

/// `ARPHRD_CAN`, the value of `type` in the sysfs directory of a CAN
/// interface.
pub(crate) const CAN_INTERFACE_TYPE: &str = "280";

fn serial_identity(usb: &UsbIds) -> Option<Identity> {
    let serial = usb.serial.as_ref()?;
    [&usb.vendor, &usb.product, serial]
        .into_iter()
        .all(|value| is_rule_value(value))
        .then(|| Identity::UsbSerial {
            vendor: usb.vendor.clone(),
            product: usb.product.clone(),
            serial: serial.clone(),
        })
}

/// Whether udev compares `value` as the literal text it is. A match value is
/// a glob pattern inside double quotes, with no way to write a quote.
pub(crate) fn is_rule_value(value: &str) -> bool {
    !value.is_empty()
        && value == value.trim()
        && value
            .chars()
            .all(|c| !c.is_control() && !"\"*?[]|\\".contains(c))
}

#[cfg(test)]
mod tests {
    use super::{Identity, Matcher, NoMatcher, Selector};
    use crate::fixtures::{
        can_interface, inventory, serial_port, usb_unit, uvc_camera, video_node,
    };
    use crate::inventory::{CanLink, Detail, Endpoint, VideoStream};

    fn matcher_of(endpoint: &Endpoint, endpoints: &[Endpoint]) -> Result<Matcher, NoMatcher> {
        Matcher::for_endpoint(endpoint, &inventory(endpoints.iter().cloned()))
    }

    #[test]
    fn a_serial_that_one_unit_reports_identifies_it() {
        let follower = serial_port(
            "ttyACM0",
            usb_unit("1-2.1", "1a86", "55d3", Some("5B8E114745")),
            "1-2.1",
        );
        let leader = serial_port(
            "ttyACM1",
            usb_unit("1-2.2", "1a86", "55d3", Some("5B79016883")),
            "1-2.2",
        );

        let matcher = matcher_of(&follower, &[follower.clone(), leader]).unwrap();

        assert_eq!(
            matcher.rule_keys(),
            "SUBSYSTEM==\"tty\", ATTRS{idVendor}==\"1a86\", ATTRS{idProduct}==\"55d3\", \
             ATTRS{serial}==\"5B8E114745\""
        );
    }

    #[test]
    fn two_units_with_one_serial_are_identified_by_their_sockets() {
        let left = usb_unit("1-2.4.1", "04b4", "4950", Some("Arducam_202500915_0001"));
        let right = usb_unit("1-2.3", "04b4", "4950", Some("Arducam_202500915_0001"));
        let [left_capture, left_metadata] = uvc_camera(0, &left, "1-2.4.1");
        let [right_capture, right_metadata] = uvc_camera(2, &right, "1-2.3");
        let all = [
            left_capture.clone(),
            left_metadata,
            right_capture,
            right_metadata,
        ];

        let matcher = matcher_of(&left_capture, &all).unwrap();

        assert_eq!(
            matcher.identity,
            Identity::PortPath("pci-0000:00:14.0-usb-0:2.4.1:1.0".to_owned())
        );
        assert_eq!(
            matcher.rule_keys(),
            "SUBSYSTEM==\"video4linux\", ENV{ID_PATH}==\"pci-0000:00:14.0-usb-0:2.4.1:1.0\", \
             ATTR{index}==\"0\""
        );
    }

    #[test]
    fn two_capture_nodes_with_one_index_are_told_apart_by_usb_interface() {
        let webcam = usb_unit("1-6", "04f2", "b865", Some("200901010001"));
        let color = video_node("video0", webcam.clone(), "1-6", 0, 0, VideoStream::Capture);
        let infrared = video_node("video2", webcam.clone(), "1-6", 2, 0, VideoStream::Capture);
        let all = [
            color.clone(),
            video_node("video1", webcam.clone(), "1-6", 0, 1, VideoStream::Metadata),
            infrared,
            video_node("video3", webcam, "1-6", 2, 1, VideoStream::Metadata),
        ];

        let matcher = matcher_of(&color, &all).unwrap();

        assert_eq!(
            matcher.rule_keys(),
            "SUBSYSTEM==\"video4linux\", ATTRS{idVendor}==\"04f2\", ATTRS{idProduct}==\"b865\", \
             ATTRS{serial}==\"200901010001\", ENV{ID_USB_INTERFACE_NUM}==\"00\", \
             ATTR{index}==\"0\""
        );
        assert!(matcher.reads_usb_properties());
    }

    #[test]
    fn the_channels_of_one_adapter_are_told_apart_by_channel() {
        let adapter = usb_unit("1-3", "0c72", "0011", None);
        let first = can_interface("can0", adapter.clone(), "1-3", 0);
        let second = can_interface("can1", adapter, "1-3", 1);

        let matcher = matcher_of(&second, &[first, second.clone()]).unwrap();

        assert_eq!(
            matcher.rule_keys(),
            "SUBSYSTEM==\"net\", ACTION==\"add\", ATTR{type}==\"280\", ENV{ID_PATH}==\"pci-0000:00:14.0-usb-0:3:1.0\", \
             ATTR{dev_id}==\"0x1\""
        );
        assert!(matches!(matcher.selector, Some(Selector::CanChannel(_))));
        assert!(matcher.reads_port_path());
    }

    #[test]
    fn a_serial_that_a_rule_cannot_hold_as_text_is_passed_over() {
        for serial in ["AB*01", "1\", RUN+=\"/bin/sh", "1\n2", "1\\"] {
            let unit = usb_unit("1-2.1", "1a86", "55d3", Some(serial));
            let port = serial_port("ttyACM0", unit, "1-2.1");

            let matcher = matcher_of(&port, std::slice::from_ref(&port)).unwrap();

            assert!(
                matches!(matcher.identity, Identity::PortPath(_)),
                "{serial}"
            );
        }
    }

    #[test]
    fn an_endpoint_with_no_hardware_has_no_matcher() {
        let virtual_can = Endpoint {
            name: "vcan0".to_owned(),
            unit: None,
            port_path: None,
            usb_interface: None,
            links: Vec::new(),
            detail: Detail::CanInterface {
                channel: None,
                link: CanLink { up: true, fd: None },
            },
        };

        assert_eq!(
            matcher_of(&virtual_can, std::slice::from_ref(&virtual_can)),
            Err(NoMatcher::NoHardware {
                name: "vcan0".to_owned()
            })
        );
    }

    #[test]
    fn duplicate_serials_with_no_port_path_have_no_matcher() {
        let mut left = serial_port(
            "ttyACM0",
            usb_unit("1-2.1", "1a86", "55d3", Some("0001")),
            "1-2.1",
        );
        let mut right = serial_port(
            "ttyACM1",
            usb_unit("1-2.2", "1a86", "55d3", Some("0001")),
            "1-2.2",
        );
        left.port_path = None;
        right.port_path = None;
        left.usb_interface = None;
        right.usb_interface = None;

        assert_eq!(
            matcher_of(&left, &[left.clone(), right]),
            Err(NoMatcher::NothingStable {
                name: "/dev/ttyACM0".to_owned()
            })
        );
    }
}
