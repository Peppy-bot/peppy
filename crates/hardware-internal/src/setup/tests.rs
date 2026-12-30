use super::{NoAnswer, Operator, Outcome, SetupError, launch_arguments, setup};
use crate::fixtures::{
    can_interface, configured, openarm_v1, openarm_v2, robot_name, serial_port, so101, usb_unit,
    uvc_camera, video_node,
};
use crate::host::{Host, HostError};
use crate::install::Installation;
use crate::inventory::{Endpoint, Inventory, Kind, VideoStream};
use crate::rules::{NamingRules, RulesFile, rules_path};
use daemon_config::hardware::{RobotHardware, VideoMode};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;

/// A computer whose devices the script of a test connects and disconnects.
/// An installation names the devices as udev does from the installed rules.
#[derive(Default)]
struct Bench {
    connected: RefCell<Vec<Endpoint>>,
    rules: RefCell<Vec<NamingRules>>,
    installations: RefCell<Vec<Installation>>,
    /// Capture nodes that do not offer what a launcher asks for.
    limited: Vec<&'static str>,
    in_use: Option<&'static str>,
    /// A device node that the user has no access to.
    forbidden: Option<&'static str>,
}

impl Bench {
    fn with(connected: impl IntoIterator<Item = Endpoint>) -> Self {
        Self {
            connected: RefCell::new(connected.into_iter().collect()),
            ..Self::default()
        }
    }

    fn with_rules(self, path: &str, text: &str) -> Self {
        self.rules.borrow_mut().push(NamingRules {
            path: PathBuf::from(path),
            text: text.to_owned(),
        });
        self
    }

    /// The kernel's or udev's name of the endpoint that answers to `name`.
    fn node_of(&self, name: &str) -> Option<String> {
        self.connected
            .borrow()
            .iter()
            .find(|endpoint| endpoint.answers_to(name))
            .map(|endpoint| {
                let path = endpoint.port_path.clone().unwrap_or_default();
                endpoint
                    .can_channel()
                    .map_or(path.clone(), |channel| format!("{path} {}", channel.number))
            })
    }

    fn installed_rules(&self, robot: &str) -> String {
        let path = rules_path(&robot_name(robot));
        self.rules
            .borrow()
            .iter()
            .find(|rules| rules.path == path)
            .map_or_default(|rules| rules.text.clone())
    }
}

impl Host for Bench {
    fn inventory(&self) -> Result<Inventory, HostError> {
        Ok(Inventory {
            endpoints: self.connected.borrow().clone(),
        })
    }

    fn naming_rules(&self) -> Result<Vec<NamingRules>, HostError> {
        Ok(self.rules.borrow().clone())
    }

    fn ip_program(&self) -> Result<String, HostError> {
        Ok("/usr/sbin/ip".to_owned())
    }

    fn offers(&self, capture_node: &Endpoint, _mode: &VideoMode) -> Result<bool, HostError> {
        Ok(!self.limited.contains(&capture_node.name.as_str()))
    }

    fn take_picture(&self, capture_node: &Endpoint) -> Result<PathBuf, HostError> {
        Ok(PathBuf::from(format!(
            "/tmp/pictures{}.png",
            capture_node.name
        )))
    }

    fn user_of(&self, endpoint: &Endpoint) -> Result<Option<String>, HostError> {
        Ok(self
            .in_use
            .filter(|name| endpoint.name == *name)
            .map(|_| "motor_driver (process 4242)".to_owned()))
    }

    fn can_open(&self, endpoint: &Endpoint) -> bool {
        self.forbidden != Some(endpoint.name.as_str())
    }

    fn install(&self, installation: &Installation) -> Result<(), HostError> {
        let mut rules = self.rules.borrow_mut();
        rules.retain(|rules| rules.path != installation.path);
        rules.push(NamingRules {
            path: installation.path.clone(),
            text: installation.rules.clone(),
        });
        let file = RulesFile::parse(&installation.rules);
        for (number, endpoint) in self.connected.borrow_mut().iter_mut().enumerate() {
            let name = file.name_for(endpoint).map(str::to_owned);
            if endpoint.kind() != Kind::CanInterface {
                endpoint.links = name.into_iter().collect();
                continue;
            }
            match name {
                Some(name) => {
                    *endpoint = configured(endpoint.clone());
                    endpoint.name = name;
                }
                None => endpoint.name = format!("can{number}"),
            }
        }
        self.installations.borrow_mut().push(installation.clone());
        Ok(())
    }
}

