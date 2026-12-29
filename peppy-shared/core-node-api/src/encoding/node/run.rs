//! Encoding types for the `NodeRun` action (streaming version with feedback).

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::str::FromStr;

use capnp::message::Builder;
use config::node::{RestartDeclaration, RestartOrigin, RestartPolicy, RestartRequest};
use config::runtime::{NodeInstancePlan, SlotBindings};

use crate::node_capnp;
use crate::{NonEmptyPayload, Payload, Result};

use super::builder::FeedbackStream;
use crate::encoding::endpoints::{read_node_endpoints, write_node_endpoints};
use crate::encoding::{
    capnp_list_len, decode_message, encode_message, encode_message_non_empty, optional_text,
    read_text_list, write_text_list,
};
use crate::graph::InstanceEndpoint;

/// Goal message for the `NodeRun` action.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeRunGoal {
    /// What to start, NOT how it is wired into the mesh. See
    /// [`NodeInstancePlan`]: the receiving daemon owns the runtime identity of
    /// every node it spawns, so the messaging endpoint, `bound_core_node`, and
    /// the resolved framework values are added by the daemon, on every path
    /// including `peppy node run`. One assembly site, one invariant.
    pub instance_plan: NodeInstancePlan,
    /// SHA256 of the manifest the planner validated this instance against,
    /// which is the manifest the coordinator resolved for the whole launch.
    /// The spawning daemon refuses if the entity now in its stack hashes
    /// differently, so an entity replaced between the launch's add phase and
    /// this dispatch fails loudly rather than starting a node against a plan
    /// that was never checked for it.
    ///
    /// `None` on the in-process launch path, where planner and spawner are the
    /// same daemon reading the same entity under the same lock and there is no
    /// window to close.
    pub manifest_sha256: Option<String>,
    pub node_name: String,
    pub tag: String,
    pub env_vars: Vec<(String, String)>,
    pub timeout_secs: u64,
    /// See [`crate::encoding::NodeAddGoal::launch_id`].
    pub launch_id: Option<String>,
    /// The core nodes to tell when a process of this instance starts and ends:
    /// the coordinator of the launch when the instance runs on another machine.
    pub lifecycle_watchers: Vec<String>,
    /// The launcher's or the flag's say on the instance's restart policy;
    /// the daemon resolves it against the node's own manifest.
    pub restart: RestartRequest,
    /// The names of the launch variables the instance takes, in name order.
    /// The spawning daemon gives the instance the value of each one that
    /// `env_vars` leaves out and that the daemon itself holds by name.
    pub launch_variables: Vec<String>,
}

impl NodeRunGoal {
    pub fn new(
        instance_plan: NodeInstancePlan,
        node_name: impl Into<String>,
        tag: impl Into<String>,
        timeout_secs: u64,
    ) -> Self {
        Self {
            instance_plan,
            manifest_sha256: None,
            node_name: node_name.into(),
            tag: tag.into(),
            env_vars: Vec::new(),
            timeout_secs,
            launch_id: None,
            lifecycle_watchers: Vec::new(),
            restart: RestartRequest::Unset,
            launch_variables: Vec::new(),
        }
    }

    /// Pins the manifest the planner validated against. Set by a coordinator
    /// dispatching to a peer; left unset on the in-process launch path.
    #[must_use]
    pub fn with_manifest_sha256(mut self, manifest_sha256: impl Into<String>) -> Self {
        self.manifest_sha256 = Some(manifest_sha256.into());
        self
    }

    #[must_use]
    pub fn with_env_vars(mut self, env_vars: Vec<(String, String)>) -> Self {
        self.env_vars = env_vars;
        self
    }

    /// Marks this goal as one step of a federated launch's dispatch, so the
    /// receiving daemon accepts it while reserved for that launch.
    #[must_use]
    pub fn with_launch_id(mut self, launch_id: impl Into<String>) -> Self {
        self.launch_id = Some(launch_id.into());
        self
    }

    /// Names the daemons that watch this instance, so the daemon that spawns
    /// it can report its lifecycle to them.
    #[must_use]
    pub fn with_lifecycle_watchers(mut self, lifecycle_watchers: Vec<String>) -> Self {
        self.lifecycle_watchers = lifecycle_watchers;
        self
    }

