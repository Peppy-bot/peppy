//! Snapshot tests for the honez wire format functions. These pin the exact
//! keyexpr strings produced for every (role × variant) combination, so a
//! change that shifts the bytes fails a test. Roundtrip tests against a
//! real router live in `peppy-messaging-interface/tests/wire.rs`.

use super::*;
use crate::adapters::mock::MockAdapter;
use crate::call_proof::{CallReceiver, CallSigning, ClientCredential, ClientKey, ClientPublicKey};
use crate::wire::ProducerSlots;
use crate::wire::test_support::{node, seg};
use config::namespace::Namespace;
use std::assert_matches;

/// Test-local shorthand: wrap a `&str` in a validated [`Namespace`]. Panics on
/// invalid input.
fn namespace(value: &str) -> Namespace {
    Namespace::parse(value).expect("test namespace value should be valid")
}

/// Test-local shorthand: build a contract-shaped target. Panics on invalid input.
fn contract_target(name: &str, tag: &str) -> SenderTarget {
    SenderTarget::contract(name, tag).expect("test contract target should be valid")
}

/// Test-local shorthand: build a pairing-shaped target. Panics on invalid input.
fn pairing(name: &str, tag: &str) -> SenderTarget {
    SenderTarget::pairing(name, tag).expect("test pairing target should be valid")
}

/// Test-local shorthand: an endpoint from the text of a link target.
fn endpoint(text: &str) -> EndpointRef {
    text.parse().expect("test endpoint should be valid")
}

/// Test-local shorthand: a call that pins a node and names no endpoint.
fn pinned(core_node: &str, instance_id: &str) -> ProducerSlots {
    ProducerSlots {
        core_node: Some(seg(core_node)),
        instance_id: Some(seg(instance_id)),
        link_id: None,
    }
}

/// Test-local shorthand: encoded bytes for a default `UserRequest` query
/// attachment. Lets selector-shape tests focus on
/// keyexpr parsing without restating the attachment payload at every
/// call site.
fn user_request_attachment_bytes() -> bytes::Bytes {
    ServiceQueryAttachment {
        kind: ServiceQueryKind::UserRequest,
        proof: None,
    }
    .encode()
}

// ─── Topics ───────────────────────────────────────────────────────────────

#[test]
fn topic_publish_node_target() {
    let sender = TopicWireSender {
        as_core_node: seg("core_node_a"),
        as_instance_id: seg("publisher_inst"),
        as_target: node("uvc_camera", "v1"),
        link_id: Segment::default_link_id(),
        as_topic_name: seg("video_stream"),
        recipient: TopicRecipient::Subscribers,
    };
    assert_eq!(
        HonezWireFormat::topic_publish(&sender),
        "*/core_node_a/*/publisher_inst/topic/node/uvc_camera/v1/_/video_stream"
    );
}

#[test]
fn topic_publish_with_contract_normalizes_tag() {
    let sender = TopicWireSender {
        as_core_node: seg("core_a"),
        as_instance_id: seg("inst_1"),
        as_target: contract_target("manipulator", "v1-beta-2"),
        link_id: Segment::default_link_id(),
        as_topic_name: seg("joint_states"),
        recipient: TopicRecipient::Subscribers,
    };
    assert_eq!(
        HonezWireFormat::topic_publish(&sender),
        "*/core_a/*/inst_1/topic/contract/manipulator/v1_beta_2/_/joint_states"
    );
}

#[test]
fn topic_publish_with_concrete_link_id() {
    let sender = TopicWireSender {
        as_core_node: seg("core_a"),
        as_instance_id: seg("inst_1"),
        as_target: contract_target("depth_camera", "v1"),
        link_id: seg("wrist_left_camera"),
        as_topic_name: seg("video_stream"),
        recipient: TopicRecipient::Subscribers,
    };
    assert_eq!(
        HonezWireFormat::topic_publish(&sender),
        "*/core_a/*/inst_1/topic/contract/depth_camera/v1/wrist_left_camera/video_stream"
    );
}

#[test]
fn topic_publish_pairing_names_both_ends() {
    // A pairing emission fills the recipient slots a subscriber pins as its
    // own, carries the publisher's OWN slot link_id at the link_id segment,
    // and ends with the peer's slot, so a slot holding several pairs reaches
    // one peer per publish.
    let sender = TopicWireSender::to_peer(
        "core_a",
        "arm_1",
        pairing("arm_link", "v1"),
        "controller",
        "joint_states",
        WirePeer::new("core_b", "ctrl_1", "arm").unwrap(),
    )
    .unwrap();
    assert_eq!(
        HonezWireFormat::topic_publish(&sender),
        "core_b/core_a/ctrl_1/arm_1/topic/pairing/arm_link/v1/controller/joint_states/arm"
    );
}

#[test]
fn topic_subscribe_paired_pins_both_ends() {
    // A paired subscription pins the peer's three coordinates and its own
    // slot: the exact key one pairing emission is published on.
    let receiver = TopicWireReceiver::paired(
        "core_b",
        "ctrl_1",
        pairing("arm_link", "v1"),
        &WirePeer::new("core_a", "arm_1", "controller").unwrap(),
        "arm",
        "joint_states",
    )
    .unwrap();
    assert_eq!(
        HonezWireFormat::topic_subscribe(&receiver),
        "core_b/core_a/ctrl_1/arm_1/topic/pairing/arm_link/v1/controller/joint_states/arm"
    );
}

#[test]
fn topic_subscribe_observing_is_open_on_the_recipient() {
    // An observer pins the source's coordinates and leaves the recipient
    // slots open, so it hears the emission to every peer of that slot.
    let receiver = TopicWireReceiver::observing(
        "core_c",
        "rec_1",
        pairing("arm_link", "v1"),
        &WirePeer::new("core_a", "arm_1", "controller").unwrap(),
        "joint_states",
    )
    .unwrap();
    assert_eq!(
        HonezWireFormat::topic_subscribe(&receiver),
        "*/core_a/*/arm_1/topic/pairing/arm_link/v1/controller/joint_states/*"
    );
}

#[test]
fn topic_subscribe_observing_a_pair_pins_the_peer() {
    // An observation pinned to a pair fills the recipient slots and the
    // trailing segment with the peer's coordinates: the exact key the source
    // publishes its emissions to that one peer on.
    let receiver = TopicWireReceiver::observing_pair(
        "core_c",
        "rec_1",
        pairing("arm_link", "v1"),
        &WirePeer::new("core_a", "arm_1", "controller").unwrap(),
        &WirePeer::new("core_b", "ctrl_1", "arm").unwrap(),
        "joint_states",
    )
    .unwrap();
    assert_eq!(
        HonezWireFormat::topic_subscribe(&receiver),
        "core_b/core_a/ctrl_1/arm_1/topic/pairing/arm_link/v1/controller/joint_states/arm"
    );
}

#[test]
fn a_pairing_emission_is_not_heard_by_an_instance_the_slot_does_not_pair_with() {
    // `ctrl_2` once held the pair of the scalar slot of `arm_1`, which now
    // pairs with `ctrl_1`. While ctrl_2 still pins arm_1 as its peer, as a
    // restarted instance does until its daemon reverts a re-pair that the
    // daemon of arm_1 refused, it hears none of the emissions to ctrl_1.
    let to_ctrl_1 = HonezWireFormat::topic_publish(
        &TopicWireSender::to_peer(
            "core_a",
            "arm_1",
            pairing("arm_link", "v1"),
            "controller",
            "joint_states",
            WirePeer::new("core_b", "ctrl_1", "arm").unwrap(),
        )
        .unwrap(),
    );
    assert_eq!(
        to_ctrl_1,
        "core_b/core_a/ctrl_1/arm_1/topic/pairing/arm_link/v1/controller/joint_states/arm"
    );
    let paired = |instance: &str| {
        HonezWireFormat::topic_subscribe(
            &TopicWireReceiver::paired(
                "core_b",
                instance,
                pairing("arm_link", "v1"),
                &WirePeer::new("core_a", "arm_1", "controller").unwrap(),
                "arm",
                "joint_states",
            )
            .unwrap(),
        )
    };
    assert!(MockAdapter::key_exprs_intersect(
        &to_ctrl_1,
        &paired("ctrl_1")
    ));
    assert!(!MockAdapter::key_exprs_intersect(
        &to_ctrl_1,
        &paired("ctrl_2")
    ));
}