#[derive(Debug, Clone)]
enum Act {
    /// The person does what the instruction asks, which changes no endpoint.
    Done,
    /// Disconnects each endpoint at this USB port.
    Disconnect(&'static str),
    Connect(Vec<Endpoint>),
    Yes,
    No,
    /// Selects the option that contains this text.
    Pick(&'static str),
}

struct Script<'a> {
    bench: &'a Bench,
    acts: VecDeque<Act>,
    transcript: String,
}

impl Script<'_> {
    fn next(&mut self, asked: &str) -> Result<Act, NoAnswer> {
        self.tell(asked);
        self.acts.pop_front().ok_or(NoAnswer::Cancelled)
    }
}

impl Operator for Script<'_> {
    fn tell(&mut self, text: &str) {
        self.transcript.push_str(text);
        self.transcript.push('\n');
    }

    fn wait_until_done(&mut self, instruction: &str) -> Result<(), NoAnswer> {
        let act = self.next(instruction)?;
        let mut connected = self.bench.connected.borrow_mut();
        match act {
            Act::Done => {}
            Act::Disconnect(port) => {
                let count = connected.len();
                connected.retain(|endpoint| {
                    let unit = endpoint.unit.as_ref().unwrap();
                    !unit.sysfs_path.ends_with(&format!("/{port}"))
                });
                assert!(connected.len() < count, "nothing at {port}");
            }
            Act::Connect(endpoints) => connected.extend(endpoints),
            other => panic!("{other:?} does not follow:\n{}", self.transcript),
        }
        Ok(())
    }

    fn confirm(&mut self, question: &str) -> Result<bool, NoAnswer> {
        match self.next(question)? {
            Act::Yes => Ok(true),
            Act::No => Ok(false),
            other => panic!("{other:?} does not answer:\n{}", self.transcript),
        }
    }

    fn choose(&mut self, question: &str, options: &[String]) -> Result<usize, NoAnswer> {
        let act = self.next(&format!("{question}\n{}", options.join("\n")))?;
        let Act::Pick(text) = act else {
            panic!("{act:?} does not answer:\n{}", self.transcript);
        };
        Ok(options
            .iter()
            .position(|option| option.contains(text))
            .unwrap_or_else(|| panic!("no option has {text}:\n{}", self.transcript)))
    }
}

fn run(
    robot: (&str, &RobotHardware),
    bench: &Bench,
    acts: impl IntoIterator<Item = Act>,
) -> (Result<Outcome, SetupError>, String) {
    let (name, hardware) = robot;
    let mut script = Script {
        bench,
        acts: acts.into_iter().collect(),
        transcript: String::new(),
    };
    let result = setup(&robot_name(name), hardware, bench, &mut script);
    assert!(
        script.acts.is_empty() || result.is_err(),
        "acts left: {:?}\n{}",
        script.acts,
        script.transcript
    );
    (result, script.transcript)
}

fn follower(node: &str) -> Endpoint {
    let unit = usb_unit("1-2.1", "1a86", "55d3", Some("5B8E114745"));
    serial_port(node, unit, "1-2.1")
}

fn leader(node: &str) -> Endpoint {
    let unit = usb_unit("1-2.2", "1a86", "55d3", Some("5B79016883"));
    serial_port(node, unit, "1-2.2")
}

/// An adapter that belongs to nothing in the setup.
fn unrelated_port(node: &str) -> Endpoint {
    serial_port(node, usb_unit("1-9", "0403", "6001", Some("FT1")), "1-9")
}

/// Two adapters of one model that report one serial number.
fn left_adapter(name: &str) -> Endpoint {
    can_interface(
        name,
        usb_unit("1-3", "1d50", "606f", Some("0001")),
        "1-3",
        0,
    )
}

fn right_adapter(name: &str) -> Endpoint {
    can_interface(
        name,
        usb_unit("1-4", "1d50", "606f", Some("0001")),
        "1-4",
        0,
    )
}

fn wrist_camera(port: &str, first_node: u32) -> [Endpoint; 2] {
    let unit = usb_unit(port, "04b4", "4950", Some("Arducam_202500915_0001"));
    uvc_camera(first_node, &unit, port)
}

fn connect_again(port: &'static str, endpoints: impl IntoIterator<Item = Endpoint>) -> [Act; 2] {
    [
        Act::Disconnect(port),
        Act::Connect(endpoints.into_iter().collect()),
    ]
}