    #[must_use]
    pub fn with_restart(mut self, restart: RestartRequest) -> Self {
        self.restart = restart;
        self
    }

    #[must_use]
    pub fn with_launch_variables(mut self, launch_variables: Vec<String>) -> Self {
        self.launch_variables = launch_variables;
        self
    }

    /// The goal of the next process of a `restarting` instance: this goal's
    /// arguments, environment, clock and restart request, with what the slot
    /// holds now: its bindings and the watchers its last exit took, as joins
    /// and removals edited them.
    #[must_use]
    pub fn for_respawn(&self, slot_bindings: SlotBindings, watchers: Vec<String>) -> Self {
        let mut goal = self.clone();
        goal.instance_plan.slot_bindings = slot_bindings;
        goal.lifecycle_watchers = watchers;
        goal
    }

    /// Builds a goal for in-process execution that bypasses the action-loop
    /// gate (see `services::stack::launch::start_node_directly`). The
    /// `timeout_secs` field feeds the gate's busy-reporting and is unread on
    /// this path, so it is zero by construction.
    pub fn for_internal_execution(
        instance_plan: NodeInstancePlan,
        node_name: impl Into<String>,
        tag: impl Into<String>,
    ) -> Self {
        Self::new(instance_plan, node_name, tag, 0)
    }

