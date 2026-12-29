pub(super) mod clock;
pub(super) mod federated;
pub(super) mod feedback;
pub(super) mod joinable;
pub(super) mod nodes;
pub(super) mod orchestrate;
pub(super) mod phases;
pub(super) mod preflight;
pub(super) mod resolve;
pub(super) mod start;
pub(super) mod variables;
pub(super) mod watchers;

use self::clock::{announce_clock_domains, plan_clocks};
use self::feedback::{publish_error, publish_stdout, publish_warning};
use self::joinable::{JoinableBuild, resolve_joinable_nodes};
use self::nodes::add_nodes_to_stack;
use self::orchestrate::{
    ValidatedPlan, fail_and_clear_stack, teardown_and_reset_stack, validate_and_order_dependencies,
};
use self::preflight::preflight_change;
use self::resolve::{LaunchPlacements, ParsedLaunch, parse_launcher_config, resolve_deployments};
use self::start::start_node_instances;
use self::watchers::{LifecycleWatchers, lifecycle_watchers};
use super::action::{StackAction, StackChangeContext};
use super::container_mounts::{LocalMounts, hosts_container_nodes, prepare_local_container_mounts};
use super::offered_parts::check_offered_parts;
use super::state::{ActiveLaunch, StackCopy};
use super::{ChangeEnd, attempt_failed, precondition_failed, rejected};
use crate::services::action_loop::WorkStop;
use config::runtime::{CopyName, CoreNodeName};
use core_node_api::encoding::LaunchIdentity;
use core_node_api::encoding::{
    InstanceEndpoints, LaunchFeedbackStep, LaunchGoal, LaunchResult, NodeAddLogEntry,
    NodeBuildLogEntry, NodeLogs, NodeRunLogEntry,
};
use daemon_config::launcher::{
    ClockIncarnations, CopyMembership, Deployment, Joinable, LaunchValues, Placements, ScopeCheck,
};
use std::collections::{BTreeSet, HashMap, HashSet};

/// Which change the node phases are running for: a whole stack's launch, or
/// a join adding one copy to it.
#[derive(Clone, Copy)]
pub(super) enum PhaseChange<'a> {
    /// A launch, with the copy each instance of its plan belongs to, and the
    /// joinable nodes it builds on the coordinator beside its own nodes.
    Launch {
        copies: &'a CopyMembership,
        joinable: &'a [JoinableBuild],
    },
    Join(&'a JoinScope),
}

impl<'a> PhaseChange<'a> {
    /// The copy `instance_id` belongs to, or `None` for an instance the
    /// launcher deploys outside any copy.
    pub(super) fn copy_of(&self, instance_id: &str) -> Option<config::runtime::Name> {
        let copies = match self {
            Self::Launch { copies, .. } => copies,
            Self::Join(scope) => &scope.copies,
        };
        copies.copy_of(instance_id).cloned()
    }

    /// The nodes the change adds and builds on the coordinator and starts no
    /// instance of: the joinable nodes of a launch. A join builds only the
    /// nodes it runs.
    pub(super) fn joinable_builds(self) -> &'a [JoinableBuild] {
        match self {
            Self::Launch { joinable, .. } => joinable,
            Self::Join(_) => &[],
        }
    }

    /// Whether the phases add to a running stack: a join reuses the nodes
    /// that already run where it places instances and extends the
    /// observations already registered.
    pub(super) fn appends(&self) -> bool {
        matches!(self, Self::Join(_))
    }

    fn reuses(&self, node: &NodeKey, core_node: &str) -> bool {
        match self {
            Self::Launch { .. } => false,
            Self::Join(scope) => scope.reuses(node, core_node),
        }
    }
}

/// What the phases need of the goal that started them.
pub(super) struct PhaseGoal {
    pub(super) launch_id: String,
    pub(super) rebuild: bool,
    /// What `peppy stack build --publish` publishes: `None` for any other
    /// change.
    pub(super) publish: Option<PhasePublish>,
}

/// The publish of a `peppy stack build --publish`: the publish repository of
/// the coordinator, which every machine pushes the nodes it builds to, and
/// the platforms each one builds beside its own.
#[derive(Debug, Clone)]
pub(super) struct PhasePublish {
    pub(super) repository: core_node_api::encoding::OciRepository,
    pub(super) extra_platforms: Vec<core_node_api::encoding::ArtifactPlatform>,
}