fn so101_acts() -> Vec<Act> {
    let mut acts = vec![Act::Done];
    acts.extend(connect_again("1-2.1", [follower("ttyACM1")]));
    acts.extend([Act::Yes, Act::Yes]);
    acts.extend(connect_again("1-2.2", [leader("ttyACM0")]));
    // The leader, no camera, and the installation.
    acts.extend([Act::Yes, Act::No, Act::Yes]);
    acts
}

fn so101_bench() -> Bench {
    Bench::with([
        unrelated_port("ttyUSB0"),
        leader("ttyACM0"),
        follower("ttyACM1"),
    ])
}

#[test]
fn an_so101_gets_its_names_whatever_the_order_of_its_ports() {
    let bench = so101_bench();

    let (result, transcript) = run(("so101", &so101()), &bench, so101_acts());

    assert_eq!(result, Ok(Outcome::Installed));
    assert_eq!(bench.node_of("/dev/so101_follower"), follower("").port_path);
    assert_eq!(bench.node_of("/dev/so101_leader"), leader("").port_path);
    let rules = bench.installed_rules("so101");
    assert!(
        !rules.contains("FT1") && !rules.contains("so101_wrist_cam"),
        "{rules}"
    );
    assert!(
        transcript.contains("it can move to any socket"),
        "{transcript}"
    );
}

#[test]
fn a_cancellation_at_any_question_leaves_the_computer_as_it_was() {
    let acts = so101_acts();
    for answered in 0..acts.len() {
        let bench = so101_bench();

        let (result, transcript) = run(
            ("so101", &so101()),
            &bench,
            acts.iter().take(answered).cloned(),
        );

        assert_eq!(result, Err(SetupError::Cancelled), "{transcript}");
        assert!(bench.installations.borrow().is_empty());
        assert_eq!(bench.installed_rules("so101"), "");
    }
}

#[test]
fn a_device_that_is_not_ready_after_the_installation_is_reported() {
    let bench = Bench {
        forbidden: Some("/dev/ttyACM1"),
        ..so101_bench()
    };

    let (result, _) = run(("so101", &so101()), &bench, so101_acts());

    let Err(SetupError::NotReady(devices)) = result else {
        panic!("{result:?}");
    };
    assert_eq!(devices.len(), 1);
    assert!(
        devices[0].contains("/dev/so101_follower: your user cannot open it"),
        "{devices:?}"
    );
    assert_eq!(bench.installations.borrow().len(), 1);
}

#[test]
fn a_refused_installation_changes_nothing() {
    let bench = so101_bench();
    let mut acts = so101_acts();
    *acts.last_mut().unwrap() = Act::No;

    let (result, transcript) = run(("so101", &so101()), &bench, acts);

    assert_eq!(result, Err(SetupError::Cancelled));
    assert!(bench.installations.borrow().is_empty());
    assert!(
        transcript.contains("/etc/udev/rules.d/70-peppy-so101.rules")
            && transcript.contains("udevadm trigger"),
        "{transcript}"
    );
}

#[test]
fn a_repeated_setup_that_keeps_each_device_installs_nothing() {
    let bench = so101_bench();
    run(("so101", &so101()), &bench, so101_acts()).0.unwrap();
    let rules = bench.installed_rules("so101");

    let (result, _) = run(
        ("so101", &so101()),
        &bench,
        [Act::Pick("Keep"), Act::Pick("Keep"), Act::No],
    );

    assert_eq!(result, Ok(Outcome::AlreadySetUp));
    assert_eq!(bench.installations.borrow().len(), 1);
    assert_eq!(bench.installed_rules("so101"), rules);
}

#[test]
fn an_optional_device_keeps_its_rules_while_it_is_away_and_loses_them_on_request() {
    let bench = so101_bench();
    run(("so101", &so101()), &bench, so101_acts()).0.unwrap();
    bench
        .connected
        .borrow_mut()
        .retain(|endpoint| !endpoint.answers_to("/dev/so101_leader"));

    let (kept, _) = run(
        ("so101", &so101()),
        &bench,
        [Act::Pick("Keep"), Act::Pick("next connection"), Act::No],
    );
    assert_eq!(kept, Ok(Outcome::AlreadySetUp));

    let (removed, _) = run(
        ("so101", &so101()),
        &bench,
        [Act::Pick("Keep"), Act::Pick("Remove"), Act::No, Act::Yes],
    );
    assert_eq!(removed, Ok(Outcome::Installed));
    let rules = bench.installed_rules("so101");
    assert!(
        rules.contains("so101_follower") && !rules.contains("so101_leader"),
        "{rules}"
    );
}

