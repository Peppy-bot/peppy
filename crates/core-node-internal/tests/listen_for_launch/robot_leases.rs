//! The fleet of a launch through `robot_leases:v1`, which the daemon serves
//! on the messaging layer: the listing of each robot with its software, the
//! leases, the move check, the halt and the changes, each call checked
//! against the scope of its sender; and the refusal of the raw calls of the
//! daemon from the instances of the stack.

use super::copies::{execute, fleet_launch, participant_request, robot_goal};
use super::*;
use crate::common::{new_test_data_dir, start_core_node_with_mock_messenger_on};
use core_node_api::encoding::{
    NodeStopRequest, StackListRequest, StackRemoveGoal, StackResetRequest,
};
use daemon_config::consts::PeppyDirs;
use daemon_config::daemon_interface::DaemonInterface;
use daemon_config::daemon_interface::robot_leases::{FleetChange, FleetListing, RobotLeasesMember};
use peppy_codec::consumer::{
    ActionClient, ConsumerError, ConsumerIdentity, GoalHandle, GoalOutcome, MemberBinding,
    ServiceClient,
};
use peppylib::core_node::transport::{poll, poll_node_stop, send_goal};
use peppylib::messaging::{DEFAULT_FEEDBACK_BOUND, ProducerRef};
use serde_json::{Value, json};

/// The lease holder of the launch, deployed outside any copy.
const DIRECTOR: &str = "director_inst";
/// The instance of the copy `alpha`.
const ALPHA_ARM: &str = "alpha_arm_inst";
/// The node of the robot `alpha` of the option `followed`, which follows the
/// fleet with no scope.
const ALPHA_FOLLOWER: &str = "alpha_follower_inst";

/// The `depends_on` of a node with the daemon target `fleet` of
/// `robot_leases:v1`.
const FLEET_TARGET: &str = r#"{ daemon: [{ name: "robot_leases", tag: "v1", link_id: "fleet" }] }"#;

/// The contract that the robots of these tests implement.
const POSES: &str = r#"{
    peppy_schema: "contract/v1",
    manifest: { name: "poses", tag: "v1", description: ["The pose of a part of a robot."] },
    interfaces: { topics: { emits: [{
        name: "pose", description: "A test topic.", qos_profile: "standard",
        message_format: { x: "f64" },
    }] } },
}"#;

/// Writes the node `follower:v1` under `directory`: a node that lists and
/// follows the fleet through its daemon target `fleet`, members that read it
/// alone, and runs `sleep`. Returns the directory of the node.
fn write_follower(directory: &Path) -> PathBuf {
    write_node_config_with_options(
        directory,
        "follower",
        "v1",
        NodeConfigOptions {
            run_cmd: &["sleep", "300"],
            depends_on: FLEET_TARGET,
            interfaces: r#"{
                services: { consumes: [{ link_id: "fleet", name: "list" }] },
                actions: { consumes: [{ link_id: "fleet", name: "changes" }] },
            }"#,
            ..Default::default()
        },
    )
}

/// A client of a daemon interface that sends as `instance_id` on the
/// daemon's machine, to the daemon that serves the interface.
pub(super) struct InterfaceClient<'a> {
    started: &'a StartedCoreNode,
    interface: DaemonInterface,
    identity: ConsumerIdentity,
    daemon: ProducerRef,
}

/// A client of `robot_leases:v1`.
type RobotLeasesClient<'a> = InterfaceClient<'a>;

impl<'a> InterfaceClient<'a> {
    /// A client of `robot_leases:v1` that sends as `instance_id`.
    async fn sending_as(started: &'a StartedCoreNode, instance_id: &str) -> Self {
        Self::of(started, DaemonInterface::RobotLeases, instance_id).await
    }

    /// A client of `interface` that sends as `instance_id`.
    pub(super) async fn of(
        started: &'a StartedCoreNode,
        interface: DaemonInterface,
        instance_id: &str,
    ) -> Self {
        let listed = participant_request(started, &StackListRequest::new()).await;
        Self {
            started,
            interface,
            identity: ConsumerIdentity {
                core_node: started.core_node_name.clone(),
                instance_id: instance_id.to_owned(),
            },
            daemon: ProducerRef::new(&listed.core_node, &listed.instance_id)
                .at(interface.endpoint()),
        }
    }

    /// A client of `robot_leases:v1` that sends as `instance_id` of the machine
    /// `core_node` of the federation, with a key that the certificate of
    /// that machine proves.
    async fn from_machine(
        started: &'a StartedCoreNode,
        core_node: &str,
        instance_id: &str,
    ) -> RobotLeasesClient<'a> {
        let mut client = Self::sending_as(started, instance_id).await;
        core_node.clone_into(&mut client.identity.core_node);
        client
    }

    /// The session that sends as the instance of this client: on the
    /// machine of the daemon, it signs with the key of the current process
    /// of the instance; on another machine, with a key that the certificate
    /// of that machine proves.
    pub(super) fn handle(&self) -> MessengerHandle {
        let ConsumerIdentity {
            core_node,
            instance_id,
        } = &self.identity;
        if *core_node == self.started.core_node_name {
            return self.started.handle_of(instance_id);
        }
        self.started.remote_handle_as(core_node, instance_id)
    }

    /// The answer of the service `member` to `request`.
    pub(super) async fn call(
        &self,
        member: impl Member,
        request: Value,
    ) -> Result<Value, ConsumerError> {
        let document = self.interface.document();
        let name = member.name();
        ServiceClient::of_contract(document, name)
            .expect("the interface declares the service")
            .call(
                &self.handle(),
                &self.identity,
                &MemberBinding::of_contract(document, name).expect("a binding"),
                &self.daemon,
                &request,
                GOAL_TIMEOUT,
            )
            .await
    }

    /// The failure of the error reply of `member` to `request`.
    pub(super) async fn refusal(&self, member: impl Member, request: Value) -> Failure {
        let error = self
            .call(member, request)
            .await
            .expect_err("the daemon refuses the call");
        let ConsumerError::Messaging(error) = error else {
            panic!("an error reply, got {error}");
        };
        error.failure().cloned().expect("an error reply")
    }

    async fn listing(&self) -> FleetListing {
        let answer = self
            .call(RobotLeasesMember::List, json!({}))
            .await
            .expect("the daemon lists the fleet");
        serde_json::from_value(answer).expect("the listing parses")
    }

    /// The refusal that `check_move` gives for a call on `called`, an instance
    /// or an endpoint of one, if any: its failure kind and its message.
    async fn check_move(&self, called: &str) -> Option<(String, String)> {
        let answer = self
            .call(RobotLeasesMember::CheckMove, json!({ "instance": called }))
            .await
            .expect("check_move answers every sender");
        answer.get("refusal").map(|refusal| {
            (
                refusal["failure_kind"].as_str().unwrap().to_owned(),
                refusal["message"].as_str().unwrap().to_owned(),
            )
        })
    }

    /// Starts the goal of the action `member`, which the daemon accepts.
    async fn goal(&self, member: impl Member) -> GoalHandle {
        let goal = self.send_goal(member, json!({})).await;
        assert!(goal.refusal().is_none(), "{:?}", goal.refusal());
        goal
    }

    /// Sends the goal `goal` of the action `member`.
    pub(super) async fn send_goal(&self, member: impl Member, goal: Value) -> GoalHandle {
        self.send_goal_on(&self.handle(), member, goal).await
    }

    /// Sends the goal `goal` of the action `member` on the session `handle`,
    /// one process of the instance of this client.
    async fn send_goal_on(
        &self,
        handle: &MessengerHandle,
        member: impl Member,
        goal: Value,
    ) -> GoalHandle {
        let document = self.interface.document();
        let name = member.name();
        ActionClient::of_contract(document, name)
            .expect("the interface declares the action")
            .fire_goal(
                handle,
                &self.identity,
                &MemberBinding::of_contract(document, name).expect("a binding"),
                &self.daemon,
                &goal,
                DEFAULT_FEEDBACK_BOUND,
                GOAL_TIMEOUT,
            )
            .await
            .expect("the goal reaches the daemon")
    }

    /// The end of `goal`.
    pub(super) async fn end_of(&self, goal: &GoalHandle) -> GoalOutcome {
        goal.result(&self.handle(), RESULT_TIMEOUT)
            .await
            .expect("the goal ends")
    }
}