impl PhasePublish {
    /// The publish request of the build goal of a container node.
    pub(super) fn request(&self) -> core_node_api::encoding::NodePublishRequest {
        core_node_api::encoding::NodePublishRequest {
            repository: Some(self.repository.clone()),
            extra_platforms: self.extra_platforms.clone(),
            refusals: core_node_api::encoding::PublishRefusals::Report,
        }
    }
}

/// One node on one machine.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct HostedNode {
    pub(super) node: NodeKey,
    pub(super) core_node: CoreNodeName,
}

/// A node whose add on a peer outlived its budget: whether the peer holds
/// it is known by asking, and the fingerprint tells the join's entity from
/// one that was there before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UnresolvedAdd {
    pub(super) hosted: HostedNode,
    pub(super) config_sha256: String,
}

/// The copy a join is adding, read by the launch phases that run for the
/// join and by its rollback: which nodes already run and are reused as
/// they are, which nodes the join brings to which machines, which machines
/// held nothing before it, and what its rollback hands back to each machine.
pub(super) struct JoinScope {
    pub(super) name: CopyName,
    pub(super) copy: StackCopy,
    /// The machines the join found live, this daemon included, which its
    /// rollback stops the copy on.
    pub(super) live: BTreeSet<String>,
    /// The copy each instance of the joined plan belongs to, the stack's
    /// copies and this one.
    pub(super) copies: CopyMembership,
    pub(super) existing_nodes: HashSet<HostedNode>,
    pub(super) planned_nodes: HashSet<HostedNode>,
    pub(super) fresh_hosts: Vec<String>,
    /// The machines the join asked to hold this launch's slice.
    pub(super) participants: Vec<String>,
    /// Where the join's plan runs every instance, so each source's watchers
    /// reach the machine hosting it.
    pub(super) placements: Placements,
    /// The watchers of the plan before the join, for every source the join
    /// re-pointed.
    pub(super) restored_watchers: LifecycleWatchers,
}

impl JoinScope {
    fn reuses(&self, node: &NodeKey, core_node: &str) -> bool {
        self.existing_nodes
            .iter()
            .any(|hosted| &hosted.node == node && hosted.core_node.as_str() == core_node)
    }

