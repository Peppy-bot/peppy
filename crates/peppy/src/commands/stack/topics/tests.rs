use super::*;
use config::rate::RateHz;
use config::runtime::EndpointRef;
use core_node_api::encoding::LatencyStats;

const JOINT_STATE_KEY: &str = "*/core_a/*/arm_1/topic/contract/arm/v1/arm/joint_state";
const FRAMES_KEY: &str = "*/core_b/*/camera_1/topic/node/uvc_camera/v2/_/frames";
const SETPOINTS_KEY: &str =
    "core_b/core_a/gripper_1/arm_1/topic/contract/gripper_link/v1/gripper/setpoints";
/// A key that the instances of a daemon with no answer publish on.
const WIDTH_KEY: &str = "*/core_c/*/gripper_1/topic/contract/gripper/v1/gripper/width";

fn hertz(hz: f64) -> RateHz {
    RateHz::new(hz).expect("a rate above zero")
}

fn measured(hz: f64) -> MeasuredHz {
    MeasuredHz::new(hz).expect("a rate from zero up")
}

fn name(owner_kind: TopicOwnerKind, owner: &str, tag: &str, topic: &str) -> TopicName {
    TopicName {
        owner_kind,
        owner_name: owner.to_string(),
        owner_tag: tag.to_string(),
        topic: topic.to_string(),
    }
}

/// The core node `core_c`, whose daemon gave no answer.
fn no_answer_from_core_c() -> Unreachable {
    Unreachable {
        core_node: "core_c".to_string(),
        reason: "the service gave no answer".to_string(),
    }
}

fn joint_state() -> TopicName {
    name(TopicOwnerKind::Contract, "arm", "v1", "joint_state")
}

fn frames() -> TopicName {
    name(TopicOwnerKind::Node, "uvc_camera", "v2", "frames")
}

/// The endpoint that a device publishes the topic `name` on: the slot of a
/// contract has the name of the contract here.
fn endpoint_of(name: &TopicName) -> Option<EndpointRef> {
    (name.owner_kind == TopicOwnerKind::Contract)
        .then(|| name.owner_name.parse().expect("an endpoint"))
}

fn published(
    keyexpr: &str,
    name: TopicName,
    instance_id: &str,
    node: &str,
    rate_hz: Option<MeasuredHz>,
    check: RateCheck,
) -> PublishedTopic {
    PublishedTopic {
        keyexpr: keyexpr.to_string(),
        endpoint: endpoint_of(&name),
        name,
        instance_id: instance_id.to_string(),
        node_name: node.to_string(),
        node_tag: "v1".to_string(),
        to_device: None,
        published: 4_200,
        rate_hz,
        check,
    }
}

fn stats(p50_ns: u64) -> LatencyStats {
    LatencyStats {
        p50_ns,
        p90_ns: p50_ns * 2,
        mean_ns: p50_ns + 50_000,
        count: 128,
    }
}

fn source(
    keyexpr: &str,
    name: TopicName,
    from: (&str, &str),
    delivery: DeliveryLatency,
) -> TopicSource {
    TopicSource {
        keyexpr: keyexpr.to_string(),
        from: ProducerRef::new(from.0, from.1).with_endpoint(endpoint_of(&name)),
        name,
        received: 4_100,
        rate_hz: Some(measured(29.5)),
        transport_lost: 7,
        delivery,
    }
}

fn subscription(instance_id: &str, node: &str, sources: Vec<TopicSource>) -> TopicSubscription {
    TopicSubscription {
        instance_id: instance_id.to_string(),
        node_name: node.to_string(),
        node_tag: "v1".to_string(),
        queue_dropped: 3,
        sources,
    }
}

fn answer(
    core_node: &str,
    published: Vec<PublishedTopic>,
    subscriptions: Vec<TopicSubscription>,
) -> StackTopicsResponse {
    StackTopicsResponse {
        core_node: core_node.to_string(),
        instance_id: format!("{core_node}-daemon"),
        host_name: format!("{core_node}-host"),
        published,
        subscriptions,
        unmeasured: Vec::new(),
    }
}

