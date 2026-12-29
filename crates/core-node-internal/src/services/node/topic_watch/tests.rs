use super::*;
use config::node::NodeConfigParser;
use config::runtime::PairedPeer;
use core_node_api::encoding::{NodePublisherStats, NodeSourceStats};

const SECOND_NS: u64 = 1_000_000_000;

fn hertz(hz: f64) -> RateHz {
    RateHz::new(hz).expect("a rate above zero")
}

fn measured(hz: f64) -> MeasuredHz {
    MeasuredHz::new(hz).expect("a rate from zero up")
}

// ─── The window ──────────────────────────────────────────────────────────

#[test]
fn the_window_is_five_seconds_or_five_periods_of_a_slow_topic() {
    assert_eq!(rate_window(None), Duration::from_secs(5));
    assert_eq!(rate_window(Some(hertz(100.0))), Duration::from_secs(5));
    assert_eq!(rate_window(Some(hertz(1.0))), Duration::from_secs(5));
    assert_eq!(rate_window(Some(hertz(0.5))), Duration::from_secs(10));
    assert_eq!(rate_window(Some(hertz(0.1))), Duration::from_secs(50));
}

/// The window of each rate a document can declare is a time a `Duration`
/// holds: 5 seconds for the highest rate, and 5 periods of a thousand million
/// seconds, to the precision of a float, for the lowest.
#[test]
fn the_window_of_the_lowest_and_of_the_highest_rate_is_a_duration() {
    assert_eq!(
        rate_window(Some(hertz(RateHz::MAX_HZ))),
        Duration::from_secs(5)
    );
    let longest = rate_window(Some(hertz(RateHz::MIN_HZ)));
    assert!(
        Duration::from_secs(4_999_999_999) < longest
            && longest <= Duration::from_secs(5_000_000_000),
        "{longest:?}"
    );
}

/// A window of 5 s that takes the count `count` at `second` seconds.
fn observe(window: &mut RateWindow, second: u64, count: u64) -> Option<MeasuredHz> {
    window.observe(second * SECOND_NS, count, Some(7))
}

#[test]
fn a_window_gives_no_rate_before_its_counts_span_it() {
    let mut window = RateWindow::new(MIN_RATE_WINDOW);
    for second in 0..5 {
        assert_eq!(observe(&mut window, second, second * 100), None, "{second}");
    }
    assert_eq!(observe(&mut window, 5, 500), Some(measured(100.0)));
}

#[test]
fn a_window_measures_from_the_count_at_its_start() {
    let mut window = RateWindow::new(MIN_RATE_WINDOW);
    // 100 messages a second for 5 s, then 20 a second.
    for second in 0..=5 {
        observe(&mut window, second, second * 100);
    }
    assert_eq!(observe(&mut window, 6, 520), Some(measured(84.0)));
    assert_eq!(observe(&mut window, 10, 600), Some(measured(20.0)));
    assert_eq!(window.rate(), Some(measured(20.0)));
}

/// The window of a topic declared at one message a day lasts 5 days. The
/// daemon reads a count each second, and the window keeps one count for each
/// of its parts at the most, so its memory does not grow with its length,
/// and it still measures the rate over its length.
#[test]
fn a_window_of_days_keeps_a_bounded_number_of_counts() {
    const DAY_SECS: u64 = 86_400;
    let window_length = rate_window(Some(hertz(1.0 / 86_400.0)));
    assert_eq!(window_length, Duration::from_secs(5 * DAY_SECS));
    let mut window = RateWindow::new(window_length);
    let mut most_kept = 0;
    // Two messages a second for 6 days, one count each second.
    for second in 0..=6 * DAY_SECS {
        let rate = observe(&mut window, second, second * 2);
        most_kept = most_kept.max(window.kept.len());
        if second >= 5 * DAY_SECS {
            assert_eq!(rate, Some(measured(2.0)), "{second}");
        }
    }
    let parts = usize::try_from(WINDOW_PARTS).expect("a small number");
    assert!(
        most_kept <= parts + 2,
        "the window kept {most_kept} counts at the most"
    );
}

/// A node that gave no answer for some turns leaves a gap: the rate is then
/// measured from the last count before the start of the window, over the
/// time that really passed.
#[test]
fn a_window_with_a_gap_measures_over_the_time_that_passed() {
    let mut window = RateWindow::new(MIN_RATE_WINDOW);
    observe(&mut window, 0, 0);
    observe(&mut window, 1, 100);
    assert_eq!(observe(&mut window, 9, 900), Some(measured(100.0)));
}

#[test]
fn a_stream_that_starts_again_is_measured_from_its_new_count() {
    let restarts: [(&str, u64, u64, Option<u64>); 3] = [
        ("a new stream id", 6, 10, Some(8)),
        ("a lower count", 6, 10, Some(7)),
        ("a time that is not later", 5, 700, Some(7)),
    ];
    for (case, second, count, stream_id) in restarts {
        let mut window = RateWindow::new(MIN_RATE_WINDOW);
        for second in 0..=5 {
            observe(&mut window, second, second * 100);
        }
        assert_eq!(
            window.observe(second * SECOND_NS, count, stream_id),
            None,
            "{case}"
        );
        assert_eq!(window.kept.len(), 1, "{case}");
    }
}

/// A publisher the node has not declared counts zero messages with no
/// stream; the first count of its stream continues that silence.
#[test]
fn a_stream_that_appears_continues_the_silence_before_it() {
    let mut window = RateWindow::new(MIN_RATE_WINDOW);
    for second in 0..4 {
        window.observe(second * SECOND_NS, 0, None);
    }
    window.observe(4 * SECOND_NS, 50, Some(7));
    assert_eq!(
        window.observe(5 * SECOND_NS, 150, Some(7)),
        Some(measured(30.0))
    );
}

// ─── The judge ───────────────────────────────────────────────────────────

/// Feeds `judge` one count each second, each `per_second` above the last,
/// from `from_second` for `seconds` seconds. Gives the edges it caused.
fn run(
    judge: &mut RateJudge,
    count: &mut u64,
    from_second: u64,
    seconds: u64,
    per_second: u64,
) -> Vec<RateEdge> {
    (from_second..from_second + seconds)
        .filter_map(|second| {
            *count += per_second;
            judge.observe(second * SECOND_NS, *count, Some(7))
        })
        .collect()
}

#[test]
fn a_topic_with_no_declared_rate_is_measured_and_never_judged() {
    let mut judge = RateJudge::new(None);
    let mut count = 0;
    assert_eq!(run(&mut judge, &mut count, 0, 20, 0), Vec::new());
    assert_eq!(judge.check(), RateCheck::Unchecked);
    assert_eq!(judge.measured, Some(MeasuredHz::ZERO));
}

#[test]
fn a_topic_is_pending_for_one_window_then_at_its_rate() {
    let mut judge = RateJudge::new(Some(hertz(100.0)));
    let mut count = 0;
    assert_eq!(run(&mut judge, &mut count, 0, 5, 100), Vec::new());
    assert_eq!(judge.check(), RateCheck::Pending(hertz(100.0)));
    assert_eq!(run(&mut judge, &mut count, 5, 1, 100), Vec::new());
    assert_eq!(judge.check(), RateCheck::OnRate(hertz(100.0)));
    assert_eq!(judge.measured, Some(measured(100.0)));
}

/// The rate ISAAC Sim gave the OpenArm in ROBOTCTRL-23: about 30 states a
/// second on a stream declared at 100.
#[test]
fn a_topic_below_three_quarters_of_its_rate_is_flagged_once() {
    let mut judge = RateJudge::new(Some(hertz(100.0)));
    let mut count = 0;
    assert_eq!(
        run(&mut judge, &mut count, 0, 12, 30),
        vec![RateEdge::FellBelow],
        "one edge at the first full window, none while it stays below"
    );
    assert_eq!(judge.check(), RateCheck::BelowRate(hertz(100.0)));
    assert_eq!(judge.below, Some(measured(30.0)));
}