/// A member of a daemon interface, by its name.
pub(super) trait Member {
    fn name(&self) -> &'static str;
}

impl Member for RobotLeasesMember {
    fn name(&self) -> &'static str {
        Self::name(*self)
    }
}

impl Member for &'static str {
    fn name(&self) -> &'static str {
        self
    }
}

/// The next change that a follow of `changes` gives.
async fn next_change(follow: &mut GoalHandle) -> FleetChange {
    let feedback = tokio::time::timeout(RESULT_TIMEOUT, follow.next_feedback())
        .await
        .expect("a change comes")
        .expect("the follow goes on")
        .expect("the follow is open");
    serde_json::from_value(feedback).expect("the change parses")
}

/// The fleet of these tests, written under a new directory: the director, a
/// lease holder with the daemon target `fleet` of `robot_leases:v1` scoped to
/// `scope`, outside any copy, and the axis `robot`, whose option `real`
/// deploys `named_robot`, which implements `poses:v1` at three slots, as the
/// instance `arm_inst` of each copy, and whose
/// option `followed` deploys the follower as the instance `follower_inst` of
/// each copy, with no scope.
fn fleet_with_a_director(started: &StartedCoreNode, scope: &str) -> (tempfile::TempDir, PathBuf) {
    fleet_with_a_director_and_copies(started, scope, "")
}

/// The fleet of [`fleet_with_a_director`], whose launch starts `copies`, the
/// `deployments` entries of the copies beside the director.
fn fleet_with_a_director_and_copies(
    started: &StartedCoreNode,
    scope: &str,
    copies: &str,
) -> (tempfile::TempDir, PathBuf) {
    let directory = tempdir().unwrap();
    let director = write_node_config_with_options(
        directory.path(),
        "director",
        "v1",
        NodeConfigOptions {
            run_cmd: &["sleep", "300"],
            depends_on: FLEET_TARGET,
            interfaces: r#"{
                services: { consumes: [{ link_id: "fleet", name: "list" }] },
                actions: { consumes: [{ link_id: "fleet", name: "lease" }] },
            }"#,
            ..Default::default()
        },
    );
    let named_robot = write_node_config_with_options(
        directory.path(),
        "named_robot",
        "v1",
        NodeConfigOptions {
            run_cmd: &["sleep", "300"],
            implements: r#"[
                { name: "poses", tag: "v1", link_id: "left" },
                { name: "poses", tag: "v1", link_id: "right" },
                { name: "poses", tag: "v1", link_id: "fingers", cardinality: "zero_or_more" },
            ]"#,
            interfaces: r#"{ topics: { emits: [
                { link_id: "left", name: "pose" },
                { link_id: "right", name: "pose" },
                { link_id: "fingers", name: "pose" },
            ] } }"#,
            ..Default::default()
        },
    );
    let poses = directory.path().join("poses.json5");
    fs::write(&poses, POSES).unwrap();
    let follower = write_follower(directory.path());
    TestPackagesCache::new()
        .fs_entry("director", "v1", &director)
        .fs_entry("named_robot", "v1", &named_robot)
        .fs_entry("follower", "v1", &follower)
        .contract_fs_entry("poses", "v1", &poses, POSES)
        .write(&started.peppy_dirs);
    let launcher = directory.path().join("fleet.json5");
    fs::write(
        &launcher,
        format!(
            r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        deployments: [
            {{ source: {{ name: "director", tag: "v1" }}, instances: [
                {{ instance_id: "{DIRECTOR}", daemon_scopes: {{ fleet: {scope} }} }}
            ] }},
            {copies}
        ],
        components: [{{ name: "robot", cardinality: "zero_or_more", options: {{
            real: {{ deployments: [{{ source: {{ name: "named_robot", tag: "v1" }},
                instances: [{{ instance_id: "arm_inst" }}] }}] }},
            followed: {{ deployments: [{{ source: {{ name: "follower", tag: "v1" }},
                instances: [{{ instance_id: "follower_inst" }}] }}] }},
        }} }}]
    }}"#
        ),
    )
    .unwrap();
    (directory, launcher)
}

/// Launches the fleet with a director of `scope` and joins the copy
/// `alpha`.
async fn launched_with_alpha(
    started: &StartedCoreNode,
    scope: &str,
    launch_id: &str,
) -> (
    tempfile::TempDir,
    Vec<AbortOnDrop<peppylib::PeppyResult<()>>>,
) {
    let (directory, launcher) = fleet_with_a_director(started, scope);
    let mut responders = answer_readiness(started, "director", DIRECTOR).await;
    responders.extend(answer_readiness(started, "named_robot", ALPHA_ARM).await);
    execute(started, &fleet_launch(launcher, launch_id))
        .await
        .assert_completed();
    execute(started, &robot_goal("alpha", "real"))
        .await
        .assert_completed();
    (directory, responders)
}