    pub fn encode(&self) -> Result<Payload> {
        let instance_plan_json5 = json5::to_string(&self.instance_plan)
            .map_err(|e| crate::Error::Encoding(format!("NodeRunGoal.instance_plan: {e}")))?;
        let mut builder = Builder::new_default();
        {
            let mut goal = builder.init_root::<node_capnp::node_run_goal::Builder<'_>>();
            goal.set_instance_plan_json5(&instance_plan_json5);
            goal.set_manifest_sha256(self.manifest_sha256.as_deref().unwrap_or(""));
            goal.set_launch_id(self.launch_id.as_deref().unwrap_or(""));

            let watcher_count = capnp_list_len(
                self.lifecycle_watchers.len(),
                "NodeRunGoal.lifecycle_watchers",
            )?;
            write_text_list(
                goal.reborrow().init_lifecycle_watchers(watcher_count),
                &self.lifecycle_watchers,
            );
            goal.set_node_name(&self.node_name);
            goal.set_tag(&self.tag);

            let env_var_count = capnp_list_len(self.env_vars.len(), "NodeRunGoal.env_vars")?;
            super::write_env_vars(goal.reborrow().init_env_vars(env_var_count), &self.env_vars);

            goal.reborrow().set_timeout_secs(self.timeout_secs);

            write_restart_request(goal.reborrow().init_restart(), self.restart);

            let variable_count =
                capnp_list_len(self.launch_variables.len(), "NodeRunGoal.launch_variables")?;
            write_text_list(
                goal.reborrow().init_launch_variables(variable_count),
                &self.launch_variables,
            );
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let goal = reader.get_root::<node_capnp::node_run_goal::Reader<'_>>()?;

        let env_vars = super::read_env_vars(goal.get_env_vars()?)?;

        // Cap'n Proto defaults an absent field to the empty string, so a goal
        // from a peppy that still ships an assembled runtime config decodes
        // here with no plan at all. Left unchecked that would spawn a node
        // under a defaulted identity. Refuse, and name the fix.
        let instance_plan_json5 = goal.get_instance_plan_json5()?.to_str()?;
        if instance_plan_json5.is_empty() {
            return Err(crate::Error::Decoding(
                "NodeRunGoal.instance_plan is empty: this goal came from a peppy that still \
                 assembles runtime configs caller-side. Upgrade the caller to the same version \
                 as this daemon."
                    .to_owned(),
            ));
        }
        let instance_plan: NodeInstancePlan = json5::from_str(instance_plan_json5)
            .map_err(|e| crate::Error::Decoding(format!("NodeRunGoal.instance_plan: {e}")))?;

        Ok(Self {
            instance_plan,
            manifest_sha256: optional_text(goal.get_manifest_sha256()?.to_str()?),
            launch_id: optional_text(goal.get_launch_id()?.to_str()?),
            lifecycle_watchers: read_text_list(goal.get_lifecycle_watchers()?)?,
            node_name: goal.get_node_name()?.to_str()?.to_owned(),
            tag: goal.get_tag()?.to_str()?.to_owned(),
            env_vars,
            timeout_secs: goal.get_timeout_secs(),
            restart: read_restart_request(goal.get_restart()?)?,
            launch_variables: read_text_list(goal.get_launch_variables()?)?,
        })
    }
}

/// Writes a restart request: an empty policy for `Unset`, else the policy,
/// the level that wrote it and its cap (0 for none).
fn write_restart_request(
    mut builder: node_capnp::restart_request::Builder<'_>,
    request: RestartRequest,
) {
    let Some(written) = request.written() else {
        return;
    };
    let (policy, max_restarts) = declaration_on_wire(written.declaration);
    builder.set_policy(policy);
    builder.set_origin(written.origin.as_str());
    builder.set_max_restarts(max_restarts);
}

/// A policy and its cap as the wire carries them: the policy's text and the
/// cap, 0 for none. [`read_declaration`] is its inverse.
pub(super) fn declaration_on_wire(declaration: RestartDeclaration) -> (&'static str, u32) {
    (
        declaration.policy().as_str(),
        declaration.max_restarts().map_or(0, NonZeroU32::get),
    )
}

/// Reads a policy and its cap as the wire carries them: an empty policy is
/// none, and carries no cap. A policy the daemon does not know, a cap on
/// `never` and a cap with no policy are decode errors.
pub(super) fn read_declaration(
    policy: &str,
    max_restarts: u32,
) -> Result<Option<RestartDeclaration>> {
    let decoding = |e: config::ParsingError| crate::Error::Decoding(e.to_string());
    if policy.is_empty() {
        return match max_restarts {
            0 => Ok(None),
            cap => Err(crate::Error::Decoding(format!(
                "a `max_restarts` of {cap} arrived with no policy"
            ))),
        };
    }
    let policy = RestartPolicy::from_str(policy).map_err(decoding)?;
    RestartDeclaration::new(policy, NonZeroU32::new(max_restarts))
        .map(Some)
        .map_err(|refusal| crate::Error::Decoding(refusal.to_string()))
}

/// Inverse of [`write_restart_request`]. A policy the daemon does not know,
/// an origin other than the three a request carries, or a cap on `never`
/// is a decode error.
fn read_restart_request(reader: node_capnp::restart_request::Reader<'_>) -> Result<RestartRequest> {
    let Some(declaration) =
        read_declaration(reader.get_policy()?.to_str()?, reader.get_max_restarts())?
    else {
        return Ok(RestartRequest::Unset);
    };
    let origin = RestartOrigin::from_str(reader.get_origin()?.to_str()?)
        .map_err(|e| crate::Error::Decoding(e.to_string()))?;
    match origin {
        RestartOrigin::Instance => Ok(RestartRequest::Instance(declaration)),
        RestartOrigin::Flag => Ok(RestartRequest::Flag(declaration)),
        RestartOrigin::LauncherRoot => Ok(RestartRequest::LauncherRoot(declaration)),
        RestartOrigin::Node | RestartOrigin::Default => Err(crate::Error::Decoding(format!(
            "`{origin}` is not an origin a restart request carries: `instance`, `flag` or \
                 `launcher_root`"
        ))),
    }
}

/// The goal response of an accepted node run: where the daemon writes the
/// run's log. The daemon refuses a goal in the goal envelope, with a failure
/// kind and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRunGoalResponse {
    pub log_path: PathBuf,
}

impl NodeRunGoalResponse {
    pub fn new(log_path: impl Into<PathBuf>) -> Self {
        Self {
            log_path: log_path.into(),
        }
    }

    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut response =
                builder.init_root::<node_capnp::node_run_goal_response::Builder<'_>>();
            response.set_log_path(self.log_path.to_string_lossy().as_ref());
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let response = reader.get_root::<node_capnp::node_run_goal_response::Reader<'_>>()?;
        Ok(Self {
            log_path: PathBuf::from(response.get_log_path()?.to_str()?),
        })
    }
}