#[test]
fn a_silent_topic_is_flagged_after_one_window() {
    let mut judge = RateJudge::new(Some(hertz(100.0)));
    let mut count = 0;
    assert_eq!(run(&mut judge, &mut count, 0, 5, 0), Vec::new());
    assert_eq!(
        run(&mut judge, &mut count, 5, 1, 0),
        vec![RateEdge::FellBelow]
    );
}

#[test]
fn the_bounds_are_three_quarters_to_flag_and_eighty_five_hundredths_to_clear() {
    // Exactly 75 % is not below the bound.
    let mut judge = RateJudge::new(Some(hertz(100.0)));
    let mut count = 0;
    assert_eq!(run(&mut judge, &mut count, 0, 8, 75), Vec::new());
    assert_eq!(judge.check(), RateCheck::OnRate(hertz(100.0)));

    // 74 a second flags; 80 a second does not clear; 85 a second clears.
    let mut judge = RateJudge::new(Some(hertz(100.0)));
    let mut count = 0;
    assert_eq!(
        run(&mut judge, &mut count, 0, 6, 74),
        vec![RateEdge::FellBelow]
    );
    assert_eq!(run(&mut judge, &mut count, 6, 10, 80), Vec::new());
    assert_eq!(judge.check(), RateCheck::BelowRate(hertz(100.0)));
    assert_eq!(judge.below, Some(measured(80.0)));
    assert_eq!(
        run(&mut judge, &mut count, 16, 5, 85),
        vec![RateEdge::Recovered]
    );
    assert_eq!(judge.check(), RateCheck::OnRate(hertz(100.0)));
    assert_eq!(judge.below, None);
}

/// A rate between the two bounds keeps the state it has: it neither flags a
/// topic at its rate nor clears a flagged one.
#[test]
fn a_rate_between_the_bounds_changes_nothing() {
    let mut judge = RateJudge::new(Some(hertz(100.0)));
    let mut count = 0;
    assert_eq!(run(&mut judge, &mut count, 0, 12, 80), Vec::new());
    assert_eq!(judge.check(), RateCheck::OnRate(hertz(100.0)));
}

#[test]
fn a_flagged_topic_whose_stream_starts_again_stays_flagged_until_it_is_at_its_rate() {
    let mut judge = RateJudge::new(Some(hertz(100.0)));
    let mut count = 0;
    run(&mut judge, &mut count, 0, 6, 30);
    // The publisher starts again: a new stream, counted from zero.
    assert_eq!(judge.observe(6 * SECOND_NS, 0, Some(8)), None);
    assert_eq!(judge.check(), RateCheck::BelowRate(hertz(100.0)));
    assert_eq!(
        judge.measured, None,
        "the new stream has no full window yet"
    );
    assert_eq!(judge.below, Some(measured(30.0)), "the last rate it had");
    let edges: Vec<RateEdge> = (7..=11)
        .filter_map(|second| judge.observe(second * SECOND_NS, (second - 6) * 100, Some(8)))
        .collect();
    assert_eq!(edges, vec![RateEdge::Recovered]);
}

// ─── The topics of an instance ───────────────────────────────────────────

/// An arm driver that declares one topic itself, implements the contract
/// `arm:v1`, plays `follower` in the pairing `arm_link:v1`, and reads a
/// topic of a node, of a contract, of its pairing and of a pairing it
/// observes.
const ARM_DRIVER: &str = r#"{
    peppy_schema: "node/v1",
    manifest: {
        name: "arm_driver",
        tag: "v1",
        description: ["A test node."],
        implements: [{ name: "arm", tag: "v1", link_id: "arm" }],
        depends_on: {
            nodes: [{ name: "uvc_camera", tag: "v2", link_id: "camera" }],
            contracts: [{ name: "gripper", tag: "v1", link_id: "gripper" }],
            pairings: [{ name: "arm_link", tag: "v1", role: "follower", link_id: "link" }],
            pairing_observers: [{ name: "teleop", tag: "v1", role: "leader", link_id: "watch" }],
        },
    },
    interfaces: {
        topics: {
            emits: [
                { name: "diagnostics", description: "A test member.", rate_hz: 2 },
                { name: "frames", description: "A test member.", rate_hz: "${parameters:fps}" },
                { name: "events", description: "A test member." },
                { link_id: "arm", name: "joint_state" },
                { link_id: "arm", name: "wrench", rate_hz: "${parameters:wrench_rate_hz}" },
                { link_id: "link", name: "state" },
            ],
            consumes: [
                { link_id: "camera", name: "frames" },
                { link_id: "gripper", name: "width" },
                { link_id: "link", name: "command" },
                { link_id: "watch", name: "command" },
            ],
        },
    },
    execution: {
        language: "rust",
        run_cmd: ["./bin"],
        parameters: { fps: "f64", wrench_rate_hz: "u32" },
    },
}"#;

const ARM_CONTRACT: &str = r#"{
    peppy_schema: "contract/v1",
    manifest: { name: "arm", tag: "v1", description: ["A test contract."] },
    interfaces: { topics: [
        { name: "joint_state", description: "A test topic.", rate_hz: 100 },
        { name: "wrench", description: "A test topic.", rate_hz: 500 },
        { name: "effort", description: "A test topic.", emitted_by: "consumer", rate_hz: 500 },
    ] },
}"#;

const ARM_LINK_PAIRING: &str = r#"{
    peppy_schema: "pairing/v1",
    manifest: { name: "arm_link", tag: "v1", description: ["A test pairing."] },
    roles: ["leader", "follower"],
    topics: [
        { emitted_by: "follower", name: "state", description: "A test topic.", rate_hz: 250 },
        { emitted_by: "leader", name: "command", description: "A test topic." },
    ],
}"#;

fn arm_driver() -> NodeConfig {
    NodeConfigParser::from_content(ARM_DRIVER).expect("the node should parse")
}

fn document_rates() -> DocumentRates {
    let mut rates = DocumentRates::default();
    rates.add(PinKind::Contract, "arm", "v1", ARM_CONTRACT);
    rates.add(PinKind::Pairing, "arm_link", "v1", ARM_LINK_PAIRING);
    rates
}

fn arguments(json5: &str) -> BTreeMap<String, AnyType> {
    json5::from_str(json5).expect("arguments")
}

fn launcher_rates(json5: &str) -> TopicRateOverrides {
    json5::from_str(json5).expect("launcher rates")
}

/// The topics of an instance of the arm driver with `arguments` and the
/// rates `launcher` states.
fn arm_topics(arguments_json5: &str, launcher: &str) -> InstanceTopics {
    InstanceTopics::resolve(
        &arm_driver(),
        &document_rates(),
        &arguments(arguments_json5),
        &launcher_rates(launcher),
    )
}

/// Each emitted topic as its readable name, with its declared rate in hertz.
fn declared(topics: &InstanceTopics) -> Vec<(String, Option<f64>)> {
    topics
        .emitted
        .iter()
        .map(|emitted| {
            (
                emitted.topic.name.to_string(),
                emitted.declared.map(RateHz::get),
            )
        })
        .collect()
}