#[test]
fn a_pairing_emission_reaches_its_peer_and_its_observers_only() {
    // Two peers on one slot: the emission to `ctrl_1` matches ctrl_1's paired
    // subscription, any observer of the slot and an observer pinned to
    // ctrl_1's pair, and never ctrl_2's subscription or an observer pinned to
    // ctrl_2's pair.
    let to_ctrl_1 = HonezWireFormat::topic_publish(
        &TopicWireSender::to_peer(
            "core_a",
            "arm_1",
            pairing("arm_link", "v1"),
            "controllers",
            "joint_states",
            WirePeer::new("core_b", "ctrl_1", "arm").unwrap(),
        )
        .unwrap(),
    );
    let paired = |instance: &str| {
        HonezWireFormat::topic_subscribe(
            &TopicWireReceiver::paired(
                "core_b",
                instance,
                pairing("arm_link", "v1"),
                &WirePeer::new("core_a", "arm_1", "controllers").unwrap(),
                "arm",
                "joint_states",
            )
            .unwrap(),
        )
    };
    let observing = HonezWireFormat::topic_subscribe(
        &TopicWireReceiver::observing(
            "core_c",
            "rec_1",
            pairing("arm_link", "v1"),
            &WirePeer::new("core_a", "arm_1", "controllers").unwrap(),
            "joint_states",
        )
        .unwrap(),
    );
    let observing_pair_of = |instance: &str| {
        HonezWireFormat::topic_subscribe(
            &TopicWireReceiver::observing_pair(
                "core_c",
                "rec_1",
                pairing("arm_link", "v1"),
                &WirePeer::new("core_a", "arm_1", "controllers").unwrap(),
                &WirePeer::new("core_b", instance, "arm").unwrap(),
                "joint_states",
            )
            .unwrap(),
        )
    };
    assert!(MockAdapter::key_exprs_intersect(
        &to_ctrl_1,
        &paired("ctrl_1")
    ));
    assert!(!MockAdapter::key_exprs_intersect(
        &to_ctrl_1,
        &paired("ctrl_2")
    ));
    assert!(MockAdapter::key_exprs_intersect(&to_ctrl_1, &observing));
    assert!(MockAdapter::key_exprs_intersect(
        &to_ctrl_1,
        &observing_pair_of("ctrl_1")
    ));
    assert!(!MockAdapter::key_exprs_intersect(
        &to_ctrl_1,
        &observing_pair_of("ctrl_2")
    ));
}

#[test]
fn a_pairing_emission_checks_its_target_then_each_segment_in_order() {
    use crate::error::Error;
    use crate::wire::SegmentError;

    let build = |core_node, target, link_id| {
        TopicWireSender::to_peer(
            core_node,
            "arm_1",
            target,
            link_id,
            "joint_states",
            WirePeer::new("core_b", "ctrl_1", "arm").unwrap(),
        )
    };
    assert_matches!(
        build("core/a", node("uvc_camera", "v1"), "*"),
        Err(Error::PeerOnNonPairingPublish)
    );
    assert_matches!(
        build("core/a", pairing("arm_link", "v1"), "*"),
        Err(Error::InvalidSegment(SegmentError::ReservedChar {
            reserved: '/',
            ..
        }))
    );
    assert_matches!(
        build("core_a", pairing("arm_link", "v1"), "*"),
        Err(Error::InvalidSegment(SegmentError::ReservedSentinel(_)))
    );
    build("core_a", pairing("arm_link", "v1"), "controller").unwrap();
}

#[test]
fn a_pairing_key_without_its_recipient_is_refused() {
    assert_matches!(
        TopicWireSender::new(
            "core_a",
            "arm_1",
            pairing("arm_link", "v1"),
            Some("controller"),
            "joint_states"
        ),
        Err(crate::error::Error::PairingPublishNamesNoPeer)
    );
    assert_matches!(
        TopicWireSender::to_peer(
            "core_a",
            "arm_1",
            node("uvc_camera", "v1"),
            "controller",
            "joint_states",
            WirePeer::new("core_b", "ctrl_1", "arm").unwrap(),
        ),
        Err(crate::error::Error::PeerOnNonPairingPublish)
    );
    assert_matches!(
        TopicWireReceiver::new(
            "core_b",
            "ctrl_1",
            Some("core_a"),
            Some("arm_1"),
            Some(pairing("arm_link", "v1")),
            Some("controller"),
            "joint_states"
        ),
        Err(crate::error::Error::PairingSubscriptionNamesNoRecipient)
    );
    assert_matches!(
        TopicWireReceiver::observing(
            "core_c",
            "rec_1",
            contract_target("arm_link", "v1"),
            &WirePeer::new("core_a", "arm_1", "controller").unwrap(),
            "joint_states",
        ),
        Err(crate::error::Error::RecipientOnNonPairingSubscription)
    );
}

#[test]
fn topic_pairing_and_contract_keyexprs_never_match() {
    // Lock-in guard: identical (name, tag, topic) under pairing vs contract
    // discriminators produce disjoint keyexprs, so a fully-wildcarded
    // contract subscription (wildcarded elsewhere, `contract` literal at
    // the discriminator slot) can never receive pairing traffic.
    let pairing_publish = HonezWireFormat::topic_publish(
        &TopicWireSender::to_peer(
            "core_a",
            "arm_1",
            pairing("arm_link", "v1"),
            "controller",
            "joint_states",
            WirePeer::new("core_b", "ctrl_1", "arm").unwrap(),
        )
        .unwrap(),
    );
    let wildcard_subscribe = HonezWireFormat::topic_subscribe(&TopicWireReceiver {
        as_core_node: seg("core_a"),
        as_instance_id: seg("obs_1"),
        from_core_node: None,
        from_instance_id: None,
        from_target: Some(contract_target("arm_link", "v1")),
        from_link_id: None,
        to_topic: seg("joint_states"),
        recipient: SubscriptionRecipient::Subscribers,
    });
    let publish_discriminator = pairing_publish.split('/').nth(5);
    let subscribe_discriminator = wildcard_subscribe.split('/').nth(5);
    assert_eq!(publish_discriminator, Some("pairing"));
    assert_eq!(subscribe_discriminator, Some("contract"));
    assert!(!MockAdapter::key_exprs_intersect(
        &pairing_publish,
        &wildcard_subscribe
    ));
}

#[test]
fn topic_subscribe_targeted_node() {
    let receiver = TopicWireReceiver {
        as_core_node: seg("core_subscriber"),
        as_instance_id: seg("sub_inst"),
        from_core_node: Some(seg("core_publisher")),
        from_instance_id: Some(seg("pub_inst")),
        from_target: Some(node("uvc_camera", "v1")),
        from_link_id: None,
        to_topic: seg("video_stream"),
        recipient: SubscriptionRecipient::Subscribers,
    };
    assert_eq!(
        HonezWireFormat::topic_subscribe(&receiver),
        "core_subscriber/core_publisher/sub_inst/pub_inst/topic/node/uvc_camera/v1/*/video_stream"
    );
}

#[test]
fn topic_subscribe_with_concrete_link_id() {
    let receiver = TopicWireReceiver {
        as_core_node: seg("core_subscriber"),
        as_instance_id: seg("sub_inst"),
        from_core_node: None,
        from_instance_id: None,
        from_target: Some(contract_target("depth_camera", "v1")),
        from_link_id: Some(seg("wrist_left_camera")),
        to_topic: seg("video_stream"),
        recipient: SubscriptionRecipient::Subscribers,
    };
    assert_eq!(
        HonezWireFormat::topic_subscribe(&receiver),
        "core_subscriber/*/sub_inst/*/topic/contract/depth_camera/v1/wrist_left_camera/video_stream"
    );
}

#[test]
fn topic_subscribe_untargeted_publisher_core_uses_wildcard() {
    let receiver = TopicWireReceiver {
        as_core_node: seg("core_subscriber"),
        as_instance_id: seg("sub_inst"),
        from_core_node: None,
        from_instance_id: None,
        from_target: Some(node("uvc_camera", "v1")),
        from_link_id: None,
        to_topic: seg("video_stream"),
        recipient: SubscriptionRecipient::Subscribers,
    };
    assert_eq!(
        HonezWireFormat::topic_subscribe(&receiver),
        "core_subscriber/*/sub_inst/*/topic/node/uvc_camera/v1/*/video_stream"
    );
}