#[test]
fn an_openarm_v1_gets_names_that_its_launch_arguments_pass_on() {
    let bench = Bench::with([right_adapter("can0"), left_adapter("can1")]);
    let mut acts = vec![Act::Done];
    acts.extend(connect_again("1-3", [left_adapter("can1")]));
    acts.push(Act::Yes);
    acts.extend(connect_again("1-4", [right_adapter("can0")]));
    acts.extend([Act::Yes, Act::No, Act::Yes]);

    let (result, transcript) = run(("openarm_v1", &openarm_v1()), &bench, acts);

    assert_eq!(result, Ok(Outcome::Installed));
    assert_eq!(
        bench.node_of("left_arm").unwrap(),
        "pci-0000:00:14.0-usb-0:3:1.0 1"
    );
    assert_eq!(
        bench.node_of("right_arm").unwrap(),
        "pci-0000:00:14.0-usb-0:4:1.0 1"
    );
    assert!(
        transcript.contains("in the same socket"),
        "one serial number on two adapters: {transcript}"
    );
    assert_eq!(
        launch_arguments(&openarm_v1()),
        [
            "--set-arguments 'left_arm_inst.can_interface=\"left_arm\"'",
            "--set-arguments 'left_gripper_inst.can_interface=\"left_arm\"'",
            "--set-arguments 'right_arm_inst.can_interface=\"right_arm\"'",
            "--set-arguments 'right_gripper_inst.can_interface=\"right_arm\"'",
        ]
    );
    assert!(launch_arguments(&openarm_v2()).is_empty());
}

/// One adapter with both arms, and two wrist cameras that report one serial
/// number, beside a webcam with two capture nodes.
fn openarm_v2_bench() -> Bench {
    let webcam = usb_unit("1-6", "04f2", "b865", Some("200901010001"));
    Bench::with(
        two_channel_adapter()
            .into_iter()
            .chain([
                video_node("video0", webcam.clone(), "1-6", 0, 0, VideoStream::Capture),
                video_node("video1", webcam.clone(), "1-6", 0, 1, VideoStream::Metadata),
                video_node("video2", webcam, "1-6", 2, 0, VideoStream::Capture),
            ])
            .chain(wrist_camera("1-2.3", 4))
            .chain(wrist_camera("1-2.4", 6)),
    )
}

fn two_channel_adapter() -> [Endpoint; 2] {
    let adapter = usb_unit("1-3", "0c72", "0011", None);
    [
        can_interface("can0", adapter.clone(), "1-3", 0),
        can_interface("can1", adapter, "1-3", 1),
    ]
}

/// The left arm is on channel 2, and the right arm takes the other channel.
fn openarm_v2_arm_acts() -> Vec<Act> {
    let mut acts = vec![Act::Done];
    acts.extend(connect_again("1-3", two_channel_adapter()));
    acts.extend([
        Act::Pick("channel 2"),
        Act::Yes,
        Act::Pick("stays connected"),
        Act::Yes,
    ]);
    acts
}

#[test]
fn an_openarm_v2_maps_the_channels_of_one_adapter_and_two_identical_cameras() {
    let bench = openarm_v2_bench();
    let mut acts = openarm_v2_arm_acts();
    // The left camera by its picture, the right one by its cable.
    acts.extend([
        Act::Yes,
        Act::Pick("picture"),
        Act::Pick("/dev/video6"),
        Act::Yes,
        Act::Yes,
        Act::Pick("connect it again"),
    ]);
    acts.extend(connect_again("1-2.3", wrist_camera("1-2.3", 4)));
    acts.extend([Act::Yes, Act::Yes]);

    let (result, transcript) = run(("openarm_v2", &openarm_v2()), &bench, acts);

    assert_eq!(result, Ok(Outcome::Installed), "{transcript}");
    for (name, node) in [
        ("left_arm", "pci-0000:00:14.0-usb-0:3:1.0 2"),
        ("right_arm", "pci-0000:00:14.0-usb-0:3:1.0 1"),
        (
            "/dev/openarm/left_wrist_cam",
            "pci-0000:00:14.0-usb-0:2.4:1.0",
        ),
        (
            "/dev/openarm/right_wrist_cam",
            "pci-0000:00:14.0-usb-0:2.3:1.0",
        ),
    ] {
        assert_eq!(bench.node_of(name).as_deref(), Some(node), "{name}");
    }
    let rules = bench.installed_rules("openarm_v2");
    assert_eq!(rules.matches("ATTR{index}==\"0\"").count(), 2, "{rules}");
}