#[test]
fn each_emitted_topic_belongs_to_the_node_a_contract_or_a_pairing() {
    let topics = arm_topics("{fps: 30, wrench_rate_hz: 1000}", "[]");
    assert_eq!(
        declared(&topics),
        vec![
            ("diagnostics".to_owned(), Some(2.0)),
            ("frames".to_owned(), Some(30.0)),
            ("events".to_owned(), None),
            ("joint_state (contract arm:v1)".to_owned(), Some(100.0)),
            ("wrench (contract arm:v1)".to_owned(), Some(1000.0)),
            ("state (pairing arm_link:v1)".to_owned(), Some(250.0)),
        ]
    );
    let at_the_arm = Recipients::ReadersAt("arm".parse().expect("an endpoint"));
    let recipients: Vec<&Recipients> = topics
        .emitted
        .iter()
        .map(|emitted| &emitted.recipients)
        .collect();
    assert_eq!(
        recipients,
        vec![
            &Recipients::Subscribers,
            &Recipients::Subscribers,
            &Recipients::Subscribers,
            &at_the_arm,
            &at_the_arm,
            &Recipients::PeersOf("link".to_owned()),
        ]
    );
}

/// The first that states a rate gives it: the launcher, then the entry of
/// the node, then the document.
#[test]
fn the_launcher_then_the_node_then_the_document_gives_the_rate() {
    let topics = arm_topics(
        "{fps: 30, wrench_rate_hz: 1000}",
        r#"[
            { name: "frames", rate_hz: 15 },
            { name: "events", rate_hz: 1 },
            { link_id: "arm", name: "wrench", rate_hz: 200 },
            { link_id: "link", name: "state", rate_hz: 50 },
        ]"#,
    );
    assert_eq!(
        declared(&topics),
        vec![
            ("diagnostics".to_owned(), Some(2.0)),
            ("frames".to_owned(), Some(15.0)),
            ("events".to_owned(), Some(1.0)),
            ("joint_state (contract arm:v1)".to_owned(), Some(100.0)),
            ("wrench (contract arm:v1)".to_owned(), Some(200.0)),
            ("state (pairing arm_link:v1)".to_owned(), Some(50.0)),
        ]
    );
}

/// A parameter that holds no rate states none: a native topic is then not
/// checked, and a linked one takes the rate of its document.
#[test]
fn a_parameter_with_no_rate_to_give_states_none() {
    let topics = arm_topics("{fps: 0, wrench_rate_hz: 0}", "[]");
    let rates = declared(&topics);
    assert_eq!(rates[1], ("frames".to_owned(), None));
    assert_eq!(
        rates[4],
        ("wrench (contract arm:v1)".to_owned(), Some(500.0))
    );
}

#[test]
fn a_document_that_states_no_rate_leaves_its_topics_unchecked() {
    let topics = InstanceTopics::resolve(
        &arm_driver(),
        &DocumentRates::default(),
        &arguments("{fps: 0, wrench_rate_hz: 0}"),
        &TopicRateOverrides::default(),
    );
    let unchecked: Vec<String> = declared(&topics)
        .into_iter()
        .filter(|(_, rate)| rate.is_none())
        .map(|(topic, _)| topic)
        .collect();
    assert_eq!(
        unchecked,
        vec![
            "frames",
            "events",
            "joint_state (contract arm:v1)",
            "wrench (contract arm:v1)",
            "state (pairing arm_link:v1)"
        ]
    );
}

#[test]
fn each_consumed_topic_is_a_topic_of_what_its_link_names() {
    let topics = arm_topics("{fps: 30, wrench_rate_hz: 1000}", "[]");
    let consumed: Vec<String> = topics
        .consumed
        .iter()
        .map(|topic| match topic.name.owner_kind {
            TopicOwnerKind::Node => format!(
                "{} (node {}:{})",
                topic.name.topic, topic.name.owner_name, topic.name.owner_tag
            ),
            TopicOwnerKind::Contract | TopicOwnerKind::Pairing => topic.name.to_string(),
        })
        .collect();
    assert_eq!(
        consumed,
        vec![
            "frames (node uvc_camera:v2)",
            "width (contract gripper:v1)",
            "command (pairing arm_link:v1)",
            "command (pairing teleop:v1)",
        ]
    );
}

#[test]
fn only_a_contract_and_a_pairing_document_declare_rates() {
    let mut rates = DocumentRates::default();
    rates.add(PinKind::Node, "arm", "v1", ARM_CONTRACT);
    rates.add(PinKind::McpExposure, "arm", "v1", ARM_CONTRACT);
    rates.add(PinKind::Contract, "arm", "v1", "not a document");
    rates.add(PinKind::Pairing, "arm_link", "v1", "not a document");
    assert!(rates.0.is_empty());
}

// ─── The watch of an instance ────────────────────────────────────────────

const JOINT_STATE_KEY: &str = "*/core_a/*/arm_1/topic/contract/arm/v1/arm/joint_state";
const DIAGNOSTICS_KEY: &str = "*/core_a/*/arm_1/topic/node/arm_driver/v1/_/diagnostics";
const STATE_TO_LEADER_KEY: &str =
    "core_b/core_a/leader_1/arm_1/topic/pairing/arm_link/v1/link/state/out";
const FRAMES_OF_THE_ARM_KEY: &str = "*/core_a/*/arm_1/topic/node/arm_driver/v1/_/frames";
const WRENCH_KEY: &str = "*/core_a/*/arm_1/topic/contract/arm/v1/arm/wrench";

fn arm_watch() -> InstanceWatch {
    InstanceWatch::new(
        ProducerRef::new("core_a", "arm_1"),
        "arm_driver",
        "v1",
        arm_topics("{fps: 30, wrench_rate_hz: 1000}", "[]"),
        ClockHost::Machine,
    )
}

/// The pairing slot `link` of the arm, which holds `peers`: each one an
/// instance on a core node, with the `link_id` of its own slot.
fn link_slot(peers: &[(&str, &str, &str)]) -> SlotLinks {
    let pairing_slots = BTreeMap::from([(
        "link".to_owned(),
        SerializedPairingSlot {
            pairing_name: "arm_link".to_owned(),
            pairing_tag: "v1".to_owned(),
            role: "follower".to_owned(),
            peers: peers
                .iter()
                .map(|(core_node, instance_id, link_id)| PairedPeer {
                    peer: ProducerRef::new(*core_node, *instance_id),
                    peer_link_id: (*link_id).to_owned(),
                    copy: None,
                })
                .collect(),
            cardinality: config::node::Cardinality::default(),
        },
    )]);
    SlotLinks {
        pairing_slots,
        ..SlotLinks::default()
    }
}

fn no_peer() -> SlotLinks {
    link_slot(&[])
}

fn publisher(keyexpr: &str, published: u64) -> NodePublisherStats {
    NodePublisherStats {
        keyexpr: keyexpr.to_owned(),
        stream_id: 7,
        published,
    }
}

fn answer_at(second: u64, publishers: Vec<NodePublisherStats>) -> NodeTopicStatsResponse {
    NodeTopicStatsResponse {
        taken_at_ns: second * SECOND_NS,
        publishers,
        subscriptions: Vec::new(),
        wall_times: None,
    }
}

/// Feeds `watch` one answer each second from `from_second` for `seconds`
/// seconds: the joint state at `joint_states` a second, the diagnostics at
/// their declared 2 a second. Gives the changes.
fn publish_for(
    watch: &mut InstanceWatch,
    from_second: u64,
    seconds: u64,
    joint_states: u64,
    joint_state_count: &mut u64,
) -> Vec<TopicRateChange> {
    (from_second..from_second + seconds)
        .flat_map(|second| {
            *joint_state_count += joint_states;
            let answer = answer_at(
                second,
                vec![
                    publisher(JOINT_STATE_KEY, *joint_state_count),
                    publisher(DIAGNOSTICS_KEY, second * 2),
                ],
            );
            watch.observe(&answer, &no_peer())
        })
        .collect()
}