/// The daemon holds the record of a launch from its commit point on: while
/// the launch waits for the start of the copy `alpha`, the director, an
/// instance of the launch, calls `robot_leases:v1` within its scope and takes the
/// lease of alpha, and the followers read the join of alpha.
#[tokio::test]
async fn an_instance_calls_robot_leases_within_its_scope_while_its_launch_starts() {
    let started = common::start_core_node_with_mock_messenger_and_no_ready_bound().await;
    let (_directory, launcher) = fleet_with_a_director_and_copies(
        &started,
        r#"{ members: ["list", "lease"] }"#,
        r#"{ robot: "real", instances: [{ instance_id: "alpha" }] }"#,
    );
    let command_line =
        RobotLeasesClient::sending_as(&started, core_node_api::names::COMMAND_LINE_INSTANCE_ID)
            .await;
    let mut changes = command_line.goal(RobotLeasesMember::Changes).await;
    let first = next_change(&mut changes).await;
    assert!(first.listing.robots.is_empty(), "no launch runs yet");
    let mut responders = answer_readiness(&started, "director", DIRECTOR).await;

    let launch = fleet_launch(launcher, "fleet-commit-test");
    let during_the_launch = async {
        let joined = next_change(&mut changes).await;
        assert_eq!(serde_json::to_value(joined.change).unwrap(), json!("join"));
        assert_eq!(joined.robot, "alpha");
        assert_eq!(
            serde_json::to_value(joined.listing.robots[0].software).unwrap(),
            json!("stopped"),
            "alpha has not started yet"
        );

        // A node calls the daemon once its process runs.
        common::wait_for_state(&started, DIRECTOR, node_stack::InstanceState::Running).await;
        let director = RobotLeasesClient::sending_as(&started, DIRECTOR).await;
        let robots: Vec<String> = director
            .listing()
            .await
            .robots
            .into_iter()
            .map(|robot| robot.name)
            .collect();
        assert_eq!(robots, ["alpha"], "the scope of the director holds");
        let lease = director.goal(RobotLeasesMember::Lease).await;
        director
            .call(
                RobotLeasesMember::Take,
                json!({ "robot": "alpha", "name": "first run" }),
            )
            .await
            .expect("the director takes alpha while the launch starts it");
        assert_eq!(
            command_line
                .check_move(ALPHA_ARM)
                .await
                .map(|(kind, _)| kind),
            Some("leased".to_owned()),
            "the move check knows the robot of the instance"
        );
        responders.extend(answer_readiness(&started, "named_robot", ALPHA_ARM).await);
        lease
    };
    let (end, _lease) = tokio::join!(execute(&started, &launch), during_the_launch);
    end.assert_completed();
    let listing = command_line.listing().await;
    assert_eq!(listing.leases.len(), 1);
    assert_eq!(listing.leases[0].holder, DIRECTOR);
    assert_eq!(
        serde_json::to_value(listing.robots[0].software).unwrap(),
        json!("running")
    );
}