/// Feedback message for the `NodeRun` action.
/// Represents a single line of output from the `run_cmd` process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRunFeedback {
    pub stream: FeedbackStream,
    /// The line of output
    pub line: String,
}

impl NodeRunFeedback {
    pub fn from_stream(stream: FeedbackStream, line: impl Into<String>) -> Self {
        Self {
            stream,
            line: line.into(),
        }
    }

    pub fn stdout(line: impl Into<String>) -> Self {
        Self::from_stream(FeedbackStream::Stdout, line)
    }

    pub fn stderr(line: impl Into<String>) -> Self {
        Self::from_stream(FeedbackStream::Stderr, line)
    }

    pub fn warning(line: impl Into<String>) -> Self {
        Self::from_stream(FeedbackStream::Warning, line)
    }

    pub fn is_stdout(&self) -> bool {
        self.stream == FeedbackStream::Stdout
    }

    pub fn is_stderr(&self) -> bool {
        self.stream == FeedbackStream::Stderr
    }

    pub fn is_warning(&self) -> bool {
        self.stream == FeedbackStream::Warning
    }

    pub fn encode(&self) -> Result<NonEmptyPayload> {
        let mut builder = Builder::new_default();
        {
            let mut feedback = builder.init_root::<node_capnp::node_run_feedback::Builder<'_>>();
            feedback.set_stream(self.stream.to_capnp());
            feedback.set_line(&self.line);
        }
        encode_message_non_empty(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let feedback = reader.get_root::<node_capnp::node_run_feedback::Reader<'_>>()?;
        Ok(Self {
            stream: FeedbackStream::from_capnp(feedback.get_stream()?),
            line: feedback.get_line()?.to_str()?.to_owned(),
        })
    }
}

/// The result of a completed node run: the started process and the
/// endpoints it serves. A failed run gives a failure kind and a message, and
/// no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRunResult {
    /// Process ID of the started node (None if not available).
    pub pid: Option<u32>,
    /// The endpoints the started instance serves, in label order, as the
    /// daemon hosting it expanded them; empty for a node that declares none.
    pub endpoints: Vec<InstanceEndpoint>,
}

impl NodeRunResult {
    /// The result of a start whose process is `pid`.
    pub fn started(pid: u32) -> Self {
        Self {
            pid: Some(pid),
            endpoints: Vec::new(),
        }
    }

    /// The endpoints the started instance serves.
    #[must_use]
    pub fn with_endpoints(mut self, endpoints: Vec<InstanceEndpoint>) -> Self {
        self.endpoints = endpoints;
        self
    }

    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut result = builder.init_root::<node_capnp::node_run_result::Builder<'_>>();
            result.set_pid(self.pid.unwrap_or(0));
            let endpoint_count = capnp_list_len(self.endpoints.len(), "NodeRunResult.endpoints")?;
            write_node_endpoints(result.init_endpoints(endpoint_count), &self.endpoints)?;
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let result = reader.get_root::<node_capnp::node_run_result::Reader<'_>>()?;
        let pid = Some(result.get_pid()).filter(|pid| *pid != 0);
        Ok(Self {
            pid,
            endpoints: read_node_endpoints(result.get_endpoints()?)?,
        })
    }
}

impl crate::encoding::Wire for NodeRunGoal {
    type Root = node_capnp::node_run_goal::Owned;
}

impl crate::encoding::Wire for NodeRunGoalResponse {
    type Root = node_capnp::node_run_goal_response::Owned;
}

impl crate::encoding::Wire for NodeRunFeedback {
    type Root = node_capnp::node_run_feedback::Owned;
}

impl crate::encoding::Wire for NodeRunResult {
    type Root = node_capnp::node_run_result::Owned;
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::runtime::ProducerRef;
    use std::collections::BTreeMap;

    // --- NodeRunGoal ---

    fn plan(instance_id: &str) -> NodeInstancePlan {
        NodeInstancePlan::new(config::runtime::Name::new(instance_id).expect("valid name"))
    }