fn flagged_joint_state(measured_hz: f64) -> FlaggedTopic {
    FlaggedTopic {
        topic: "joint_state (contract arm:v1) on arm".to_owned(),
        declared_hz: hertz(100.0),
        measured_hz: measured(measured_hz),
    }
}

/// The published topic of `watch` on `keyexpr`.
fn published_on(watch: &InstanceWatch, keyexpr: &str) -> PublishedTopic {
    watch
        .published_topics()
        .into_iter()
        .find(|topic| topic.keyexpr == keyexpr)
        .unwrap_or_else(|| panic!("the instance publishes on {keyexpr}"))
}

/// The changes of `changes` that are about the joint state.
fn of_the_joint_state(changes: Vec<TopicRateChange>) -> Vec<TopicRateChange> {
    changes
        .into_iter()
        .filter(|change| change.flagged.topic.starts_with("joint_state"))
        .collect()
}

#[test]
fn a_topic_that_falls_below_its_rate_is_flagged_and_then_cleared() {
    let mut watch = arm_watch();
    let mut count = 0;
    let changes = publish_for(&mut watch, 0, 8, 100, &mut count);
    assert_eq!(of_the_joint_state(changes), Vec::new());

    let changes = publish_for(&mut watch, 8, 6, 30, &mut count);
    assert_eq!(
        of_the_joint_state(changes),
        vec![TopicRateChange {
            edge: RateEdge::FellBelow,
            flagged: flagged_joint_state(72.0),
        }],
        "flagged at the first window below three quarters of 100"
    );
    assert!(watch.flagged().contains(&flagged_joint_state(30.0)));
    assert_eq!(
        published_on(&watch, JOINT_STATE_KEY).check,
        RateCheck::BelowRate(hertz(100.0))
    );

    let changes = publish_for(&mut watch, 14, 6, 100, &mut count);
    assert_eq!(
        of_the_joint_state(changes),
        vec![TopicRateChange {
            edge: RateEdge::Recovered,
            flagged: flagged_joint_state(86.0),
        }]
    );
    assert!(
        !watch
            .flagged()
            .iter()
            .any(|flagged| flagged.topic.starts_with("joint_state"))
    );
}

/// A topic that declares a rate and that its node never publishes counts
/// zero messages: it is flagged after one window, with the others in the
/// order of their names. A topic with no declared rate is not.
#[test]
fn a_topic_its_node_never_publishes_is_flagged_after_one_window() {
    let mut watch = arm_watch();
    let mut count = 0;
    let changes = publish_for(&mut watch, 0, 5, 100, &mut count);
    assert_eq!(changes, Vec::new(), "no topic is judged before one window");
    let changes = publish_for(&mut watch, 5, 1, 100, &mut count);
    let mut fell_below: Vec<(RateEdge, String, f64)> = changes
        .into_iter()
        .map(|change| {
            (
                change.edge,
                change.flagged.topic,
                change.flagged.measured_hz.get(),
            )
        })
        .collect();
    fell_below.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        fell_below,
        vec![
            (RateEdge::FellBelow, "frames".to_owned(), 0.0),
            (
                RateEdge::FellBelow,
                "wrench (contract arm:v1) on arm".to_owned(),
                0.0
            ),
        ]
    );
    let flagged: Vec<String> = watch
        .flagged()
        .into_iter()
        .map(|flagged| flagged.topic)
        .collect();
    assert_eq!(flagged, vec!["frames", "wrench (contract arm:v1) on arm"]);
}

#[test]
fn the_published_topics_carry_the_count_the_rate_and_the_check_of_each_key() {
    let mut watch = arm_watch();
    let mut count = 0;
    publish_for(&mut watch, 0, 8, 100, &mut count);
    let joint_state = published_on(&watch, JOINT_STATE_KEY);
    assert_eq!(
        joint_state.name.to_string(),
        "joint_state (contract arm:v1)"
    );
    assert_eq!(
        (
            joint_state.instance_id.as_str(),
            joint_state.node_name.as_str(),
            joint_state.node_tag.as_str()
        ),
        ("arm_1", "arm_driver", "v1")
    );
    assert_eq!(joint_state.endpoint, Some("arm".parse().unwrap()));
    assert_eq!(joint_state.to_peer, None);
    assert_eq!(joint_state.published, 800);
    assert_eq!(joint_state.rate_hz, Some(measured(100.0)));
    assert_eq!(joint_state.check, RateCheck::OnRate(hertz(100.0)));

    let diagnostics = published_on(&watch, DIAGNOSTICS_KEY);
    assert_eq!(diagnostics.rate_hz, Some(measured(2.0)));
    assert_eq!(diagnostics.check, RateCheck::OnRate(hertz(2.0)));

    // A topic with no declared rate is measured and not checked.
    let events = watch
        .published_topics()
        .into_iter()
        .find(|topic| topic.name.topic == "events")
        .expect("the node emits `events`");
    assert_eq!(events.published, 0);
    assert_eq!(events.rate_hz, Some(MeasuredHz::ZERO));
    assert_eq!(events.check, RateCheck::Unchecked);
}

/// A writer publishes a topic of a contract to each device of its slot. The
/// topic of an `on_demand` writer is never judged: it is silent between its
/// turns.
#[test]
fn a_command_has_one_key_for_each_device_of_its_slot() {
    let watch_of = |write_access: &str| {
        let config = NodeConfigParser::from_content(&format!(
            r#"{{
                peppy_schema: "node/v1",
                manifest: {{
                    name: "driver", tag: "v1", description: ["A test node."],
                    depends_on: {{ contracts: [{{
                        name: "arm", tag: "v1", link_id: "arms",
                        cardinality: "zero_or_more", write_access: "{write_access}",
                    }}] }},
                }},
                interfaces: {{ topics: {{ emits: [{{ link_id: "arms", name: "effort" }}] }} }},
                execution: {{ language: "rust", run_cmd: ["./bin"] }},
            }}"#
        ))
        .expect("the node should parse");
        let topics = InstanceTopics::resolve(
            &config,
            &document_rates(),
            &BTreeMap::new(),
            &TopicRateOverrides::default(),
        );
        InstanceWatch::new(
            ProducerRef::new("core_a", "driver_1"),
            "driver",
            "v1",
            topics,
            ClockHost::Machine,
        )
    };
    let device = ProducerRef::new("core_b", "arm_1").at("arm".parse().unwrap());
    let links = SlotLinks {
        slot_bindings: SlotBindings::from([("arms".to_owned(), device.clone().into())]),
        ..SlotLinks::default()
    };

    for (write_access, check) in [
        ("while_linked", RateCheck::BelowRate(hertz(500.0))),
        ("on_demand", RateCheck::Unchecked),
    ] {
        let mut watch = watch_of(write_access);
        assert!(watch.published_topics().is_empty());
        for second in 0..8 {
            watch.observe(&answer_at(second, Vec::new()), &links);
        }
        let published = watch.published_topics();
        assert_eq!(published.len(), 1, "{published:?}");
        assert_eq!(published[0].to_peer.as_ref(), Some(&device));
        assert!(published[0].keyexpr.starts_with("core_b/core_a/arm_1/"));
        assert_eq!(published[0].check, check, "{write_access}");

        watch.observe(&answer_at(8, Vec::new()), &no_peer());
        assert!(watch.published_topics().is_empty(), "the device left");
    }
}