/// Two daemons. On `core_a`, the arm publishes its joint state below its
/// declared rate, read by a planner on `core_a` and a viewer on `core_b`, and
/// the setpoints to a gripper on `core_b` that nothing has received yet. On
/// `core_b`, the camera publishes frames that the arm on `core_a` reads.
fn two_daemons() -> Gathered {
    let mut setpoints = published(
        SETPOINTS_KEY,
        name(TopicOwnerKind::Contract, "gripper_link", "v1", "setpoints"),
        "arm_1",
        "arm_driver",
        None,
        RateCheck::Pending(hertz(250.0)),
    );
    setpoints.endpoint = None;
    setpoints.to_device =
        Some(ProducerRef::new("core_b", "gripper_1").at("gripper".parse().expect("an endpoint")));
    let core_a = answer(
        "core_a",
        vec![
            published(
                JOINT_STATE_KEY,
                joint_state(),
                "arm_1",
                "arm_driver",
                Some(measured(31.24)),
                RateCheck::BelowRate(hertz(100.0)),
            ),
            setpoints,
        ],
        vec![
            subscription(
                "planner_1",
                "planner",
                vec![source(
                    JOINT_STATE_KEY,
                    joint_state(),
                    ("core_a", "arm_1"),
                    DeliveryLatency::SameHost(stats(210_000)),
                )],
            ),
            subscription(
                "arm_1",
                "arm_driver",
                vec![source(
                    FRAMES_KEY,
                    frames(),
                    ("core_b", "camera_1"),
                    DeliveryLatency::Corrected {
                        stats: stats(1_500_000),
                        uncertainty_ns: 40_000,
                    },
                )],
            ),
        ],
    );
    let core_b = answer(
        "core_b",
        vec![published(
            FRAMES_KEY,
            frames(),
            "camera_1",
            "uvc_camera",
            Some(measured(30.0)),
            RateCheck::Unchecked,
        )],
        vec![subscription(
            "viewer_1",
            "viewer",
            vec![source(
                JOINT_STATE_KEY,
                joint_state(),
                ("core_a", "arm_1"),
                DeliveryLatency::Flagged {
                    note: "the clocks of the producer and of the subscriber are too far apart"
                        .to_string(),
                },
            )],
        )],
    );
    Gathered {
        answers: vec![core_a, core_b],
        failed: Vec::new(),
    }
}

/// The rows of the table of `gathered`, each cell with its lines joined by a
/// space, in no color.
fn plain_rows(gathered: &Gathered) -> Vec<Vec<String>> {
    TopicsReport::join(gathered)
        .topics
        .iter()
        .flat_map(|topic| topic_rows(topic, false))
        .map(|row| {
            row.into_iter()
                .map(|cell| cell.replace('\n', " "))
                .collect()
        })
        .collect()
}

#[test]
fn each_subscriber_of_each_key_has_a_row_whatever_daemon_reported_it() {
    let gathered = two_daemons();
    let rows = plain_rows(&gathered);
    let expected: Vec<Vec<&str>> = vec![
        // The frames of the camera on core_b, read by the arm on core_a.
        vec![
            "frames",
            "camera_1 @core_b",
            "arm_1 @core_a",
            "-",
            "30 Hz",
            "29.5 Hz",
            "7",
            "3",
            "1.50ms",
            "3.00ms",
            "1.55ms",
            "corrected ±40µs",
        ],
        // The joint state of the arm, read on its own daemon and on core_b.
        vec![
            "joint_state (contract arm:v1) on arm",
            "arm_1 @core_a",
            "planner_1 @core_a",
            "100 Hz",
            "31.2 Hz below rate",
            "29.5 Hz",
            "7",
            "3",
            "210µs",
            "420µs",
            "260µs",
            "same-host",
        ],
        vec![
            "joint_state (contract arm:v1) on arm",
            "arm_1 @core_a",
            "viewer_1 @core_b",
            "100 Hz",
            "31.2 Hz below rate",
            "29.5 Hz",
            "7",
            "3",
            "-",
            "-",
            "-",
            "flagged",
        ],
        // A setpoint nothing has received yet: its device, no subscriber, and
        // no rate before one full window.
        vec![
            "setpoints (contract gripper_link:v1) to gripper_1/gripper@core_b",
            "arm_1 @core_a",
            "-",
            "250 Hz",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
        ],
    ];
    assert_eq!(rows, expected);
}

#[test]
fn the_order_of_the_answers_does_not_change_the_report() {
    let mut reversed = two_daemons();
    reversed.answers.reverse();
    assert_eq!(plain_rows(&reversed), plain_rows(&two_daemons()));
}

