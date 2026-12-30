use super::types::RobotHardware;
use crate::{error::Result, parsing::read_non_empty_file};
use std::path::Path;

#[derive(Debug)]
pub struct RobotHardwareParser;

impl RobotHardwareParser {
    pub fn from_path(file: impl AsRef<Path>) -> Result<RobotHardware> {
        let path = file.as_ref();
        let content = read_non_empty_file(path)?;
        Self::from_content(&content)
    }

    pub fn from_content(content: &str) -> Result<RobotHardware> {
        crate::error::deserialize_json5_with_path(content)
    }
}

#[cfg(test)]
mod tests {
    use super::RobotHardwareParser;
    use crate::hardware::{
        CameraEncoding, CanFdTiming, Connection, HardwareDevice, Resolution, VideoMode,
    };
    use std::num::NonZeroU32;

    fn positive(number: u32) -> NonZeroU32 {
        NonZeroU32::new(number).unwrap()
    }

    fn with_devices(devices: &str) -> String {
        format!(
            r#"{{ peppy_schema: "hardware/v1", description: ["A test robot."], devices: [{devices}] }}"#
        )
    }

    fn refusal(devices: &str) -> String {
        RobotHardwareParser::from_content(&with_devices(devices))
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn each_connection_reads_into_its_own_form() {
        let hardware = RobotHardwareParser::from_content(&with_devices(
            r#"
            { label: "follower arm", serial_port: { path: "/dev/so101_follower" } },
            {
              label: "left arm and gripper",
              set_arguments: ["left_arm_inst.can_interface", "left_gripper_inst.can_interface"],
              can_interface: { name: "left_arm", bitrate: 1000000, data_bitrate: 5000000 },
            },
            {
              label: "left wrist camera",
              optional: true,
              camera: {
                path: "/dev/openarm/left_wrist_cam",
                video: {
                  frame_rate: 15,
                  resolution: { width: 960, height: 600 },
                  camera_encoding: "yuyv",
                },
              },
            },
            { label: "chest camera", optional: true, camera: { path: "/dev/openarm/chest_cam" } },
            "#,
        ))
        .unwrap();

        let names: Vec<&str> = hardware.devices.iter().map(HardwareDevice::name).collect();
        assert_eq!(
            names,
            [
                "/dev/so101_follower",
                "left_arm",
                "/dev/openarm/left_wrist_cam",
                "/dev/openarm/chest_cam"
            ]
        );
        let [follower, left_arm, wrist, chest] = &hardware.devices[..] else {
            panic!("four devices");
        };
        assert!(!follower.optional && follower.drives_motors());
        assert_eq!(left_arm.set_arguments.len(), 2);
        let Connection::CanInterface { timing, .. } = &left_arm.connection else {
            panic!("a CAN interface");
        };
        assert_eq!(
            *timing,
            CanFdTiming {
                bitrate: positive(1_000_000),
                data_bitrate: positive(5_000_000)
            }
        );
        assert!(wrist.optional && !wrist.drives_motors());
        let Connection::Camera { path, video } = &wrist.connection else {
            panic!("a camera");
        };
        assert_eq!(path.below_dev(), "openarm/left_wrist_cam");
        assert_eq!(
            *video,
            Some(VideoMode {
                camera_encoding: CameraEncoding::Yuyv,
                resolution: Resolution {
                    width: positive(960),
                    height: positive(600)
                },
                frame_rate: positive(15),
            })
        );
        assert!(matches!(
            chest.connection,
            Connection::Camera { video: None, .. }
        ));
    }

    #[test]
    fn a_device_states_exactly_one_connection() {
        for device in [
            r#"{ label: "arm" }"#,
            r#"{ label: "arm", serial_port: { path: "/dev/arm" }, camera: { path: "/dev/cam" } }"#,
        ] {
            let text = refusal(device);
            assert!(
                text.contains("one of `serial_port`, `can_interface` and `camera`"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_name_that_a_rule_cannot_hold_is_refused() {
        for (device, expected) in [
            (
                r#"{ label: "arm", serial_port: { path: "so101_follower" } }"#,
                "is not under `/dev/`",
            ),
            (
                r#"{ label: "arm", serial_port: { path: "/dev/../etc/passwd" } }"#,
                "cannot have",
            ),
            (
                r#"{ label: "arm", serial_port: { path: "/dev/arm\", RUN+=\"/bin/sh" } }"#,
                "cannot have",
            ),
            (
                r#"{ label: "arm", can_interface: { name: "can0", bitrate: 1, data_bitrate: 1 } }"#,
                "in the order they appear",
            ),
            (
                r#"{ label: "arm", can_interface: { name: "the_left_arm_bus", bitrate: 1, data_bitrate: 1 } }"#,
                "at most 15",
            ),
            (
                r#"{ label: "arm", can_interface: { name: "left_arm", bitrate: 0, data_bitrate: 1 } }"#,
                "nonzero u32",
            ),
            (
                r#"{ label: "arm", set_arguments: ["can_interface"], serial_port: { path: "/dev/arm" } }"#,
                "is not a launch argument",
            ),
            (
                r#"{ label: " ", serial_port: { path: "/dev/arm" } }"#,
                "`label`",
            ),
        ] {
            let text = refusal(device);
            assert!(text.contains(expected), "{device}: {text}");
        }
    }

    #[test]
    fn two_devices_with_one_name_or_one_label_are_refused() {
        let same_name = refusal(
            r#"{ label: "a", serial_port: { path: "/dev/arm" } },
               { label: "b", camera: { path: "/dev/arm" } }"#,
        );
        assert!(
            same_name.contains("two devices have the name `/dev/arm`"),
            "{same_name}"
        );
        let same_label = refusal(
            r#"{ label: "a", serial_port: { path: "/dev/arm" } },
               { label: "a", camera: { path: "/dev/cam" } }"#,
        );
        assert!(
            same_label.contains("two devices have the label `a`"),
            "{same_label}"
        );
        assert!(refusal("").contains("lists no device"));
    }
}
