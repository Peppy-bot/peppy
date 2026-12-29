use super::test_support::{node, seg};
use super::*;
use std::assert_matches;

// ─── Identifier constructors ─────────────────────────────────────────────

type TargetConstructor = fn(&str, &str) -> Result<SenderTarget, SenderTargetError>;

/// The contract, node and pairing constructors share one name and tag
/// validation, so each constructor test runs against all three.
const TARGET_CONSTRUCTORS: [(&str, TargetConstructor); 3] = [
    ("contract", SenderTarget::contract),
    ("node", SenderTarget::node),
    ("pairing", SenderTarget::pairing),
];

#[test]
fn target_constructors_preserve_an_alphanumeric_tag() {
    for (kind, new_target) in TARGET_CONSTRUCTORS {
        let target =
            new_target("camera_driver", "v1").unwrap_or_else(|err| panic!("{kind}: {err}"));
        assert_eq!(target.name(), "camera_driver", "{kind}");
        assert_eq!(target.tag(), "v1", "{kind}");
    }
}

#[test]
fn target_constructors_normalize_a_hyphenated_tag() {
    for (kind, new_target) in TARGET_CONSTRUCTORS {
        let target =
            new_target("camera_driver", "v1-beta-2").unwrap_or_else(|err| panic!("{kind}: {err}"));
        assert_eq!(target.tag(), "v1_beta_2", "{kind}");
    }
}

#[test]
fn target_constructors_keep_an_underscored_tag() {
    for (kind, new_target) in TARGET_CONSTRUCTORS {
        let target = new_target("nav", "v2_stable").unwrap_or_else(|err| panic!("{kind}: {err}"));
        assert_eq!(target.tag(), "v2_stable", "{kind}");
    }
}

#[test]
fn target_constructors_reject_a_segment_with_a_slash() {
    for (kind, new_target) in TARGET_CONSTRUCTORS {
        let err = new_target("nav/sub", "v1").unwrap_err();
        assert_matches!(err, SenderTargetError::InvalidSegment(_), "{kind}");
    }
}

#[test]
fn contract_new_rejects_reserved_sentinel() {
    let err = ContractIdentifier::new("_", "v1").unwrap_err();
    assert_matches!(err, SenderTargetError::InvalidSegment(_));
}

// ─── Segment validators ───────────────────────────────────────────────────

#[test]
fn segment_try_from_rejects_at_sign() {
    let err = "foo@bar".parse::<Segment>().unwrap_err();
    assert_matches!(err, SegmentError::ReservedChar { segment, reserved: '@' } if segment == "foo@bar");
}

#[test]
fn segment_try_link_id_rejects_at_sign() {
    let err = Segment::try_link_id("cam@a").unwrap_err();
    assert_matches!(err, SegmentError::ReservedChar { segment, reserved: '@' } if segment == "cam@a");
}

#[test]
fn segment_try_link_id_still_rejects_slash_and_wildcards() {
    assert_matches!(
        Segment::try_link_id("a/b"),
        Err(SegmentError::ReservedChar { reserved: '/', .. })
    );
    assert_matches!(
        Segment::try_link_id("*"),
        Err(SegmentError::ReservedSentinel(_))
    );
}

/// A segment refuses each character of the wire-segment rule, the rule the
/// config parser holds a pairing `link_id` to, wherever it sits.
#[test]
fn segment_refuses_each_character_of_the_shared_wire_segment_rule() {
    for reserved in config::consts::WIRE_SEGMENT_RESERVED_CHARS.chars() {
        for segment in [
            format!("{reserved}arm"),
            format!("ar{reserved}m"),
            format!("arm{reserved}"),
        ] {
            let expected = SegmentError::ReservedChar {
                segment: segment.clone(),
                reserved,
            };
            assert_eq!(segment.as_str().parse::<Segment>(), Err(expected.clone()));
            assert_eq!(Segment::try_link_id(&segment), Err(expected));
        }
    }
}

// ─── SenderTarget ─────────────────────────────────────────────────────────

#[test]
fn sender_target_contract_discriminator_is_contract() {
    let target = SenderTarget::contract("manipulator", "v1").expect("valid contract target");
    assert_eq!(target.discriminator(), "contract");
    assert_eq!(target.name(), "manipulator");
    assert_eq!(target.tag(), "v1");
    assert!(target.is_contract());
    assert!(!target.is_node());
}