/// A slot that offers several endpoints publishes its topic at each one that
/// something is linked to, on a key of its own. An endpoint with no link need
/// not publish, so it is neither listed nor judged.
#[test]
fn a_topic_of_named_endpoints_is_judged_at_each_linked_one() {
    let config = NodeConfigParser::from_content(
        r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "simulator", tag: "v1", description: ["A test node."],
                implements: [
                    { name: "arm", tag: "v1", link_id: "arms", cardinality: "zero_or_more" },
                    { name: "arm", tag: "v1", link_id: "own" },
                ],
            },
            interfaces: { topics: { emits: [
                { link_id: "arms", name: "joint_state" },
                { link_id: "own", name: "joint_state" },
            ] } },
            execution: { language: "rust", run_cmd: ["./bin"] },
        }"#,
    )
    .expect("the node should parse");
    let topics = InstanceTopics::resolve(
        &config,
        &document_rates(),
        &BTreeMap::new(),
        &TopicRateOverrides::default(),
    );
    let mut watch = InstanceWatch::new(
        ProducerRef::new("core_a", "sim_1"),
        "simulator",
        "v1",
        topics,
        ClockHost::Machine,
    );
    let endpoints = |watch: &InstanceWatch| -> Vec<(String, RateCheck)> {
        watch
            .published_topics()
            .into_iter()
            .map(|topic| {
                let endpoint = topic.endpoint.expect("a topic of a contract");
                (endpoint.to_string(), topic.check)
            })
            .collect()
    };
    let linked = |names: &[&str]| SlotLinks {
        linked_members: names.iter().map(|name| name.parse().unwrap()).collect(),
        ..SlotLinks::default()
    };
    let own_key = "*/core_a/*/sim_1/topic/contract/arm/v1/own/joint_state";
    let left_key = "*/core_a/*/sim_1/topic/contract/arm/v1/arms.alpha.left/joint_state";

    let both = linked(&["arms/alpha.left", "arms/bravo.left"]);
    for second in 0..8 {
        let at_their_rates = vec![
            publisher(own_key, second * 100),
            publisher(left_key, second * 100),
        ];
        watch.observe(&answer_at(second, at_their_rates), &both);
    }
    let on_rate = RateCheck::OnRate(hertz(100.0));
    assert_eq!(
        endpoints(&watch),
        vec![
            ("arms/alpha.left".to_owned(), on_rate),
            (
                "arms/bravo.left".to_owned(),
                RateCheck::BelowRate(hertz(100.0))
            ),
            ("own".to_owned(), on_rate),
        ]
    );
    let flagged: Vec<String> = watch
        .flagged()
        .into_iter()
        .map(|topic| topic.topic)
        .collect();
    assert_eq!(
        flagged,
        ["joint_state (contract arm:v1) on arms/bravo.left"]
    );

    watch.observe(&answer_at(8, Vec::new()), &linked(&[]));
    let left: Vec<String> = endpoints(&watch)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(left, ["own"], "nothing is linked to the named ones");
}

/// A slot with no peer publishes nothing, so its pairing topic has no key and
/// is not flagged. Once the slot holds a peer, the topic is published to that
/// peer, and a silent one is flagged after one window.
#[test]
fn a_pairing_topic_is_judged_only_while_its_slot_holds_a_peer() {
    let mut watch = arm_watch();
    for second in 0..8 {
        watch.observe(&answer_at(second, Vec::new()), &no_peer());
    }
    assert!(
        !watch
            .published_topics()
            .iter()
            .any(|topic| topic.name.owner_kind == TopicOwnerKind::Pairing),
        "no peer: no key"
    );

    let paired = link_slot(&[("core_b", "leader_1", "out")]);
    let mut changes = Vec::new();
    for second in 8..14 {
        changes.extend(watch.observe(&answer_at(second, Vec::new()), &paired));
    }
    let to_leader = published_on(&watch, STATE_TO_LEADER_KEY);
    assert_eq!(
        to_leader.to_peer,
        Some(ProducerRef::new("core_b", "leader_1"))
    );
    assert_eq!(to_leader.check, RateCheck::BelowRate(hertz(250.0)));
    let flagged: Vec<&str> = changes
        .iter()
        .map(|change| change.flagged.topic.as_str())
        .collect();
    assert_eq!(
        flagged,
        vec!["state (pairing arm_link:v1) to leader_1@core_b"]
    );

    // The peer leaves: the key is forgotten, and its flag with it. The
    // change says so, as the topic did not recover.
    let unpaired = watch.observe(&answer_at(14, Vec::new()), &no_peer());
    assert_eq!(
        unpaired,
        vec![TopicRateChange {
            edge: RateEdge::PeerLeft,
            flagged: FlaggedTopic {
                topic: "state (pairing arm_link:v1) to leader_1@core_b".to_owned(),
                declared_hz: hertz(250.0),
                measured_hz: MeasuredHz::ZERO,
            },
        }]
    );
    assert!(
        !watch
            .flagged()
            .iter()
            .any(|flagged| flagged.topic.starts_with("state"))
    );
    assert_eq!(
        watch.observe(&answer_at(15, Vec::new()), &no_peer()),
        Vec::new(),
        "one change for the peer that left"
    );
}

/// A peer that leaves while its topic is at its rate changes nothing.
#[test]
fn a_peer_that_leaves_a_topic_at_its_rate_gives_no_change() {
    let mut watch = arm_watch();
    let paired = link_slot(&[("core_b", "leader_1", "out")]);
    let at_their_rates = |second: u64| {
        answer_at(
            second,
            vec![
                publisher(JOINT_STATE_KEY, second * 100),
                publisher(DIAGNOSTICS_KEY, second * 2),
                publisher(STATE_TO_LEADER_KEY, second * 250),
                publisher(FRAMES_OF_THE_ARM_KEY, second * 30),
                publisher(WRENCH_KEY, second * 1000),
            ],
        )
    };
    for second in 0..8 {
        assert_eq!(watch.observe(&at_their_rates(second), &paired), Vec::new());
    }
    assert_eq!(
        published_on(&watch, STATE_TO_LEADER_KEY).check,
        RateCheck::OnRate(hertz(250.0))
    );
    assert_eq!(watch.observe(&at_their_rates(8), &no_peer()), Vec::new());
}

#[test]
fn a_slot_with_two_peers_publishes_its_topic_on_one_key_for_each() {
    let mut watch = arm_watch();
    let paired = link_slot(&[("core_b", "leader_1", "out"), ("core_a", "leader_2", "out")]);
    watch.observe(&answer_at(0, Vec::new()), &paired);
    let peers: Vec<String> = watch
        .published_topics()
        .into_iter()
        .filter_map(|topic| topic.to_peer)
        .map(|peer| format!("{}@{}", peer.instance_id, peer.core_node))
        .collect();
    assert_eq!(peers, vec!["leader_2@core_a", "leader_1@core_b"]);
}

// ─── What an instance receives ───────────────────────────────────────────

const FRAMES_KEY: &str = "*/core_b/*/camera_1/topic/node/uvc_camera/v2/_/frames";
const WIDTH_KEY: &str = "*/core_a/*/gripper_1/topic/contract/gripper/v1/gripper/width";
/// The clock of the daemon, which every node subscribes to: not a topic of
/// the stack.
const DAEMON_CLOCK_KEY: &str = "*/core_a/*/daemon_1/topic/node/core_a/core/_/clock";

fn source(keyexpr: &str, received: u64, delivery_ns: Vec<i64>) -> NodeSourceStats {
    NodeSourceStats {
        keyexpr: keyexpr.to_owned(),
        stream_id: 3,
        received,
        transport_lost: 4,
        delivery_ns,
    }
}

fn subscription(keyexpr: &str, sources: Vec<NodeSourceStats>) -> NodeSubscriptionStats {
    NodeSubscriptionStats {
        keyexpr: keyexpr.to_owned(),
        queue_dropped: 9,
        sources,
    }
}