#[test]
fn topic_subscribe_contract_target() {
    let receiver = TopicWireReceiver {
        as_core_node: seg("core_subscriber"),
        as_instance_id: seg("sub_inst"),
        from_core_node: Some(seg("core_publisher")),
        from_instance_id: None,
        from_target: Some(contract_target("manipulator", "v1")),
        from_link_id: None,
        to_topic: seg("joint_states"),
        recipient: SubscriptionRecipient::Subscribers,
    };
    assert_eq!(
        HonezWireFormat::topic_subscribe(&receiver),
        "core_subscriber/core_publisher/sub_inst/*/topic/contract/manipulator/v1/*/joint_states"
    );
}

#[test]
fn topic_subscribe_fully_untargeted_wildcards_all_slots() {
    let receiver = TopicWireReceiver {
        as_core_node: seg("core_subscriber"),
        as_instance_id: seg("sub_inst"),
        from_core_node: None,
        from_instance_id: None,
        from_target: None,
        from_link_id: None,
        to_topic: seg("video_stream"),
        recipient: SubscriptionRecipient::Subscribers,
    };
    assert_eq!(
        HonezWireFormat::topic_subscribe(&receiver),
        "core_subscriber/*/sub_inst/*/topic/*/*/*/*/video_stream"
    );
}

// ─── Topics: parse ─────────────────────────────────────────────────────────

#[test]
fn parse_topic_keyexpr_extracts_caller_addressing() {
    let key = "core_subscriber/publisher_core/sub_inst/publisher_inst/topic/node/sensor_node/v1/_/temperature";
    let parsed = HonezWireFormat::parse_topic_keyexpr(key).expect("should parse");
    assert_eq!(parsed.core_node, "publisher_core");
    assert_eq!(parsed.instance_id, "publisher_inst");
}

#[test]
fn parse_topic_keyexpr_roundtrips_through_topic_publish() {
    let sender = TopicWireSender {
        as_core_node: seg("core_a"),
        as_instance_id: seg("inst_1"),
        as_target: node("sensor", "v1"),
        link_id: Segment::default_link_id(),
        as_topic_name: seg("humidity"),
        recipient: TopicRecipient::Subscribers,
    };
    let key = HonezWireFormat::topic_publish(&sender);
    let parsed = HonezWireFormat::parse_topic_keyexpr(&key).expect("should parse");
    assert_eq!(parsed.core_node, sender.as_core_node.as_str());
    assert_eq!(parsed.instance_id, sender.as_instance_id.as_str());
}

#[test]
fn parse_topic_keyexpr_rejects_a_missing_empty_or_wildcard_caller_slot() {
    use HonezWireParseError::{MissingSegment, WildcardInCallerSegment};
    for (keyexpr, expected) in [
        ("only_one_segment", MissingSegment("caller_core_node")),
        ("a//c/d/rest", MissingSegment("caller_core_node")),
        ("a/b/c", MissingSegment("caller_instance_id")),
        ("a/b/c//rest", MissingSegment("caller_instance_id")),
        ("a/*/c/d/rest", WildcardInCallerSegment("caller_core_node")),
        (
            "a/b/c/*/rest",
            WildcardInCallerSegment("caller_instance_id"),
        ),
    ] {
        let err = HonezWireFormat::parse_topic_keyexpr(keyexpr).unwrap_err();
        assert_eq!(err, expected, "{keyexpr}");
    }
}

// ─── Services: queryable declare ──────────────────────────────────────────

fn sample_service_receiver(kind: ServiceKind) -> ServiceWireReceiver {
    ServiceWireReceiver::new(
        "server_core",
        "server_inst",
        node("robot_arm", "v1"),
        "ping",
        kind,
    )
    .expect("valid sample service receiver")
}

#[test]
fn service_queryable_declare_node_identity_plain_service() {
    // A node serves its own interfaces under the reserved `_`, which the `*`
    // of a caller matches.
    let recv = sample_service_receiver(ServiceKind::Service);
    let key = HonezWireFormat::service_queryable_declare(&recv);
    assert_eq!(
        key,
        "server_core/*/server_inst/*/service/node/robot_arm/v1/_/ping"
    );
}

#[test]
fn service_queryable_declare_action_goal_appends_suffix() {
    let recv = ServiceWireReceiver::new(
        "server_core",
        "server_inst",
        node("robot_arm", "v1"),
        "pick_place",
        ServiceKind::ActionGoal,
    )
    .expect("valid receiver");
    assert_eq!(
        HonezWireFormat::service_queryable_declare(&recv),
        "server_core/*/server_inst/*/action/node/robot_arm/v1/_/pick_place/goal"
    );
}

#[test]
fn service_queryable_declare_contract_identity_normalizes_tag() {
    let recv = ServiceWireReceiver::new(
        "server_core",
        "server_inst",
        contract_target("manipulator", "v2-beta").at(endpoint("arms/alpha.left")),
        "ping",
        ServiceKind::Service,
    )
    .expect("valid receiver");
    assert_eq!(
        HonezWireFormat::service_queryable_declare(&recv),
        "server_core/*/server_inst/*/service/contract/manipulator/v2_beta/arms.alpha.left/ping"
    );
}

// ─── Services: get selector ───────────────────────────────────────────────

fn sample_service_sender(kind: ServiceKind) -> ServiceWireSender {
    ServiceWireSender {
        bound_core_node: seg("caller_core"),
        as_instance_id: seg("caller_inst"),
        producer: pinned("target_core", "target_inst"),
        to_target: node("robot_arm", "v1"),
        to_service_name: seg("ping"),
        kind,
        signing: None,
    }
}

#[test]
fn service_get_selector_specific_target() {
    let sender = sample_service_sender(ServiceKind::Service);
    assert_eq!(
        HonezWireFormat::service_get_selector(&sender),
        "target_core/caller_core/target_inst/caller_inst/service/node/robot_arm/v1/*/ping"
    );
}

#[test]
fn service_get_selector_broadcast_instance() {
    // An open slot becomes the Honez single-chunk wildcard, which
    // `session.get` accepts.
    let mut sender = sample_service_sender(ServiceKind::Service);
    sender.producer.instance_id = None;
    assert_eq!(
        HonezWireFormat::service_get_selector(&sender),
        "target_core/caller_core/*/caller_inst/service/node/robot_arm/v1/*/ping"
    );
}

#[test]
fn service_get_selector_broadcast_core() {
    let mut sender = sample_service_sender(ServiceKind::Service);
    sender.producer.core_node = None;
    assert_eq!(
        HonezWireFormat::service_get_selector(&sender),
        "*/caller_core/target_inst/caller_inst/service/node/robot_arm/v1/*/ping"
    );
}

#[test]
fn service_get_selector_full_broadcast() {
    let mut sender = sample_service_sender(ServiceKind::Service);
    sender.producer = ProducerSlots::default();
    assert_eq!(
        HonezWireFormat::service_get_selector(&sender),
        "*/caller_core/*/caller_inst/service/node/robot_arm/v1/*/ping"
    );
}

#[test]
fn service_get_selector_scoped_to_core_node() {
    // The core-without-instance half-address: `scoped_to_core_node` pins the
    // target core slot and wildcards the instance slot, regardless of what
    // the sender carried before.
    let sender = sample_service_sender(ServiceKind::Service)
        .scoped_to_core_node("other_core")
        .expect("valid core node segment");
    assert_eq!(
        HonezWireFormat::service_get_selector(&sender),
        "other_core/caller_core/*/caller_inst/service/node/robot_arm/v1/*/ping"
    );
}

#[test]
fn service_get_selector_of_a_contract_names_the_endpoint() {
    let sender = ServiceWireSender::new(
        "caller_core",
        "caller_inst",
        Some(&ProducerRef::new("target_core", "target_inst").at(endpoint("arms/alpha.left"))),
        contract_target("manipulator", "v1"),
        "ping",
        ServiceKind::Service,
    )
    .expect("valid sender");
    assert_eq!(
        HonezWireFormat::service_get_selector(&sender),
        "target_core/caller_core/target_inst/caller_inst/service/contract/manipulator/v1/arms.alpha.left/ping"
    );
}

#[test]
fn service_get_selector_action_goal() {
    let mut sender = sample_service_sender(ServiceKind::ActionGoal);
    sender.to_service_name = seg("pick_place");
    assert_eq!(
        HonezWireFormat::service_get_selector(&sender),
        "target_core/caller_core/target_inst/caller_inst/action/node/robot_arm/v1/*/pick_place/goal"
    );
}

