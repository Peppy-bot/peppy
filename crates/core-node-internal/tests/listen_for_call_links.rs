//! `peppy node run` of an instance whose links let instances call each other in
//! a circle: the daemon follows the calls of the instances that the new one
//! calls, on its own machine and on the others, and refuses the start.

mod common;

use common::{
    CALLER_INSTANCE_ID, DASHBOARD, GoalEnd, LISTENER, MOTION, Mock, RELAY, StartedCoreNode,
    TEST_CORE_NODE, TEST_NODE_TAG, TestPackagesCache, answer_health_probes, answer_ready_probe,
    assert_failure, calling_nodes, core_node_target, default_instance_plan,
    install_shutdown_listener_for_instance, never, peer_daemon_service, run_plan,
    send_node_add_then_build, settle, start_core_node_with_mock_messenger, write_peppy_json5,
};
use config::failure_kind::PeppyFailureKind;
use config::runtime::{BoundProducers, ProducerRef, SlotBindings};
use core_node_api::ServiceId;
use core_node_api::encoding::{
    CallLink, CallLinksRequest, CallLinksResponse, NodeRunResult, NodeStopRequest,
};
use peppylib::core_node::transport::{poll, poll_node_stop};
use peppylib::messaging::{CoreNodePresenceMessenger, Failure};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tempfile::TempDir;

/// The daemon of another machine.
const CLOUD: &str = "cloud";

const REQUEST_BOUND: Duration = Duration::from_secs(30);

/// The daemon of a test, with its three nodes in the stack.
struct Daemon {
    started: StartedCoreNode,
    _directories: Vec<TempDir>,
}

/// An instance that runs, with the mocks of its process.
struct Running {
    _mocks: [Mock; 3],
}

impl Daemon {
    async fn start() -> Self {
        let started = start_core_node_with_mock_messenger().await;
        let contracts = TempDir::new().expect("a directory for the contract");
        let path = contracts.path().join("motion.json5");
        std::fs::write(&path, MOTION).expect("the contract is written");
        TestPackagesCache::new()
            .contract_fs_entry("motion", "v1", &path, MOTION)
            .write(&started.peppy_dirs);
        let mut directories = vec![contracts];
        for (name, manifest) in calling_nodes() {
            let directory = TempDir::new().expect("a node directory");
            write_peppy_json5(directory.path(), &manifest);
            send_node_add_then_build(
                &started.caller_handle,
                &started.core_node_name,
                directory.path(),
            )
            .await
            .unwrap_or_else(|error| panic!("`{name}` is added and built: {error}"));
            directories.push(directory);
        }
        Self {
            started,
            _directories: directories,
        }
    }

    /// How the start of `instance_id` of `node` ends with its slot `slot` linked
    /// to `callees`. The instance runs until its mocks are dropped.
    async fn run(
        &self,
        node: &str,
        instance_id: &str,
        slot: &str,
        callees: &[ProducerRef],
    ) -> (GoalEnd<NodeRunResult>, Running) {
        let started = &self.started;
        let mocks = [
            answer_ready_probe(started, node, instance_id).await,
            answer_health_probes(started, node, instance_id).await,
            install_shutdown_listener_for_instance(started, node, TEST_NODE_TAG, instance_id)
                .await
                .0,
        ];
        settle().await;
        let mut plan = default_instance_plan(instance_id);
        let bound = BoundProducers::try_from(callees.to_vec()).expect("distinct callees");
        plan.slot_bindings = SlotBindings::from([(slot.to_owned(), bound)]);
        let end = run_plan(started, node, plan, never())
            .await
            .expect("the daemon answers the goal");
        (end, Running { _mocks: mocks })
    }

    async fn run_relay(
        &self,
        instance_id: &str,
        peers: &[ProducerRef],
    ) -> (GoalEnd<NodeRunResult>, Running) {
        self.run(RELAY, instance_id, "peers", peers).await
    }

    async fn stop(&self, instance_id: &str, running: Running) {
        let core_node = self.started.core_node_name.as_str();
        poll_node_stop(
            &NodeStopRequest::new(instance_id),
            &self.started.caller_handle,
            core_node,
            CALLER_INSTANCE_ID,
            core_node_target(core_node),
            core_node,
            REQUEST_BOUND,
        )
        .await
        .unwrap_or_else(|error| panic!("`{instance_id}` stops: {error}"));
        drop(running);
    }
}

/// The endpoint `slot` of an instance of `core_node`.
fn endpoint(core_node: &str, instance_id: &str, slot: &str) -> ProducerRef {
    ProducerRef::new(core_node, instance_id).at(slot.parse().expect("an endpoint"))
}

fn circle(links: &str) -> String {
    format!(
        "these links let instances call each other in a circle, in which each can wait for the \
         next one for ever: {links}. Remove one of these links"
    )
}