/// An answer at `second` in which the arm received `frames` frames from the
/// camera on `core_b`, with the delivery times `deliveries_ns`, 50 widths a
/// second from the gripper on `core_a`, and the ticks of the daemon's clock.
fn received_at(second: u64, frames: u64, deliveries_ns: Vec<i64>) -> NodeTopicStatsResponse {
    NodeTopicStatsResponse {
        taken_at_ns: second * SECOND_NS,
        publishers: Vec::new(),
        subscriptions: vec![
            subscription(
                "core_a/core_b/arm_1/camera_1/topic/node/uvc_camera/v2/*/frames",
                vec![source(FRAMES_KEY, frames, deliveries_ns)],
            ),
            subscription(
                "core_a/*/arm_1/*/topic/node/core_a/core/_/clock",
                vec![source(DAEMON_CLOCK_KEY, second * 10, vec![100])],
            ),
            subscription(
                "core_a/core_a/arm_1/gripper_1/topic/contract/gripper/v1/*/width",
                vec![source(WIDTH_KEY, second * 50, vec![2_000, 4_000])],
            ),
        ],
        wall_times: None,
    }
}

/// The clock of each producer: the clock of this machine.
fn on_this_machine() -> impl Fn(&ProducerRef) -> Option<StampClock> {
    |_| Some(StampClock::Machine)
}

#[test]
fn the_subscriptions_hold_the_topics_the_instance_reads_and_no_other() {
    let mut watch = arm_watch();
    for second in 0..=6 {
        watch.observe(&received_at(second, second * 30, Vec::new()), &no_peer());
    }
    let fresh = received_at(7, 205, vec![1_000, 3_000, 2_000]);
    let subscriptions = watch.subscriptions(&fresh, &StampClock::Machine, &on_this_machine());
    assert_eq!(
        subscriptions.len(),
        2,
        "the daemon's clock is no topic of the stack"
    );

    let frames = &subscriptions[0];
    assert_eq!(
        (
            frames.instance_id.as_str(),
            frames.node_name.as_str(),
            frames.node_tag.as_str(),
            frames.queue_dropped
        ),
        ("arm_1", "arm_driver", "v1", 9)
    );
    assert_eq!(frames.sources.len(), 1);
    let from_camera = &frames.sources[0];
    assert_eq!(from_camera.keyexpr, FRAMES_KEY);
    assert_eq!(from_camera.name.topic, "frames");
    assert_eq!(from_camera.name.owner_kind, TopicOwnerKind::Node);
    assert_eq!(from_camera.from, ProducerRef::new("core_b", "camera_1"));
    assert_eq!(from_camera.received, 205, "the count of the fresh answer");
    assert_eq!(from_camera.transport_lost, 4);
    assert_eq!(
        from_camera.rate_hz,
        Some(measured(30.0)),
        "the rate the answers of the monitor gave"
    );
    assert_eq!(
        from_camera.delivery,
        DeliveryLatency::SameHost(LatencyStats {
            p50_ns: 2_000,
            p90_ns: 3_000,
            mean_ns: 2_000,
            count: 3,
        })
    );
    assert_eq!(
        subscriptions[1].sources[0].name.to_string(),
        "width (contract gripper:v1)"
    );
}

#[test]
fn a_source_has_no_rate_before_the_monitor_followed_it_for_one_window() {
    let mut watch = arm_watch();
    watch.observe(&received_at(0, 0, Vec::new()), &no_peer());
    let subscriptions = watch.subscriptions(
        &received_at(1, 30, Vec::new()),
        &StampClock::Machine,
        &on_this_machine(),
    );
    assert_eq!(subscriptions[0].sources[0].rate_hz, None);
    assert_eq!(
        subscriptions[0].sources[0].delivery,
        DeliveryLatency::NoSample
    );
}

/// A node can hold two subscriptions on one key expression: each one keeps
/// the rate of what it receives.
#[test]
fn two_subscriptions_on_one_key_expression_each_have_their_rate() {
    const SUBSCRIPTION: &str = "core_a/core_b/arm_1/camera_1/topic/node/uvc_camera/v2/*/frames";
    let received = |second: u64| NodeTopicStatsResponse {
        taken_at_ns: second * SECOND_NS,
        publishers: Vec::new(),
        subscriptions: vec![
            subscription(
                SUBSCRIPTION,
                vec![source(FRAMES_KEY, second * 30, Vec::new())],
            ),
            subscription(
                SUBSCRIPTION,
                vec![source(FRAMES_KEY, second * 10, Vec::new())],
            ),
        ],
        wall_times: None,
    };
    let mut watch = arm_watch();
    for second in 0..=6 {
        watch.observe(&received(second), &no_peer());
    }
    let rates: Vec<Option<MeasuredHz>> = watch
        .subscriptions(&received(7), &StampClock::Machine, &on_this_machine())
        .iter()
        .map(|subscription| subscription.sources[0].rate_hz)
        .collect();
    assert_eq!(rates, vec![Some(measured(30.0)), Some(measured(10.0))]);
}

#[test]
fn the_producers_of_an_answer_are_the_instances_whose_topics_the_instance_reads() {
    let watch = arm_watch();
    let fresh = received_at(7, 205, Vec::new());
    assert_eq!(
        watch.producers(&fresh),
        vec![
            ProducerRef::new("core_a", "gripper_1"),
            ProducerRef::new("core_b", "camera_1"),
        ],
        "the daemon's clock is no producer of the stack"
    );
}

#[test]
fn the_delivery_times_of_a_source_are_read_against_the_clock_of_its_producer() {
    let watch = arm_watch();
    let fresh = received_at(7, 205, vec![1_000_000, 1_200_000]);
    let clock_of = |producer: &ProducerRef| {
        Some(match producer.core_node.as_str() {
            "core_b" => StampClock::Remote(Ok(Correction::measured(ClockOffset {
                offset_ns: -900_000,
                round_trip_ns: 80_000,
            }))),
            _ => StampClock::Machine,
        })
    };
    let subscriptions = watch.subscriptions(&fresh, &StampClock::Machine, &clock_of);
    assert_eq!(
        subscriptions[0].sources[0].delivery,
        DeliveryLatency::Corrected {
            stats: LatencyStats {
                p50_ns: 300_000,
                p90_ns: 300_000,
                mean_ns: 200_000,
                count: 2,
            },
            uncertainty_ns: 40_000,
        }
    );
    assert_eq!(
        subscriptions[1].sources[0].delivery.confidence(),
        "same-host"
    );
}

// ─── The delivery latency ────────────────────────────────────────────────

fn peer(offset_ns: i64, round_trip_ns: u64) -> DeliveryClocks {
    DeliveryClocks::Corrected(Correction::measured(ClockOffset {
        offset_ns,
        round_trip_ns,
    }))
}

#[test]
fn no_delivery_time_gives_no_sample_whatever_the_clock() {
    for clock in [
        DeliveryClocks::OneClock,
        peer(5, 10),
        DeliveryClocks::Uncompared {
            note: "no answer".to_owned(),
        },
    ] {
        assert_eq!(delivery_latency(&[], &clock), DeliveryLatency::NoSample);
    }
}

#[test]
fn delivery_times_on_one_host_are_taken_as_they_are() {
    assert_eq!(
        delivery_latency(&[400, 100, 300, 200, 0], &DeliveryClocks::OneClock),
        DeliveryLatency::SameHost(LatencyStats {
            p50_ns: 200,
            p90_ns: 400,
            mean_ns: 200,
            count: 5,
        })
    );
}

/// One clock stamped both ends, so a delivery time below zero says the clock
/// changed while the message travelled.
#[test]
fn a_delivery_time_below_zero_or_above_five_seconds_on_one_clock_is_flagged() {
    for raw_ns in [-1, 5_000_000_001] {
        let latency = delivery_latency(&[200, raw_ns], &DeliveryClocks::OneClock);
        let DeliveryLatency::Flagged { note } = latency else {
            panic!("{raw_ns} is no delivery time, got {latency:?}");
        };
        assert!(
            note.contains("the clock that stamped both ends changed"),
            "{note}"
        );
    }
    assert_eq!(
        delivery_latency(&[5_000_000_000], &DeliveryClocks::OneClock).confidence(),
        "same-host",
        "exactly 5 s is still a delivery time"
    );
}