#[test]
fn sender_target_node_discriminator_is_node() {
    let target = node("uvc_camera", "v1");
    assert_eq!(target.discriminator(), "node");
    assert_eq!(target.name(), "uvc_camera");
    assert_eq!(target.tag(), "v1");
    assert!(target.is_node());
    assert!(!target.is_contract());
}

#[test]
fn sender_target_contract_and_node_with_same_name_tag_are_distinct() {
    let contract = SenderTarget::contract("widget", "v1").expect("valid contract target");
    let node_target = node("widget", "v1");
    assert_ne!(contract, node_target);
    assert_ne!(contract.discriminator(), node_target.discriminator());
}

#[test]
fn sender_target_pairing_discriminator_is_pairing() {
    let target = SenderTarget::pairing("arm_link", "v1").expect("valid pairing target");
    assert_eq!(target.discriminator(), "pairing");
    assert_eq!(target.name(), "arm_link");
    assert_eq!(target.tag(), "v1");
    assert!(target.is_pairing());
    assert!(!target.is_contract());
    assert!(!target.is_node());
}

#[test]
fn sender_target_pairing_and_contract_with_same_name_tag_are_distinct() {
    // The load-bearing lock-in property: pairing traffic can never match a
    // contract subscription because the wire discriminators differ.
    let pairing = SenderTarget::pairing("widget", "v1").expect("valid pairing target");
    let contract = SenderTarget::contract("widget", "v1").expect("valid contract target");
    assert_ne!(pairing, contract);
    assert_ne!(pairing.discriminator(), contract.discriminator());
}

// ─── ServiceKind ──────────────────────────────────────────────────────────

#[test]
fn service_kind_service_has_no_suffix() {
    assert_eq!(ServiceKind::Service.root_segment(), "service");
    assert_eq!(ServiceKind::Service.suffix(), None);
}

#[test]
fn service_kind_action_variants_share_root_with_distinct_suffixes() {
    assert_eq!(ServiceKind::ActionGoal.root_segment(), "action");
    assert_eq!(ServiceKind::ActionCancel.root_segment(), "action");
    assert_eq!(ServiceKind::ActionResult.root_segment(), "action");

    assert_eq!(ServiceKind::ActionGoal.suffix(), Some("goal"));
    assert_eq!(ServiceKind::ActionCancel.suffix(), Some("cancel"));
    assert_eq!(ServiceKind::ActionResult.suffix(), Some("result"));
}

// ─── Caller-side sender constructors ──────────────────────────────────────