    /// The nodes the join brought: every planned node that was not
    /// already running where the join placed it.
    pub(super) fn added_nodes(&self) -> impl Iterator<Item = &HostedNode> {
        self.planned_nodes
            .iter()
            .filter(|hosted| !self.existing_nodes.contains(hosted))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct NodeKey {
    pub(super) name: String,
    pub(super) tag: String,
}

impl NodeKey {
    pub(super) fn new(name: impl Into<String>, tag: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            tag: tag.into(),
        }
    }

    pub(super) fn label(&self) -> String {
        format!("{}:{}", self.name, self.tag)
    }
}

#[derive(Debug, Clone)]
pub(super) struct PlannedDeployment {
    pub(super) deployment: Deployment,
    pub(super) node_name: String,
    pub(super) node_tag: String,
    pub(super) config: config::node::NodeConfig,
    /// This daemon's fingerprint of the resolved manifest, echoed onto every
    /// instance dispatched to a peer so a peer whose entity moved between
    /// dispatch and start refuses rather than running a config the plan was
    /// never checked against.
    pub(super) config_sha256: String,
    /// What the deployment runs: the root pin of a node's resolved closure,
    /// or the pinned exposures of the built-in MCP server.
    pub(super) root: daemon_config::repository::DeploymentRoot,
    /// The rest of the closure: for a node, dependency-node pins plus, once
    /// `mint_doc_pins` has run, the contract and pairing document pins every
    /// add of this deployment carries; for the built-in server, the contract
    /// pins its exposures reference.
    pub(super) closure_pins: Vec<daemon_config::repository::PinnedItem>,
    /// Every manifest in the deployment's closure, root first. What the
    /// doc-pin minting walks after the graph validation has had first say.
    pub(super) pin_manifests: Vec<config::node::Manifest>,
    /// How this deployment's node reads the sets its slots hold, which the
    /// binding validator holds the launcher to.
    pub(super) addressing: daemon_config::launcher::MemberAddressing,
    /// The targets of the deployment, which the launch checks of daemon
    /// scopes read: those of the exposures of a built-in MCP deployment, or
    /// the slots and daemon targets of a node's manifest.
    pub(super) targets: daemon_config::launcher::DeploymentTargets,
}

/// The id of each instance of `planned`.
pub(super) fn planned_instance_ids(
    planned: &[PlannedDeployment],
) -> impl Iterator<Item = &config::runtime::Name> {
    planned
        .iter()
        .flat_map(|planned| &planned.deployment.instances)
        .map(|instance| &instance.instance_id)
}

/// The launch checks of daemon scopes over a planned stack: every scope
/// parsed into its interface's type, and, at a launch, held against
/// `prepared`, the launcher the stack was composed from, and the stack
/// selection. A launch and each join run them once the deployments are
/// resolved and before the link rules, which would read a link to a daemon
/// target as one to an unknown slot. A join holds each instance to its
/// rules alone: the launcher and the stack selection of a launch do not
/// change, so a join cannot change the launch's verdict.
///
/// Returns what the joins of a launch can start, and nothing for a join.
pub(super) fn check_planned_daemon_scopes(
    prepared: &daemon_config::launcher::PreparedLauncher,
    planned: &[PlannedDeployment],
    copies: &CopyMembership,
    check: ScopeCheck<'_>,
) -> Result<Joinable, String> {
    daemon_config::launcher::check_daemon_scopes(
        prepared,
        planned.iter().map(|item| (&item.deployment, &item.targets)),
        copies,
        check,
    )
    .map_err(|refusals| refusals.to_string())
}

impl PlannedDeployment {
    /// The node this deployment runs, under the resolved name and tag that
    /// every plan order and lookup keys it by.
    pub(super) fn key(&self) -> NodeKey {
        NodeKey::new(&self.node_name, &self.node_tag)
    }
}

/// Process a stack launch request.
///
/// This function orchestrates the complete launch sequence:
/// 1. Parse launcher configuration
/// 2. Resolve deployments and mint their node pins, then check the scopes
///    of the daemon targets, which gives what the joins of the launch can
///    start, then the launch variables of the instances the launch and these
///    joins can start
/// 3. Validate dependencies and compute order, then mint the doc pins, then
///    resolve the joinable nodes and mint theirs
/// 4. Federated preflight, carrying the pins
/// 5. Snapshot and clear stack
/// 6. Add and build nodes in dependency order, then the joinable nodes on
///    this machine
/// 7. Prepare this machine's container host mounts
/// 8. Start instances in dependency order
///
/// A build ends after step 6: every node is built and no instance starts.
///
/// A cancel of the change stops it at the step it reached, as a failure of
/// that step does: before step 5 nothing has changed, from step 5 on the
/// stack is torn down and cleared on every machine.
pub(super) async fn process_launch(mut goal: LaunchGoal, ctx: StackChangeContext) -> ChangeEnd {
    let builds_only = ctx.action == StackAction::Build;
    // Step 1: Parse the launcher and bind its core node links to machines.
    let ParsedLaunch {
        prepared,
        composed,
        placements:
            LaunchPlacements {
                placements,
                copy_core_nodes,
                defaulted_links,
            },
    } = match parse_launcher_config(&ctx, &goal).await {
        Ok(result) => result,
        Err(reason) => return ChangeEnd::stopped(rejected(reason)),
    };

    for link in defaulted_links {
        publish_stdout(
            &ctx,
            format!(
                "Optional core node link `{link}` defaults to coordinator `{}`",
                placements.coordinator()
            ),
            LaunchFeedbackStep::LauncherStep,
        )
        .await;
    }

    // Step 1b: `peppy stack build --publish` checks, before any build, that
    // this daemon names a publish repository, that this peppy has a release
    // tag, and that the registry accepts a push from this machine. Each
    // other machine of the placement checks the push with its own
    // credentials when it is reserved.
    let publish = match goal.publish.as_ref() {
        None => None,
        Some(_) if !builds_only => {
            return ChangeEnd::stopped(rejected("`--publish` applies to `peppy stack build` only"));
        }
        Some(request) => match prepare_stack_publish(&ctx, request).await {
            Ok(publish) => Some(publish),
            Err(failure) => {
                publish_error(
                    &ctx,
                    failure.message().to_owned(),
                    LaunchFeedbackStep::LauncherStep,
                )
                .await;
                return ChangeEnd::stopped(failure);
            }
        },
    };

    let copies = composed.copies().to_vec();
    let copy_membership = CopyMembership::of(&copies);
    let daemon_config::launcher::ComposedLaunch {
        launcher: flat,
        selection,
        ..
    } = composed;

    // Step 2: Resolve every deployment, once, on this daemon, minting the
    // node pins the whole launch runs. Resolution touches no other machine
    // and tears nothing down, so refusing here is free, and the
    // reservations below need the pins to carry.
    if let Err(cancelled) = ctx.stop_if_cancelled() {
        return ChangeEnd::stopped(cancelled);
    }
    let mut planned = match resolve_deployments(&ctx, flat.deployments.clone(), &placements).await {
        Ok(result) => result,
        Err(reason) => return ChangeEnd::stopped(rejected(reason)),
    };

    // Step 2a: The resolution knows which targets are daemon targets, so
    // every scope is parsed into its interface's type here, before anything
    // starts. A `robot_membership` scope that holds gives the nodes a join of
    // its options can bring, and the instances of these joins that take
    // launch variables.
    let Joinable {
        nodes: joinable,
        variable_needs,
    } = match check_planned_daemon_scopes(
        &prepared,
        &planned,
        &copy_membership,
        ScopeCheck::Launch(&selection),
    ) {
        Ok(joinable) => joinable,
        Err(reason) => {
            publish_error(&ctx, reason.clone(), LaunchFeedbackStep::LauncherStep).await;
            return ChangeEnd::stopped(rejected(reason));
        }
    };

    // Step 2b: The values of this launch: the value of each launch variable
    // of the launcher that the environment of the launching shell holds.
    // Every other entry of that environment is dropped here, so it reaches
    // no node, add or build. Every instance that the stack starts, in this
    // launch and in each later join, takes the values of the launch from
    // these alone, so a variable that an instance of the launch, or
    // of a copy that a join through one of its scopes can add, requires and
    // that they do not hold refuses the launch here, while the running stack
    // and its kept values stay as they are, and not when a join fails in the
    // middle of a session. A launch variable that the shell holds with no
    // value that a node can use is named, by a refusal when an instance
    // requires it and by a warning else, so an optional one is never absent
    // with no word. A build starts nothing, so it checks none and keeps
    // none.
    let launch_environment = std::mem::take(&mut goal.launch_environment);
    let launch_values = if builds_only {
        LaunchValues::default()
    } else {
        let (values, unusable) = LaunchValues::read(
            launch_environment.into_entries(),
            &prepared.launch_variable_names(),
        );
        if let Err(reason) = variables::check_launch(
            flat.deployments
                .iter()
                .flat_map(|deployment| &deployment.instances),
            &placements,
            variable_needs,
            &values,
        ) {
            publish_error(&ctx, reason.clone(), LaunchFeedbackStep::LauncherStep).await;
            return ChangeEnd::stopped(rejected(reason));
        }
        if !unusable.is_empty() {
            publish_warning(
                &ctx,
                format!("launch variables: {unusable}"),
                LaunchFeedbackStep::LauncherStep,
            )
            .await;
        }
        values
    };

    // Step 2c: The clock every instance reads, with a fresh lifetime minted
    // for each simulated domain this launch declares. A replacement therefore
    // starts a new timeline even under the old names, and the consumers of
    // the one it replaces are never silently rebound to it.
    let (clocks, incarnations) = match plan_clocks(&flat, &placements, &ClockIncarnations::new()) {
        Ok(resolved) => resolved,
        Err(reason) => {
            publish_error(&ctx, reason.clone(), LaunchFeedbackStep::LauncherStep).await;
            return ChangeEnd::stopped(rejected(reason));
        }
    };

    // A launch that starts nothing records the launcher and stops: its
    // copies arrive by stack join. A build of it has nothing to build.
    if planned.is_empty() {
        teardown_and_reset_stack(&ctx, "a launch replaced the stack").await;
        if builds_only {
            publish_stdout(
                &ctx,
                "Nothing to build: the launcher deploys no node",
                LaunchFeedbackStep::LauncherStep,
            )
            .await;
            return ChangeEnd::without_node_logs(Ok(LaunchResult::default()));
        }
        ctx.slice_ownership.record_slice(
            LaunchIdentity::new(&goal.launch_id, &ctx.bound_core_node),
            &ctx.core_instance_id,
        );
        super::state::commit_active_launch(
            &ctx.slice_ownership,
            &ctx.node_stack,
            ActiveLaunch::new(
                &goal.launch_id,
                prepared,
                flat,
                selection,
                placements,
                planned,
            )
            .with_clocks(clocks, incarnations)
            .with_launch_values(launch_values)
            .with_launcher(goal.launcher_origin.label()),
        );
        publish_stdout(
            &ctx,
            "Launcher active; add copies with peppy stack join OPTION:NAME",
            LaunchFeedbackStep::LauncherStep,
        )
        .await;
        return ChangeEnd::without_node_logs(Ok(LaunchResult::default()));
    }

    // Step 3: Validate dependencies and compute one global topological order,
    // across every machine. There is exactly one planner. Runs before the
    // doc pins are minted so a graph refusal, which points at the launcher
    // and the manifests, has first say over a document missing from this
    // machine's caches.
    let ValidatedPlan {
        ordered,
        slot_bindings: resolved_slot_bindings,
        pairings: planned_pairings,
        observations: planned_observations,
    } = match validate_and_order_dependencies(
        &ctx,
        &planned,
        &placements,
        &copy_membership,
        &clocks,
    )
    .await
    {
        Ok(result) => result,
        Err(reason) => return ChangeEnd::stopped(rejected(reason)),
    };

    // Step 3b: Pin the contract and pairing documents every manifest in the
    // launch names. Still before any reservation, so a document this
    // machine cannot pin refuses the launch while it has cost nothing.
    if let Err(reason) = resolve::mint_doc_pins(&ctx, &mut planned, &placements).await {
        return ChangeEnd::stopped(rejected(reason));
    }

    // Step 3c: The joinable nodes, resolved for this machine with their doc
    // pins, unless the goal asks for the launch's own nodes alone. A node
    // the launch runs keeps the launch's resolution.
    let joinable_builds = if goal.prebuild {
        match resolve_joinable_nodes(&ctx, joinable, &planned, placements.coordinator_name()).await
        {
            Ok(builds) => builds,
            Err(reason) => return ChangeEnd::stopped(rejected(reason)),
        }
    } else {
        Vec::new()
    };
    if let Err(cancelled) = ctx.stop_if_cancelled() {
        return ChangeEnd::stopped(cancelled);
    }

    // Step 4: The clock the launch runs on, and the federated preflight:
    // reachability, reservations carrying each participant's pins, and the
    // bind sources each machine's containers need, all BEFORE anything is
    // torn down. A refusal at this point has cost no machine, including
    // this one, its stack.
    let publish_repository = publish.as_ref().map(|publish| &publish.repository);
    let change = match preflight_change(
        &ctx,
        &goal.launch_id,
        &planned,
        &placements,
        None,
        publish_repository,
    )
    .await
    {
        Ok(change) => change,
        Err(stop) => {
            publish_error(
                &ctx,
                stop.failure().message().to_owned(),
                LaunchFeedbackStep::LauncherStep,
            )
            .await;
            return ChangeEnd::stopped(stop);
        }
    };
    if !builds_only {
        announce_clock_domains(&ctx, &clocks).await;
    }
    let watchers = match lifecycle_watchers(
        &planned_observations,
        &placements,
        planned_instance_ids(&planned),
    ) {
        Ok(watchers) => watchers,
        Err(reason) => {
            publish_error(&ctx, reason.clone(), LaunchFeedbackStep::LauncherStep).await;
            return ChangeEnd::stopped(release_and_fail(change.reserved, rejected(reason)).await);
        }
    };

    // Step 4b: A planned instance id must not collide with a participant's
    // own root entity, which occupies that machine's namespace before this
    // launch touches it.
    let refusals = change.reserved.root_instance_collisions(
        &planned
            .iter()
            .flat_map(|item| &item.deployment.instances)
            .map(|instance| instance.instance_id.as_str())
            .collect(),
    );
    if !refusals.is_empty() {
        let msg = daemon_config::format_bulleted(&refusals);
        publish_error(&ctx, msg.clone(), LaunchFeedbackStep::LauncherStep).await;
        return ChangeEnd::stopped(
            release_and_fail(change.reserved, precondition_failed(msg)).await,
        );
    }
    // The last step before the commit point: a cancel here still leaves every
    // stack as it was.
    if let Err(cancelled) = ctx.stop_if_cancelled() {
        return ChangeEnd::stopped(release_and_fail(change.reserved, cancelled).await);
    }

    // Step 5: The commit point. Every participant is reserved and the whole
    // plan is validated, so now, and only now, do stacks get replaced. Peers
    // first: if one refuses, this daemon still has its own stack. Each one is
    // handed the bind sources its slice needs, to prepare while it is empty,
    // and the machines watching each instance it will host. A build starts no
    // instance, so it registers no watcher and prepares no bind source.
    let no_mounts = HashMap::new();
    let no_watchers = LifecycleWatchers::new();
    let (mounts, watchers_to_register) = if builds_only {
        (&no_mounts, &no_watchers)
    } else {
        (&change.mounts, &watchers)
    };
    let participants = change.reserved.core_nodes();
    if let Err(refusal) = federated::begin_participant_slices(
        &ctx,
        &goal.launch_id,
        &participants,
        mounts,
        watchers_to_register,
        &placements,
        federated::SliceBegin::Replace,
    )
    .await
    {
        publish_error(
            &ctx,
            refusal.failure.message().to_owned(),
            LaunchFeedbackStep::LauncherStep,
        )
        .await;
        federated::clear_participant_slices(&ctx, &refusal.holders_among(&participants)).await;
        return ChangeEnd::stopped(release_and_fail(change.reserved, refusal.failure).await);
    }
    teardown_and_reset_stack(&ctx, "a launch replaced the stack").await;

    // Record which launch this daemon's slice belongs to, so the slice is
    // self-describing from here on and `stack reset` / a relaunch can
    // rediscover the whole launch by query. Each participant recorded its own
    // when it began its slice.
    ctx.slice_ownership.record_slice(
        LaunchIdentity::new(&goal.launch_id, &ctx.bound_core_node),
        &ctx.core_instance_id,
    );

    let mut active = ActiveLaunch::new(
        &goal.launch_id,
        prepared,
        flat,
        selection,
        placements.clone(),
        planned.clone(),
    )
    .with_clocks(clocks.clone(), incarnations)
    .with_watchers(watchers)
    .with_joinable_resolutions(&joinable_builds)
    .with_launch_values(launch_values.clone())
    .with_launcher(goal.launcher_origin.label());
    active.record_copies(copies, &ordered, &copy_core_nodes);
    let watchers = active.watchers.clone();
    let restart = active.flat.framework.restart;
    // The launcher record is what `stack join` and `stack remove` act on, and
    // what the daemon interfaces read: the scope of each daemon target, the
    // robots and their leases. It holds the launch from the commit point on,
    // so an instance that calls the daemon while the launch starts the next
    // ones is in it. A failure of the launch drops it as it tears the stack
    // down. After a build nothing runs for a copy to join.
    if !builds_only {
        super::state::commit_active_launch(&ctx.slice_ownership, &ctx.node_stack, active);
    }
    let phase = PhaseGoal {
        launch_id: goal.launch_id.clone(),
        rebuild: goal.rebuild,
        publish,
    };
    let planned_by_key: HashMap<NodeKey, PlannedDeployment> =
        planned.into_iter().map(|item| (item.key(), item)).collect();
    let phase_change = PhaseChange::Launch {
        copies: &copy_membership,
        joinable: &joinable_builds,
    };

    let mut add_log_paths: Vec<NodeAddLogEntry> = Vec::new();
    let mut build_log_paths: Vec<NodeBuildLogEntry> = Vec::new();
    let mut run_log_paths: Vec<NodeRunLogEntry> = Vec::new();
    let mut instance_endpoints: Vec<InstanceEndpoints> = Vec::new();
    let mut published: Vec<core_node_api::encoding::NodePublishLine> = Vec::new();

    // Step 6: Add and build, one group per machine. The groups run
    // concurrently because nothing orders one machine's add against another's,
    // and fetching plus building is where a launch spends its time; within a
    // group the dependency order is preserved exactly as on a single machine.
    // This machine's group ends with the joinable nodes, so their builds take
    // the build slots after the launch's own nodes here, and every build ends
    // before any instance starts.
    //
    // Steps 6-8 short-circuit: each phase appends to the log vectors before
    // returning `Err`, so the logs collected up to a failure are reported
    // whichever phase failed.
    let outcome = async {
        add_nodes_to_stack(
            &ctx,
            &phase,
            phase_change,
            &ordered,
            &planned_by_key,
            &placements,
            &mut add_log_paths,
            &mut build_log_paths,
            // A failed launch clears every participant's slice, and with it
            // whatever a peer holds for an add that outlived its budget.
            &mut Vec::new(),
            &mut published,
        )
        .await?;

        if builds_only {
            return Ok(());
        }

        // Step 7: Prepare this machine's Lima host mounts before the first
        // container starts. Updating Lima's mount table can restart the VM;
        // doing it lazily during a later instance start would kill containers
        // already launched by this stack operation.
        prepare_local_container_mounts(
            &ctx,
            hosts_container_nodes(
                ordered.iter().filter_map(|key| planned_by_key.get(key)),
                &placements,
                &ctx.bound_core_node,
            ),
            change
                .mounts
                .get(ctx.bound_core_node.as_str())
                .cloned()
                .unwrap_or_default(),
            LocalMounts::WholeStack,
        )
        .await
        .map_err(attempt_failed)?;
        ctx.stop_if_cancelled()?;

        // Step 8: Start instances in dependency order.
        start_node_instances(
            &ctx,
            &phase,
            phase_change,
            &ordered,
            &planned_by_key,
            &mut run_log_paths,
            &mut instance_endpoints,
            &resolved_slot_bindings,
            &planned_pairings,
            &planned_observations,
            &watchers,
            &placements,
            &clocks,
            restart,
            &launch_values,
        )
        .await?;
        check_offered_parts(
            ctx.relationships.contract_links(),
            planned_by_key.values(),
            &resolved_slot_bindings,
            |_, _, _| true,
        )
        .await
        .map_err(|reason| attempt_failed(reason).into())
    }
    .await;

    let node_logs = NodeLogs {
        node_add_logs: add_log_paths,
        node_build_logs: build_log_paths,
        node_run_logs: run_log_paths,
    };
    if let Err(stop) = outcome {
        let stop = fail_and_clear_stack(&ctx, stop, &participants).await;
        return ChangeEnd {
            node_logs,
            outcome: Err(release_and_fail(change.reserved, stop).await),
        };
    }

    // The nodes of the launch now hold the documents that the fleet listing
    // gives.
    let summary = if builds_only {
        "Build complete; no instance started"
    } else {
        super::state::refresh_launch_listing(&ctx.slice_ownership, &ctx.node_stack);
        "Launch complete"
    };
    publish_stdout(&ctx, summary, LaunchFeedbackStep::LauncherStep).await;
    // Release every participant now that the launch is done. The SLICE record
    // stays: the reservation guards the launch, the slice describes its result,
    // and rediscovery needs the latter long after the former is gone.
    change.reserved.release().await;
    ChangeEnd {
        node_logs,
        outcome: Ok(LaunchResult::new(instance_endpoints).with_published(published)),
    }
}

/// Checks 1, 2 and 6 of `peppy node publish` for a `peppy stack build
/// --publish`, on this daemon: its publish repository, the release tag of
/// this peppy, and a push to the repository from this machine.
async fn prepare_stack_publish(
    ctx: &StackChangeContext,
    request: &core_node_api::encoding::StackPublish,
) -> Result<PhasePublish, peppylib::messaging::Failure> {
    let settings = ctx.node_stack.publish_settings();
    let repository = crate::services::node::publish::configured_repository(settings)
        .map_err(precondition_failed)?;
    settings
        .version
        .as_ref()
        .map_err(|e| precondition_failed(e.to_string()))?;
    publish_stdout(
        ctx,
        format!(
            "Checking that {repository} accepts a push from `{}`",
            ctx.bound_core_node
        ),
        LaunchFeedbackStep::LauncherStep,
    )
    .await;
    crate::services::node::publish::check_push_from(&repository, ctx.bound_core_node.as_str())
        .await
        .map_err(precondition_failed)?;
    Ok(PhasePublish {
        repository,
        extra_platforms: request.extra_platforms.clone(),
    })
}

/// Releases every participant and returns the stop.
///
/// Every failure path, and every stop at a cancel, funnels through here so a
/// launch can never end while still holding a machine. Whether the
/// participants' stacks were also cleared is a separate question the caller
/// answers, because it depends on whether anything had been dispatched to
/// them yet.
async fn release_and_fail(
    reserved: federated::ReservedParticipants,
    stop: impl Into<WorkStop>,
) -> WorkStop {
    reserved.release().await;
    stop.into()
}