#[test]
fn delivery_times_across_machines_are_corrected_with_the_offset_of_the_clocks() {
    // The clock of the producer leads by 1 ms: a raw delivery time is 1 ms
    // too short, and the offset from this clock to that one is +1 ms.
    let latency = delivery_latency(&[-700_000, -600_000, -500_000], &peer(1_000_000, 100_000));
    assert_eq!(
        latency,
        DeliveryLatency::Corrected {
            stats: LatencyStats {
                p50_ns: 400_000,
                p90_ns: 500_000,
                mean_ns: 400_000,
                count: 3,
            },
            uncertainty_ns: 50_000,
        }
    );
}

/// The offset is exact to within half the round trip of the exchange, so a
/// corrected time below zero by no more than that is zero, and one below it
/// says the clocks are too far apart.
#[test]
fn a_corrected_time_just_below_zero_is_zero_and_one_further_below_is_flagged() {
    let clock = peer(0, 100_000);
    assert_eq!(
        delivery_latency(&[-50_000, -1, 30_000], &clock),
        DeliveryLatency::Corrected {
            stats: LatencyStats {
                p50_ns: 0,
                p90_ns: 30_000,
                mean_ns: 10_000,
                count: 3,
            },
            uncertainty_ns: 50_000,
        }
    );
    for raw_ns in [-50_001, 5_000_000_001] {
        let latency = delivery_latency(&[30_000, raw_ns], &clock);
        let DeliveryLatency::Flagged { note } = latency else {
            panic!("{raw_ns} is no delivery time, got {latency:?}");
        };
        assert!(
            note.contains("the clocks of the producer and of the subscriber are too far apart")
                && note.contains("PTP or NTP"),
            "{note}"
        );
    }
}

/// The offset is a whole number of nanoseconds, so half of an odd round trip
/// is rounded up: the uncertainty never says less than the offset can be
/// wrong by.
#[test]
fn half_of_an_odd_round_trip_is_rounded_up() {
    let clock = peer(0, 99_999);
    assert_eq!(
        delivery_latency(&[-50_000, 30_000], &clock),
        DeliveryLatency::Corrected {
            stats: LatencyStats {
                p50_ns: 30_000,
                p90_ns: 30_000,
                mean_ns: 15_000,
                count: 2,
            },
            uncertainty_ns: 50_000,
        }
    );
}

/// Two clocks that cannot be compared give no number: the note says why.
#[test]
fn delivery_times_whose_clocks_cannot_be_compared_are_flagged_with_the_reason() {
    let clocks = DeliveryClocks::Uncompared {
        note: "the clock of core node `core_b` gave no answer".to_owned(),
    };
    assert_eq!(
        delivery_latency(&[200], &clocks),
        DeliveryLatency::Flagged {
            note: "the clock of core node `core_b` gave no answer".to_owned(),
        }
    );
}

// ─── The two clocks of a delivery ────────────────────────────────────────

fn offset(offset_ns: i64, round_trip_ns: u64) -> ClockOffset {
    ClockOffset {
        offset_ns,
        round_trip_ns,
    }
}

fn vm(offset_ns: i64, round_trip_ns: u64) -> StampClock {
    StampClock::Vm(Ok(Correction::measured(offset(offset_ns, round_trip_ns))))
}

fn remote(offset_ns: i64, round_trip_ns: u64) -> StampClock {
    StampClock::Remote(Ok(Correction::measured(offset(offset_ns, round_trip_ns))))
}

/// Two instances of this daemon on the clock of its machine, or two in its
/// VM, read one clock: their delivery times are exact, whatever the measured
/// offset of the VM.
#[test]
fn two_ends_on_one_clock_of_this_daemon_need_no_correction() {
    assert_eq!(
        DeliveryClocks::of(&StampClock::Machine, &StampClock::Machine),
        DeliveryClocks::OneClock
    );
    assert_eq!(
        DeliveryClocks::of(&vm(-40_000_000, 900_000), &vm(-39_000_000, 300_000)),
        DeliveryClocks::OneClock
    );
    assert_eq!(
        DeliveryClocks::of(
            &StampClock::Vm(Err("not measured".to_owned())),
            &StampClock::Vm(Err("not measured".to_owned())),
        ),
        DeliveryClocks::OneClock,
        "one clock needs no measurement"
    );
}

/// A delivery time is the time of the subscriber less the time of the
/// producer: it is corrected by the offset of the producer less the offset
/// of the subscriber, and the two uncertainties add up.
#[test]
fn a_delivery_between_the_machine_and_its_vm_is_corrected_with_the_offset_of_the_vm() {
    // The clock of the VM lags the clock of the machine by 40 ms.
    let lagging_vm = vm(-40_000_000, 1_000_000);
    assert_eq!(
        DeliveryClocks::of(&StampClock::Machine, &lagging_vm),
        DeliveryClocks::Corrected(Correction {
            offset_ns: 40_000_000,
            uncertainty_ns: 500_000,
        }),
        "a subscriber in the VM times each message 40 ms early"
    );
    assert_eq!(
        DeliveryClocks::of(&lagging_vm, &StampClock::Machine),
        DeliveryClocks::Corrected(Correction {
            offset_ns: -40_000_000,
            uncertainty_ns: 500_000,
        }),
        "a producer in the VM stamps each message 40 ms early"
    );
    assert_eq!(
        DeliveryClocks::of(&remote(3_000, 200), &lagging_vm),
        DeliveryClocks::Corrected(Correction {
            offset_ns: 40_003_000,
            uncertainty_ns: 500_100,
        })
    );
}

/// A delivery from a producer of another core node is never on one clock,
/// even from its VM to the VM of this daemon.
#[test]
fn a_delivery_from_another_core_node_is_always_corrected() {
    assert_eq!(
        DeliveryClocks::of(&remote(-900_000, 80_000), &StampClock::Machine),
        DeliveryClocks::Corrected(Correction {
            offset_ns: -900_000,
            uncertainty_ns: 40_000,
        })
    );
    assert!(matches!(
        DeliveryClocks::of(&remote(0, 0), &vm(0, 0)),
        DeliveryClocks::Corrected(_)
    ));
}

/// A clock that cannot be compared leaves the delivery times uncompared,
/// with the note of the end that has no comparison.
#[test]
fn an_end_with_no_comparison_leaves_the_delivery_times_uncompared() {
    let unmeasured = StampClock::Vm(Err("the VM is not measured".to_owned()));
    let unreachable = StampClock::Remote(Err("the peer gave no answer".to_owned()));
    for (producer, subscriber, note) in [
        (&StampClock::Machine, &unmeasured, "the VM is not measured"),
        (&unmeasured, &StampClock::Machine, "the VM is not measured"),
        (
            &unreachable,
            &StampClock::Machine,
            "the peer gave no answer",
        ),
        (&unreachable, &unmeasured, "the peer gave no answer"),
    ] {
        assert_eq!(
            DeliveryClocks::of(producer, subscriber),
            DeliveryClocks::Uncompared {
                note: note.to_owned()
            }
        );
    }
}