/// The outcome of building a service sender and an action sender from the
/// same arguments, so that one case checks both constructors.
fn build_caller_senders(
    own_core_node: &str,
    target: Option<&ProducerRef>,
    name: &str,
) -> [(&'static str, crate::error::Result<()>); 2] {
    [
        (
            "ServiceWireSender",
            ServiceWireSender::new(
                own_core_node,
                "caller_inst",
                target,
                node("robot_arm", "v1"),
                name,
                ServiceKind::Service,
            )
            .map(drop),
        ),
        (
            "ActionWireSender",
            ActionWireSender::new(
                own_core_node,
                "caller_inst",
                target,
                node("robot_arm", "v1"),
                name,
            )
            .map(drop),
        ),
    ]
}

#[test]
fn caller_senders_check_their_own_core_node_then_the_target_then_the_name() {
    let invalid_core_node = ProducerRef::new("bad/core", "target_inst");
    let invalid_instance_id = ProducerRef::new("target_core", "bad@inst");
    let cases = [
        (
            "caller@core",
            Some(&invalid_core_node),
            "ping",
            SegmentError::ReservedChar {
                segment: "caller@core".to_string(),
                reserved: '@',
            },
        ),
        (
            "caller_core",
            Some(&invalid_core_node),
            "bad/name",
            SegmentError::ReservedChar {
                segment: "bad/core".to_string(),
                reserved: '/',
            },
        ),
        (
            "caller_core",
            Some(&invalid_instance_id),
            "bad/name",
            SegmentError::ReservedChar {
                segment: "bad@inst".to_string(),
                reserved: '@',
            },
        ),
        (
            "caller_core",
            None,
            "bad/name",
            SegmentError::ReservedChar {
                segment: "bad/name".to_string(),
                reserved: '/',
            },
        ),
    ];

    for (own_core_node, target, name, expected) in cases {
        for (constructor, result) in build_caller_senders(own_core_node, target, name) {
            match result {
                Err(crate::error::Error::InvalidSegment(error)) => {
                    assert_eq!(error, expected, "{constructor}");
                }
                other => panic!("{constructor}: expected {expected:?}, got {other:?}"),
            }
        }
    }
}

#[test]
fn caller_senders_pin_both_producer_slots_or_leave_both_open() {
    let target = ProducerRef::new("target_core", "target_inst");
    let pinned = ServiceWireSender::new(
        "caller_core",
        "caller_inst",
        Some(&target),
        node("robot_arm", "v1"),
        "ping",
        ServiceKind::Service,
    )
    .expect("valid service sender");
    assert_eq!(pinned.producer, slots("target_core", "target_inst"));

    let open = ActionWireSender::new(
        "caller_core",
        "caller_inst",
        None,
        node("robot_arm", "v1"),
        "pick_place",
    )
    .expect("valid action sender");
    assert_eq!(open.producer, ProducerSlots::default());
}

/// An instance can offer several endpoints of one contract, so nothing
/// addresses the contract of one instance without its endpoint, and nothing
/// names the endpoint of a node.
#[test]
fn a_contract_of_one_instance_is_addressed_with_its_endpoint_only() {
    let contract = SenderTarget::contract("manipulator", "v1").expect("contract target");
    let endpoint: EndpointRef = "arms/left".parse().expect("an endpoint");
    let instance = ProducerRef::new("core", "sim");
    let device = instance.clone().at(endpoint.clone());
    let call = |target: &ProducerRef, of: &SenderTarget| {
        ServiceWireSender::new(
            "core_a",
            "a",
            Some(target),
            of.clone(),
            "ping",
            ServiceKind::Service,
        )
    };

    assert_eq!(
        call(&device, &contract).expect("sender").producer.link_id,
        Some(seg("arms.left"))
    );
    assert_matches!(
        call(&instance, &contract),
        Err(crate::error::Error::ContractNamesNoEndpoint)
    );
    assert_matches!(
        call(&device, &node("simulator", "v1")),
        Err(crate::error::Error::EndpointOnNonContract)
    );
    assert_matches!(
        ActionWireReceiver::new("core", "sim", contract.clone(), "move"),
        Err(crate::error::Error::ContractNamesNoEndpoint)
    );
    assert_matches!(
        ActionWireReceiver::new("core", "sim", node("simulator", "v1").at(endpoint), "move"),
        Err(crate::error::Error::EndpointOnNonContract)
    );
    assert_matches!(
        TopicWireSender::new("core", "sim", contract.clone(), None, "states"),
        Err(crate::error::Error::ContractNamesNoEndpoint)
    );
    assert_matches!(
        TopicWireSender::to_device("core_a", "a", contract, "commands", &instance),
        Err(crate::error::Error::ContractNamesNoEndpoint)
    );
}

fn slots(core_node: &str, instance_id: &str) -> ProducerSlots {
    ProducerSlots {
        core_node: Some(seg(core_node)),
        instance_id: Some(seg(instance_id)),
        link_id: None,
    }
}

// ─── ActionWireSender derived services ────────────────────────────────────

fn sample_action_sender() -> ActionWireSender {
    ActionWireSender {
        as_core_node: seg("caller_core"),
        as_instance_id: seg("caller_inst"),
        producer: slots("target_core", "target_inst"),
        to_target: node("robot_arm", "v1"),
        to_action_name: seg("pick_place"),
    }
}

#[test]
fn action_sender_goal_service_threads_kind_and_name() {
    let action = sample_action_sender();
    let goal = action.goal_service();
    assert_eq!(goal.kind, ServiceKind::ActionGoal);
    assert_eq!(goal.to_service_name, "pick_place");
    assert_eq!(goal.bound_core_node, "caller_core");
    assert_eq!(goal.as_instance_id, "caller_inst");
    assert_eq!(goal.producer, slots("target_core", "target_inst"));
    assert_eq!(goal.to_target.name(), "robot_arm");
    assert_eq!(goal.to_target.tag(), "v1");
    assert!(goal.to_target.is_node());
}

#[test]
fn action_sender_cancel_and_result_only_differ_by_kind() {
    let action = sample_action_sender();
    let cancel = action.cancel_service();
    let result = action.result_service();
    assert_eq!(cancel.kind, ServiceKind::ActionCancel);
    assert_eq!(result.kind, ServiceKind::ActionResult);
    let goal = action.goal_service();
    assert_eq!(cancel.to_service_name, goal.to_service_name);
    assert_eq!(cancel.to_target, goal.to_target);
    assert_eq!(result.to_service_name, goal.to_service_name);
    assert_eq!(result.to_target, goal.to_target);
}

#[test]
fn action_sender_pinned_to_overwrites_identity_and_preserves_rest() {
    // Mimic the wildcard-goal case: start with no target identity, then
    // latch to a concrete responder after `goal_response` arrives.
    let mut wildcard = sample_action_sender();
    wildcard.producer = ProducerSlots::default();

    let responder = sample_action_receiver().goal_service();
    let response = TopicMessage::new(
        &honez_format::HonezWireFormat::service_reply_keyexpr(
            &responder,
            "caller_core",
            "caller_inst",
        ),
        bytes::Bytes::new(),
    )
    .expect("a goal response");
    let pinned = wildcard
        .pinned_to(&response)
        .expect("pinned_to should validate the segments");

    assert_eq!(
        pinned.producer,
        ProducerSlots {
            link_id: Some(seg("arms.left")),
            ..slots("server_core", "server_inst")
        }
    );
    // Everything else carries over unchanged.
    assert_eq!(pinned.as_core_node, wildcard.as_core_node);
    assert_eq!(pinned.as_instance_id, wildcard.as_instance_id);
    assert_eq!(pinned.to_target, wildcard.to_target);
    assert_eq!(pinned.to_action_name, wildcard.to_action_name);
}

#[test]
fn action_sender_pinned_to_rejects_invalid_identity_segment() {
    let response = TopicMessage::from_parts(
        "ok_core".to_owned(),
        "bad/inst".to_owned(),
        bytes::Bytes::new(),
    );
    let err = sample_action_sender().pinned_to(&response).unwrap_err();
    assert!(format!("{err}").contains('/'));
}

// ─── ActionWireReceiver derived services ──────────────────────────────────

fn sample_action_receiver() -> ActionWireReceiver {
    ActionWireReceiver::new(
        "server_core",
        "server_inst",
        SenderTarget::contract("manipulator", "v1")
            .expect("valid contract target")
            .at("arms/left".parse().expect("an endpoint")),
        "pick_place",
    )
    .expect("valid action receiver")
}

#[test]
fn action_receiver_goal_service_threads_kind_and_name() {
    let action = sample_action_receiver();
    let goal = action.goal_service();
    assert_eq!(goal.kind, ServiceKind::ActionGoal);
    assert_eq!(goal.as_service_name, "pick_place");
    assert_eq!(goal.bound_core_node, "server_core");
    assert_eq!(goal.as_instance_id, "server_inst");
    assert_eq!(goal.as_identity.name(), "manipulator");
    assert!(goal.as_identity.is_contract());
}

#[test]
fn action_receiver_all_three_variants_have_consistent_addressing() {
    let action = sample_action_receiver();
    let goal = action.goal_service();
    let cancel = action.cancel_service();
    let result = action.result_service();
    for derived in [&cancel, &result] {
        assert_eq!(derived.bound_core_node, goal.bound_core_node);
        assert_eq!(derived.as_instance_id, goal.as_instance_id);
        assert_eq!(derived.as_identity, goal.as_identity);
        assert_eq!(derived.link_id, "arms.left");
        assert_eq!(derived.as_service_name, goal.as_service_name);
    }
    assert_eq!(cancel.kind, ServiceKind::ActionCancel);
    assert_eq!(result.kind, ServiceKind::ActionResult);
}

// ─── from_validated panic contract ──────────────────────────────────────────

#[test]
fn node_from_validated_builds_a_node_target_for_safe_segments() {
    let target = SenderTarget::node_from_validated("uvc_camera", "v1");
    assert!(target.is_node());
    assert_eq!(target.name(), "uvc_camera");
    assert_eq!(target.tag(), "v1");
}

#[test]
fn node_from_validated_normalizes_hyphenated_tag_like_new() {
    // from_validated funnels through new(), so the hyphen-to-underscore tag
    // normalization still applies to the validated path.
    let target = SenderTarget::node_from_validated("arm", "v1-beta");
    assert_eq!(target.tag(), "v1_beta");
}

#[test]
#[should_panic(expected = "validated name and tag should be wire-segment safe")]
fn node_from_validated_panics_on_reserved_sentinel() {
    // The documented panic contract: a degenerate name that collides with a
    // reserved wire sentinel must blow up rather than produce a bad target.
    let _ = NodeIdentifier::from_validated("_", "v1");
}

// ─── Topic publish key ───────────────────────────────────────────────────

#[test]
fn a_node_publish_key_reads_back_as_its_sender() {
    let sender = TopicWireSender::new(
        "core_a",
        "camera_1",
        node("uvc_camera", "v1"),
        None,
        "frames",
    )
    .expect("sender");
    let keyexpr = sender.publish_keyexpr();
    assert_eq!(
        keyexpr,
        "*/core_a/*/camera_1/topic/node/uvc_camera/v1/_/frames"
    );
    assert_eq!(
        TopicPublishKey::parse(&keyexpr),
        Some(TopicPublishKey {
            producer: ProducerRef::new("core_a", "camera_1"),
            target: node("uvc_camera", "v1"),
            link_id: DEFAULT_LINK_ID.to_string(),
            topic: "frames".to_string(),
            recipient: TopicRecipient::Subscribers,
        })
    );
}

#[test]
fn a_contract_publish_key_reads_back_with_its_tag_as_the_wire_writes_it() {
    let target = SenderTarget::contract("depth_camera", "v1-beta").expect("contract target");
    let endpoint: EndpointRef = "cameras/alpha.wrist".parse().expect("an endpoint");
    let sender = TopicWireSender::new(
        "core_a",
        "sim_1",
        target.clone(),
        Some(&endpoint.to_wire_segment()),
        "depth",
    )
    .expect("sender");
    let key = TopicPublishKey::parse(&sender.publish_keyexpr()).expect("a topic publish key");
    assert_eq!(
        key.producer,
        ProducerRef::new("core_a", "sim_1").at(endpoint)
    );
    assert_eq!(key.link_id, "cameras.alpha.wrist");
    assert_eq!(key.target, target);
    assert_eq!(key.target.tag(), "v1_beta");
    assert_eq!(key.recipient, TopicRecipient::Subscribers);
}

#[test]
fn a_pairing_publish_key_reads_back_with_the_peer_it_is_for() {
    let pairing = SenderTarget::pairing("arm_link", "v1").expect("pairing target");
    let peer = WirePeer::new("core_b", "follower_1", "leader").expect("peer");
    let sender = TopicWireSender::to_peer(
        "core_a",
        "leader_1",
        pairing.clone(),
        "follower",
        "command",
        peer.clone(),
    )
    .expect("sender");
    let keyexpr = sender.publish_keyexpr();
    assert_eq!(
        keyexpr,
        "core_b/core_a/follower_1/leader_1/topic/pairing/arm_link/v1/follower/command/leader"
    );
    let key = TopicPublishKey::parse(&keyexpr).expect("a topic publish key");
    assert_eq!(key.producer, ProducerRef::new("core_a", "leader_1"));
    assert_eq!(key.target, pairing);
    assert_eq!(key.link_id, "follower");
    assert_eq!(key.topic, "command");
    let to_peer = key
        .recipient
        .peer()
        .expect("a pairing emission names its peer");
    assert_eq!(to_peer, &peer);
    assert_eq!(
        (
            to_peer.core_node(),
            to_peer.instance_id(),
            to_peer.link_id()
        ),
        ("core_b", "follower_1", "leader")
    );
}

#[test]
fn a_key_of_another_shape_is_no_topic_publish_key() {
    for keyexpr in [
        "",
        "*/core_a/*/camera_1/topic/node/uvc_camera/v1/_",
        // A goal's feedback.
        "*/core_a/*/arm_1/action/node/arm/v1/_/move/feedback/arm_1/g7",
        // A service.
        "core_a/*/camera_1/*/service/node/uvc_camera/v1/*/node_health",
        // A subscription: its publisher slots are open.
        "core_a/*/sub_1/*/topic/node/uvc_camera/v1/*/frames",
        // An unknown discriminator.
        "*/core_a/*/camera_1/topic/widget/uvc_camera/v1/_/frames",
        // A recipient on a target that is not a pairing.
        "core_b/core_a/sub_1/camera_1/topic/node/uvc_camera/v1/_/frames",
        "*/core_a/*/camera_1/topic/node/uvc_camera/v1/_/frames/extra",
        // A pairing emission that names no peer.
        "*/core_a/*/leader_1/topic/pairing/arm_link/v1/follower/command",
        "*/core_a/*/leader_1/topic/pairing/arm_link/v1/follower/command/leader",
    ] {
        assert_eq!(TopicPublishKey::parse(keyexpr), None, "{keyexpr}");
    }
}

/// A consumer of a contract emits to one endpoint of one device: the device and
/// its readers match the key whoever the writer is, and no subscription to
/// another device or to another endpoint does.
#[test]
fn a_consumer_emission_of_a_contract_reaches_its_one_device() {
    let contract = SenderTarget::contract("drive_link", "v1").expect("contract target");
    let device_at = |instance_id: &str, endpoint: &str| {
        ProducerRef::new("core_b", instance_id).at(endpoint.parse().expect("an endpoint"))
    };
    let device = device_at("backbone_1", "drives/left");
    let sender = TopicWireSender::to_device(
        "core_a",
        "commander_1",
        contract.clone(),
        "drive_commands",
        &device,
    )
    .expect("sender");
    let keyexpr = sender.publish_keyexpr();
    assert_eq!(
        keyexpr,
        "core_b/core_a/backbone_1/commander_1/topic/contract/drive_link/v1/drives.left/drive_commands"
    );
    let key = TopicPublishKey::parse(&keyexpr).expect("a topic publish key");
    assert_eq!(key.producer, ProducerRef::new("core_a", "commander_1"));
    assert_eq!(key.target, contract);
    assert_eq!(key.recipient.instance(), Some(device.clone()));
    assert_eq!(key.recipient.peer(), None);

    let written_to = |reader: &ProducerRef, device: &ProducerRef| {
        let subscription = TopicWireReceiver::written_to(
            &reader.core_node,
            &reader.instance_id,
            contract.clone(),
            device,
            "drive_commands",
        )
        .expect("subscription");
        honez_format::HonezWireFormat::topic_subscribe(&subscription)
    };
    let reader = ProducerRef::new("core_c", "dashboard_1");
    for subscriber in [&device, &reader] {
        assert_eq!(
            written_to(subscriber, &device),
            "core_b/*/backbone_1/*/topic/contract/drive_link/v1/drives.left/drive_commands"
        );
    }
    assert_eq!(
        written_to(&reader, &device_at("backbone_2", "drives/left")),
        "core_b/*/backbone_2/*/topic/contract/drive_link/v1/drives.left/drive_commands"
    );
    assert_eq!(
        written_to(&reader, &device_at("backbone_1", "drives/right")),
        "core_b/*/backbone_1/*/topic/contract/drive_link/v1/drives.right/drive_commands"
    );
}

#[test]
fn only_a_contract_topic_is_emitted_to_a_device() {
    let device = ProducerRef::new("core_b", "backbone_1");
    for target in [
        node("backbone", "v1"),
        SenderTarget::pairing("drive_link", "v1").expect("pairing target"),
    ] {
        assert_matches!(
            TopicWireSender::to_device("core_a", "a", target.clone(), "commands", &device),
            Err(crate::error::Error::DeviceOnNonContractTopic)
        );
        assert_matches!(
            TopicWireReceiver::written_to("core_a", "a", target, &device, "commands"),
            Err(crate::error::Error::DeviceOnNonContractTopic)
        );
    }
    assert_eq!(
        TopicPublishKey::parse("core_b/core_a/backbone_1/a/topic/node/backbone/v1/_/commands"),
        None,
        "a node topic names no recipient"
    );
}