    /// A publisher binding, so a plan on the wire carries a whole clock
    /// identity: the domain's name, its machine and its incarnation.
    fn sim_clock() -> config::runtime::ClockBinding {
        config::runtime::ClockBinding::publisher(config::runtime::ClockDomainId::new(
            config::runtime::Name::new("robot").expect("valid name"),
            config::runtime::CoreNodeName::new("cn-sim").expect("valid core node name"),
            config::runtime::ClockIncarnation::try_from(7).expect("non-zero"),
        ))
    }

    #[test]
    fn node_run_goal_new_has_empty_env_vars() {
        let goal = NodeRunGoal::new(plan("inst_1"), "node", "tag", 30);
        assert_eq!(goal.instance_plan.instance_id.as_str(), "inst_1");
        assert_eq!(goal.node_name, "node");
        assert_eq!(goal.tag, "tag");
        assert!(goal.env_vars.is_empty());
        assert_eq!(goal.timeout_secs, 30);
        assert_eq!(goal.manifest_sha256, None);
    }

    #[test]
    fn node_run_goal_roundtrip_empty_env_vars() {
        let goal = NodeRunGoal::new(plan("inst_1"), "node", "tag", 30);
        let encoded = goal.encode().expect("encode");
        let decoded = NodeRunGoal::decode(&encoded).expect("decode");
        assert_eq!(decoded, goal);
        assert!(decoded.env_vars.is_empty());
    }

    #[test]
    fn node_run_goal_roundtrip_instance_plan_fields() {
        let goal = NodeRunGoal::new(
            NodeInstancePlan {
                clock: sim_clock(),
                slot_bindings: BTreeMap::from([(
                    "camera".to_owned(),
                    config::runtime::BoundProducers::try_from(vec![ProducerRef::new(
                        "cn-robot-7",
                        "wrist_cam_inst",
                    )])
                    .expect("one producer is a valid set"),
                )]),
                daemon_scopes: BTreeMap::from([(
                    "stack".to_owned(),
                    serde_json::json!({ "max_copies": 4, "options": [] }),
                )]),
                ..plan("planner_inst")
            },
            "deliberative_planner",
            "v1",
            30,
        )
        .with_manifest_sha256("a".repeat(64));

        let encoded = goal.encode().expect("encode");
        let decoded = NodeRunGoal::decode(&encoded).expect("decode");
        assert_eq!(decoded, goal);
        assert_eq!(decoded.instance_plan.clock, sim_clock());
        assert_eq!(
            decoded.instance_plan.daemon_scopes["stack"]["max_copies"],
            4
        );
        assert_eq!(
            decoded.instance_plan.slot_bindings["camera"].as_slice()[0]
                .producer
                .core_node,
            "cn-robot-7"
        );
        assert_eq!(decoded.manifest_sha256, Some("a".repeat(64)));
    }

    /// A cross-daemon producer binding is carried the same way a local one is:
    /// the `ProducerRef` already names its core node, so nothing at the point
    /// of use records which machine the producer sits on.
    #[test]
    fn node_run_goal_carries_producers_on_other_core_nodes() {
        let goal = NodeRunGoal::new(
            NodeInstancePlan {
                slot_bindings: BTreeMap::from([(
                    "scene".to_owned(),
                    config::runtime::BoundProducers::try_from(vec![ProducerRef::new(
                        "cn-robot-7",
                        "wrist_cam_inst",
                    )])
                    .expect("one producer is a valid set"),
                )]),
                ..plan("planner_inst")
            },
            "deliberative_planner",
            "v1",
            0,
        );
        let decoded = NodeRunGoal::decode(&goal.encode().expect("encode")).expect("decode");
        assert_eq!(decoded, goal);
    }

    /// The break with pre-federation callers is enforced here, not by the
    /// codec: Cap'n Proto defaults an absent field to the empty string, so a
    /// goal that still ships an assembled runtime config would otherwise
    /// decode into a defaulted plan and spawn a node under the wrong identity.
    #[test]
    fn node_run_goal_decode_rejects_a_goal_carrying_no_instance_plan() {
        let mut builder = Builder::new_default();
        {
            let mut goal = builder.init_root::<node_capnp::node_run_goal::Builder<'_>>();
            goal.set_node_name("node");
            goal.set_tag("tag");
        }
        let encoded = encode_message(&builder).expect("encode");
        let error = NodeRunGoal::decode(&encoded).expect_err("a goal with no plan must fail");
        assert!(
            error.to_string().contains("instance_plan is empty"),
            "got: {error}"
        );
        assert!(
            error.to_string().contains("assembles runtime configs"),
            "the message must name the version gap, got: {error}"
        );
    }

