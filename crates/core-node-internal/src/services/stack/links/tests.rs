use super::*;
use config::node::NodeConfigParser;
use config::runtime::{BoundProducers, Name};
use node_stack::{PairEndpoint, SlotAddr};

#[test]
fn contract_links_follow_only_the_running_consumers_bound_slots() {
    let config = NodeConfigParser::from_content(
        r#"{
        peppy_schema: "node/v1",
        manifest: {
            name: "planner", tag: "v1", description: ["Plans motions."],
            depends_on: { contracts: [
                { name: "camera", tag: "v2", link_id: "depth" },
                { name: "camera", tag: "v2", link_id: "spare", cardinality: "zero_or_one" },
                { name: "motion", tag: "v1", link_id: "motion" },
            ] },
        },
        interfaces: {
            topics: { consumes: [
                { link_id: "depth", name: "frames" },
                { link_id: "spare", name: "frames" },
                { link_id: "motion", name: "state" },
            ] },
            services: { consumes: [{ link_id: "depth", name: "intrinsics" }] },
            actions: { consumes: [{ link_id: "depth", name: "capture" }] },
        },
        execution: { language: "rust", run_cmd: ["./bin"] },
    }"#,
    )
    .unwrap();
    let planner = ProducerRef::new("alpha", "sensor");
    let camera = ProducerRef::new("bravo", "sensor");
    let read = |state| {
        let instance = TrackedNodeInstance::new(
            Name::new(&planner.instance_id).unwrap(),
            state,
            BTreeMap::from([
                ("depth".into(), camera.clone().into()),
                ("spare".into(), BoundProducers::default()),
                ("motion".into(), planner.clone().into()),
            ]),
        );
        instance_links("alpha", &config, &instance, &[], &BTreeMap::new())
    };
    assert!(read(InstanceState::Starting).is_empty());
    let links = read(InstanceState::Running);
    let camera_link = |source: &ProducerRef, target: &ProducerRef, kind, name: &str| StackLink {
        source: source.clone(),
        target: target.clone(),
        kind,
        name: name.into(),
        link_id: "depth".into(),
        owner_kind: TopicOwnerKind::Contract,
        owner_name: "camera".into(),
        owner_tag: "v2".into(),
        pairing: None,
    };
    let expected = [
        camera_link(&camera, &planner, InterfaceKind::Topic, "frames"),
        camera_link(&planner, &camera, InterfaceKind::Service, "intrinsics"),
        camera_link(&planner, &camera, InterfaceKind::Action, "capture"),
        StackLink {
            source: planner.clone(),
            target: planner.clone(),
            kind: InterfaceKind::Topic,
            name: "state".into(),
            link_id: "motion".into(),
            owner_kind: TopicOwnerKind::Contract,
            owner_name: "motion".into(),
            owner_tag: "v1".into(),
            pairing: None,
        },
    ];
    assert_eq!(links.len(), expected.len());
    for link in expected {
        assert!(links.contains(&link), "missing {link:?} in {links:?}");
    }
}

#[test]
fn a_writer_is_the_source_of_what_it_emits_to_each_of_its_devices() {
    let config = NodeConfigParser::from_content(
        r#"{
        peppy_schema: "node/v1",
        manifest: {
            name: "commander", tag: "v1", description: ["Drives bases."],
            depends_on: { contracts: [
                { name: "drive_link", tag: "v1", link_id: "base", cardinality: "zero_or_more" },
            ] },
        },
        interfaces: { topics: {
            emits: [{ link_id: "base", name: "drive_setpoints" }],
            consumes: [{ link_id: "base", name: "drive_states" }],
        } },
        execution: { language: "rust", run_cmd: ["./bin"] },
    }"#,
    )
    .unwrap();
    let commander = ProducerRef::new("alpha", "headset");
    let base = ProducerRef::new("bravo", "base_1");
    let instance = TrackedNodeInstance::new(
        Name::new(&commander.instance_id).unwrap(),
        InstanceState::Running,
        BTreeMap::from([("base".into(), base.clone().into())]),
    );
    let links = instance_links("alpha", &config, &instance, &[], &BTreeMap::new());
    let link = |source: &ProducerRef, target: &ProducerRef, name: &str| StackLink {
        source: source.clone(),
        target: target.clone(),
        kind: InterfaceKind::Topic,
        name: name.into(),
        link_id: "base".into(),
        owner_kind: TopicOwnerKind::Contract,
        owner_name: "drive_link".into(),
        owner_tag: "v1".into(),
        pairing: None,
    };
    assert_eq!(
        links,
        [
            link(&base, &commander, "drive_states"),
            link(&commander, &base, "drive_setpoints"),
        ]
    );
}

#[test]
fn a_pairing_topic_identifies_the_publication_for_each_peer() {
    let config = NodeConfigParser::from_content(r#"{
        peppy_schema: "node/v1",
        manifest: {
            name: "arm", tag: "v1", description: ["Follows commands."],
            depends_on: { pairings: [
                { name: "arm_link", tag: "v1", role: "follower", link_id: "control", cardinality: "zero_or_more" },
            ] },
        },
        interfaces: { topics: { consumes: [{ link_id: "control", name: "command" }] } },
        execution: { language: "rust", run_cmd: ["./bin"] },
    }"#).unwrap();
    let arm = TrackedNodeInstance::new(
        Name::new("arm_inst").unwrap(),
        InstanceState::Running,
        BTreeMap::new(),
    );
    let pairs = ["alpha", "bravo"].map(|core| Pairing {
        pairing_name: "arm_link".into(),
        pairing_tag: "v1".into(),
        a: PairEndpoint {
            slot: SlotAddr::new("alpha", "arm_inst", "control"),
            role: "follower".into(),
            copy: None,
        },
        b: PairEndpoint {
            slot: SlotAddr::new(core, "leader_inst", "arm"),
            role: "leader".into(),
            copy: None,
        },
    });
    let links = instance_links("alpha", &config, &arm, &pairs, &BTreeMap::new());
    assert_eq!(links.len(), 2);
    for (link, core) in links.iter().zip(["alpha", "bravo"]) {
        assert_eq!(link.source, ProducerRef::new(core, "leader_inst"));
        assert_eq!(link.target, ProducerRef::new("alpha", "arm_inst"));
        assert_eq!(
            link.pairing,
            Some(PairingTopic {
                source_link_id: "arm".into(),
                peer: Some(ObservedPeer {
                    peer: link.target.clone(),
                    peer_link_id: "control".into()
                }),
            })
        );
    }
}