#[test]
fn arms_that_were_set_up_on_the_wrong_sides_change_places() {
    let bench = Bench::with(two_channel_adapter());
    let no_cameras = [Act::No, Act::No, Act::Yes];
    let acts = openarm_v2_arm_acts().into_iter().chain(no_cameras.clone());
    run(("openarm_v2", &openarm_v2()), &bench, acts).0.unwrap();
    let [first, second] = two_channel_adapter().map(|mut endpoint| {
        endpoint.name = format!("{}_again", endpoint.name);
        endpoint
    });
    let mut acts = vec![Act::Pick("Set it up again"), Act::Done];
    acts.extend(connect_again("1-3", [first, second]));
    acts.extend([
        Act::Pick("channel 1"),
        Act::Yes,
        Act::Pick("Set it up again"),
        Act::Pick("stays connected"),
        Act::Yes,
    ]);

    let (result, _) = run(
        ("openarm_v2", &openarm_v2()),
        &bench,
        acts.into_iter().chain(no_cameras),
    );

    assert_eq!(result, Ok(Outcome::Installed));
    assert_eq!(
        bench.node_of("left_arm").unwrap(),
        "pci-0000:00:14.0-usb-0:3:1.0 1"
    );
    assert_eq!(
        bench.node_of("right_arm").unwrap(),
        "pci-0000:00:14.0-usb-0:3:1.0 2"
    );
}

#[test]
fn a_camera_without_the_video_mode_of_the_launcher_is_left_out() {
    let bench = Bench {
        limited: vec!["/dev/video0", "/dev/video2", "/dev/video4"],
        ..openarm_v2_bench()
    };
    let mut acts = openarm_v2_arm_acts();
    acts.extend([Act::Yes, Act::Pick("picture"), Act::Yes, Act::No, Act::Yes]);

    let (result, transcript) = run(("openarm_v2", &openarm_v2()), &bench, acts);

    assert_eq!(result, Ok(Outcome::Installed), "{transcript}");
    assert!(
        transcript.contains("does not offer yuyv 960x600 at 15 frames per second"),
        "{transcript}"
    );
    assert_eq!(
        bench.node_of("/dev/openarm/left_wrist_cam").unwrap(),
        "pci-0000:00:14.0-usb-0:2.4:1.0"
    );
}

#[test]
fn a_connection_that_shows_nothing_or_several_devices_is_asked_again() {
    let bench = so101_bench();
    let mut acts = vec![Act::Done, Act::Done, Act::Done];
    acts.extend(connect_again(
        "1-2.1",
        [
            follower("ttyACM1"),
            serial_port("ttyUSB1", usb_unit("1-8", "0403", "6001", None), "1-8"),
        ],
    ));

    let (result, transcript) = run(("so101", &so101()), &bench, acts);

    assert_eq!(result, Err(SetupError::Cancelled));
    assert!(
        transcript.contains("No serial port appeared"),
        "{transcript}"
    );
    assert!(
        transcript.contains("More than one serial port appeared"),
        "{transcript}"
    );
}

#[test]
fn a_device_with_a_role_does_not_take_a_second_one() {
    let bench = so101_bench();
    let mut acts = vec![Act::Done];
    acts.extend(connect_again("1-2.1", [follower("ttyACM1")]));
    acts.extend([Act::Yes, Act::Yes]);
    acts.extend(connect_again("1-2.1", [follower("ttyACM1")]));

    let (result, transcript) = run(("so101", &so101()), &bench, acts);

    assert_eq!(result, Err(SetupError::Cancelled));
    assert!(
        transcript.contains("That is the follower arm, which already has its role"),
        "{transcript}"
    );
}

#[test]
fn a_name_that_another_rules_file_gives_stops_the_setup_before_a_question() {
    let bench = so101_bench().with_rules(
        "/etc/udev/rules.d/60-so101.rules",
        "SUBSYSTEM==\"tty\", ATTRS{serial}==\"X\", SYMLINK+=\"so101_leader\"\n",
    );

    let (result, transcript) = run(("so101", &so101()), &bench, []);

    assert_eq!(
        result,
        Err(SetupError::NameTaken {
            name: "/dev/so101_leader".to_owned(),
            path: PathBuf::from("/etc/udev/rules.d/60-so101.rules"),
            line: 1,
        })
    );
    assert_eq!(transcript, "");
}