    /// Pins tenet 9 at the type level: a daemon owns the runtime identity of
    /// every node it spawns, so nothing a requester sends may name a messaging
    /// endpoint or a daemon. This holds for `peppy node run` exactly as it does
    /// for a federated dispatch, which is what makes the invariant checkable in
    /// one place instead of two.
    #[test]
    fn an_instance_plan_names_no_endpoint_and_no_daemon() {
        let serialized = json5::to_string(&plan("inst_1")).expect("serialize");

        for forbidden in [
            "messaging_host",
            "messaging_port",
            "bound_core_node",
            "discovery",
            "lifecycle",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "an instance plan must not carry `{forbidden}`, got: {serialized}"
            );
        }
    }

    #[test]
    fn node_run_goal_roundtrip_populated_env_vars() {
        let goal = NodeRunGoal::new(plan("inst_1"), "node", "tag", 42).with_env_vars(vec![
            ("KEY1".to_owned(), "VAL1".to_owned()),
            ("KEY2".to_owned(), "VAL2".to_owned()),
        ]);
        let encoded = goal.encode().expect("encode");
        let decoded = NodeRunGoal::decode(&encoded).expect("decode");
        assert_eq!(decoded, goal);
        assert_eq!(
            decoded.env_vars,
            vec![
                ("KEY1".to_owned(), "VAL1".to_owned()),
                ("KEY2".to_owned(), "VAL2".to_owned()),
            ]
        );
    }

    #[test]
    fn node_run_goal_for_internal_execution_has_zero_timeout() {
        let goal = NodeRunGoal::for_internal_execution(plan("inst_1"), "node", "tag");
        assert_eq!(goal.timeout_secs, 0);
        assert!(goal.env_vars.is_empty());
        // The in-process path has no preflight/dispatch window to close, so it
        // pins no manifest.
        assert_eq!(goal.manifest_sha256, None);
        let encoded = goal.encode().expect("encode");
        let decoded = NodeRunGoal::decode(&encoded).expect("decode");
        assert_eq!(decoded, goal);
    }

    /// A dispatched start names the launch that reserved the machine; a
    /// user-typed one names nothing. The receiving daemon tells them apart by
    /// exactly this field, so it has to survive the wire.
    #[test]
    fn node_run_goal_round_trips_the_launch_it_belongs_to() {
        let dispatched = NodeRunGoal::new(plan("inst_1"), "node", "tag", 30)
            .with_launch_id("launch-abc123")
            .with_lifecycle_watchers(vec!["cn-atlas".to_owned()]);
        let decoded = NodeRunGoal::decode(&dispatched.encode().expect("encode")).expect("decode");
        assert_eq!(decoded.launch_id.as_deref(), Some("launch-abc123"));
        assert_eq!(decoded.lifecycle_watchers, ["cn-atlas"]);
        assert_eq!(decoded, dispatched);

        let typed = NodeRunGoal::new(plan("inst_1"), "node", "tag", 30);
        let decoded = NodeRunGoal::decode(&typed.encode().expect("encode")).expect("decode");
        assert_eq!(
            decoded.launch_id, None,
            "a goal nobody dispatched must not claim a launch"
        );
        assert!(decoded.lifecycle_watchers.is_empty());
    }

    /// The names of the launch variables an instance takes survive the wire,
    /// so the daemon that spawns it on another machine knows which of its own
    /// values the instance takes; a goal that names none decodes with none.
    #[test]
    fn node_run_goal_round_trips_the_launch_variables_it_names() {
        let named =
            NodeRunGoal::new(plan("inst_1"), "node", "tag", 30).with_launch_variables(vec![
                "GEMINI_API_KEY".to_owned(),
                "OPENAI_COMPATIBLE_API_BASE".to_owned(),
            ]);
        let decoded = NodeRunGoal::decode(&named.encode().expect("encode")).expect("decode");
        assert_eq!(
            decoded.launch_variables,
            ["GEMINI_API_KEY", "OPENAI_COMPATIBLE_API_BASE"]
        );
        assert_eq!(decoded, named);

        let unnamed = NodeRunGoal::new(plan("inst_1"), "node", "tag", 30);
        let decoded = NodeRunGoal::decode(&unnamed.encode().expect("encode")).expect("decode");
        assert!(decoded.launch_variables.is_empty());
    }

    #[test]
    fn node_run_goal_decode_rejects_malformed_bytes() {
        NodeRunGoal::decode(&[0xde, 0xad, 0xbe, 0xef]).unwrap_err();
    }

    /// Each level's request survives the wire with its cap; a goal that
    /// writes none decodes as unset.
    #[test]
    fn node_run_goal_restart_request_round_trips() {
        let capped = RestartDeclaration::new(RestartPolicy::OnFailure, NonZeroU32::new(5))
            .expect("a cap on a restarting policy");
        let plain = RestartDeclaration::policy_only(RestartPolicy::Always);
        for request in [
            RestartRequest::Unset,
            RestartRequest::Instance(capped),
            RestartRequest::Flag(plain),
            RestartRequest::LauncherRoot(capped),
        ] {
            let goal = NodeRunGoal::new(plan("inst_1"), "node", "tag", 30).with_restart(request);
            let decoded = NodeRunGoal::decode(&goal.encode().expect("encode")).expect("decode");
            assert_eq!(decoded.restart, request);
            assert_eq!(decoded, goal);
        }
    }

    /// The goal of a respawn keeps everything of the first goal but its
    /// bindings and its watchers, which it takes from the slot.
    #[test]
    fn for_respawn_takes_what_the_slot_holds() {
        let bound = |instance_id: &str| {
            BTreeMap::from([(
                "arms".to_owned(),
                config::runtime::BoundProducers::try_from(vec![ProducerRef::new(
                    "core",
                    instance_id,
                )])
                .unwrap(),
            )])
        };
        let mut goal = NodeRunGoal::new(
            NodeInstancePlan {
                slot_bindings: bound("alpha"),
                ..plan("inst_1")
            },
            "node",
            "tag",
            30,
        )
        .with_restart(RestartRequest::Flag(RestartDeclaration::policy_only(
            RestartPolicy::OnFailure,
        )));
        goal.env_vars = vec![("SPEED".to_owned(), "3".to_owned())];
        goal.launch_variables = vec!["GEMINI_API_KEY".to_owned()];
        goal.lifecycle_watchers = vec!["cn-b".to_owned()];

        let respawn = goal.for_respawn(bound("bravo"), vec!["cn-c".to_owned()]);
        assert_eq!(respawn.instance_plan.slot_bindings, bound("bravo"));
        assert_eq!(respawn.lifecycle_watchers, ["cn-c"]);
        assert_eq!(respawn.launch_variables, ["GEMINI_API_KEY"]);
        assert_eq!(
            NodeRunGoal {
                instance_plan: NodeInstancePlan {
                    slot_bindings: goal.instance_plan.slot_bindings.clone(),
                    ..respawn.instance_plan.clone()
                },
                lifecycle_watchers: goal.lifecycle_watchers.clone(),
                ..respawn
            },
            goal,
            "everything else is the first goal's"
        );
    }

    /// A request names a policy the daemon knows and one of the three levels a
    /// launcher or a flag writes; another origin, a cap on `never`, a cap with
    /// no policy and an unknown policy are refused at decode.
    #[test]
    fn node_run_goal_refuses_a_restart_request_it_cannot_resolve() {
        let cases = [
            (
                "on_failure",
                "node",
                0,
                "`node` is not an origin a restart request carries: `instance`, `flag` or \
                 `launcher_root`",
            ),
            (
                "never",
                "flag",
                2,
                "`max_restarts` takes a policy that restarts",
            ),
            ("", "", 3, "a `max_restarts` of 3 arrived with no policy"),
            ("sometimes", "instance", 0, "got `sometimes`"),
        ];
        for (policy, origin, max_restarts, refusal) in cases {
            let mut builder = Builder::new_default();
            {
                let mut goal = builder.init_root::<node_capnp::node_run_goal::Builder<'_>>();
                goal.set_instance_plan_json5(
                    json5::to_string(&plan("inst_1")).expect("a plan serializes"),
                );
                let mut restart = goal.init_restart();
                restart.set_policy(policy);
                restart.set_origin(origin);
                restart.set_max_restarts(max_restarts);
            }
            let bytes = encode_message(&builder).expect("encode");
            let error = NodeRunGoal::decode(&bytes).expect_err(refusal);
            assert!(
                error.to_string().contains(refusal),
                "{policy} / {origin} / {max_restarts}: {error}"
            );
        }
    }

    // --- NodeRunGoalResponse ---

    #[test]
    fn node_run_goal_response_roundtrip() {
        let response = NodeRunGoalResponse::new("/var/log/run.log");
        assert_eq!(response.log_path, PathBuf::from("/var/log/run.log"));
        let encoded = response.encode().expect("encode");
        let decoded = NodeRunGoalResponse::decode(&encoded).expect("decode");
        assert_eq!(decoded, response);
    }

    #[test]
    fn node_run_goal_response_decode_rejects_malformed_bytes() {
        NodeRunGoalResponse::decode(&[0xde, 0xad, 0xbe, 0xef]).unwrap_err();
    }

    // --- NodeRunFeedback ---

    #[test]
    fn node_run_feedback_from_stream_roundtrip() {
        let feedback = NodeRunFeedback::from_stream(FeedbackStream::Stdout, "line");
        assert_eq!(feedback.stream, FeedbackStream::Stdout);
        assert_eq!(feedback.line, "line");
        let encoded = feedback.encode().expect("encode");
        let decoded = NodeRunFeedback::decode(&encoded.into_inner()).expect("decode");
        assert_eq!(decoded, feedback);
    }

    /// Each constructor sets exactly the predicate of its stream, before and
    /// after the trip.
    #[test]
    fn node_run_feedback_predicates_name_its_stream() {
        let predicates = |f: &NodeRunFeedback| [f.is_stdout(), f.is_stderr(), f.is_warning()];
        for (feedback, expected) in [
            (NodeRunFeedback::stdout("out"), [true, false, false]),
            (NodeRunFeedback::stderr("err"), [false, true, false]),
            (NodeRunFeedback::warning("warn"), [false, false, true]),
        ] {
            assert_eq!(predicates(&feedback), expected, "{feedback:?}");
            let encoded = feedback.encode().expect("encode");
            let decoded = NodeRunFeedback::decode(&encoded.into_inner()).expect("decode");
            assert_eq!(decoded, feedback);
            assert_eq!(predicates(&decoded), expected, "{decoded:?}");
        }
    }

    #[test]
    fn node_run_feedback_decode_rejects_malformed_bytes() {
        NodeRunFeedback::decode(&[0xde, 0xad, 0xbe, 0xef]).unwrap_err();
    }

    // --- NodeRunResult ---

    #[test]
    fn node_run_result_roundtrip() {
        let result = NodeRunResult::started(1234);
        assert_eq!(result.pid, Some(1234));
        let encoded = result.encode().expect("encode");
        let decoded = NodeRunResult::decode(&encoded).expect("decode");
        assert_eq!(decoded, result);
    }

    #[test]
    fn node_run_result_decode_rejects_malformed_bytes() {
        NodeRunResult::decode(&[0xde, 0xad, 0xbe, 0xef]).unwrap_err();
    }

    /// The endpoints a started instance serves ride the result, with their
    /// kind and every URL; a node that declares none carries the empty set.
    #[test]
    fn node_run_result_roundtrips_endpoints() {
        let endpoints = crate::encoding::endpoints::sample_endpoints();
        let result = NodeRunResult::started(42).with_endpoints(endpoints.clone());
        let decoded = NodeRunResult::decode(&result.encode().expect("encode")).expect("decode");
        assert_eq!(decoded.endpoints, endpoints);
        assert_eq!(decoded, result);

        let plain = NodeRunResult::started(42);
        let decoded = NodeRunResult::decode(&plain.encode().expect("encode")).expect("decode");
        assert!(decoded.endpoints.is_empty());
    }
}