/// The process of each instance of a copy runs before its join commits, so
/// a follower of the changes reads the robot that joined as running in the
/// change of its join, with no other change of the fleet.
#[tokio::test]
async fn a_follower_reads_the_software_of_a_robot_that_joined_as_running_in_its_join() {
    let started = start_core_node_with_mock_messenger().await;
    let (_directory, launcher) =
        fleet_with_a_director(&started, r#"{ members: ["list", "lease"] }"#);
    let mut responders = answer_readiness(&started, "director", DIRECTOR).await;
    execute(
        &started,
        &fleet_launch(launcher, "fleet-join-software-test"),
    )
    .await
    .assert_completed();
    let command_line =
        RobotLeasesClient::sending_as(&started, core_node_api::names::COMMAND_LINE_INSTANCE_ID)
            .await;
    let mut changes = command_line.goal(RobotLeasesMember::Changes).await;
    let first = next_change(&mut changes).await;
    assert!(first.listing.robots.is_empty(), "no copy joined yet");

    responders.extend(answer_readiness(&started, "named_robot", ALPHA_ARM).await);
    execute(&started, &robot_goal("alpha", "real"))
        .await
        .assert_completed();
    let joined = next_change(&mut changes).await;
    assert_eq!(serde_json::to_value(joined.change).unwrap(), json!("join"));
    assert_eq!(joined.robot, "alpha");
    assert_eq!(
        serde_json::to_value(joined.listing.robots[0].software).unwrap(),
        json!("running"),
        "the process of alpha runs before its join commits"
    );
}

/// The listing gives each robot with its software and the halt; the halt
/// refuses every move until it is cleared; and the daemon checks each call
/// against the scope of its sender.
#[tokio::test]
async fn the_fleet_lists_each_robot_and_the_halt_refuses_every_move_until_cleared() {
    let started = start_core_node_with_mock_messenger().await;
    let (_directory, _responders) =
        launched_with_alpha(&started, r#"{ members: ["list"] }"#, "fleet-listing-test").await;
    let command_line =
        RobotLeasesClient::sending_as(&started, core_node_api::names::COMMAND_LINE_INSTANCE_ID)
            .await;
    let director = RobotLeasesClient::sending_as(&started, DIRECTOR).await;

    let listing = director.listing().await;
    assert_eq!(listing.core_node, started.core_node_name);
    assert!(!listing.halted);
    let robots: Vec<(&str, &str)> = listing
        .robots
        .iter()
        .map(|robot| (robot.name.as_str(), robot.option.as_str()))
        .collect();
    assert_eq!(robots, [("alpha", "real")]);
    assert_eq!(
        serde_json::to_value(listing.robots[0].software).unwrap(),
        json!("running"),
        "every instance of the copy runs"
    );
    assert_eq!(listing.robots[0].instances[0].instance, ALPHA_ARM);
    let [poses] = listing.robots[0].contracts.as_slice() else {
        panic!("alpha implements one contract: {:?}", listing.robots[0]);
    };
    assert_eq!((poses.name.as_str(), poses.tag.as_str()), ("poses", "v1"));
    assert_eq!(poses.instances, ["arm_inst"]);
    let named_robot = listing
        .nodes
        .iter()
        .find(|node| node.name == "named_robot")
        .expect("the listing gives the node of alpha");
    let endpoints: Vec<(&str, &str)> = named_robot
        .endpoints
        .iter()
        .map(|endpoint| (endpoint.slot.as_str(), endpoint.contract.as_str()))
        .collect();
    assert_eq!(
        endpoints,
        [("left", "poses"), ("right", "poses")],
        "the slot of named endpoints is not listed"
    );

    let refusal = director.refusal(RobotLeasesMember::Halt, json!({})).await;
    assert_eq!(refusal.kind().as_str(), "rejected");
    assert!(
        refusal
            .message()
            .contains("has no daemon target of robot_leases:v1 whose scope gives `halt`"),
        "{}",
        refusal.message()
    );

    command_line
        .call(RobotLeasesMember::Halt, json!({}))
        .await
        .expect("the command line halts the stack");
    let listing = director.listing().await;
    assert!(listing.halted);
    assert!(
        listing.halted_by.contains("peppy-cli"),
        "{}",
        listing.halted_by
    );
    let (kind, _message) = director
        .check_move(ALPHA_ARM)
        .await
        .expect("the halt refuses the move");
    assert_eq!(kind, "halted");
    assert_eq!(
        command_line
            .check_move(DIRECTOR)
            .await
            .map(|(kind, _)| kind),
        Some("halted".to_owned()),
        "the halt refuses a call on an instance outside any copy too"
    );

    command_line
        .call(RobotLeasesMember::ClearHalt, json!({}))
        .await
        .expect("the command line clears the halt");
    assert_eq!(director.check_move(ALPHA_ARM).await, None);
    assert!(!director.listing().await.halted);
}

/// A lease holder takes a robot: the move check refuses every other client,
/// a removal of the robot by another client is refused, and the release
/// lets every client move it again. The follow of the changes gives each
/// change in order, the stop and the start of the software of the robot
/// included.
#[tokio::test]
async fn a_lease_holder_takes_a_robot_and_the_moves_follow_its_lease() {
    let started = start_core_node_with_mock_messenger().await;
    let (_directory, _responders) = launched_with_alpha(
        &started,
        r#"{ members: ["list", "lease", "changes"] }"#,
        "fleet-lease-test",
    )
    .await;
    let command_line =
        RobotLeasesClient::sending_as(&started, core_node_api::names::COMMAND_LINE_INSTANCE_ID)
            .await;
    let director = RobotLeasesClient::sending_as(&started, DIRECTOR).await;

    let mut changes = director.goal(RobotLeasesMember::Changes).await;
    let first = next_change(&mut changes).await;
    assert_eq!(
        serde_json::to_value(first.change).unwrap(),
        json!("listing")
    );

    let refusal = director
        .refusal(
            RobotLeasesMember::Take,
            json!({ "robot": "alpha", "name": "tidy" }),
        )
        .await;
    assert_eq!(
        refusal.kind().as_str(),
        "precondition_failed",
        "no lease goal runs: {}",
        refusal.message()
    );
    let _lease = director.goal(RobotLeasesMember::Lease).await;
    director
        .call(
            RobotLeasesMember::Take,
            json!({ "robot": "alpha", "name": "tidy" }),
        )
        .await
        .expect("the director takes alpha");
    let taken = next_change(&mut changes).await;
    assert_eq!(
        serde_json::to_value(taken.change).unwrap(),
        json!("lease_start")
    );
    assert_eq!(taken.robot, "alpha");
    assert_eq!(taken.listing.leases[0].holder, DIRECTOR);

    assert_eq!(director.check_move(ALPHA_ARM).await, None);
    let (kind, message) = command_line
        .check_move(ALPHA_ARM)
        .await
        .expect("another client may not move alpha");
    assert_eq!(kind, "leased");
    assert!(
        message.contains(DIRECTOR) && message.contains("tidy"),
        "{message}"
    );

    let refused_at =
        async |called: &str| command_line.check_move(called).await.map(|(kind, _)| kind);
    let part_of_alpha = format!("{DIRECTOR}/arms/alpha.left");
    assert_eq!(
        refused_at(&part_of_alpha).await,
        Some("leased".to_owned()),
        "an endpoint that an instance outside every copy offers for alpha is part of alpha"
    );
    assert_eq!(director.check_move(&part_of_alpha).await, None);
    for unleased in [
        DIRECTOR.to_owned(),
        format!("{DIRECTOR}/arms"),
        format!("{DIRECTOR}/arms/left"),
        format!("{DIRECTOR}/arms/bravo.left"),
    ] {
        assert_eq!(refused_at(&unleased).await, None, "{unleased}");
    }
    let malformed = command_line
        .refusal(RobotLeasesMember::CheckMove, json!({ "instance": "a//b" }))
        .await;
    assert_eq!(malformed.kind().as_str(), "rejected");

    let refused = refused_removal(&started, "alpha").await;
    assert_eq!(refused.kind().as_str(), "leased", "{}", refused.message());

    stop_alpha(&started).await;
    let stop = next_change(&mut changes).await;
    assert_eq!(
        serde_json::to_value(stop.change).unwrap(),
        json!("software_stop")
    );
    assert_eq!(stop.robot, "alpha");
    assert_eq!(
        serde_json::to_value(stop.listing.robots[0].software).unwrap(),
        json!("stopped")
    );

    director
        .call(RobotLeasesMember::Release, json!({ "robot": "alpha" }))
        .await
        .expect("the director releases alpha");
    let released = next_change(&mut changes).await;
    assert_eq!(
        serde_json::to_value(released.change).unwrap(),
        json!("lease_end")
    );
    assert_eq!(command_line.check_move(ALPHA_ARM).await, None);
}

/// Two lease holders ask at the same moment to take over a robot whose lease a
/// third one holds open: the daemon gives the robot to exactly one, and names
/// it to the other, until it ends its take-over or its `lease` goal ends.
#[tokio::test]
async fn one_of_two_lease_holders_takes_over_a_robot_whose_lease_is_open() {
    const HANDS: &str = "hands_inst";
    const HEADSET: &str = "headset_inst";
    let scope = r#"{ members: ["lease"] }"#;
    let started = start_core_node_with_mock_messenger().await;
    let commanders = format!(
        r#"{{ source: {{ name: "director", tag: "v1" }}, instances: [
            {{ instance_id: "{HANDS}", daemon_scopes: {{ fleet: {scope} }} }},
            {{ instance_id: "{HEADSET}", daemon_scopes: {{ fleet: {scope} }} }},
        ] }},"#
    );
    let (_directory, launcher) = fleet_with_a_director_and_copies(&started, scope, &commanders);
    let mut responders = answer_readiness(&started, "named_robot", ALPHA_ARM).await;
    for instance in [DIRECTOR, HANDS, HEADSET] {
        responders.extend(answer_readiness(&started, "director", instance).await);
    }
    execute(&started, &fleet_launch(launcher, "fleet-take-over-test"))
        .await
        .assert_completed();
    execute(&started, &robot_goal("alpha", "real"))
        .await
        .assert_completed();

    let director = RobotLeasesClient::sending_as(&started, DIRECTOR).await;
    let hands = RobotLeasesClient::sending_as(&started, HANDS).await;
    let headset = RobotLeasesClient::sending_as(&started, HEADSET).await;
    let _director_lease = director.goal(RobotLeasesMember::Lease).await;
    let hands_lease = hands.goal(RobotLeasesMember::Lease).await;
    let headset_lease = headset.goal(RobotLeasesMember::Lease).await;
    director
        .call(
            RobotLeasesMember::Take,
            json!({ "robot": "alpha", "name": "tidy" }),
        )
        .await
        .expect("the director takes alpha");

    let take_over =
        |number: u64| json!({ "robot": "alpha", "name": "teleop", "number": number.to_string() });
    let end = |number: u64| json!({ "robot": "alpha", "number": number.to_string() });
    let closed = headset
        .refusal(RobotLeasesMember::TakeOver, take_over(1))
        .await;
    assert_eq!(closed.kind().as_str(), "leased", "{}", closed.message());
    director
        .call(RobotLeasesMember::Open, json!({ "robot": "alpha" }))
        .await
        .expect("the director opens its lease");

    let (of_hands, of_headset) = tokio::join!(
        hands.call(RobotLeasesMember::TakeOver, take_over(1)),
        headset.call(RobotLeasesMember::TakeOver, take_over(1)),
    );
    let (driver, driver_lease, other) = match (of_hands, of_headset) {
        (Ok(_), Err(_)) => (&hands, hands_lease, &headset),
        (Err(_), Ok(_)) => (&headset, headset_lease, &hands),
        both => panic!("exactly one takes alpha over: {both:?}"),
    };
    let refused = other
        .refusal(RobotLeasesMember::TakeOver, take_over(1))
        .await;
    assert_eq!(refused.kind().as_str(), "taken_over");
    assert!(
        refused.message().contains(&driver.identity.instance_id)
            && refused.message().contains("teleop"),
        "{}",
        refused.message()
    );
    assert_eq!(director.check_move(ALPHA_ARM).await, None);

    driver
        .call(RobotLeasesMember::EndTakeOver, end(1))
        .await
        .expect("the driver ends its take-over");
    let late = driver
        .refusal(RobotLeasesMember::TakeOver, take_over(1))
        .await;
    assert_eq!(late.kind().as_str(), "precondition_failed");
    other
        .call(RobotLeasesMember::TakeOver, take_over(1))
        .await
        .expect("the robot is free");
    other
        .call(RobotLeasesMember::EndTakeOver, end(1))
        .await
        .expect("the other ends its take-over");

    driver
        .call(RobotLeasesMember::TakeOver, take_over(2))
        .await
        .expect("the driver takes alpha over again");
    driver_lease
        .cancel(&driver.handle(), GOAL_TIMEOUT)
        .await
        .expect("the daemon takes the cancel");
    driver.end_of(&driver_lease).await;
    other
        .call(RobotLeasesMember::TakeOver, take_over(2))
        .await
        .expect("the end of the lease goal of the driver frees the robot");
}