// ─── Services: reply keyexpr ──────────────────────────────────────────────

#[test]
fn service_reply_keyexpr_topic_shape_addresses_caller() {
    // The reply keyexpr is topic-shape (caller at segments 0/2, responder
    // at segments 1/3) so the caller's `parse_topic_keyexpr` surfaces the
    // responder's identity via `TopicMessage::core_node()` / `instance_id()`.
    let receiver = sample_service_receiver(ServiceKind::Service);
    assert_eq!(
        HonezWireFormat::service_reply_keyexpr(&receiver, "caller_core", "caller_inst"),
        "caller_core/server_core/caller_inst/server_inst/service/node/robot_arm/v1/_/ping"
    );
}

#[test]
fn service_reply_keyexpr_action_result_appends_suffix() {
    let receiver = ServiceWireReceiver::new(
        "server_core",
        "server_inst",
        contract_target("manipulator", "v1").at(endpoint("left_arm")),
        "pick_place",
        ServiceKind::ActionResult,
    )
    .expect("valid receiver");
    assert_eq!(
        HonezWireFormat::service_reply_keyexpr(&receiver, "caller_core", "caller_inst"),
        "caller_core/server_core/caller_inst/server_inst/action/contract/manipulator/v1/left_arm/pick_place/result"
    );
}

// ─── Services: parse_inbound_query ────────────────────────────────────────

#[test]
fn parse_inbound_query_extracts_caller_identity_and_literal_link_id() {
    let receiver = sample_service_receiver(ServiceKind::Service);
    let query = "server_core/caller_core/server_inst/caller_inst/service/node/robot_arm/v1/_/ping";
    let parsed =
        HonezWireFormat::parse_inbound_query(&receiver, query, &user_request_attachment_bytes())
            .expect("should parse");
    assert_eq!(parsed.caller_core, "caller_core");
    assert_eq!(parsed.caller_inst, "caller_inst");
    assert!(parsed.claims(&receiver));
    assert_eq!(parsed.kind, ServiceQueryKind::UserRequest);
}

#[test]
fn parse_inbound_query_accepts_wildcard_in_target_slots_and_link_id() {
    // A consumer's selector may wildcard the to_core/to_inst slots and the
    // link_id slot with Honez `*`, which every producer that Honez matched
    // accepts.
    let receiver = sample_service_receiver(ServiceKind::Service);
    let query = "*/caller_core/*/caller_inst/service/node/robot_arm/v1/*/ping";
    let parsed =
        HonezWireFormat::parse_inbound_query(&receiver, query, &user_request_attachment_bytes())
            .expect("should parse");
    assert_eq!(parsed.caller_core, "caller_core");
    assert_eq!(parsed.caller_inst, "caller_inst");
    assert!(parsed.claims(&receiver));
}

#[test]
fn parse_inbound_query_rejects_concrete_target_core_mismatch() {
    let receiver = sample_service_receiver(ServiceKind::Service);
    let query = "other_core/caller_core/server_inst/caller_inst/service/node/robot_arm/v1/_/ping";
    let err =
        HonezWireFormat::parse_inbound_query(&receiver, query, &user_request_attachment_bytes())
            .unwrap_err();
    assert_matches!(
        err,
        HonezWireParseError::TargetSlotMismatch {
            field: "target_core_node",
            ..
        }
    );
}

#[test]
fn parse_inbound_query_rejects_concrete_target_instance_mismatch() {
    let receiver = sample_service_receiver(ServiceKind::Service);
    let query = "server_core/caller_core/other_inst/caller_inst/service/node/robot_arm/v1/_/ping";
    let err =
        HonezWireFormat::parse_inbound_query(&receiver, query, &user_request_attachment_bytes())
            .unwrap_err();
    assert_matches!(
        err,
        HonezWireParseError::TargetSlotMismatch {
            field: "target_instance_id",
            ..
        }
    );
}

#[test]
fn parse_inbound_query_surfaces_probe_kind_from_attachment() {
    // The probe kind lives on the attachment, so discrimination never reads
    // the payload.
    let receiver = sample_service_receiver(ServiceKind::Service);
    let query = "*/caller_core/*/caller_inst/service/node/robot_arm/v1/*/ping";
    let probe_attachment = ServiceQueryAttachment {
        kind: ServiceQueryKind::Probe,
        proof: None,
    }
    .encode();
    let parsed = HonezWireFormat::parse_inbound_query(&receiver, query, &probe_attachment)
        .expect("should parse");
    assert_eq!(parsed.kind, ServiceQueryKind::Probe);
}

#[test]
fn parse_inbound_query_rejects_missing_attachment_with_structured_error() {
    // A query with no attachment must surface the structured error rather
    // than be treated as a default UserRequest: dropping the query is what
    // gives the consumer ServiceUnreachable.
    let receiver = sample_service_receiver(ServiceKind::Service);
    let query = "server_core/caller_core/server_inst/caller_inst/service/node/robot_arm/v1/_/ping";
    let err = HonezWireFormat::parse_inbound_query(&receiver, query, &[]).unwrap_err();
    assert_matches!(err, HonezWireParseError::MissingServiceQueryAttachment);
}

#[test]
fn parse_inbound_query_rejects_v1_magic_with_structured_error() {
    // Attachment bytes with magic `0x01` must produce a structured mismatch
    // error so mid-rollout skew is loud, not silent.
    let receiver = sample_service_receiver(ServiceKind::Service);
    let query = "server_core/caller_core/server_inst/caller_inst/service/node/robot_arm/v1/_/ping";
    let v1_bytes: &[u8] = &[0x01, 0x00];
    let err = HonezWireFormat::parse_inbound_query(&receiver, query, v1_bytes).unwrap_err();
    assert_matches!(
        err,
        HonezWireParseError::ServiceQueryAttachmentMagicMismatch { .. }
    );
}

#[test]
fn parse_inbound_query_rejects_service_root_mismatch() {
    let receiver = sample_service_receiver(ServiceKind::Service);
    let query =
        "server_core/caller_core/server_inst/caller_inst/service/node/different_node/v1/_/ping";
    let err =
        HonezWireFormat::parse_inbound_query(&receiver, query, &user_request_attachment_bytes())
            .unwrap_err();
    assert_matches!(err, HonezWireParseError::ServiceRootMismatch { .. });
}

#[test]
fn parse_inbound_query_rejects_discriminator_mismatch() {
    // Receiver expects `node/robot_arm/v1`; query uses `contract/robot_arm/v1`.
    // The wire format's service_root parse catches the collision.
    let receiver = sample_service_receiver(ServiceKind::Service);
    let query =
        "server_core/caller_core/server_inst/caller_inst/service/contract/robot_arm/v1/_/ping";
    let err =
        HonezWireFormat::parse_inbound_query(&receiver, query, &user_request_attachment_bytes())
            .unwrap_err();
    assert_matches!(err, HonezWireParseError::ServiceRootMismatch { .. });
}

#[test]
fn parse_inbound_query_rejects_too_short() {
    let receiver = sample_service_receiver(ServiceKind::Service);
    let query = "server_core/caller_core/server_inst";
    let err =
        HonezWireFormat::parse_inbound_query(&receiver, query, &user_request_attachment_bytes())
            .unwrap_err();
    assert_matches!(err, HonezWireParseError::MissingSegment(_));
}

// ─── Actions: feedback ────────────────────────────────────────────────────

fn sample_action_receiver() -> ActionWireReceiver {
    ActionWireReceiver {
        bound_core_node: seg("server_core"),
        as_instance_id: seg("server_inst"),
        as_identity: node("robot_arm", "v1"),
        link_id: Segment::default_link_id(),
        as_action_name: seg("pick_place"),
    }
}

fn sample_action_sender() -> ActionWireSender {
    ActionWireSender {
        as_core_node: seg("client_core"),
        as_instance_id: seg("client_inst"),
        producer: pinned("server_core", "server_inst"),
        to_target: node("robot_arm", "v1"),
        to_action_name: seg("pick_place"),
    }
}

#[test]
fn action_feedback_publish_node_identity() {
    let recv = sample_action_receiver();
    assert_eq!(
        HonezWireFormat::action_feedback_publish(&recv, "goal_xyz"),
        "*/server_core/*/server_inst/action/node/robot_arm/v1/_/pick_place/feedback/server_inst/goal_xyz"
    );
}