#[test]
fn a_name_that_an_unrelated_interface_holds_stops_the_setup() {
    let unit = usb_unit("1-9", "1d50", "606f", Some("0009"));
    let bench = Bench::with(two_channel_adapter().into_iter().chain([can_interface(
        "right_arm",
        unit,
        "1-9",
        0,
    )]));
    let acts = openarm_v2_arm_acts().into_iter().chain([Act::No, Act::No]);

    let (result, _) = run(("openarm_v2", &openarm_v2()), &bench, acts);

    assert!(
        matches!(&result, Err(SetupError::NameHeld { name, .. }) if name == "right_arm"),
        "{result:?}"
    );
    assert!(bench.installations.borrow().is_empty());
}

#[test]
fn a_device_in_use_stops_the_setup() {
    let bench = Bench {
        in_use: Some("/dev/ttyACM1"),
        ..so101_bench()
    };

    let (result, _) = run(
        ("so101", &so101()),
        &bench,
        so101_acts().into_iter().take(4),
    );

    assert_eq!(
        result,
        Err(SetupError::Busy {
            label: "follower arm".to_owned(),
            user: "motor_driver (process 4242)".to_owned(),
        })
    );
}

#[test]
fn a_device_that_is_disconnected_before_the_end_stops_the_setup() {
    let bench = so101_bench();
    let mut acts = vec![Act::Done];
    acts.extend(connect_again("1-2.1", [follower("ttyACM1")]));
    acts.extend([Act::Yes, Act::Yes]);
    acts.extend([
        Act::Disconnect("1-2.2"),
        Act::Connect(vec![leader("ttyACM0")]),
        Act::No,
        Act::Disconnect("1-2.1"),
        Act::Done,
        Act::Disconnect("1-2.2"),
        Act::Connect(vec![leader("ttyACM0")]),
        Act::Yes,
        Act::No,
    ]);

    let (result, transcript) = run(("so101", &so101()), &bench, acts);

    assert_eq!(
        result,
        Err(SetupError::NotConnected {
            label: "follower arm".to_owned()
        }),
        "{transcript}"
    );
}

#[test]
fn a_device_of_another_robot_stops_the_setup() {
    let bench = so101_bench();
    run(("so101", &so101()), &bench, so101_acts()).0.unwrap();
    let mut second = so101();
    second.devices.truncate(1);
    let own = bench.installed_rules("so101");
    let renamed = own.replace("so101_", "first_so101_");
    let bench = so101_bench().with_rules("/etc/udev/rules.d/70-peppy-first.rules", &renamed);

    let (result, _) = run(("so101", &second), &bench, so101_acts().into_iter().take(4));

    assert_eq!(
        result,
        Err(SetupError::AssignedElsewhere {
            label: "follower arm".to_owned(),
            name: "/dev/first_so101_follower".to_owned(),
            path: PathBuf::from("/etc/udev/rules.d/70-peppy-first.rules"),
        })
    );
}

#[test]
fn an_absent_camera_with_the_serial_number_of_a_new_one_stops_the_setup() {
    let bench = Bench::with(
        two_channel_adapter()
            .into_iter()
            .chain(wrist_camera("1-2.4", 6)),
    );
    let mut acts = openarm_v2_arm_acts();
    acts.extend([Act::Yes, Act::Pick("picture"), Act::Yes, Act::No, Act::Yes]);
    run(("openarm_v2", &openarm_v2()), &bench, acts).0.unwrap();
    bench
        .connected
        .borrow_mut()
        .retain(|endpoint| endpoint.kind() == Kind::CanInterface);

    let (result, _) = run(
        ("openarm_v2", &openarm_v2()),
        &bench,
        [
            Act::Pick("Keep"),
            Act::Pick("Keep"),
            Act::Pick("next connection"),
            Act::Yes,
            Act::Done,
            Act::Connect(wrist_camera("1-2.3", 6).into()),
            Act::Yes,
        ],
    );

    assert_eq!(
        result,
        Err(SetupError::SharedIdentity {
            label: "right wrist camera".to_owned(),
            kept: "/dev/openarm/left_wrist_cam".to_owned(),
        })
    );
    assert_eq!(bench.installations.borrow().len(), 1);
}