/// An instance calls the contract that its node implements on another instance.
/// Once that instance calls it back, it does not start again: over the same
/// contract, and over a direct link to its node.
#[tokio::test]
async fn an_instance_starts_unless_an_instance_that_it_calls_calls_it_back() {
    let daemon = Daemon::start().await;
    let here = |instance_id: &str, slot: &str| endpoint(TEST_CORE_NODE, instance_id, slot);

    let (end, alpha) = daemon.run_relay("alpha", &[]).await;
    end.completed();
    let (end, bravo) = daemon.run_relay("bravo", &[here("alpha", "left")]).await;
    end.completed();
    let direct = [ProducerRef::new(TEST_CORE_NODE, "bravo")];
    let (end, _panel) = daemon.run(DASHBOARD, "panel", "relays", &direct).await;
    end.completed();

    let links = &CallLinksRequest;
    let core_node = daemon.started.core_node_name.as_str();
    let listed = poll(
        links,
        &daemon.started.caller_handle,
        core_node,
        CALLER_INSTANCE_ID,
        core_node,
        REQUEST_BOUND,
    )
    .await
    .expect("the daemon lists the calls");
    let mut listed: Vec<_> = listed
        .links
        .into_iter()
        .map(|link| {
            (
                link.caller.instance_id,
                link.link_id,
                link.callee.link_target(),
            )
        })
        .collect();
    listed.sort();
    let call = |caller: &str, link_id: &str, callee: &str| {
        (caller.to_owned(), link_id.to_owned(), callee.to_owned())
    };
    assert_eq!(
        listed,
        [
            call("bravo", "peers", "alpha/left"),
            call("panel", "relays", "bravo"),
        ]
    );

    daemon.stop("alpha", alpha).await;
    for (callee, links) in [
        (
            here("bravo", "right"),
            "`alpha.links.peers` calls `bravo`, `bravo.links.peers` calls `alpha`",
        ),
        (
            here("panel", "own"),
            "`alpha.links.peers` calls `panel`, `panel.links.relays` calls `bravo`, \
             `bravo.links.peers` calls `alpha`",
        ),
        (here("alpha", "right"), "`alpha.links.peers` calls `alpha`"),
    ] {
        let (end, _) = daemon.run_relay("alpha", &[callee]).await;
        assert_failure(
            end.failure(),
            PeppyFailureKind::PreconditionFailed,
            &circle(links),
        );
    }
    daemon.stop("bravo", bravo).await;
    let (end, _alpha) = daemon.run_relay("alpha", &[here("panel", "own")]).await;
    end.completed();
}

/// Two instances that listen to each other call nobody.
#[tokio::test]
async fn instances_that_listen_to_each_other_start() {
    let daemon = Daemon::start().await;
    let listen = async |instance_id: &str, peer: &str| {
        let peer = [endpoint(TEST_CORE_NODE, peer, "own")];
        daemon.run(LISTENER, instance_id, "peers", &peer).await
    };
    let (end, alpha) = listen("alpha", "charlie").await;
    end.completed();
    let (end, _bravo) = listen("bravo", "alpha").await;
    end.completed();
    daemon.stop("alpha", alpha).await;
    let (end, _alpha) = listen("alpha", "bravo").await;
    end.completed();
}

/// The daemon of another machine lists the calls of its instances. The start
/// waits for its answer, unless its machine is gone.
#[tokio::test]
async fn the_calls_of_another_machine_close_a_circle_too() {
    let daemon = Daemon::start().await;
    let started = &daemon.started;
    let on_cloud = [endpoint(CLOUD, "charlie", "left")];

    let (end, alpha) = daemon.run_relay("alpha", &on_cloud).await;
    end.completed();
    daemon.stop("alpha", alpha).await;

    let (handle, boot) = started.remote_daemon(CLOUD);
    let _presence = CoreNodePresenceMessenger::declare(&handle, CLOUD, &boot)
        .await
        .expect("the daemon is present");
    let call = |caller: &str, link_id: &str, callee: ProducerRef| CallLink {
        caller: ProducerRef::new(CLOUD, caller),
        link_id: link_id.to_owned(),
        callee,
    };
    let back = call("delta", "relays", ProducerRef::new(TEST_CORE_NODE, "alpha"));
    let next = call("charlie", "peers", endpoint(CLOUD, "delta", "own"));
    let answers = [
        Err(Failure::new(
            PeppyFailureKind::AttemptFailed,
            "the machine is cut off",
        )),
        Ok(vec![next.clone(), back.clone()]),
        Ok(vec![back]),
    ];
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    let _service = peer_daemon_service(started, CLOUD, ServiceId::CallLinks, move |context| {
        CallLinksRequest::decode(&context.message().payload_bytes()).expect("a question");
        let answer = answers[count.fetch_add(1, Ordering::SeqCst)].clone();
        std::future::ready(answer.map(|links| {
            CallLinksResponse { links }
                .encode()
                .expect("the answer encodes")
        }))
    })
    .await;

    let (end, _) = daemon.run_relay("alpha", &on_cloud).await;
    let failure = end.failure();
    assert_failure(
        failure,
        PeppyFailureKind::ResourceUnavailable,
        "the daemon of `cloud` did not list the calls of its instances",
    );
    assert!(failure.message().contains("the machine is cut off"));

    let (end, _) = daemon.run_relay("alpha", &on_cloud).await;
    assert_failure(
        end.failure(),
        PeppyFailureKind::PreconditionFailed,
        &circle(
            "`alpha.links.peers` calls `charlie` on `cloud`, `charlie.links.peers` calls \
             `delta`, `delta.links.relays` calls `alpha` on `test_core_node`",
        ),
    );

    let (end, _alpha) = daemon.run_relay("alpha", &on_cloud).await;
    end.completed();
    assert_eq!(asked.load(Ordering::SeqCst), 3, "one question per start");
}