#[test]
fn action_feedback_publish_normalizes_contract_tag() {
    let recv = ActionWireReceiver::new(
        "server_core",
        "server_inst",
        contract_target("manipulator", "v1-rc1").at(endpoint("arms/left")),
        "pick_place",
    )
    .expect("valid receiver");
    assert_eq!(
        HonezWireFormat::action_feedback_publish(&recv, "goal_xyz"),
        "*/server_core/*/server_inst/action/contract/manipulator/v1_rc1/arms.left/pick_place/feedback/server_inst/goal_xyz"
    );
}

#[test]
fn action_feedback_subscribe_targeted() {
    let sender = sample_action_sender();
    assert_eq!(
        HonezWireFormat::action_feedback_subscribe(&sender, "goal_xyz"),
        "client_core/server_core/client_inst/server_inst/action/node/robot_arm/v1/*/pick_place/feedback/server_inst/goal_xyz"
    );
}

#[test]
fn action_feedback_subscribe_untargeted() {
    let mut sender = sample_action_sender();
    sender.producer = ProducerSlots::default();
    assert_eq!(
        HonezWireFormat::action_feedback_subscribe(&sender, "goal_xyz"),
        "client_core/*/client_inst/*/action/node/robot_arm/v1/*/pick_place/feedback/*/goal_xyz"
    );
}

#[test]
fn action_feedback_subscribe_partial_target_uses_wildcard_only_for_missing() {
    let mut sender = sample_action_sender();
    sender.producer.instance_id = None;
    assert_eq!(
        HonezWireFormat::action_feedback_subscribe(&sender, "goal_xyz"),
        "client_core/server_core/client_inst/*/action/node/robot_arm/v1/*/pick_place/feedback/*/goal_xyz"
    );
}

// ─── Liveliness ───────────────────────────────────────────────────

#[test]
fn action_liveliness_token_uses_concrete_producer_identity() {
    let receiver = sample_action_receiver();
    assert_eq!(
        HonezWireFormat::action_liveliness_token(&receiver),
        "action_liveliness/server_core/server_inst/node/robot_arm/v1/_/pick_place"
    );
}

#[test]
fn action_liveliness_watch_uses_pinned_target_identity() {
    let sender = sample_action_sender();
    assert_eq!(
        HonezWireFormat::action_liveliness_watch(&sender),
        "action_liveliness/server_core/server_inst/node/robot_arm/v1/*/pick_place"
    );
}

/// The caller of an action at one endpoint watches, and hears the feedback of,
/// that endpoint alone.
#[test]
fn an_action_of_a_contract_is_watched_and_heard_at_its_endpoint() {
    let contract = || contract_target("manipulator", "v1");
    let serve = |at: &str| {
        ActionWireReceiver::new("core", "sim", contract().at(endpoint(at)), "move")
            .expect("valid receiver")
    };
    let sender = ActionWireSender::new(
        "caller_core",
        "caller_inst",
        Some(&ProducerRef::new("core", "sim").at(endpoint("arms/alpha.left"))),
        contract(),
        "move",
    )
    .expect("valid sender");
    assert_eq!(
        HonezWireFormat::action_liveliness_watch(&sender),
        "action_liveliness/core/sim/contract/manipulator/v1/arms.alpha.left/move"
    );
    let own = serve("arms/alpha.left");
    let other = serve("arms/beta.left");
    assert_eq!(
        HonezWireFormat::action_liveliness_token(&own),
        HonezWireFormat::action_liveliness_watch(&sender)
    );
    assert_ne!(
        HonezWireFormat::action_liveliness_token(&other),
        HonezWireFormat::action_liveliness_watch(&sender)
    );
    let hears = |by| {
        MockAdapter::key_exprs_intersect(
            &HonezWireFormat::action_feedback_publish(by, "g1"),
            &HonezWireFormat::action_feedback_subscribe(&sender, "g1"),
        )
    };
    assert!(hears(&own));
    assert!(!hears(&other));
}

#[test]
fn action_liveliness_watch_wildcards_unpinned_producer_slots() {
    let mut sender = sample_action_sender();
    sender.producer = ProducerSlots::default();
    assert_eq!(
        HonezWireFormat::action_liveliness_watch(&sender),
        "action_liveliness/*/*/node/robot_arm/v1/*/pick_place"
    );
}

#[test]
fn client_presence_token_pins_the_wire_grammar() {
    let client = ClientPresence {
        core_node: seg("robot_a"),
        instance_id: seg("brain"),
        generation: seg("3f9a2c1d"),
    };
    assert_eq!(
        HonezWireFormat::client_presence_token(&client),
        "client_presence/robot_a/brain/3f9a2c1d"
    );
}

#[test]
fn core_node_presence_token_and_filters_pin_the_wire_grammar() {
    let core_node = seg("daemon_a");
    let instance_id = seg("generation_42");
    assert_eq!(
        HonezWireFormat::core_node_presence_token(&core_node, &instance_id),
        "core_node_presence/daemon_a/generation_42"
    );
    assert_eq!(
        HonezWireFormat::core_node_presence_filter(PresenceScope::Session, Some(&core_node)),
        "core_node_presence/daemon_a/*"
    );
    assert_eq!(
        HonezWireFormat::core_node_presence_filter(PresenceScope::Session, None),
        "core_node_presence/*/*"
    );
}

/// A namespace-free observer must name the workspace it enumerates, and the
/// key it builds must be exactly what a namespaced session puts on the wire:
/// the session's own namespace prefix followed by the bare grammar.
#[test]
fn namespace_scoped_presence_filter_prefixes_the_workspace() {
    let workspace = namespace("4f1b2e2c-9a71-4d0e-b3c8-0d2b9f6a11c4");
    let core_node = seg("daemon_a");
    assert_eq!(
        HonezWireFormat::core_node_presence_filter(
            PresenceScope::Namespace(&workspace),
            Some(&core_node)
        ),
        "4f1b2e2c-9a71-4d0e-b3c8-0d2b9f6a11c4/core_node_presence/daemon_a/*"
    );
    assert_eq!(
        HonezWireFormat::core_node_presence_filter(PresenceScope::Namespace(&workspace), None),
        "4f1b2e2c-9a71-4d0e-b3c8-0d2b9f6a11c4/core_node_presence/*/*"
    );
}

#[test]
fn core_node_presence_parser_roundtrips_token_builder() {
    let core_node = seg("daemon_a");
    let instance_id = seg("generation_42");
    let keyexpr = HonezWireFormat::core_node_presence_token(&core_node, &instance_id);
    let parsed = HonezWireFormat::parse_core_node_presence(PresenceScope::Session, &keyexpr)
        .expect("presence token should parse");
    assert_eq!(parsed.core_node, core_node.as_str());
    assert_eq!(parsed.instance_id, instance_id.as_str());
}

/// A namespace-scoped reply carries the workspace prefix, and parsing it must
/// yield exactly the identity a session-scoped parse of the same token yields.
/// The two scopes observe the same daemon, so they must not report it
/// differently.
#[test]
fn namespace_scoped_parser_yields_the_same_identity_as_the_session_scope() {
    let workspace = namespace("4f1b2e2c-9a71-4d0e-b3c8-0d2b9f6a11c4");
    let core_node = seg("daemon_a");
    let instance_id = seg("generation_42");
    let bare = HonezWireFormat::core_node_presence_token(&core_node, &instance_id);
    let on_the_wire = format!("4f1b2e2c-9a71-4d0e-b3c8-0d2b9f6a11c4/{bare}");

    let observed = HonezWireFormat::parse_core_node_presence(
        PresenceScope::Namespace(&workspace),
        &on_the_wire,
    )
    .expect("a prefixed token should parse under its own namespace");
    let from_session = HonezWireFormat::parse_core_node_presence(PresenceScope::Session, &bare)
        .expect("the bare token should parse under the session scope");
    assert_eq!(observed, from_session);
}