/// The correction of a clock behind another adds the two offsets and the
/// two uncertainties.
#[test]
fn two_corrections_one_after_the_other_add_up() {
    let peer = Correction::measured(offset(3_600_000_000_000, 401));
    let vm_of_the_peer = Correction::measured(offset(-40_000_000, 1_000_000));
    assert_eq!(
        peer.then(vm_of_the_peer),
        Correction {
            offset_ns: 3_599_960_000_000,
            uncertainty_ns: 201 + 500_000,
        }
    );
    assert_eq!(
        Correction::measured(offset(i64::MAX, u64::MAX))
            .then(Correction::measured(offset(1, u64::MAX))),
        Correction {
            offset_ns: i64::MAX,
            uncertainty_ns: u64::MAX,
        },
        "an offset out of range saturates"
    );
}

// ─── The clock of an instance ────────────────────────────────────────────

fn vm_watch() -> InstanceWatch {
    InstanceWatch::new(
        ProducerRef::new("core_a", "arm_1"),
        "arm_driver",
        "v1",
        arm_topics("{fps: 30, wrench_rate_hz: 1000}", "[]"),
        ClockHost::Vm,
    )
}

fn exchange_at(start: Instant, second: u64, offset_ns: i64, round_trip_ns: u64) -> ClockExchange {
    ClockExchange {
        at: start + Duration::from_secs(second),
        offset: offset(offset_ns, round_trip_ns),
    }
}

/// A node on the clock of the machine reads the clock of its daemon: its
/// exchanges are not kept, and the daemon answers that it reads its clock.
#[test]
fn an_instance_on_the_clock_of_the_machine_reads_the_clock_of_its_daemon() {
    let start = Instant::now();
    let mut watch = arm_watch();
    watch.take_clock_exchange(exchange_at(start, 0, 5_000, 100));
    assert_eq!(
        watch.instance_clock(start),
        InstanceClockResponse::DaemonClock
    );
    assert_eq!(watch.stamp_clock(start, "core_a"), StampClock::Machine);
}

/// The clock of a node in the VM is the offset of the exchange with the
/// shortest round trip among the ones of the last 30 s.
#[test]
fn the_clock_of_an_instance_in_the_vm_is_its_least_delayed_recent_exchange() {
    let start = Instant::now();
    let mut watch = vm_watch();
    for (second, offset_ns, round_trip_ns) in [
        (0, -40_100_000, 300_000),
        (1, -40_000_000, 100_000),
        (2, -39_800_000, 900_000),
    ] {
        watch.take_clock_exchange(exchange_at(start, second, offset_ns, round_trip_ns));
    }
    let now = start + Duration::from_secs(2);
    assert_eq!(
        watch.instance_clock(now),
        InstanceClockResponse::VmClock(offset(-40_000_000, 100_000))
    );
    assert_eq!(watch.stamp_clock(now, "core_a"), vm(-40_000_000, 100_000));

    // 30 s after it, the best exchange is no longer used.
    let later = start + Duration::from_secs(1) + CLOCK_OFFSET_LIFETIME;
    assert_eq!(
        watch.instance_clock(later),
        InstanceClockResponse::VmClock(offset(-39_800_000, 900_000))
    );
}

/// A node in the VM with no exchange in the last 30 s gives no comparison,
/// with the reason.
#[test]
fn an_instance_in_the_vm_with_no_recent_exchange_is_unmeasured() {
    let start = Instant::now();
    let mut watch = vm_watch();
    let InstanceClockResponse::Unmeasured { reason } = watch.instance_clock(start) else {
        panic!("no exchange measured the VM");
    };
    assert_eq!(
        reason,
        "no answer of its node in the last 30 s gave the time of its clock"
    );
    assert_eq!(
        watch.stamp_clock(start, "core_a"),
        StampClock::Vm(Err(
            "core node `core_a` has not measured the clock of the VM in which instance `arm_1` \
             runs (no answer of its node in the last 30 s gave the time of its clock), so the \
             delivery times cannot be corrected"
                .to_owned()
        ))
    );

    watch.take_clock_exchange(exchange_at(start, 0, 1_000, 50));
    let stale = start + CLOCK_OFFSET_LIFETIME;
    assert!(matches!(
        watch.instance_clock(stale),
        InstanceClockResponse::Unmeasured { .. }
    ));
}

/// A node that answers more often than once a second keeps a bounded
/// number of exchanges: the newest ones.
#[test]
fn a_watch_keeps_a_bounded_number_of_clock_exchanges() {
    let start = Instant::now();
    let mut exchanges = ClockExchanges::default();
    // The best exchange first, then more exchanges than are kept, in the
    // same second.
    exchanges.take(exchange_at(start, 0, 1, 1));
    for _ in 0..KEPT_CLOCK_EXCHANGES {
        exchanges.take(exchange_at(start, 0, 2, 50));
    }
    assert_eq!(exchanges.0.len(), KEPT_CLOCK_EXCHANGES);
    assert_eq!(exchanges.best(start), Some(offset(2, 50)));
}

/// A source whose producer is gone is left out, and a subscription with no
/// source left is too.
#[test]
fn a_source_whose_producer_is_gone_is_left_out() {
    let watch = arm_watch();
    let fresh = received_at(7, 205, vec![1_000]);
    let only_this_core_node =
        |producer: &ProducerRef| (producer.core_node == "core_a").then_some(StampClock::Machine);
    let subscriptions = watch.subscriptions(&fresh, &StampClock::Machine, &only_this_core_node);
    let sources: Vec<&ProducerRef> = subscriptions
        .iter()
        .flat_map(|subscription| &subscription.sources)
        .map(|source| &source.from)
        .collect();
    let gripper = ProducerRef::new("core_a", "gripper_1").at("gripper".parse().unwrap());
    assert_eq!(sources, vec![&gripper]);
}

// ─── The watches of a daemon ─────────────────────────────────────────────

fn arm_id() -> Name {
    Name::new("arm_1").expect("a name")
}

#[test]
fn a_followed_instance_takes_the_answers_of_its_node() {
    let watches = TopicWatches::default();
    assert_eq!(
        watches.observe(&arm_id(), &answer_at(0, Vec::new()), &no_peer(), None),
        None,
        "an instance that is not followed takes no answer"
    );
    let _following = watches.follow(arm_id(), arm_watch());
    assert_eq!(watches.instance_ids(), vec![arm_id()]);

    let mut observed = None;
    for second in 0..=5 {
        observed = watches.observe(
            &arm_id(),
            &answer_at(second, vec![publisher(JOINT_STATE_KEY, second * 30)]),
            &no_peer(),
            None,
        );
    }
    let observed = observed.expect("the instance is followed");
    let fell_below: Vec<&str> = observed
        .changes
        .iter()
        .map(|change| change.flagged.topic.as_str())
        .collect();
    assert_eq!(
        fell_below,
        vec![
            "joint_state (contract arm:v1) on arm",
            "wrench (contract arm:v1) on arm",
            "diagnostics",
            "frames"
        ]
    );
    assert_eq!(observed.flagged.len(), 4);
    assert_eq!(
        watches.read(&arm_id(), |watch| watch.node_name().to_owned()),
        Some("arm_driver".to_owned())
    );
}

#[test]
fn a_watch_leaves_with_its_guard() {
    let watches = TopicWatches::default();
    let following = watches.follow(arm_id(), arm_watch());
    drop(following);
    assert_eq!(watches.instance_ids(), Vec::<Name>::new());
    assert_eq!(watches.read(&arm_id(), |_| ()), None);
}

/// An instance that starts again follows a new watch before the monitor of
/// its last process ends: the guard of that monitor takes out its own watch
/// alone.
#[test]
fn the_guard_of_an_earlier_process_leaves_the_watch_of_the_next_one() {
    let watches = TopicWatches::default();
    let earlier = watches.follow(arm_id(), arm_watch());
    let _next = watches.follow(arm_id(), arm_watch());
    drop(earlier);
    assert_eq!(watches.instance_ids(), vec![arm_id()]);
}