/// The node of a robot crashed, and is stopped and started again by hand while
/// the daemon still cleans up after its first process. The robot is listed as
/// running, and the end of that cleanup changes nothing.
#[tokio::test]
async fn a_robot_whose_node_is_started_again_by_hand_is_listed_as_running() {
    let started = start_core_node_with_mock_messenger().await;
    let (_directory, _responders) =
        launched_with_alpha(&started, r#"{ members: ["list"] }"#, "fleet-by-hand-test").await;
    let director = RobotLeasesClient::sending_as(&started, DIRECTOR).await;
    let software =
        async || serde_json::to_value(director.listing().await.robots[0].software).unwrap();

    let cleanup =
        common::HeldCleanup::after_a_crash_of(&started, ALPHA_ARM, alpha_pid(&started)).await;
    stop_alpha(&started).await;
    assert_eq!(software().await, json!("stopped"));
    common::run(&started, "named_robot", ALPHA_ARM, common::never()).await;
    assert_eq!(software().await, json!("running"));

    cleanup.finish_beside_the_next_process(&started).await;
    assert_eq!(software().await, json!("running"));
}

/// The pid of the instance of `alpha`, which runs.
fn alpha_pid(started: &StartedCoreNode) -> u32 {
    started
        .node_stack
        .find("named_robot", "v1")
        .expect("the robot node is in the stack")
        .read()
        .instances()
        .iter()
        .find(|instance| instance.instance_id().as_str() == ALPHA_ARM)
        .expect("the instance of alpha is in the stack")
        .pid()
        .expect("alpha runs")
}

/// Stops the instance of `alpha`, as `peppy node stop` does.
async fn stop_alpha(started: &StartedCoreNode) {
    poll_node_stop(
        &NodeStopRequest::new(ALPHA_ARM),
        &started.caller_handle,
        &started.core_node_name,
        CALLER_INSTANCE_ID,
        common::core_node_target(&started.core_node_name),
        &started.core_node_name,
        GOAL_TIMEOUT,
    )
    .await
    .unwrap_or_else(|error| panic!("alpha stops: {error}"));
}

/// No client takes the lease of a robot while a removal of it runs: the
/// removal checks the leases once, at its admission, and the robot leaves
/// the stack with no lease. The copy hears the shutdown request of the
/// removal and exits only when the test kills it, under a grace that
/// outlasts the test.
#[tokio::test]
async fn no_client_takes_the_lease_of_a_robot_that_a_removal_takes_off_the_stack() {
    let started = common::start_core_node_with_shutdown_grace(3600).await;
    let (_directory, launcher) = fleet_with_a_director_and_copies(
        &started,
        r#"{ members: ["list", "lease"] }"#,
        r#"{ robot: "real", instances: [{ instance_id: "alpha" }] }"#,
    );
    let mut responders = answer_readiness(&started, "director", DIRECTOR).await;
    responders.extend(answer_readiness(&started, "named_robot", ALPHA_ARM).await);
    execute(&started, &fleet_launch(launcher, "fleet-removal-test"))
        .await
        .assert_completed();
    let director = RobotLeasesClient::sending_as(&started, DIRECTOR).await;
    let _lease = director.goal(RobotLeasesMember::Lease).await;

    let messenger = MessengerHandle::from_shared(Arc::clone(&started.shared_messenger));
    let (_listener, shutdown) = peppylib::services::shutdown::listen_for_shutdown(
        &messenger,
        &started.core_node_name,
        ALPHA_ARM,
        common::test_node_target("named_robot"),
    )
    .await
    .unwrap();
    let alpha_pid = alpha_pid(&started);
    let removal = StackRemoveGoal::new(config::runtime::CopyName::new("alpha").unwrap());
    let (removed, ()) = tokio::join!(execute(&started, &removal), async {
        shutdown
            .await
            .expect("the removal asks the copy to shut down");
        let refusal = director
            .refusal(
                RobotLeasesMember::Take,
                json!({ "robot": "alpha", "name": "late run" }),
            )
            .await;
        assert_eq!(refusal.kind().as_str(), "precondition_failed");
        assert!(
            refusal.message().contains("a removal of it runs"),
            "{}",
            refusal.message()
        );
        std::process::Command::new("kill")
            .arg("-KILL")
            .arg(alpha_pid.to_string())
            .status()
            .expect("kill runs");
    });
    removed.assert_completed();
    let listing = director.listing().await;
    assert!(listing.robots.is_empty(), "alpha left the stack");
    assert!(listing.leases.is_empty(), "with no lease");
}

/// The failure of the removal of the copy `name` that the command line
/// sends.
async fn refused_removal(started: &StartedCoreNode, name: &str) -> Failure {
    refused_removal_goal(
        started,
        &StackRemoveGoal::new(config::runtime::CopyName::new(name).unwrap()),
    )
    .await
}

/// The failure of the removal `goal` that the command line sends.
async fn refused_removal_goal(started: &StartedCoreNode, goal: &StackRemoveGoal) -> Failure {
    let handle = send_daemon_goal(
        &started.caller_handle,
        &started.core_node_name,
        goal,
        GOAL_TIMEOUT,
    )
    .await
    .expect("the removal reaches the daemon");
    goal_answer(&handle, LaunchGoalResponse::decode, "goal response")
        .expect("decode the goal answer")
        .expect_err("the daemon refuses the removal")
}

/// Only the daemon names the client of a stack goal: a removal of another
/// sender that names the lease holder as its client is refused, and the
/// leased robot stays on the stack.
#[tokio::test]
async fn a_stack_goal_of_another_sender_does_not_act_for_a_lease_holder() {
    let started = start_core_node_with_mock_messenger().await;
    let (_directory, _responders) = launched_with_alpha(
        &started,
        r#"{ members: ["list", "lease"] }"#,
        "fleet-goal-client-test",
    )
    .await;
    let director = RobotLeasesClient::sending_as(&started, DIRECTOR).await;
    let _lease = director.goal(RobotLeasesMember::Lease).await;
    director
        .call(
            RobotLeasesMember::Take,
            json!({ "robot": "alpha", "name": "tidy" }),
        )
        .await
        .expect("the director takes alpha");

    let refusal = refused_removal_goal(
        &started,
        &StackRemoveGoal {
            client: Some(core_node_api::encoding::GoalClient {
                core_node: started.core_node_name.clone(),
                instance_id: DIRECTOR.to_owned(),
            }),
            ..StackRemoveGoal::new(config::runtime::CopyName::new("alpha").unwrap())
        },
    )
    .await;
    assert_eq!(refusal.kind().as_str(), "rejected");
    assert!(
        refusal
            .message()
            .contains("only the daemon names the client"),
        "{}",
        refusal.message()
    );
    let robots: Vec<String> = director
        .listing()
        .await
        .robots
        .into_iter()
        .map(|robot| robot.name)
        .collect();
    assert_eq!(robots, ["alpha"], "the leased robot stays");
}

/// The daemon refuses its raw goals, and its raw services that change the
/// stack, from an instance of the stack, and answers the services that
/// read. An instance that calls under the id of the command line is refused
/// before the daemon reads the sender.
#[tokio::test]
async fn the_daemon_refuses_its_raw_calls_that_change_the_stack_from_its_instances() {
    let started = start_core_node_with_mock_messenger().await;
    let (_directory, _responders) =
        launched_with_alpha(&started, r#"{ members: ["list"] }"#, "fleet-raw-calls-test").await;

    // The node calls as the command line, with its own key: the daemon
    // refuses the call before it reads the sender.
    let impersonation = poll(
        &StackResetRequest::new(),
        &started.handle_of(ALPHA_ARM),
        &started.core_node_name,
        CALLER_INSTANCE_ID,
        &started.core_node_name,
        GOAL_TIMEOUT,
    )
    .await
    .expect_err("a node does not reset the stack as the command line");
    let failure = impersonation.failure().expect("an error reply");
    assert_eq!(failure.kind().as_str(), "rejected");
    assert!(
        failure
            .message()
            .contains("does not verify with the key of `peppy-cli`"),
        "{}",
        failure.message()
    );

    let reset = poll(
        &StackResetRequest::new(),
        &started.handle_of(ALPHA_ARM),
        &started.core_node_name,
        ALPHA_ARM,
        &started.core_node_name,
        GOAL_TIMEOUT,
    )
    .await
    .expect_err("a node of the stack does not reset the stack");
    let failure = reset.failure().expect("an error reply");
    assert_eq!(failure.kind().as_str(), "rejected");
    assert!(
        failure
            .message()
            .contains("raw call `stack_reset` from `alpha_arm_inst`"),
        "{}",
        failure.message()
    );

    let removal = send_goal(
        &StackRemoveGoal::new(config::runtime::CopyName::new("alpha").unwrap()),
        &started.handle_of(DIRECTOR),
        &started.core_node_name,
        DIRECTOR,
        None,
        GOAL_TIMEOUT,
    )
    .await
    .expect("the goal reaches the daemon");
    let refusal = goal_answer(&removal, LaunchGoalResponse::decode, "goal response")
        .expect("decode the goal answer")
        .expect_err("a node of the stack does not remove a copy");
    assert!(
        refusal
            .message()
            .contains("raw call `stack_remove` from `director_inst`"),
        "{}",
        refusal.message()
    );

    poll(
        &StackListRequest::new(),
        &started.handle_of(DIRECTOR),
        &started.core_node_name,
        DIRECTOR,
        &started.core_node_name,
        GOAL_TIMEOUT,
    )
    .await
    .expect("a node of the stack reads the stack listing");
}

/// The coordinator takes a call of an instance as that instance only from
/// the machine where the launch places it: another machine of the
/// federation that gives the id of the director, with a key that its own
/// certificate proves, gets no scope, and reads the fleet as every sender
/// does.
#[tokio::test]
async fn another_machine_gets_no_scope_of_an_instance_that_this_machine_runs() {
    let started = start_core_node_with_mock_messenger().await;
    let (_directory, _responders) = launched_with_alpha(
        &started,
        r#"{ members: ["clear_halt"] }"#,
        "fleet-machine-test",
    )
    .await;

    RobotLeasesClient::sending_as(&started, DIRECTOR)
        .await
        .call(RobotLeasesMember::ClearHalt, json!({}))
        .await
        .expect("the scope of the director gives `clear_halt`");

    let impostor = RobotLeasesClient::from_machine(&started, "cn-other", DIRECTOR).await;
    let refusal = impostor
        .refusal(RobotLeasesMember::ClearHalt, json!({}))
        .await;
    assert_eq!(refusal.kind().as_str(), "rejected");
    assert!(
        refusal
            .message()
            .contains("has no daemon target of robot_leases:v1 whose scope gives `clear_halt`"),
        "{}",
        refusal.message()
    );
    assert_eq!(
        impostor.listing().await.robots[0].name,
        "alpha",
        "`list` answers every sender"
    );
}

/// A halt that a daemon before this one wrote keeps the stack halted from
/// the start of the daemon.
#[tokio::test]
async fn a_halt_on_disk_keeps_the_stack_halted_from_the_start() {
    let data_dir = new_test_data_dir();
    let halt = PeppyDirs::new(data_dir.path()).fleet_halt_path();
    fs::create_dir_all(halt.parent().unwrap()).unwrap();
    fs::write(&halt, r#"{ "halted_by": "`peppy-cli` on `cn-desk`" }"#).unwrap();
    let started = start_core_node_with_mock_messenger_on(data_dir).await;

    let command_line =
        RobotLeasesClient::sending_as(&started, core_node_api::names::COMMAND_LINE_INSTANCE_ID)
            .await;
    let listing = command_line.listing().await;
    assert!(listing.halted);
    assert_eq!(listing.halted_by, "`peppy-cli` on `cn-desk`");
    command_line
        .call(RobotLeasesMember::ClearHalt, json!({}))
        .await
        .expect("the command line clears the halt");
    assert!(!halt.exists(), "the end of the halt removes it from disk");
}

/// A daemon that runs a slice of a launch of another machine refuses the
/// calls of the daemon interfaces and names the coordinator, whose daemon
/// serves them.
#[tokio::test]
async fn a_participant_refuses_the_daemon_interfaces_and_names_the_coordinator() {
    let started = start_core_node_with_mock_messenger().await;
    started.slice_ownership.record_slice(
        core_node_api::encoding::LaunchIdentity::new("launch-of-the-desk", "cn-desk"),
        "desk-boot",
    );

    let command_line =
        RobotLeasesClient::sending_as(&started, core_node_api::names::COMMAND_LINE_INSTANCE_ID)
            .await;
    let refusal = command_line
        .refusal(RobotLeasesMember::List, json!({}))
        .await;
    assert_eq!(refusal.kind().as_str(), "precondition_failed");
    assert_eq!(
        refusal.message(),
        "this machine runs a slice of launch `launch-of-the-desk`, which `cn-desk` coordinates: \
         call the daemon of `cn-desk`"
    );
    let copies = InterfaceClient::of(
        &started,
        DaemonInterface::RobotMembership,
        core_node_api::names::COMMAND_LINE_INSTANCE_ID,
    )
    .await;
    assert_eq!(
        copies.refusal("list", json!({})).await.kind().as_str(),
        "precondition_failed"
    );
}

/// A lease ends when the `lease` goal of its holder ends, and a reset of the
/// stack ends every lease, each change in order.
#[tokio::test]
async fn a_lease_ends_with_its_goal_and_a_reset_ends_every_lease() {
    let started = start_core_node_with_mock_messenger().await;
    let (_directory, _responders) = launched_with_alpha(
        &started,
        r#"{ members: ["lease", "changes"] }"#,
        "fleet-lease-end-test",
    )
    .await;
    let director = RobotLeasesClient::sending_as(&started, DIRECTOR).await;
    let mut changes = director.goal(RobotLeasesMember::Changes).await;
    next_change(&mut changes).await;
    let take = || {
        director.call(
            RobotLeasesMember::Take,
            json!({ "robot": "alpha", "name": "tidy" }),
        )
    };

    let lease = director.goal(RobotLeasesMember::Lease).await;
    take().await.expect("the director takes alpha");
    assert_eq!(
        serde_json::to_value(next_change(&mut changes).await.change).unwrap(),
        json!("lease_start")
    );
    lease
        .cancel(&director.handle(), GOAL_TIMEOUT)
        .await
        .expect("the daemon takes the cancel");
    let ended = next_change(&mut changes).await;
    assert_eq!(
        serde_json::to_value(ended.change).unwrap(),
        json!("lease_end")
    );
    assert!(
        ended.listing.leases.is_empty(),
        "{:?}",
        ended.listing.leases
    );

    let _lease = director.goal(RobotLeasesMember::Lease).await;
    take().await.expect("the director takes alpha again");
    next_change(&mut changes).await;
    poll(
        &StackResetRequest::new(),
        &started.caller_handle,
        &started.core_node_name,
        CALLER_INSTANCE_ID,
        &started.core_node_name,
        GOAL_TIMEOUT,
    )
    .await
    .expect("the command line resets the stack");
    let mut kinds = Vec::new();
    while kinds.len() < 2 {
        let change = next_change(&mut changes).await;
        kinds.push(serde_json::to_value(change.change).unwrap());
    }
    assert_eq!(
        kinds,
        [json!("lease_end"), json!("removal")],
        "the reset ends the lease, then the robot leaves the stack"
    );
}

/// Waits until the process of `instance_id` runs with its own key, which it
/// holds from its spawn on, before its start ends.
async fn wait_for_its_key(started: &StartedCoreNode, instance_id: &str) {
    let name = Name::new(instance_id).expect("an instance id");
    poll_until(
        common::WAIT,
        &format!("`{instance_id}` runs with its key"),
        || {
            started
                .node_stack
                .find_instance_any_state(&name)?
                .credential_path()
                .map(|_| ())
        },
    )
    .await;
}

/// The kind of the refusal of `lease` to `client`, and its message.
async fn lease_refusal(client: &RobotLeasesClient<'_>) -> (String, String) {
    let goal = client.send_goal(RobotLeasesMember::Lease, json!({})).await;
    let refusal = goal.refusal().expect("the daemon refuses the lease");
    (
        refusal.kind().as_str().to_owned(),
        refusal.message().to_owned(),
    )
}

/// A node of a copy follows the fleet with no scope, from the start of its
/// process during its own join, before the daemon reads its scopes, and on
/// after the join: it reads the halt in its first listing, then the
/// `halt_end` of a clear and the `halt_start` of the next halt. Every member
/// that changes the fleet is refused to it.
#[tokio::test]
async fn a_node_of_a_copy_follows_the_fleet_from_its_own_join() {
    let started = start_core_node_with_mock_messenger().await;
    let (_directory, launcher) = fleet_with_a_director(&started, r#"{ members: ["list"] }"#);
    let mut responders = answer_readiness(&started, "director", DIRECTOR).await;
    execute(&started, &fleet_launch(launcher, "fleet-follower-test"))
        .await
        .assert_completed();
    let command_line =
        RobotLeasesClient::sending_as(&started, core_node_api::names::COMMAND_LINE_INSTANCE_ID)
            .await;
    command_line
        .call(RobotLeasesMember::Halt, json!({}))
        .await
        .expect("the command line halts the stack");

    let during_the_join = async {
        wait_for_its_key(&started, ALPHA_FOLLOWER).await;
        let follower = RobotLeasesClient::sending_as(&started, ALPHA_FOLLOWER).await;
        let mut changes = follower.goal(RobotLeasesMember::Changes).await;
        let first = next_change(&mut changes).await;
        assert_eq!(
            serde_json::to_value(first.change).unwrap(),
            json!("listing")
        );
        assert!(first.listing.halted, "the stack is halted");
        assert!(
            first.listing.robots.is_empty(),
            "the join of alpha has not committed yet"
        );
        assert!(follower.listing().await.halted, "`list` answers it too");
        let (kind, message) = lease_refusal(&follower).await;
        assert_eq!(kind, "rejected");
        assert!(
            message.contains("has no daemon target of robot_leases:v1 whose scope gives `lease`"),
            "{message}"
        );
        responders.extend(answer_readiness(&started, "follower", ALPHA_FOLLOWER).await);
        (follower, changes)
    };
    let join = robot_goal("alpha", "followed");
    let (end, (follower, mut changes)) = tokio::join!(execute(&started, &join), during_the_join);
    end.assert_completed();

    let joined = next_change(&mut changes).await;
    assert_eq!(serde_json::to_value(joined.change).unwrap(), json!("join"));
    assert_eq!(joined.robot, "alpha");
    assert_eq!(
        joined.listing.robots[0].instances[0].instance,
        ALPHA_FOLLOWER
    );

    command_line
        .call(RobotLeasesMember::ClearHalt, json!({}))
        .await
        .expect("the command line clears the halt");
    let cleared = next_change(&mut changes).await;
    assert_eq!(
        serde_json::to_value(cleared.change).unwrap(),
        json!("halt_end")
    );
    assert!(!cleared.listing.halted);

    command_line
        .call(RobotLeasesMember::Halt, json!({}))
        .await
        .expect("the command line halts the stack again");
    let halted = next_change(&mut changes).await;
    assert_eq!(
        serde_json::to_value(halted.change).unwrap(),
        json!("halt_start")
    );
    assert!(halted.listing.halted);
    assert!(
        halted.listing.halted_by.contains("peppy-cli"),
        "{}",
        halted.listing.halted_by
    );

    assert_eq!(lease_refusal(&follower).await.0, "rejected");
    let refusal = follower
        .refusal(RobotLeasesMember::ClearHalt, json!({}))
        .await;
    assert_eq!(refusal.kind().as_str(), "rejected");
    assert!(
        refusal
            .message()
            .contains("has no daemon target of robot_leases:v1 whose scope gives `clear_halt`"),
        "{}",
        refusal.message()
    );
}

/// A node that `peppy node run` starts alone, in no launch, reads the fleet
/// of the daemon that runs it: the members that read the fleet answer every
/// sender. It reads a halt as it comes, and the members that change the
/// fleet, which need a scope that no launch gave it, are refused.
#[tokio::test]
async fn a_node_run_alone_reads_the_fleet_of_its_daemon() {
    const LONE: &str = "lone_follower";
    let started = start_core_node_with_mock_messenger().await;
    let directory = tempdir().unwrap();
    let follower = write_follower(directory.path());
    common::send_node_add_then_build(
        &started.caller_handle,
        &started.core_node_name,
        follower.as_path(),
    )
    .await
    .expect("the follower is added and built");
    let _responders = answer_readiness(&started, "follower", LONE).await;
    let run = common::send_node_run_and_wait(
        &started.caller_handle,
        &started.core_node_name,
        common::default_instance_plan(LONE),
        "follower",
        "v1",
        &common::TIMEOUTS,
        None,
    )
    .await
    .expect("the run ends");
    assert!(matches!(run.end, GoalEnd::Completed(_)), "{:?}", run.end);

    let lone = RobotLeasesClient::sending_as(&started, LONE).await;
    let mut changes = lone.goal(RobotLeasesMember::Changes).await;
    let first = next_change(&mut changes).await;
    assert_eq!(first.listing.core_node, started.core_node_name);
    assert!(!first.listing.halted);
    assert_eq!(lone.listing().await.core_node, started.core_node_name);
    assert_eq!(
        lone.check_move("lone_follower").await,
        None,
        "`check_move` answers it"
    );
    let unknown = lone
        .refusal(
            RobotLeasesMember::Contract,
            json!({ "name": "limb_motion", "tag": "v1", "sha256": "0".repeat(64) }),
        )
        .await;
    assert_eq!(
        unknown.message(),
        format!(
            "this daemon holds no document of contract `limb_motion:v1` at sha256 `{}`",
            "0".repeat(64)
        ),
        "`contract` answers it, from the documents the daemon holds"
    );

    let command_line =
        RobotLeasesClient::sending_as(&started, core_node_api::names::COMMAND_LINE_INSTANCE_ID)
            .await;
    command_line
        .call(RobotLeasesMember::Halt, json!({}))
        .await
        .expect("the command line halts the stack");
    let halted = next_change(&mut changes).await;
    assert_eq!(
        serde_json::to_value(halted.change).unwrap(),
        json!("halt_start")
    );

    let refusal = lone.refusal(RobotLeasesMember::ClearHalt, json!({})).await;
    assert_eq!(refusal.kind().as_str(), "rejected");
    assert_eq!(lease_refusal(&lone).await.0, "rejected");
}

/// A process follows the fleet once: a later `changes` goal of the same
/// process ends the one before it, cancelled, and follows on.
#[tokio::test]
async fn a_later_changes_goal_of_a_process_replaces_the_one_before_it() {
    let started = start_core_node_with_mock_messenger().await;
    let (_directory, _responders) =
        launched_with_alpha(&started, r#"{ members: ["list"] }"#, "fleet-replace-test").await;
    let director = RobotLeasesClient::sending_as(&started, DIRECTOR).await;
    let process = director.handle();
    let first = director
        .send_goal_on(&process, RobotLeasesMember::Changes, json!({}))
        .await;
    let mut second = director
        .send_goal_on(&process, RobotLeasesMember::Changes, json!({}))
        .await;
    assert_eq!(
        director.end_of(&first).await,
        GoalOutcome::Cancelled {
            reason: "a later `changes` goal of the same process of the client replaced it"
                .to_owned(),
            result: json!({}),
        }
    );
    next_change(&mut second).await;
    RobotLeasesClient::sending_as(&started, core_node_api::names::COMMAND_LINE_INSTANCE_ID)
        .await
        .call(RobotLeasesMember::Halt, json!({}))
        .await
        .expect("the command line halts the stack");
    assert_eq!(
        serde_json::to_value(next_change(&mut second).await.change).unwrap(),
        json!("halt_start"),
        "the later goal follows on"
    );
}