/// The security property the workspace listing rests on: a namespace-scoped
/// parse matches on chunk boundaries, so `ws-a` never accepts `ws-ab`'s
/// tokens. String-prefix matching would silently leak one workspace's daemons
/// into another's roster whenever one namespace happens to start with another.
#[test]
fn namespace_scoped_parser_matches_on_chunk_boundaries_not_string_prefixes() {
    let workspace = namespace("ws-a");
    let neighbour = namespace("ws-ab");
    let bare = "core_node_presence/daemon_a/generation_42";

    let own = format!("ws-a/{bare}");
    assert!(
        HonezWireFormat::parse_core_node_presence(PresenceScope::Namespace(&workspace), &own)
            .is_ok(),
        "a workspace must parse its own tokens"
    );

    // `ws-ab/...` starts with the string `ws-a`, and must still be rejected.
    let neighbours = format!("ws-ab/{bare}");
    assert_matches!(
        HonezWireFormat::parse_core_node_presence(
            PresenceScope::Namespace(&workspace),
            &neighbours
        ),
        Err(HonezWireParseError::InvalidCoreNodePresenceKey(_)),
        "namespace ws-a must not accept a token from ws-ab"
    );
    assert_matches!(
        HonezWireFormat::parse_core_node_presence(PresenceScope::Namespace(&neighbour), &own),
        Err(HonezWireParseError::InvalidCoreNodePresenceKey(_)),
        "namespace ws-ab must not accept a token from ws-a"
    );
}

#[test]
fn core_node_presence_parser_rejects_non_concrete_or_wrong_shape_keys() {
    for malformed in [
        "other_root/daemon_a/generation_42",
        "core_node_presence/daemon_a",
        "core_node_presence/daemon_a/generation_42/extra",
        "core_node_presence/*/generation_42",
        "core_node_presence/daemon_a/_",
        "core_node_presence/daemon@a/generation_42",
    ] {
        assert_matches!(
            HonezWireFormat::parse_core_node_presence(PresenceScope::Session, malformed),
            Err(HonezWireParseError::InvalidCoreNodePresenceKey(_)),
            "malformed key should be rejected: {malformed}"
        );
    }
}

/// A namespace-scoped parse must reject an unprefixed key rather than fall
/// back to reading it as its own, and must reject a key whose prefix is right
/// but whose body is malformed.
#[test]
fn namespace_scoped_parser_rejects_unprefixed_and_malformed_keys() {
    let workspace = namespace("ws-a");
    for malformed in [
        // No prefix at all: a session-scoped key reaching a namespaced parse.
        "core_node_presence/daemon_a/generation_42",
        // Right prefix, wrong body.
        "ws-a/other_root/daemon_a/generation_42",
        "ws-a/core_node_presence/daemon_a",
        "ws-a/core_node_presence/daemon_a/generation_42/extra",
        "ws-a/core_node_presence/*/generation_42",
        // The prefix alone is not a token.
        "ws-a",
        "ws-a/",
    ] {
        assert_matches!(
            HonezWireFormat::parse_core_node_presence(
                PresenceScope::Namespace(&workspace),
                malformed
            ),
            Err(HonezWireParseError::InvalidCoreNodePresenceKey(_)),
            "malformed key should be rejected: {malformed}"
        );
    }
}

// ─── Collision safety: node vs contract with overlapping name+tag ────────
//
// Core property of the wire format: a `NodeIdentifier { name, tag }` must
// never share a wire key with a `ContractIdentifier { name, tag }` even when
// both carry the same `name` and `tag`. The wire format embeds a
// `contract` | `node` discriminator immediately before the name/tag pair to
// prevent the two identifier namespaces from colliding.

#[test]
fn topic_publish_distinguishes_node_and_contract_with_same_name_tag() {
    let common = TopicWireSender {
        as_core_node: seg("core_a"),
        as_instance_id: seg("inst_1"),
        // Replaced per-case below.
        as_target: node("placeholder", "v1"),
        link_id: Segment::default_link_id(),
        as_topic_name: seg("frames"),
        recipient: TopicRecipient::Subscribers,
    };
    let mut as_node = common.clone();
    as_node.as_target = node("widget", "v1");
    let mut as_contract = common;
    as_contract.as_target = contract_target("widget", "v1");

    let node_key = HonezWireFormat::topic_publish(&as_node);
    let contract_key = HonezWireFormat::topic_publish(&as_contract);

    assert_ne!(node_key, contract_key);
    assert!(
        node_key.contains("/topic/node/widget/v1/_/"),
        "node-shaped publish should carry the `node` discriminator: {node_key}"
    );
    assert!(
        contract_key.contains("/topic/contract/widget/v1/_/"),
        "contract-shaped publish should carry the `contract` discriminator: {contract_key}"
    );
}

#[test]
fn service_get_selector_distinguishes_node_and_contract_with_same_name_tag() {
    let base = ServiceWireSender {
        bound_core_node: seg("caller_core"),
        as_instance_id: seg("caller_inst"),
        producer: pinned("target_core", "target_inst"),
        to_target: node("placeholder", "v1"),
        to_service_name: seg("ping"),
        kind: ServiceKind::Service,
        signing: None,
    };
    let mut as_node = base.clone();
    as_node.to_target = node("widget", "v1");
    let mut as_contract = base;
    as_contract.to_target = contract_target("widget", "v1");

    let node_key = HonezWireFormat::service_get_selector(&as_node);
    let contract_key = HonezWireFormat::service_get_selector(&as_contract);

    assert_ne!(node_key, contract_key);
    assert!(node_key.contains("/service/node/widget/v1/*/ping"));
    assert!(contract_key.contains("/service/contract/widget/v1/*/ping"));
}

#[test]
fn action_feedback_distinguishes_node_and_contract_with_same_name_tag() {
    let base = ActionWireReceiver {
        bound_core_node: seg("server_core"),
        as_instance_id: seg("server_inst"),
        as_identity: node("placeholder", "v1"),
        link_id: Segment::default_link_id(),
        as_action_name: seg("pick_place"),
    };
    let mut as_node = base.clone();
    as_node.as_identity = node("widget", "v1");
    let mut as_contract = base;
    as_contract.as_identity = contract_target("widget", "v1");

    let node_key = HonezWireFormat::action_feedback_publish(&as_node, "goal_xyz");
    let contract_key = HonezWireFormat::action_feedback_publish(&as_contract, "goal_xyz");

    assert_ne!(node_key, contract_key);
    assert!(node_key.contains("/action/node/widget/v1/_/pick_place/"));
    assert!(contract_key.contains("/action/contract/widget/v1/_/pick_place/"));
}

#[test]
fn topic_subscribe_node_only_segment_does_not_match_contract_publisher() {
    // A subscriber that pins on a node target should ONLY match publishers
    // emitting under the node discriminator, not contract publishers with the
    // same name+tag. The discriminator literal in the keyexpr enforces this:
    // `topic/node/widget/v1/...` and `topic/contract/widget/v1/...` differ on
    // a literal segment (no wildcard intersection).
    let receiver = TopicWireReceiver {
        as_core_node: seg("core_a"),
        as_instance_id: seg("inst_1"),
        from_core_node: None,
        from_instance_id: None,
        from_target: Some(node("widget", "v1")),
        from_link_id: None,
        to_topic: seg("frames"),
        recipient: SubscriptionRecipient::Subscribers,
    };
    let publisher_as_node = TopicWireSender {
        as_core_node: seg("core_a"),
        as_instance_id: seg("inst_2"),
        as_target: node("widget", "v1"),
        link_id: Segment::default_link_id(),
        as_topic_name: seg("frames"),
        recipient: TopicRecipient::Subscribers,
    };
    let publisher_as_contract = TopicWireSender {
        as_core_node: seg("core_a"),
        as_instance_id: seg("inst_2"),
        as_target: contract_target("widget", "v1"),
        link_id: Segment::default_link_id(),
        as_topic_name: seg("frames"),
        recipient: TopicRecipient::Subscribers,
    };

    let sub_key = HonezWireFormat::topic_subscribe(&receiver);
    let node_pub_key = HonezWireFormat::topic_publish(&publisher_as_node);
    let contract_pub_key = HonezWireFormat::topic_publish(&publisher_as_contract);

    // The subscriber keyexpr has `topic/node/widget/v1/*/frames` in its tail.
    // The node-shaped publisher key matches segment-by-segment (after the
    // per-`*` caller-side wildcards) while the contract-shaped one differs
    // on the discriminator literal. The substring checks pin the
    // discriminator segments, and the matcher checks pin the intersection
    // itself.
    assert!(sub_key.contains("/topic/node/widget/v1/*/frames"));
    assert!(node_pub_key.contains("/topic/node/widget/v1/_/frames"));
    assert!(contract_pub_key.contains("/topic/contract/widget/v1/_/frames"));
    // Cross-check: the contract publisher's tail must NOT appear inside the
    // node-pinned subscriber's keyexpr.
    assert!(!sub_key.contains("/topic/contract/"));
    // The node publisher reaches the subscriber, the contract publisher does
    // not.
    assert!(MockAdapter::key_exprs_intersect(&node_pub_key, &sub_key));
    assert!(!MockAdapter::key_exprs_intersect(
        &contract_pub_key,
        &sub_key
    ));
}