/// A subscriber on a daemon that answers received from an instance of a
/// daemon that does not: the key has its subscriber and no publisher.
#[test]
fn a_key_no_daemon_reported_as_published_keeps_its_subscribers() {
    let gathered = Gathered {
        answers: vec![answer(
            "core_a",
            Vec::new(),
            vec![subscription(
                "arm_1",
                "arm_driver",
                vec![source(
                    WIDTH_KEY,
                    name(TopicOwnerKind::Contract, "gripper", "v1", "width"),
                    ("core_c", "gripper_1"),
                    DeliveryLatency::NoSample,
                )],
            )],
        )],
        failed: vec![no_answer_from_core_c()],
    };
    assert_eq!(
        plain_rows(&gathered),
        vec![vec![
            "width (contract gripper:v1) on gripper",
            "gripper_1 @core_c",
            "arm_1 @core_a",
            "-",
            "-",
            "29.5 Hz",
            "7",
            "3",
            "-",
            "-",
            "-",
            "-",
        ]]
    );
    let table = TopicsReport::join(&gathered).render_table(false, None);
    assert!(
        table.ends_with("no answer from core node `core_c`: the service gave no answer\n"),
        "{table}"
    );
}

/// A subscriber keeps counting what it received from a publisher that
/// stopped: when the daemon of that publisher answers with no instance that
/// publishes on the key, the subscriber of the key has no row.
#[test]
fn a_key_its_core_node_answered_without_leaves_its_subscribers_out() {
    let mut gathered = two_daemons();
    // The camera on core_b stopped: its daemon publishes on no key now.
    gathered.answers[1].published.clear();
    let rows = plain_rows(&gathered);
    assert!(
        rows.iter().all(|row| row[0] != "frames"),
        "no row of the frames of the camera that stopped: {rows:?}"
    );
    assert_eq!(rows.len(), 3, "the other rows stay: {rows:?}");

    let json = TopicsReport::join(&gathered).render_json();
    assert!(!json.contains(FRAMES_KEY), "{json}");
}

/// Two daemons that claim one core node name publish under it together: a
/// key one of them publishes on keeps its subscribers.
#[test]
fn the_keys_of_two_daemons_of_one_core_node_are_published_together() {
    let mut gathered = two_daemons();
    let mut second_core_b = answer("core_b", Vec::new(), Vec::new());
    second_core_b.instance_id = "core_b-daemon-2".to_string();
    gathered.answers.push(second_core_b);
    assert_eq!(plain_rows(&gathered), plain_rows(&two_daemons()));
}

#[test]
fn the_table_has_its_headers_and_a_note_for_each_flagged_latency() {
    let gathered = two_daemons();
    let table = TopicsReport::join(&gathered).render_table(false, None);
    for header in HEADERS {
        assert!(table.contains(header), "missing header {header}:\n{table}");
    }
    let notes: Vec<&str> = table
        .lines()
        .filter(|line| !line.starts_with(['┌', '├', '└', '│']) && !line.is_empty())
        .collect();
    assert_eq!(
        notes,
        vec![
            "flagged: joint_state (contract arm:v1) from arm_1/arm@core_a to viewer_1@core_b: \
             the clocks of the producer and of the subscriber are too far apart"
        ]
    );
}

#[test]
fn a_stack_with_no_topic_says_so() {
    let gathered = Gathered {
        answers: vec![answer("core_a", Vec::new(), Vec::new())],
        failed: Vec::new(),
    };
    assert_eq!(
        TopicsReport::join(&gathered).render_table(false, None),
        "No topic in the running stack.\n"
    );
}

#[test]
fn an_instance_with_no_measurement_is_named_under_the_table() {
    let mut core_a = answer("core_a", Vec::new(), Vec::new());
    core_a.unmeasured.push(UnmeasuredInstance {
        instance_id: "arm_1".to_string(),
        node_name: "arm_driver".to_string(),
        node_tag: "v1".to_string(),
        reason: "the service `node_topic_stats` gave no answer".to_string(),
    });
    let gathered = Gathered {
        answers: vec![core_a],
        failed: Vec::new(),
    };
    let table = TopicsReport::join(&gathered).render_table(false, None);
    assert!(
        table.ends_with(
            "no measurement from instance `arm_1` of node `arm_driver:v1` on core node \
             `core_a`: the service `node_topic_stats` gave no answer\n"
        ),
        "{table}"
    );
}

/// A topic below its declared rate is yellow, in its name and in its
/// published rate, and says `below rate` in words so the flag reads with no
/// color. Colorizing adds codes and changes no other byte.
#[test]
fn a_topic_below_its_rate_is_highlighted() {
    let gathered = two_daemons();
    let report = TopicsReport::join(&gathered);
    let colored = report.render_table(true, None);
    assert!(
        colored.contains(&paint(true, HEALTH_DEGRADED_COLOR, "joint_state")),
        "{colored}"
    );
    assert!(
        !colored.contains(&paint(true, HEALTH_DEGRADED_COLOR, "frames")),
        "a topic at its rate keeps the color of a name"
    );
    assert!(
        colored.contains(&paint(true, HEALTH_DEGRADED_COLOR, "flagged")),
        "{colored}"
    );
    let plain = report.render_table(false, None);
    assert!(plain.contains(BELOW_RATE));
    assert_eq!(crate::commands::table::strip_ansi(&colored), plain);
}

