use super::*;
use config::node::NodeConfigParser;
use config::runtime::BoundProducers;

/// A node that implements `motion:v1` in two slots, and depends on `motion:v1`
/// at `peer` and at `watched`, on the node `driver:v1` at `driver`, and on the
/// interface of its daemon at `leases`. It calls over every one of them but
/// `watched`, which it only listens to.
fn relay() -> NodeConfig {
    NodeConfigParser::from_content(
        r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "relay",
                tag: "v1",
                description: ["A test node."],
                implements: [
                    { name: "motion", tag: "v1", link_id: "left" },
                    { name: "motion", tag: "v1", link_id: "right" },
                ],
                depends_on: {
                    nodes: [{ name: "driver", tag: "v1", link_id: "driver" }],
                    contracts: [
                        { name: "motion", tag: "v1", link_id: "peer", cardinality: "zero_or_more" },
                        { name: "motion", tag: "v1", link_id: "watched" },
                    ],
                    daemon: [{ name: "robot_leases", tag: "v1", link_id: "leases" }],
                },
            },
            interfaces: {
                services: { consumes: [
                    { link_id: "peer", name: "stop" },
                    { link_id: "leases", name: "check_move" },
                ] },
                actions: { consumes: [
                    { link_id: "peer", name: "move" },
                    { link_id: "driver", name: "home" },
                ] },
                topics: { consumes: [{ link_id: "watched", name: "states" }] },
            },
            execution: { language: "rust", run_cmd: ["./bin"] },
        }"#,
    )
    .expect("the manifest parses")
}

fn call(caller: &str, link_id: &str, callee: &str) -> CallLink {
    let instance = |address: &str| {
        let (id, core_node) = address.split_once('@').unwrap_or((address, "cn-robot"));
        ProducerRef::new(core_node, id)
    };
    CallLink {
        caller: instance(caller),
        link_id: link_id.to_owned(),
        callee: instance(callee),
    }
}

fn circle(calls: &[CallLink]) -> Option<String> {
    find_call_circle(calls).map(|circle| circle.to_string())
}

/// A slot calls each instance that it is linked to once, whatever it calls
/// there. A slot that only listens, and one of the daemon, make no call.
#[test]
fn the_calls_of_an_instance_are_its_service_and_action_links() {
    let caller = ProducerRef::new("cn-robot", "relay_inst");
    let endpoint = |id: &str, endpoint: &str| {
        ProducerRef::new("cn-robot", id).at(endpoint.parse().expect("an endpoint"))
    };
    let arms = [endpoint("arm_1", "left"), endpoint("arm_2", "drive")];
    let bindings = SlotBindings::from([
        ("peer".to_owned(), arms.to_vec().try_into().unwrap()),
        (
            "watched".to_owned(),
            BoundProducers::from(endpoint("arm_3", "drive")),
        ),
        (
            "driver".to_owned(),
            BoundProducers::from(ProducerRef::new("cn-robot", "driver_inst")),
        ),
        (
            "leases".to_owned(),
            BoundProducers::from(endpoint("daemon", "robot_leases")),
        ),
    ]);
    let calls: Vec<_> = calls_of(&caller, &relay(), &bindings)
        .into_iter()
        .map(|link| (link.link_id, link.callee.instance_id))
        .collect();
    let named = |link_id: &str, callee: &str| (link_id.to_owned(), callee.to_owned());
    assert_eq!(
        calls,
        [
            named("peer", "arm_1"),
            named("peer", "arm_2"),
            named("driver", "driver_inst"),
        ]
    );
}

#[test]
fn calls_that_lead_to_no_caller_are_no_circle() {
    for calls in [
        vec![],
        vec![call("a", "peer", "b"), call("b", "peer", "c")],
        vec![
            call("a", "peer", "b"),
            call("a", "peer", "c"),
            call("b", "peer", "d"),
            call("c", "peer", "d"),
        ],
        vec![call("a", "peer", "a@cn-cloud")],
    ] {
        assert_eq!(circle(&calls), None, "{calls:?}");
    }
}

/// The message names each link of the circle, and no link beside it.
#[test]
fn a_circle_names_the_links_that_close_it() {
    let introduction = "these links let instances call each other in a circle, in which each can \
                        wait for the next one for ever: ";
    for (calls, links) in [
        (
            vec![call("a", "to_self", "a")],
            "`a.links.to_self` calls `a`",
        ),
        (
            vec![
                call("dashboard", "arm", "a"),
                call("b", "driver", "a"),
                call("a", "peer", "b"),
                call("b", "lamp", "c"),
            ],
            "`a.links.peer` calls `b`, `b.links.driver` calls `a`",
        ),
        (
            vec![
                call("a", "peer", "b@cn-cloud"),
                call("b@cn-cloud", "peer", "c@cn-cloud"),
                call("c@cn-cloud", "driver", "a"),
            ],
            "`b.links.peer` calls `c`, `c.links.driver` calls `a` on `cn-robot`, \
             `a.links.peer` calls `b` on `cn-cloud`",
        ),
    ] {
        assert_eq!(
            circle(&calls),
            Some(format!("{introduction}{links}. Remove one of these links"))
        );
    }
}

/// The start of an instance is refused for a circle that it is part of, and for
/// no other.
#[test]
fn a_circle_of_others_is_not_one_of_the_instance() {
    let calls = [
        call("a", "peer", "b"),
        call("b", "peer", "c"),
        call("c", "peer", "b"),
    ];
    let through = |id: &str| circle_through(&ProducerRef::new("cn-robot", id), &calls);
    assert_eq!(through("a"), None);
    assert!(through("b").is_some());
}