#[test]
fn topic_subscribe_contract_only_segment_does_not_match_node_publisher() {
    // Mirror of the previous test: a subscriber pinned on a contract target
    // must not match a node-shaped publisher with the same name+tag.
    let receiver = TopicWireReceiver {
        as_core_node: seg("core_a"),
        as_instance_id: seg("inst_1"),
        from_core_node: None,
        from_instance_id: None,
        from_target: Some(contract_target("widget", "v1")),
        from_link_id: None,
        to_topic: seg("frames"),
        recipient: SubscriptionRecipient::Subscribers,
    };
    let sub_key = HonezWireFormat::topic_subscribe(&receiver);
    assert!(sub_key.contains("/topic/contract/widget/v1/*/frames"));
    assert!(!sub_key.contains("/topic/node/"));
}

#[test]
fn topic_subscribe_untargeted_wildcards_discriminator_too() {
    // `from_target: None` must wildcard all three target segments
    // (discriminator + name + tag) so a subscriber matches both node-shaped
    // and contract-shaped publishers. Without this, an untargeted subscriber
    // would silently miss one of the two namespaces.
    let receiver = TopicWireReceiver {
        as_core_node: seg("core_a"),
        as_instance_id: seg("inst_1"),
        from_core_node: None,
        from_instance_id: None,
        from_target: None,
        from_link_id: None,
        to_topic: seg("frames"),
        recipient: SubscriptionRecipient::Subscribers,
    };
    let key = HonezWireFormat::topic_subscribe(&receiver);
    assert!(
        key.contains("/topic/*/*/*/*/frames"),
        "untargeted subscribe should wildcard the discriminator, name, tag, and link_id: {key}"
    );
}

#[test]
fn parse_inbound_query_node_receiver_rejects_contract_shaped_query() {
    // A server bound as a `Node` must not handle a query addressed under the
    // `Contract` discriminator with the same name+tag (and vice-versa). The
    // wire format's service_root parse catches the mismatch.
    let node_receiver = ServiceWireReceiver::new(
        "server_core",
        "server_inst",
        node("widget", "v1"),
        "ping",
        ServiceKind::Service,
    )
    .expect("valid receiver");
    let contract_shaped_query =
        "server_core/caller_core/server_inst/caller_inst/service/contract/widget/v1/_/ping";
    let err = HonezWireFormat::parse_inbound_query(
        &node_receiver,
        contract_shaped_query,
        &user_request_attachment_bytes(),
    )
    .unwrap_err();
    assert_matches!(err, HonezWireParseError::ServiceRootMismatch { .. });

    let contract_receiver = ServiceWireReceiver::new(
        "server_core",
        "server_inst",
        contract_target("widget", "v1").at(endpoint("widget")),
        "ping",
        ServiceKind::Service,
    )
    .expect("valid receiver");
    let node_shaped_query =
        "server_core/caller_core/server_inst/caller_inst/service/node/widget/v1/_/ping";
    let err = HonezWireFormat::parse_inbound_query(
        &contract_receiver,
        node_shaped_query,
        &user_request_attachment_bytes(),
    )
    .unwrap_err();
    assert_matches!(err, HonezWireParseError::ServiceRootMismatch { .. });
}

// ─── Topic attachment ────────────────────────────────────────────────────

fn topic_attachment(is_primary: bool) -> TopicAttachment {
    TopicAttachment {
        is_primary,
        stream_id: 0x0102_0304_0506_0708,
        seq: 0x1112_1314_1516_1718,
        send_wall_ns: 0x2122_2324_2526_2728,
        turn: TurnId::new(0x3132_3334_3536_3738),
    }
}

#[test]
fn topic_attachment_roundtrips_through_its_fixed_layout() {
    for is_primary in [true, false] {
        let attachment = topic_attachment(is_primary);
        let encoded = attachment.encode();
        assert_eq!(encoded.len(), TopicAttachment::LEN);
        assert_eq!(encoded[0], u8::from(is_primary), "the marker");
        assert_eq!(encoded[1], TopicAttachment::VERSION);
        assert_eq!(
            encoded[2..10],
            [0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01],
            "stream_id, little-endian"
        );
        assert_eq!(
            encoded[10..18],
            [0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11],
            "seq, little-endian"
        );
        assert_eq!(
            encoded[18..26],
            [0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21],
            "send_wall_ns, little-endian"
        );
        assert_eq!(
            encoded[26..34],
            [0x38, 0x37, 0x36, 0x35, 0x34, 0x33, 0x32, 0x31],
            "turn, little-endian"
        );
        assert_eq!(
            ReadAttachment::read(Some(&encoded)),
            ReadAttachment::Whole(attachment)
        );
    }
}

/// An attachment in another layout gives its marker alone: its first byte,
/// whatever its length and its version. So a subscriber keeps one publish of
/// a message from a publisher that writes a layout it does not know.
#[test]
fn topic_attachment_of_another_layout_gives_its_marker_alone() {
    for is_primary in [true, false] {
        let encoded = topic_attachment(is_primary).encode();
        let marker_alone = ReadAttachment::MarkerAlone { is_primary };
        // One byte, the marker with nothing after it.
        assert_eq!(ReadAttachment::read(Some(&encoded[..1])), marker_alone);
        assert_eq!(
            ReadAttachment::read(Some(&encoded[..TopicAttachment::LEN - 1])),
            marker_alone
        );
        let mut longer = encoded.to_vec();
        longer.push(0);
        assert_eq!(ReadAttachment::read(Some(&longer)), marker_alone);
        let mut other_version = encoded;
        other_version[1] = TopicAttachment::VERSION + 1;
        assert_eq!(ReadAttachment::read(Some(&other_version)), marker_alone);
        assert_eq!(marker_alone.is_primary(), is_primary);
    }
}

/// Only a first byte of `0x00` marks a secondary publish: a message with no
/// attachment, an attachment with no byte and any other first byte are a
/// primary publish, so a marker that cannot be read never loses a message.
#[test]
fn topic_attachment_marks_a_secondary_with_a_zero_first_byte_alone() {
    let primary = ReadAttachment::MarkerAlone { is_primary: true };
    assert_eq!(ReadAttachment::read(None), primary);
    assert_eq!(ReadAttachment::read(Some(&[])), primary);
    assert_eq!(ReadAttachment::read(Some(&[0x01])), primary);
    assert_eq!(ReadAttachment::read(Some(&[0xFF, 0x02, 0x03])), primary);
    assert_eq!(
        ReadAttachment::read(Some(&[0x00, 0x02, 0x03])),
        ReadAttachment::MarkerAlone { is_primary: false }
    );
    let mut whole = topic_attachment(true).encode();
    whole[0] = 0x7F;
    assert_eq!(
        ReadAttachment::read(Some(&whole)),
        ReadAttachment::Whole(topic_attachment(true))
    );
}

// ─── Service query attachment (kind only) ────────────────────────────────

#[test]
fn service_query_attachment_roundtrips_every_kind() {
    for kind in [ServiceQueryKind::UserRequest, ServiceQueryKind::Probe] {
        let attachment = ServiceQueryAttachment { kind, proof: None };
        let decoded = ServiceQueryAttachment::decode(attachment.encode().as_ref())
            .expect("encoded attachment decodes");
        assert_eq!(decoded, attachment);
    }
}

/// The producer that `sample_service_sender` calls.
fn sample_sender_producer() -> ServiceWireReceiver {
    ServiceWireReceiver::new(
        "target_core",
        "target_inst",
        node("robot_arm", "v1"),
        "ping",
        ServiceKind::Service,
    )
    .expect("valid producer of the sample sender")
}

/// A sender of `sample_service_sender`'s call that signs it for `receiver`.
fn signed_sender(receiver: CallReceiver) -> (ServiceWireSender, ClientPublicKey) {
    let signer = ClientCredential::new(
        ClientKey::generate(),
        Some(bytes::Bytes::from_static(b"machine proof")),
    )
    .into_signer();
    let key = signer.public_key();
    let sender = sample_service_sender(ServiceKind::Service)
        .signed(CallSigning::new(std::sync::Arc::new(signer), receiver));
    (sender, key)
}