#[test]
fn the_json_groups_the_subscribers_of_each_key_under_its_publisher() {
    let gathered = two_daemons();
    let doc: serde_json::Value =
        serde_json::from_str(&TopicsReport::join(&gathered).render_json()).expect("valid JSON");
    let topics = doc["topics"].as_array().expect("a list of topics");
    assert_eq!(topics.len(), 3);
    assert_eq!(doc["unmeasured"], serde_json::json!([]));
    assert_eq!(doc["unreachable"], serde_json::json!([]));

    assert_eq!(
        topics[1],
        serde_json::json!({
            "topic": "joint_state",
            "owner": { "kind": "contract", "name": "arm", "tag": "v1" },
            "key_expr": JOINT_STATE_KEY,
            "from": { "core_node": "core_a", "instance_id": "arm_1", "endpoint": "arm" },
            "publisher": {
                "core_node": "core_a",
                "instance_id": "arm_1",
                "node": "arm_driver:v1",
                "to_device": null,
                "published": 4200,
                "rate_hz": 31.24,
                "declared_hz": 100.0,
                "state": "below-rate",
                "flagged": true,
            },
            "subscribers": [
                {
                    "core_node": "core_a",
                    "instance_id": "planner_1",
                    "node": "planner:v1",
                    "received": 4100,
                    "rate_hz": 29.5,
                    "transport_lost": 7,
                    "queue_dropped": 3,
                    "delivery": {
                        "clock": "same-host",
                        "p50_ns": 210_000,
                        "p90_ns": 420_000,
                        "mean_ns": 260_000,
                        "count": 128,
                        "uncertainty_ns": null,
                        "note": null,
                    },
                },
                {
                    "core_node": "core_b",
                    "instance_id": "viewer_1",
                    "node": "viewer:v1",
                    "received": 4100,
                    "rate_hz": 29.5,
                    "transport_lost": 7,
                    "queue_dropped": 3,
                    "delivery": {
                        "clock": "flagged",
                        "p50_ns": null,
                        "p90_ns": null,
                        "mean_ns": null,
                        "count": null,
                        "uncertainty_ns": null,
                        "note": "the clocks of the producer and of the subscriber are too far apart",
                    },
                },
            ],
        })
    );

    // A topic with no declared rate, read across two machines.
    let frames = &topics[0];
    assert_eq!(frames["publisher"]["state"], "unchecked");
    assert_eq!(frames["publisher"]["flagged"], false);
    assert!(frames["publisher"]["declared_hz"].is_null());
    assert_eq!(frames["subscribers"][0]["delivery"]["clock"], "corrected");
    assert_eq!(
        frames["subscribers"][0]["delivery"]["uncertainty_ns"],
        40_000
    );

    // A setpoint with its device, no subscriber, and no rate yet.
    let setpoints = &topics[2];
    assert!(setpoints["from"]["endpoint"].is_null());
    assert_eq!(
        setpoints["publisher"]["to_device"],
        serde_json::json!({
            "core_node": "core_b", "instance_id": "gripper_1", "endpoint": "gripper"
        })
    );
    assert_eq!(setpoints["publisher"]["state"], "pending");
    assert!(setpoints["publisher"]["rate_hz"].is_null());
    assert_eq!(setpoints["subscribers"], serde_json::json!([]));
}

#[test]
fn the_json_names_what_gave_no_measurement() {
    let mut core_a = answer("core_a", Vec::new(), Vec::new());
    core_a.unmeasured.push(UnmeasuredInstance {
        instance_id: "arm_1".to_string(),
        node_name: "arm_driver".to_string(),
        node_tag: "v1".to_string(),
        reason: "no answer".to_string(),
    });
    let gathered = Gathered {
        answers: vec![core_a],
        failed: vec![no_answer_from_core_c()],
    };
    let doc: serde_json::Value =
        serde_json::from_str(&TopicsReport::join(&gathered).render_json()).expect("valid JSON");
    assert_eq!(
        doc["unmeasured"],
        serde_json::json!([{
            "core_node": "core_a",
            "instance_id": "arm_1",
            "node": "arm_driver:v1",
            "reason": "no answer",
        }])
    );
    assert_eq!(
        doc["unreachable"],
        serde_json::json!([{ "core_node": "core_c", "reason": "the service gave no answer" }])
    );
}