#[test]
fn a_signed_call_carries_a_proof_that_the_receiver_verifies_against_the_key_expression_it_reads() {
    let (sender, key) = signed_sender(CallReceiver::OtherMachine);
    let selector = HonezWireFormat::service_get_selector(&sender);
    let attachment = HonezWireFormat::service_get_selector_attachment(
        &sender,
        "ws-a",
        &selector,
        ServiceQueryKind::UserRequest,
        &Payload::from_bytes(bytes::Bytes::from_static(b"payload")),
    );

    let receiver = sample_sender_producer();
    let parsed = HonezWireFormat::parse_inbound_query(&receiver, &selector, &attachment)
        .expect("a signed query parses");
    let proof = parsed.proof.expect("the query carries its proof");
    let call = |namespace, payload| SignedCall {
        namespace,
        key_expr: &selector,
        kind: ServiceQueryKind::UserRequest,
        payload,
    };
    assert!(proof.verifies(&key, &call("ws-a", b"payload")));
    assert!(
        !proof.verifies(&key, &call("ws-b", b"payload")),
        "another namespace"
    );
    assert!(
        !proof.verifies(&key, &call("ws-a", b"other")),
        "another payload"
    );
    assert_eq!(
        proof.machine_proof().map(AsRef::as_ref),
        Some(&b"machine proof"[..])
    );
}

#[test]
fn an_unsigned_call_carries_no_proof() {
    let sender = sample_service_sender(ServiceKind::Service);
    let selector = HonezWireFormat::service_get_selector(&sender);
    let attachment = HonezWireFormat::service_get_selector_attachment(
        &sender,
        "ws-a",
        &selector,
        ServiceQueryKind::UserRequest,
        &Payload::from_bytes(bytes::Bytes::from_static(b"payload")),
    );
    assert_eq!(
        attachment.as_ref(),
        user_request_attachment_bytes().as_ref()
    );
    let receiver = sample_sender_producer();
    let parsed = HonezWireFormat::parse_inbound_query(&receiver, &selector, &attachment)
        .expect("an unsigned query parses");
    assert_eq!(parsed.proof, None);
}

#[test]
fn service_query_attachment_decode_rejects_a_proof_that_does_not_decode() {
    let (sender, _) = signed_sender(CallReceiver::ThisMachine);
    let selector = HonezWireFormat::service_get_selector(&sender);
    let attachment = HonezWireFormat::service_get_selector_attachment(
        &sender,
        "ws-a",
        &selector,
        ServiceQueryKind::UserRequest,
        &Payload::from_bytes(bytes::Bytes::new()),
    );
    let cut = &attachment[..attachment.len() - 1];
    assert_matches!(
        ServiceQueryAttachment::decode(cut),
        Err(HonezWireParseError::CallProof(_))
    );
}

#[test]
fn service_query_attachment_decode_rejects_empty_bytes() {
    assert_matches!(
        ServiceQueryAttachment::decode(&[]),
        Err(HonezWireParseError::MissingServiceQueryAttachment)
    );
}

#[test]
fn service_query_attachment_decode_rejects_older_magic() {
    // A query attachment with another magic, such as `0x02`, is refused so
    // schema skew surfaces loudly.
    assert_matches!(
        ServiceQueryAttachment::decode(&[0x02, 0x00, 0x00]),
        Err(HonezWireParseError::ServiceQueryAttachmentMagicMismatch { .. })
    );
}

#[test]
fn service_query_attachment_decode_rejects_unknown_kind_byte() {
    let bytes = [ServiceQueryAttachment::MAGIC_V3, 0xff];
    assert_matches!(
        ServiceQueryAttachment::decode(&bytes),
        Err(HonezWireParseError::UnknownServiceQueryKind(0xff))
    );
}

#[test]
fn service_query_attachment_decode_rejects_truncated_payload() {
    // Magic present without the kind byte.
    let bytes = vec![ServiceQueryAttachment::MAGIC_V3];
    assert_matches!(
        ServiceQueryAttachment::decode(&bytes),
        Err(HonezWireParseError::TruncatedServiceQueryAttachment)
    );
}

// ─── Service reply attachment (Ack / Response / Failure) ─────────────────

#[test]
fn service_reply_attachment_roundtrips_every_kind() {
    for kind in [
        ServiceReplyKind::Ack,
        ServiceReplyKind::Response,
        ServiceReplyKind::Failure,
    ] {
        let attachment = ServiceReplyAttachment { kind };
        let decoded = ServiceReplyAttachment::decode(attachment.encode().as_ref())
            .expect("encoded reply attachment decodes");
        assert_eq!(decoded.kind, kind);
    }
}

#[test]
fn service_reply_attachment_decode_rejects_empty_bytes() {
    assert_matches!(
        ServiceReplyAttachment::decode(&[]),
        Err(HonezWireParseError::MissingServiceReplyAttachment)
    );
}

#[test]
fn service_reply_attachment_decode_rejects_unknown_magic() {
    assert_matches!(
        ServiceReplyAttachment::decode(&[0xff, 0x00]),
        Err(HonezWireParseError::ServiceReplyAttachmentMagicMismatch { .. })
    );
}

#[test]
fn service_reply_attachment_decode_rejects_unknown_kind_byte() {
    let bytes = [ServiceReplyAttachment::MAGIC_V1, 0xff];
    assert_matches!(
        ServiceReplyAttachment::decode(&bytes),
        Err(HonezWireParseError::UnknownServiceReplyKind(0xff))
    );
}

// ─── ParsedInboundQuery::claims ──────────────────────────────────────────

#[test]
fn a_query_is_answered_by_the_endpoint_it_names_and_by_no_other() {
    let query_at = |link_id: &str| ParsedInboundQuery {
        caller_core: "caller_core".to_string(),
        caller_inst: "caller_inst".to_string(),
        link_id: link_id.to_string(),
        kind: ServiceQueryKind::UserRequest,
        proof: None,
    };
    let of_node = sample_service_receiver(ServiceKind::Service);
    let of_contract = ServiceWireReceiver::new(
        "server_core",
        "server_inst",
        contract_target("depth_camera", "v1").at(endpoint("cameras/alpha.wrist")),
        "ping",
        ServiceKind::Service,
    )
    .expect("valid receiver");
    for (link_id, by_node, by_contract) in [
        (SINGLE_CHUNK_WILDCARD, true, true),
        ("_", true, false),
        ("cameras.alpha.wrist", false, true),
        ("cameras.beta.wrist", false, false),
    ] {
        let query = query_at(link_id);
        assert_eq!(query.claims(&of_node), by_node, "{link_id} at the node");
        assert_eq!(
            query.claims(&of_contract),
            by_contract,
            "{link_id} at the contract"
        );
    }
}

// ─── parse_topic_keyexpr extracts link_id ────────────────────────────────

#[test]
fn parse_topic_keyexpr_surfaces_concrete_link_id_at_segment_eight() {
    // Publish format: `*/{as_core}/*/{as_inst}/topic/{disc}/{name}/{tag}/{link_id}/{topic}`.
    // Index 8 is the link_id slot, which a consumer reads to tell a
    // producer's slots apart.
    let key = "*/publisher_core/*/publisher_inst/topic/node/sensor_node/v1/wrist_left/temperature";
    let parsed = HonezWireFormat::parse_topic_keyexpr(key).expect("should parse");
    assert_eq!(parsed.link_id, "wrist_left");
}

#[test]
fn parse_topic_keyexpr_surfaces_default_link_id_literal() {
    // An emission that names no link_id publishes under the reserved `_`
    // slot. It surfaces as `_`, like any other literal.
    let key = "*/publisher_core/*/publisher_inst/topic/node/sensor_node/v1/_/temperature";
    let parsed = HonezWireFormat::parse_topic_keyexpr(key).expect("should parse");
    assert_eq!(parsed.link_id, "_");
}

#[test]
fn parse_topic_keyexpr_surfaces_an_empty_link_id_for_a_short_key_or_an_empty_slot() {
    // A key cut short before index 8 and a key with an empty segment there
    // both parse, and both surface an empty link_id rather than an error.
    for key in [
        "*/publisher_core/*/publisher_inst/topic",
        "*/publisher_core/*/publisher_inst/topic/node/sensor_node/v1//temperature",
    ] {
        let parsed = HonezWireFormat::parse_topic_keyexpr(key).expect("should parse");
        assert_eq!(parsed.link_id, "", "{key}");
    }
}
