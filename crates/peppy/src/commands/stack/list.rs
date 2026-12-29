use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use crate::commands::robot_leases::{self, LeaseStatus};
use crate::commands::{CALLER_INSTANCE_ID, DomainLabels};
use crate::context::AppContext;
use crate::error::{Error, Result};
use core_node_api::encoding::{CopyAction, CopyChange, LaunchIdentity, StackListRequest};
use core_node_api::{
    InstanceHealth, InstanceState, NodeStage, SerializedEdge, SerializedInstance, SerializedNode,
};
use daemon_config::daemon_interface::robot_leases::FleetLease;
use futures::future::join_all;

use peppylib::{CoreNodePresenceMessenger, core_node::transport::poll};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// One independently queried core-node stack. Query and decode failures stay
/// in their section so a disappearing daemon does not hide healthy peers.
#[derive(Debug)]
struct StackSection {
    /// Attributed from the response's self-reported identity; falls back to
    /// the queried name when the query failed.
    pub core_node: String,
    /// Self-reported generation of the daemon that answered (`None` when the
    /// query failed). During an active name collision this identifies which
    /// claimant served the section.
    pub instance_id: Option<String>,
    pub host_name: String,
    /// Live instance ids advertising this name at enumeration time; more than
    /// one means an active collision. Zero when no live token was found.
    pub live_claimants: usize,
    /// The federated launch this daemon's stack slice came from, as the
    /// daemon self-reports it.
    pub launch: Option<LaunchIdentity>,
    /// The launch currently HOLDING this daemon, as it self-reports it. A
    /// reservation without a matching live launch is a machine every new
    /// launch bounces off, so it must be visible here.
    pub reservation: Option<LaunchIdentity>,
    /// The copies on this daemon's stack, whoever added them, as it reports
    /// them.
    pub copies: Vec<core_node_api::encoding::CopyInfo>,
    /// The join or the removal of a copy that holds this daemon's stack now.
    pub copy_change: Option<CopyChange>,
    /// The copies the launch of this daemon's stack started, each as the
    /// launch started it, as the daemon reports them.
    pub launch_copies: Vec<core_node_api::encoding::CopyInfo>,
    /// Only a coordinator or standalone daemon serves the halt and leases.
    pub lease_query: std::result::Result<Option<LeaseStatus>, String>,
    pub outcome: std::result::Result<(Vec<SerializedNode>, Vec<SerializedEdge>), String>,
}

impl StackSection {
    fn owns_leases(&self) -> bool {
        self.launch
            .as_ref()
            .is_none_or(|launch| launch.coordinator_core_node == self.core_node)
    }

    fn lease_status(&self) -> Option<&LeaseStatus> {
        self.lease_query.as_ref().ok()?.as_ref()
    }
}

/// The rendered output of a command that asks each core node of the
/// federation, `stack list` or `stack topics`, plus the core nodes that gave
/// it no answer. Callers own the failure policy: the CLI prints the output
/// and exits non-zero on any failed name, tests assert on the fields
/// directly.
#[derive(Debug)]
pub struct FederationReport {
    pub output: String,
    pub failed_names: Vec<String>,
}

impl FederationReport {
    /// Prints the output of `command`, and fails when a core node gave no
    /// answer, after the output of the ones that did.
    pub(super) fn print(self, command: &str) -> Result<()> {
        print!("{}", self.output);
        if self.failed_names.is_empty() {
            return Ok(());
        }
        Err(Error::ExecutionFailed(format!(
            "{command} failed for: {}",
            self.failed_names.join(", ")
        )))
    }
}

pub(super) fn list_nodes(ctx: &Arc<AppContext>, json: bool) -> Result<()> {
    let report = if json {
        crate::commands::block_on(list_nodes_json_collecting(ctx))?
    } else {
        let colorize = crate::terminal::colors_enabled();
        crate::commands::block_on(list_nodes_collecting(
            ctx,
            colorize,
            crate::terminal::stdout_width(),
        ))?
    };
    report.print("stack list")
}

/// Like `list_nodes` but returns the [`FederationReport`] instead of printing
/// and deciding the exit status. `colorize` is passed in rather than read from
/// the ambient terminal so the result is deterministic: the CLI passes
/// [`crate::terminal::colors_enabled`], while integration tests pass `false`
/// for stable, color-free assertions. `max_width` caps the panels and their
/// tables at that many columns (the CLI passes the terminal's width);
/// `None` keeps every line unwrapped.
pub async fn list_nodes_collecting(
    ctx: &Arc<AppContext>,
    colorize: bool,
    max_width: Option<usize>,
) -> Result<FederationReport> {
    let sections = collect_sections(ctx).await?;
    Ok(FederationReport {
        output: format_stack_list(&sections, colorize, max_width),
        failed_names: failed_names(&sections),
    })
}

/// Like [`list_nodes_collecting`] but renders the sections as one JSON
/// document (`render_stack_json`); colour and width do not apply to it.
pub async fn list_nodes_json_collecting(ctx: &Arc<AppContext>) -> Result<FederationReport> {
    let sections = collect_sections(ctx).await?;
    Ok(FederationReport {
        output: render_stack_json(&sections),
        failed_names: failed_names(&sections),
    })
}

/// One queried [`StackSection`] per distinct live core-node name, the
/// local daemon first, in the order every report prints them.
async fn collect_sections(ctx: &Arc<AppContext>) -> Result<Vec<StackSection>> {
    let conn = ctx.connect_to_daemon().await?;
    let targets = listing_targets(&conn).await?;

    let sections = join_all(targets.into_iter().map(|(core_node, live_claimants)| {
        let conn = &conn;
        async move {
            let response = poll(
                &StackListRequest::new(),
                conn.messenger,
                &conn.core_node_name,
                CALLER_INSTANCE_ID,
                &core_node,
                REQUEST_TIMEOUT,
            )
            .await;

            let response = match response {
                Ok(response) => response,
                Err(error) => {
                    return StackSection {
                        core_node,
                        instance_id: None,
                        host_name: "unknown".to_string(),
                        live_claimants,
                        launch: None,
                        reservation: None,
                        copies: Vec::new(),
                        copy_change: None,
                        launch_copies: Vec::new(),
                        lease_query: Ok(None),
                        outcome: Err(error.to_string()),
                    };
                }
            };
            let mut section = StackSection {
                // Attribute the section to the identity the daemon
                // self-reports, not the name the request targeted; an
                // empty name (daemon predating identity self-reporting)
                // falls back to the target.
                core_node: if response.core_node.is_empty() {
                    core_node
                } else {
                    response.core_node
                },
                instance_id: (!response.instance_id.is_empty()).then_some(response.instance_id),
                host_name: response.host_name,
                live_claimants,
                launch: response.launch,
                reservation: response.reservation,
                copies: response.copies,
                copy_change: response.copy_change,
                launch_copies: response.launch_copies,
                lease_query: Ok(None),
                outcome: crate::commands::parse_stack_graph(&response.graph_json)
                    .map(|mut graph| {
                        sort_graph(&mut graph.nodes, &mut graph.edges);
                        (graph.nodes, graph.edges)
                    })
                    .map_err(|error| error.to_string()),
            };
            if section.owns_leases() {
                let result = match &section.instance_id {
                    Some(id) => {
                        robot_leases::list(
                            conn,
                            &robot_leases::fleet_of(&section.core_node, id),
                            REQUEST_TIMEOUT,
                        )
                        .await
                    }
                    None => Err(Error::ExecutionFailed(
                        "Cannot query robot_leases.list without a daemon instance id".into(),
                    )),
                };
                section.lease_query = result.map(Some).map_err(|error| error.to_string());
            }
            section
        }
    }))
    .await;

    Ok(sections)
}

/// The core nodes whose section failed, in section order: the names the
/// CLI exits non-zero over, whichever rendering it printed.
fn failed_names(sections: &[StackSection]) -> Vec<String> {
    sections
        .iter()
        .filter(|section| section.outcome.is_err() || section.lease_query.is_err())
        .map(|section| section.core_node.clone())
        .collect()
}

/// The report as one JSON document: one entry per core node carrying the
/// section's identity facts, its `launch` and `reservation`, its `copies`,
/// `copy_change`, `launch_copies`, halt and leases, and either the `stack` graph (`nodes`
/// and `edges`, as the daemon serialized them, each instance with its
/// `health` beside them) or the query `error`; exactly one of the two is
/// null. The separate `lease_error` preserves a successful graph when the
/// daemon cannot report its leases.
fn render_stack_json(sections: &[StackSection]) -> String {
    let launch_json = |identity: &Option<LaunchIdentity>| match identity {
        Some(identity) => serde_json::json!({
            "launch_id": identity.launch_id,
            "coordinator_core_node": identity.coordinator_core_node,
        }),
        None => serde_json::Value::Null,
    };
    let core_nodes: Vec<serde_json::Value> = sections
        .iter()
        .map(|section| {
            let status = section.lease_status();
            let (stack, error) = match &section.outcome {
                Ok((nodes, edges)) => (
                    serde_json::json!({ "nodes": nodes_json(nodes), "edges": edges }),
                    serde_json::Value::Null,
                ),
                Err(error) => (serde_json::Value::Null, serde_json::json!(error)),
            };
            serde_json::json!({
                "core_node": section.core_node,
                "instance_id": section.instance_id,
                "host_name": section.host_name,
                "live_claimants": section.live_claimants,
                "launch": launch_json(&section.launch),
                "reservation": launch_json(&section.reservation),
                "copies": section.copies,
                "copy_change": section.copy_change,
                "launch_copies": section.launch_copies,
                "halted": status.map(|status| status.halted),
                "halted_by": status.map(|status| &status.halted_by),
                "leases": status.map(|status| &status.leases),
                "lease_error": section.lease_query.as_ref().err(),
                "stack": stack,
                "error": error,
            })
        })
        .collect();
    format!("{}\n", serde_json::json!({ "core_nodes": core_nodes }))
}

/// The core nodes a command that lists the federation asks, each with how
/// many live daemons claim its name: the core node `--core-node` names,
/// alone and whether a daemon claims it or not, or else the local daemon
/// first and then each other live name. A core node no daemon answers for is
/// asked too, so the command reports it and never passes over it.
pub(super) async fn listing_targets(
    conn: &crate::context::DaemonConnection<'_>,
) -> Result<Vec<(String, usize)>> {
    let live = CoreNodePresenceMessenger::list_live(
        conn.messenger,
        conn.target_is_override
            .then_some(conn.target_core_node.as_str()),
        CoreNodePresenceMessenger::LIST_TIMEOUT,
    )
    .await?;
    if conn.target_is_override {
        return Ok(vec![(
            conn.target_core_node.clone(),
            live_instance_count(&conn.target_core_node, live),
        )]);
    }
    Ok(ordered_targets(&conn.core_node_name, live))
}

fn ordered_targets(
    local_core_node: &str,
    live: Vec<pmi::CoreNodePresence>,
) -> Vec<(String, usize)> {
    let mut claims: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for presence in live {
        claims
            .entry(presence.core_node)
            .or_default()
            .insert(presence.instance_id);
    }

    let mut targets = Vec::with_capacity(claims.len().max(1));
    let local_claimants = claims.remove(local_core_node).map_or(0, |ids| ids.len());
    targets.push((local_core_node.to_string(), local_claimants));
    targets.extend(claims.into_iter().map(|(name, ids)| (name, ids.len())));
    targets
}

fn live_instance_count(core_node: &str, live: Vec<pmi::CoreNodePresence>) -> usize {
    live.into_iter()
        .filter(|presence| presence.core_node == core_node)
        .map(|presence| presence.instance_id)
        .collect::<BTreeSet<_>>()
        .len()
}

/// Orders the daemon's own Root node first, then every node and edge by its
/// `name:tag` label. The keys are cached because `label` allocates.
fn sort_graph(nodes: &mut [SerializedNode], edges: &mut [SerializedEdge]) {
    nodes.sort_by_cached_key(|node| (node.stage != NodeStage::Root, node.label()));
    edges.sort_by_cached_key(|edge| (edge.from.label(), edge.to.label()));
}

/// The nodes as the daemon serialized them, each instance with one more key:
/// `health`, the word the HEALTH column shows for it (`healthy`, `not_ready`,
/// `degraded` or `unhealthy`), or `null` for an instance with no process. The
/// instance keeps `healthy`, the result of its health checks alone,
/// `unready_links`, the links whose endpoint no device offers, and
/// `flagged_topics`, the topics the daemon judges below their declared rate.
fn nodes_json(nodes: &[SerializedNode]) -> serde_json::Value {
    let nodes: Vec<serde_json::Value> = nodes
        .iter()
        .map(|node| {
            let instances: Vec<serde_json::Value> = node
                .instances
                .iter()
                .map(|instance| {
                    let mut json = serde_json::json!(instance);
                    json["health"] =
                        serde_json::json!(instance.health().map(InstanceHealth::as_str));
                    json
                })
                .collect();
            let mut json = serde_json::json!(node);
            json["instances"] = serde_json::Value::Array(instances);
            json
        })
        .collect();
    serde_json::Value::Array(nodes)
}

/// Pure multi-core-node formatter for `peppy stack list`. Each distinct name
/// keeps its graph, host annotation, duplicate-name warning, or query error in
/// a separate outer panel.
fn format_stack_list(
    sections: &[StackSection],
    colorize: bool,
    max_width: Option<usize>,
) -> String {
    use std::fmt::Write as _;

    // The panel wraps every body line in `│ … │`, so its interior, where
    // the tables render, is four columns narrower than the whole line.
    let inner_width = max_width.map(|w| w.saturating_sub(4));
    let mut out = String::new();
    let mut halted = Vec::new();
    for (index, section) in sections.iter().enumerate() {
        if index > 0 {
            let _ = writeln!(out);
        }
        let header = format!(
            "Core node: {} (host: {})",
            paint(colorize, CORE_NODE_COLOR, &section.core_node),
            section.host_name
        );
        let mut body = String::new();
        if let Err(error) = &section.lease_query {
            let _ = writeln!(body, "Halt and leases unavailable: {error}");
        }
        if let Some(status) = section.lease_status()
            && status.halted
        {
            halted.push(section.core_node.as_str());
            let banner = format!(
                "HALTED by {}: no robot moves until `peppy stack clear-halt`",
                status.halted_by
            );
            let _ = writeln!(body, "{}", paint(colorize, STATUS_FAILED_COLOR, &banner));
        }
        write_claimant_warning(&mut body, section);
        write_launch_ownership(&mut body, section);
        write_copies(&mut body, section);
        match &section.outcome {
            Ok((nodes, edges)) => {
                body.push_str(&format_stack_body(nodes, edges, colorize, inner_width));
            }
            Err(error) => {
                let _ = writeln!(body, "error: {error}");
            }
        }

        render_section_panel(&mut out, &header, &body, max_width);
    }
    if !halted.is_empty() {
        let summary = format!(
            "HALTED: {}. Clear with `peppy stack clear-halt`.",
            halted.join(", ")
        );
        let _ = writeln!(out, "{}", paint(colorize, STATUS_FAILED_COLOR, &summary));
    }
    out
}

/// The warning of a name that more than one live daemon claims, naming the
/// instance that answered when the section knows it.
fn write_claimant_warning(body: &mut String, section: &StackSection) {
    use std::fmt::Write as _;

    if section.live_claimants <= 1 {
        return;
    }
    let _ = match &section.instance_id {
        Some(instance_id) => writeln!(
            body,
            "warning: {} live daemons currently claim this name; answered by instance {}",
            section.live_claimants, instance_id
        ),
        None => writeln!(
            body,
            "warning: {} live daemons currently claim this name",
            section.live_claimants
        ),
    };
    let _ = writeln!(body);
}

/// Launch ownership, written before the tables: which launch produced this
/// slice, and which launch is holding the machine right now. The
/// reservation line is what tells an operator WHERE a refused launch is
/// wedged and the exact command that clears it.
fn write_launch_ownership(body: &mut String, section: &StackSection) {
    use std::fmt::Write as _;

    if let Some(launch) = &section.launch {
        let _ = writeln!(
            body,
            "Slice of launch {} (coordinator: {})",
            launch.launch_id, launch.coordinator_core_node
        );
    }
    if let Some(reservation) = &section.reservation {
        let _ = writeln!(
            body,
            "Reserved for launch {} driven by {}; clear with `peppy stack reset \
             --core-node {}`",
            reservation.launch_id, reservation.coordinator_core_node, section.core_node
        );
    }
    if section.launch.is_some() || section.reservation.is_some() {
        let _ = writeln!(body);
    }
}

/// The copies on the stack, whoever added them: each copy's option,
/// machine and selections, its instances, and the set members it adds; then
/// the join or the removal of a copy that holds the stack now; then, under
/// `Launch copies`, each copy the launch started as the launch started it,
/// in the order the daemon lists them. The selections are the words that
/// add the copy again, joined by `,`, each placed part with its machine, so
/// the text after the colon pastes into `--with`.
fn write_copies(body: &mut String, section: &StackSection) {
    use std::fmt::Write as _;

    let mut leases: BTreeMap<_, _> = section
        .lease_status()
        .into_iter()
        .flat_map(|status| &status.leases)
        .map(|lease| (lease.robot.as_str(), lease))
        .collect();
    if section.copies.is_empty()
        && leases.is_empty()
        && section.copy_change.is_none()
        && section.launch_copies.is_empty()
    {
        return;
    }
    for copy in &section.copies {
        let _ = writeln!(body, "Copy {}", copy_line(copy));
        if let Some(lease) = leases.remove(copy.name.as_str()) {
            let _ = writeln!(body, "  Lease: {}", lease_line(lease));
        }
        let _ = writeln!(
            body,
            "  Instances: {}",
            copy.instance_ids
                .iter()
                .map(config::runtime::Name::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        );
        // One row per slot the copy adds to, however many members it put
        // there: a camera rig fills three slots of one panel.
        let by_slot = core_node_api::encoding::slots_in_first_added_order(&copy.set_members);
        if !by_slot.is_empty() {
            let _ = writeln!(body, "  Set members:");
        }
        for ((instance_id, link_id), targets) in by_slot {
            let _ = writeln!(
                body,
                "    {instance_id}.links.{link_id} → {}",
                targets
                    .into_iter()
                    .map(config::runtime::LinkTarget::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    for (robot, lease) in leases {
        let _ = writeln!(body, "Lease on removed copy {robot}: {}", lease_line(lease));
    }
    if let Some(change) = &section.copy_change {
        let moves = match change.action {
            CopyAction::Join => "joins",
            CopyAction::Remove => "leaves",
        };
        let _ = writeln!(
            body,
            "Copy {} of {} {moves} the stack now",
            change.name, change.option
        );
    }
    if !section.launch_copies.is_empty() {
        let _ = writeln!(body, "Launch copies");
    }
    for copy in &section.launch_copies {
        let _ = writeln!(body, "  Launch copy {}", copy_line(copy));
    }
    let _ = writeln!(body);
}

fn lease_line(lease: &FleetLease) -> String {
    use std::fmt::Write as _;

    let mut line = format!(
        "{} on {} for `{}` (open: {})",
        lease.holder, lease.holder_core_node, lease.name, lease.open
    );
    if !lease.giver.is_empty() {
        let _ = write!(line, ", from {} on {}", lease.giver, lease.giver_core_node);
    }
    if !lease.receiver.is_empty() {
        let _ = write!(
            line,
            ", offered to {} on {}",
            lease.receiver, lease.receiver_core_node
        );
    }
    line
}

/// `{name} of {option} on {core_node}`, followed by `: ` and the copy's
/// selections when it has any.
fn copy_line(copy: &core_node_api::encoding::CopyInfo) -> String {
    let selection = if copy.selections.is_empty() {
        String::new()
    } else {
        let words: Vec<String> = copy.selections.iter().map(ToString::to_string).collect();
        format!(": {}", words.join(","))
    };
    format!(
        "{} of {} on {}{selection}",
        copy.name, copy.option, copy.core_node
    )
}

/// Encloses one core node's complete report in a panel. Nested table borders
/// remain intact, while the continuous outer edge makes ownership clear when
/// several independently queried stacks are printed together. Under
/// `max_width` every line wider than the panel's interior wraps with
/// [`wrap`]; the nested tables were already fitted to that interior, so only
/// prose lines (warnings, launch ownership, dependencies) ever need it.
fn render_section_panel(out: &mut String, header: &str, body: &str, max_width: Option<usize>) {
    use std::fmt::Write as _;

    // `│ ` and ` │` around every line.
    let budget = max_width.map(|w| w.saturating_sub(4));
    let fit = |line: &str| -> Vec<String> {
        match budget {
            Some(budget) if col_width(line) > budget => {
                wrap(line, budget).split('\n').map(str::to_owned).collect()
            }
            _ => vec![line.to_owned()],
        }
    };
    let header_lines = fit(header);
    let body_lines: Vec<String> = body.lines().flat_map(fit).collect();

    let width = header_lines
        .iter()
        .chain(&body_lines)
        .map(|line| col_width(line))
        .max()
        .unwrap_or(0);

    let _ = writeln!(out, "┌{}┐", "─".repeat(width + 2));
    for line in &header_lines {
        write_panel_line(out, line, width);
    }
    let _ = writeln!(out, "├{}┤", "─".repeat(width + 2));
    for line in &body_lines {
        write_panel_line(out, line, width);
    }
    let _ = writeln!(out, "└{}┘", "─".repeat(width + 2));
}

fn write_panel_line(out: &mut String, line: &str, width: usize) {
    use std::fmt::Write as _;

    let _ = writeln!(
        out,
        "│ {}{} │",
        line,
        " ".repeat(width.saturating_sub(col_width(line)))
    );
}

/// Formats the existing tables inside one core-node section. `colorize` tints
/// node labels, instances, and bindings; table width measurement strips those
/// codes so colored and plain layouts remain identical.
fn format_stack_body(
    nodes: &[SerializedNode],
    edges: &[SerializedEdge],
    colorize: bool,
    max_width: Option<usize>,
) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out, "Node stack");
    let _ = writeln!(out);

    if nodes.is_empty() {
        let _ = writeln!(out, "  (empty)");
        let _ = writeln!(out);
    } else {
        render_nodes_table(&mut out, nodes, colorize, max_width);
    }

    // Per-instance bindings. A distinct view from the node table above, but it
    // rides the same `graph_json` payload (each instance carries its resolved
    // slot bindings) so there is no extra wire round-trip.
    let _ = writeln!(out, "Instance bindings");
    let _ = writeln!(out);
    let binding_nodes: Vec<&SerializedNode> =
        nodes.iter().filter(|n| !n.instances.is_empty()).collect();
    if binding_nodes.is_empty() {
        let _ = writeln!(out, "  (none)");
        let _ = writeln!(out);
    } else {
        render_bindings_table(&mut out, &binding_nodes, colorize, max_width);
    }

    // The links that make an instance `not_ready`. Only rendered when some
    // instance has one: one line per link under its instance, with what it
    // waits for or the part that its device does not have.
    write_unready_links(&mut out, nodes, colorize);

    // The topics that make an instance `degraded`. Only rendered when some
    // instance publishes a topic below its declared rate: one line per topic
    // under its instance, with the measured and the declared rate.
    write_flagged_topics(&mut out, nodes, colorize);

    // Per-instance endpoints. Only rendered when some tracked instance serves
    // one: one row per URL, under the label and kind the node's manifest
    // declares, so an operator finds them here rather than in the node.
    let endpoint_nodes: Vec<&SerializedNode> = nodes
        .iter()
        .filter(|n| n.instances.iter().any(|i| !i.endpoints.is_empty()))
        .collect();
    if !endpoint_nodes.is_empty() {
        let _ = writeln!(out, "Instance endpoints");
        let _ = writeln!(out);
        render_endpoints_table(&mut out, &endpoint_nodes, colorize, max_width);
    }

    // Per-instance pairing slots. Only rendered when some tracked instance
    // declares `depends_on.pairings`; the `⇌` arrow marks the relationship as
    // bidirectional, unlike the one-way binding `→` above.
    let pairing_nodes: Vec<&SerializedNode> = nodes
        .iter()
        .filter(|n| n.instances.iter().any(|i| !i.pairing_slots.is_empty()))
        .collect();
    if !pairing_nodes.is_empty() {
        let _ = writeln!(out, "Instance pairings");
        let _ = writeln!(out);
        render_pairings_table(&mut out, &pairing_nodes, colorize, max_width);
    }

    // Dependencies reuse node labels but a distinct `➔` arrow (bindings above
    // use a lighter `→`) so the two relationships never read as the same edge.
    let _ = writeln!(out, "Dependencies");
    if edges.is_empty() {
        let _ = writeln!(out, "  (none)");
    } else {
        for edge in edges {
            // A contract-implementation edge is annotated with the contract it
            // routes through, so it reads distinctly from a direct node dep. The
            // interface name is tinted the same as the node labels it relates.
            let via = match &edge.via_contract {
                Some(iface) => format!(
                    " (via {} contract implementation)",
                    paint(colorize, NODE_COLOR, iface)
                ),
                None => String::new(),
            };
            let _ = writeln!(
                out,
                "  {} ➔ {}{}",
                paint(colorize, NODE_COLOR, &edge.from.label()),
                paint(colorize, NODE_COLOR, &edge.to.label()),
                via,
            );
        }
    }

    out
}

/// The topics each live instance publishes below its declared rate, under a
/// `Flagged topics` heading: nothing when no instance has one. `peppy stack
/// topics` shows every topic with its rates.
fn write_flagged_topics(out: &mut String, nodes: &[SerializedNode], colorize: bool) {
    write_faults(out, "Flagged topics", nodes, colorize, |instance| {
        crate::commands::shown_flagged_topics(instance.health(), &instance.flagged_topics)
            .iter()
            .map(crate::commands::flagged_topic_line)
            .collect()
    });
}

/// The links of each live instance whose endpoint no device offers, under a
/// `Links not ready` heading: nothing when every link is ready.
fn write_unready_links(out: &mut String, nodes: &[SerializedNode], colorize: bool) {
    write_faults(out, "Links not ready", nodes, colorize, |instance| {
        crate::commands::shown_unready_links(instance.health(), &instance.unready_links)
            .iter()
            .map(crate::commands::unready_link_line)
            .collect()
    });
}

/// The lines that `faults` gives for each instance, under the instance and one
/// `heading`: nothing when no instance has one.
fn write_faults(
    out: &mut String,
    heading: &str,
    nodes: &[SerializedNode],
    colorize: bool,
    faults: impl Fn(&SerializedInstance) -> Vec<String>,
) {
    use std::fmt::Write as _;

    let faulty: Vec<(&SerializedInstance, Vec<String>)> = nodes
        .iter()
        .flat_map(|node| &node.instances)
        .map(|instance| (instance, faults(instance)))
        .filter(|(_, lines)| !lines.is_empty())
        .collect();
    if faulty.is_empty() {
        return;
    }
    let _ = writeln!(out, "{heading}");
    let _ = writeln!(out);
    for (instance, lines) in faulty {
        let _ = writeln!(
            out,
            "  {}",
            paint(colorize, INSTANCE_COLOR, &instance.instance_id)
        );
        for line in lines {
            let _ = writeln!(out, "    {}", paint(colorize, HEALTH_DEGRADED_COLOR, &line));
        }
    }
    let _ = writeln!(out);
}

// The tables are tinted with the shared `stack` color palette so `stack list`
// and `stack benchmark` color the same things the same way. `col_width` strips
// these codes before measuring, so a colored cell occupies the same display
// columns as its plain text and the box stays aligned.
use crate::commands::colors::{
    BINDING_COLOR, CORE_NODE_COLOR, COUNT_COLOR, ENDPOINT_LABEL_COLOR, HEALTH_DEGRADED_COLOR,
    HEALTH_HEALTHY_COLOR, HEALTH_UNHEALTHY_COLOR, INSTANCE_COLOR, NODE_COLOR, STATUS_FAILED_COLOR,
    STATUS_FINISHED_COLOR, STATUS_RUNNING_COLOR, STATUS_STARTING_COLOR, paint,
};
use crate::commands::table::{col_width, render_table, wrap};

/// Headers for the nodes table, one row per node.
const HEADERS: [&str; 4] = ["NODE", "STAGE", "INSTANCES", "PATH"];

fn render_nodes_table(
    out: &mut String,
    nodes: &[SerializedNode],
    colorize: bool,
    max_width: Option<usize>,
) {
    let rows: Vec<Vec<String>> = nodes
        .iter()
        .map(|n| {
            vec![
                paint(colorize, NODE_COLOR, &n.label()),
                n.stage.as_str().to_string(),
                paint(colorize, COUNT_COLOR, &format_instances_compact(n)),
                display_path(n),
            ]
        })
        .collect();

    // A single block: the nodes table has no internal group rules.
    render_table(out, &HEADERS, &[rows], max_width);
}

/// Headers for the per-instance bindings table. The node→instance→binding
/// hierarchy is conveyed by row grouping rather than nesting columns: a node
/// label appears only on the first row of its group, an instance id (with its
/// status and health) only on the first of its binding rows, and a horizontal
/// rule separates node groups.
const BINDING_HEADERS: [&str; 7] = [
    "NODE", "INSTANCE", "STATUS", "HEALTH", "RESTARTS", "CLOCK", "BINDINGS",
];

/// Renders the per-instance bindings table. `nodes` must already be filtered
/// to entries with at least one instance; the caller prints `(none)` when
/// none qualify, so this never emits an empty body.
fn render_bindings_table(
    out: &mut String,
    nodes: &[&SerializedNode],
    colorize: bool,
    max_width: Option<usize>,
) {
    // One block of rows per node, so `render_table` draws a rule between node
    // groups (keeping it unambiguous which instances belong to which node, even
    // when a node's last instance has a single binding). Within a block, the
    // NODE cell is populated only on the first row and each instance's INSTANCE,
    // STATUS, and HEALTH cells only on the first of its binding rows; the rest
    // are blank continuation cells.
    //
    // The domains of every instance in the table at once, so a frozen lifetime
    // and the one that replaced it are told apart in the column naming them.
    let labels = DomainLabels::of(
        nodes
            .iter()
            .flat_map(|node| &node.instances)
            .filter_map(|instance| instance.clock.domain()),
    );
    let blocks: Vec<Vec<Vec<String>>> = nodes
        .iter()
        .map(|node| {
            let mut rows: Vec<Vec<String>> = Vec::new();
            let mut node_cell = paint(colorize, NODE_COLOR, &node.label());
            for instance in &node.instances {
                let mut instance_cell = paint(colorize, INSTANCE_COLOR, &instance.instance_id);
                let mut status_cell = format_instance_status(instance, colorize);
                let mut health_cell = format_instance_health(instance, colorize);
                let mut restarts_cell = instance.restart_status.restart_count.to_string();
                let mut clock_cell = format_instance_clock(instance, &labels, colorize);
                for binding in format_instance_bindings(instance, colorize) {
                    rows.push(vec![
                        std::mem::take(&mut node_cell),
                        std::mem::take(&mut instance_cell),
                        std::mem::take(&mut status_cell),
                        std::mem::take(&mut health_cell),
                        std::mem::take(&mut restarts_cell),
                        std::mem::take(&mut clock_cell),
                        binding,
                    ]);
                }
            }
            rows
        })
        .collect();

    render_table(out, &BINDING_HEADERS, &blocks, max_width);
}

/// The clock an instance reads, as `stack list` shows it: `wall`, or a
/// simulated domain as `name@core_node`, carrying the incarnation that tells
/// it apart where the table holds a second lifetime of that name on that
/// machine. An instance reads one clock for its lifetime, so this is a
/// property of the instance, not of any one binding.
fn format_instance_clock(
    instance: &SerializedInstance,
    labels: &DomainLabels,
    colorize: bool,
) -> String {
    let label = instance
        .clock
        .domain()
        .map_or_else(|| instance.clock.label(), |domain| labels.label(domain));
    paint(colorize, BINDING_COLOR, &label)
}

/// Headers for the per-instance endpoints table; grouped like the bindings
/// table (node label on the first row of its group, instance id on the first
/// of its endpoint rows, kind and label on the first of an endpoint's URL
/// rows).
const ENDPOINT_HEADERS: [&str; 5] = ["NODE", "INSTANCE", "KIND", "LABEL", "ENDPOINT"];

/// Renders the per-instance endpoints table, one row per URL. `nodes` must
/// already be filtered to entries with at least one instance serving an
/// endpoint.
fn render_endpoints_table(
    out: &mut String,
    nodes: &[&SerializedNode],
    colorize: bool,
    max_width: Option<usize>,
) {
    let blocks: Vec<Vec<Vec<String>>> = nodes
        .iter()
        .map(|node| {
            let mut rows: Vec<Vec<String>> = Vec::new();
            let mut node_cell = paint(colorize, NODE_COLOR, &node.label());
            for instance in &node.instances {
                if instance.endpoints.is_empty() {
                    continue;
                }
                let mut instance_cell = paint(colorize, INSTANCE_COLOR, &instance.instance_id);
                for endpoint in &instance.endpoints {
                    let mut kind_cell = endpoint.kind.to_string();
                    let mut label_cell = paint(colorize, ENDPOINT_LABEL_COLOR, &endpoint.label);
                    for url in &endpoint.urls {
                        rows.push(vec![
                            std::mem::take(&mut node_cell),
                            std::mem::take(&mut instance_cell),
                            std::mem::take(&mut kind_cell),
                            std::mem::take(&mut label_cell),
                            url.clone(),
                        ]);
                    }
                }
            }
            rows
        })
        .collect();

    render_table(out, &ENDPOINT_HEADERS, &blocks, max_width);
}

/// Headers for the per-instance pairings table; grouped like the bindings
/// table (node label on the first row of its group, instance id on the first
/// of its slot rows).
const PAIRING_HEADERS: [&str; 3] = ["NODE", "INSTANCE", "PAIRINGS"];

/// Renders the per-instance pairing-slot table. `nodes` must already be
/// filtered to entries with at least one instance carrying pairing slots.
fn render_pairings_table(
    out: &mut String,
    nodes: &[&SerializedNode],
    colorize: bool,
    max_width: Option<usize>,
) {
    let blocks: Vec<Vec<Vec<String>>> = nodes
        .iter()
        .map(|node| {
            let mut rows: Vec<Vec<String>> = Vec::new();
            let mut node_cell = paint(colorize, NODE_COLOR, &node.label());
            for instance in &node.instances {
                if instance.pairing_slots.is_empty() {
                    continue;
                }
                let mut instance_cell = paint(colorize, INSTANCE_COLOR, &instance.instance_id);
                for line in format_instance_pairings(instance, colorize) {
                    rows.push(vec![
                        std::mem::take(&mut node_cell),
                        std::mem::take(&mut instance_cell),
                        line,
                    ]);
                }
            }
            rows
        })
        .collect();

    render_table(out, &PAIRING_HEADERS, &blocks, max_width);
}

/// One display string per pair on the instance, ordered by link id and, on
/// a slot holding several, in establishment order:
/// `link_id ⇌ peer_instance:peer_link@core_node (pairing:tag)` per pair (the
/// `@core_node` suffix matches the bindings table's `instance@node` producer
/// style), `link_id ⇌ (unpaired) [role r of pairing:tag]` for a slot holding
/// none; the role makes an unpaired row self-describing when composing a
/// `--link` for it.
fn format_instance_pairings(instance: &SerializedInstance, colorize: bool) -> Vec<String> {
    instance
        .pairing_slots
        .iter()
        .flat_map(|(link_id, slot)| {
            let link = paint(colorize, BINDING_COLOR, link_id);
            if slot.peers.is_empty() {
                // A slot whose cardinality admits an empty set is holding its
                // steady state; every other one is missing the peer it expects.
                let empty = if slot.cardinality.allows_empty() {
                    "(no pairs)"
                } else {
                    "(unpaired)"
                };
                return vec![format!(
                    "{link} ⇌ {empty} [role {} of {}:{}]",
                    slot.role, slot.pairing_name, slot.pairing_tag,
                )];
            }
            slot.peers
                .iter()
                .map(|pair| {
                    let peer = paint(
                        colorize,
                        INSTANCE_COLOR,
                        &format!(
                            "{}:{}@{}",
                            pair.peer.instance_id, pair.peer_link_id, pair.peer.core_node
                        ),
                    );
                    // The copy is what tells one robot's limb from another's.
                    format!(
                        "{link} ⇌ {peer}{} ({}:{})",
                        copy_label(pair.copy.as_ref()),
                        slot.pairing_name,
                        slot.pairing_tag,
                    )
                })
                .collect()
        })
        .collect()
}

/// The instance's lifecycle state for the STATUS column. Tinted as a
/// traffic-light cue (green once running, yellow while still starting, blue
/// once finished cleanly, red if it crashed) and rendered from the same
/// `InstanceState` that `peppy node info` shows as `[running]`/`[starting]`,
/// without the brackets since the column delimits it.
fn format_instance_status(instance: &SerializedInstance, colorize: bool) -> String {
    let color = match instance.state {
        InstanceState::Running => STATUS_RUNNING_COLOR,
        InstanceState::Starting | InstanceState::Restarting => STATUS_STARTING_COLOR,
        InstanceState::Finished => STATUS_FINISHED_COLOR,
        InstanceState::Failed => STATUS_FAILED_COLOR,
    };
    paint(colorize, color, &instance.state.to_string())
}

/// The instance's health for the HEALTH column, as
/// [`SerializedInstance::health`] gives it: green for `healthy`, yellow for
/// `not_ready` (a device does not offer what it is linked to) and for
/// `degraded` (it publishes a topic below its declared rate), red for
/// `unhealthy` (it answers no health check), so an instance with a fault
/// stands out. An instance without a process (restarting/finished/failed) has
/// no health to report and renders a neutral, uncolored `-`.
fn format_instance_health(instance: &SerializedInstance, colorize: bool) -> String {
    let health = instance.health();
    let label = crate::commands::instance_health_label(health);
    let Some(health) = health else {
        return label.to_string();
    };
    let color = match health {
        InstanceHealth::Healthy => HEALTH_HEALTHY_COLOR,
        InstanceHealth::NotReady | InstanceHealth::Degraded => HEALTH_DEGRADED_COLOR,
        InstanceHealth::Unhealthy => HEALTH_UNHEALTHY_COLOR,
    };
    paint(colorize, color, label)
}

/// One display string per slot binding on the instance, in `link_id →
/// producers` form and ordered by link id (`BTreeMap` iteration order). Each
/// side is tinted by what it denotes: the link id in the binding color, the
/// producers in the instance color (they name other instances), so the line
/// is readable by hue rather than by column. The `→` arrow is deliberately
/// lighter than the `➔` used for dependencies so the two relationships read
/// differently. Returns `["(none)"]` when the instance has no bindings so its
/// row still renders.
fn format_instance_bindings(instance: &SerializedInstance, colorize: bool) -> Vec<String> {
    if instance.slot_bindings.is_empty() {
        return vec!["(none)".to_string()];
    }
    instance
        .slot_bindings
        .iter()
        .map(|(link_id, bound)| {
            format!(
                "{} → {}",
                paint(colorize, BINDING_COLOR, link_id),
                paint(colorize, INSTANCE_COLOR, &format_slot_binding(bound)),
            )
        })
        .collect()
}

/// Right-hand side of a `link_id -> …` binding line: the slot's bound
/// producer set in declaration order, each member rendered as its full address,
/// `<link target>@<core node>`, so the endpoints of one instance stay apart,
/// followed by ` [copy NAME]` for a member a copy brought, and joined with
/// commas. An empty set (a `zero_or_more` slot bound to nothing, or a
/// `zero_or_one` slot the deployment declared vacant) renders as
/// `(empty set)` so it never reads as a missing row.
fn format_slot_binding(bound: &config::runtime::BoundProducers) -> String {
    if bound.is_empty() {
        return "(empty set)".to_string();
    }
    bound
        .iter()
        .map(|member| {
            format!(
                "{}{}",
                member.producer,
                copy_label(member.copy.as_ref().map(|copy| &copy.name))
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The ` [copy NAME]` a member of a set or a pair carries when a copy brought
/// it; an instance running outside a copy has none to name.
fn copy_label(copy: Option<&config::runtime::Name>) -> String {
    copy.map_or_default(|copy| format!(" [copy {}]", copy.as_str()))
}

/// The states of an instance, in the order the instance summary of a node
/// lists them.
const INSTANCE_SUMMARY_ORDER: [InstanceState; 5] = [
    InstanceState::Running,
    InstanceState::Starting,
    InstanceState::Restarting,
    InstanceState::Finished,
    InstanceState::Failed,
];

/// Compact per-node instance summary. Detailed per-instance info is
/// intentionally deferred to `peppy node info`; the list view is meant to
/// fit one node per row. Terminal instances (finished/crashed) are counted too,
/// so a one-shot node that has completed still shows up rather than reading as
/// `0` once its only instance exits.
fn format_instances_compact(node: &SerializedNode) -> String {
    if node.instances.is_empty() {
        return "0".to_string();
    }
    let parts: Vec<String> = INSTANCE_SUMMARY_ORDER
        .into_iter()
        .filter_map(|state| {
            let count = node
                .instances
                .iter()
                .filter(|instance| instance.state == state)
                .count();
            (count > 0).then(|| format!("{count} {}", state.as_str()))
        })
        .collect();

    // Instances that share one state use a compact phrasing; any mix
    // (including instances without a process) is an explicit per-state
    // breakdown under the count of all instances, so no instance is silently
    // dropped from the count.
    match parts.as_slice() {
        [only] => only.clone(),
        _ => format!("{} ({})", node.instances.len(), parts.join(", ")),
    }
}

/// For nodes that have been built, the artifact path is the most useful
/// locator; otherwise fall back to the source config path. The home directory
/// is collapsed to `~` to keep the column narrow.
fn display_path(node: &SerializedNode) -> String {
    shorten_home(node.artifact_path.as_deref().unwrap_or(&node.config_path))
}

/// Collapses a leading home-directory prefix to `~`, matching shell display.
/// Returns the path unchanged when the home dir can't be resolved.
fn shorten_home(path: &str) -> String {
    match dirs::home_dir().as_deref().and_then(|h| h.to_str()) {
        Some(home) => shorten_home_with(path, home),
        None => path.to_string(),
    }
}

/// Core of [`shorten_home`], split out so it can be tested without depending on
/// the ambient home directory. Only an exact home dir or one followed by a
/// separator is rewritten, so a sibling like `/home/user2/...` is never
/// mangled into `~2/...`.
fn shorten_home_with(path: &str, home: &str) -> String {
    // Trailing separators on the resolved home would break the boundary check
    // below; a home of `/` has no useful `~` form, so leave such paths as-is.
    let home = home.trim_end_matches('/');
    if home.is_empty() {
        return path.to_string();
    }
    if path == home {
        return "~".to_string();
    }
    if let Some(rest) = path.strip_prefix(home)
        && rest.starts_with('/')
    {
        return format!("~{rest}");
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::serialized_node;
    use crate::commands::table::strip_ansi;
    use config::runtime::ClockBinding;
    use peppylib::messaging::ProducerRef;
    use unicode_width::UnicodeWidthStr;

    /// A publisher that stopped leaves its consumers reading the instant it
    /// froze on, so a replacement under the same name puts two lifetimes in
    /// one table. The CLOCK column carries the incarnation that tells them
    /// apart, and a single lifetime keeps reading as `name@core_node`.
    #[test]
    fn the_clock_column_tells_two_lifetimes_of_one_name_apart() {
        let reading = |instance_id: &str, incarnation: u64| SerializedInstance {
            clock: ClockBinding::consumer(
                config::runtime::ClockDomainId::new(
                    config::runtime::Name::new("robot").expect("a domain name"),
                    config::runtime::CoreNodeName::new("core-a").expect("a machine name"),
                    config::runtime::ClockIncarnation::try_from(incarnation).expect("non-zero"),
                ),
                ProducerRef::new("core-a", "sim_1"),
            ),
            ..SerializedInstance::of(instance_id.to_string(), InstanceState::Running)
        };
        let listing = |instances: Vec<SerializedInstance>| {
            format_stack_body(
                &[SerializedNode {
                    instances,
                    ..serialized_node("arm", "v1", NodeStage::Ready, &[])
                }],
                &[],
                false,
                None,
            )
        };

        let both = listing(vec![
            reading("frozen_1", 0x0011_2222_3333_4444),
            reading("fresh_1", 0x001a_aabb_bccc_cddd),
        ]);
        assert!(
            both.contains("robot@core-a#00112222") && both.contains("robot@core-a#001aaabb"),
            "each lifetime carries its own incarnation:\n{both}"
        );

        let one = listing(vec![reading("only_1", 0x0011_2222_3333_4444)]);
        assert!(
            one.contains("robot@core-a") && !one.contains("robot@core-a#"),
            "a single lifetime reads as name@core_node:\n{one}"
        );
    }

    /// The endpoints table appears only when an instance serves one, with
    /// one row per endpoint URL under the kind and label of the endpoint
    /// and the instance that serves it.
    #[test]
    fn endpoints_are_listed_per_instance_and_only_when_served() {
        let mut server = serialized_node(
            "mcp_camera_and_recording_v1",
            "builtin",
            NodeStage::Ready,
            &[("mcp", InstanceState::Running)],
        );
        server.instances[0].endpoints = vec![
            core_node_api::InstanceEndpoint {
                label: "camera_and_recording_v1".to_string(),
                kind: config::node::EndpointKind::Mcp,
                urls: vec!["http://127.0.0.1:8900/camera_and_recording/v1/mcp".to_string()],
            },
            core_node_api::InstanceEndpoint {
                label: "camera_only_v1".to_string(),
                kind: config::node::EndpointKind::Mcp,
                urls: vec!["http://127.0.0.1:8900/camera_only/v1/mcp".to_string()],
            },
        ];
        let mut panel = serialized_node(
            "openarm_web_commander",
            "v1",
            NodeStage::Ready,
            &[("panel_inst", InstanceState::Running)],
        );
        panel.instances[0].endpoints = vec![core_node_api::InstanceEndpoint {
            label: "panel".to_string(),
            kind: config::node::EndpointKind::Page,
            urls: vec![
                "http://127.0.0.1:8765".to_string(),
                "http://192.168.1.5:8765".to_string(),
            ],
        }];
        let camera = serialized_node(
            "uvc_camera",
            "v1",
            NodeStage::Ready,
            &[("the_camera", InstanceState::Running)],
        );
        let out = format_stack_body(&[camera.clone(), server, panel], &[], false, None);
        assert!(out.contains("Instance endpoints"), "{out}");
        for header in ["KIND", "LABEL", "ENDPOINT"] {
            assert!(
                out.contains(header),
                "the `{header}` column is present: {out}"
            );
        }
        let row = |needle: &str| {
            out.lines()
                .find(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("a row for {needle}: {out}"))
                .to_string()
        };
        let first_mcp = row("http://127.0.0.1:8900/camera_and_recording/v1/mcp");
        assert!(
            first_mcp.contains("mcp") && first_mcp.contains("camera_and_recording_v1"),
            "the row carries the kind and label: {first_mcp}"
        );
        let second_mcp = row("http://127.0.0.1:8900/camera_only/v1/mcp");
        assert!(second_mcp.contains("camera_only_v1"), "{second_mcp}");
        let first_url = row("http://127.0.0.1:8765");
        assert!(
            first_url.contains("page") && first_url.contains("panel"),
            "the first URL row of an endpoint carries its kind and label: {first_url}"
        );
        let second_url = row("http://192.168.1.5:8765");
        assert!(
            !second_url.contains("page") && !second_url.contains("panel_inst"),
            "a further URL of the same endpoint has its own row under blank cells: {second_url}"
        );
        let endpoints_section = out
            .split("Instance endpoints")
            .nth(1)
            .expect("the section exists");
        assert!(
            !endpoints_section
                .split("Dependencies")
                .next()
                .unwrap()
                .contains("uvc_camera"),
            "a node serving no endpoint has no row: {out}"
        );

        let without = format_stack_body(&[camera], &[], false, None);
        assert!(!without.contains("Instance endpoints"), "{without}");
    }

    /// `(instance_id, state, [(slot, producers)])` rows fed to
    /// [`binding_node`]; each slot carries its ordered bound set.
    type InstanceSpec<'a> = (&'a str, InstanceState, Vec<(&'a str, Vec<ProducerRef>)>);

    /// A bound member a copy brought names the copy beside its address; one
    /// the launcher bound does not.
    #[test]
    fn a_bound_member_names_the_copy_it_belongs_to() {
        let bound = config::runtime::BoundProducers::try_from(vec![
            config::runtime::BoundMember::from(ProducerRef::new("core_a", "hub_arm")),
            config::runtime::BoundMember {
                producer: ProducerRef::new("core_b", "alpha_arm"),
                copy: Some(config::runtime::CopyTag {
                    name: config::runtime::Name::new("alpha").unwrap(),
                    instance_id: config::runtime::Name::new("arm").unwrap(),
                }),
            },
        ])
        .unwrap();
        assert_eq!(
            format_slot_binding(&bound),
            "hub_arm@core_a, alpha_arm@core_b [copy alpha]"
        );
    }

    /// Like `commands::serialized_node` but lets each instance carry slot bindings, for
    /// exercising the bindings table. Always `Ready`/`v1`.
    fn binding_node(name: &str, instances: Vec<InstanceSpec<'_>>) -> SerializedNode {
        SerializedNode {
            instances: instances
                .into_iter()
                .map(|(id, state, binds)| SerializedInstance {
                    slot_bindings: binds
                        .into_iter()
                        .map(|(slot, producers)| {
                            (
                                slot.to_string(),
                                config::runtime::BoundProducers::try_from(producers)
                                    .expect("test producer sets are duplicate-free"),
                            )
                        })
                        .collect(),
                    ..SerializedInstance::of(id.to_string(), state)
                })
                .collect(),
            ..serialized_node(name, "v1", NodeStage::Ready, &[])
        }
    }

    fn successful_section(core_node: &str, host_name: &str) -> StackSection {
        StackSection {
            core_node: core_node.to_string(),
            instance_id: Some("gen-1".to_string()),
            host_name: host_name.to_string(),
            live_claimants: 1,
            launch: None,
            reservation: None,
            copies: Vec::new(),
            copy_change: None,
            launch_copies: Vec::new(),
            lease_query: Ok(None),
            outcome: Ok((
                vec![serialized_node(core_node, "v1", NodeStage::Root, &[])],
                Vec::new(),
            )),
        }
    }

    #[test]
    fn participants_and_failed_queries_report_unknown_halt_and_leases() {
        let mut participant = successful_section("peer", "b");
        participant.launch = Some(LaunchIdentity::new("launch", "coordinator"));
        assert!(!participant.owns_leases());
        let mut coordinator = successful_section("coordinator", "a");
        coordinator.launch = participant.launch.clone();
        let mut standalone = successful_section("solo", "c");
        for section in [&mut coordinator, &mut standalone] {
            assert!(section.owns_leases());
            section.lease_query = Err("robot_leases.list failed".into());
        }
        standalone.outcome = Err("invalid graph".into());
        let sections = [participant, coordinator, standalone];
        assert_eq!(failed_names(&sections), ["coordinator", "solo"]);
        let output = format_stack_list(&sections, false, None);
        assert_eq!(
            output
                .matches("Halt and leases unavailable: robot_leases.list failed")
                .count(),
            2
        );
        assert!(output.contains("coordinator:v1"), "{output}");
        assert!(output.contains("invalid graph"), "{output}");
        assert!(!output.contains("HALTED"));
        let doc: serde_json::Value = serde_json::from_str(&render_stack_json(&sections)).unwrap();
        for (index, node) in doc["core_nodes"].as_array().unwrap().iter().enumerate() {
            for field in ["halted", "halted_by", "leases"] {
                assert_eq!(node.get(field), Some(&serde_json::Value::Null));
            }
            if index == 0 {
                assert!(node["lease_error"].is_null());
            } else {
                assert_eq!(node["lease_error"], "robot_leases.list failed");
            }
        }
        let nodes = &doc["core_nodes"];
        assert!(nodes[1]["error"].is_null());
        assert_eq!(nodes[1]["stack"]["nodes"][0]["name"], "coordinator");
        assert!(nodes[2]["stack"].is_null());
        assert_eq!(nodes[2]["error"], "invalid graph");
    }

    #[test]
    fn a_halt_is_visible_above_the_stack_and_after_the_last_panel() {
        let mut solo = successful_section("solo", "a");
        solo.lease_query = Ok(Some(LeaseStatus {
            halted: true,
            halted_by: "operator".into(),
            leases: vec![],
        }));
        let output = format_stack_list(&[solo, successful_section("peer", "b")], false, None);
        let banner = "HALTED by operator: no robot moves until `peppy stack clear-halt`";
        assert!(output.find(banner).unwrap() < output.find("Core node: peer").unwrap());
        assert!(
            output.ends_with("HALTED: solo. Clear with `peppy stack clear-halt`.\n"),
            "{output}"
        );
    }

    fn lease(robot: &str) -> FleetLease {
        FleetLease {
            robot: robot.into(),
            holder: "director".into(),
            holder_core_node: "desk".into(),
            name: "pick".into(),
            open: false,
            giver: String::new(),
            giver_core_node: String::new(),
            receiver: String::new(),
            receiver_core_node: String::new(),
        }
    }

    #[test]
    fn leases_survive_the_removal_of_the_last_copy() {
        let mut section = successful_section("solo", "a");
        let mut orphan = lease("alpha");
        orphan.giver = "client".into();
        orphan.giver_core_node = "laptop".into();
        section.lease_query = Ok(Some(LeaseStatus {
            halted: false,
            halted_by: String::new(),
            leases: vec![orphan],
        }));
        let output = format_stack_list(&[section], false, None);
        assert!(output.contains("Lease on removed copy alpha: director on desk for `pick` (open: false), from client on laptop"), "{output}");
    }

    /// The JSON report mirrors the sections: the identity facts, the
    /// launch and reservation identities, and per section either the
    /// daemon's serialized graph or the query error, exactly one of the
    /// two null.
    #[test]
    fn json_report_carries_the_graph_or_the_error() {
        let mut healthy = successful_section("core-a", "host-a");
        healthy.launch = Some(LaunchIdentity::new("launch-1", "cn-coordinator"));
        if let Ok((nodes, _)) = &mut healthy.outcome {
            nodes.push(serialized_node(
                "worker",
                "v1",
                NodeStage::Ready,
                &[("w-1", InstanceState::Running)],
            ));
        }
        let failed = StackSection {
            core_node: "core-b".to_string(),
            instance_id: None,
            host_name: "unknown".to_string(),
            live_claimants: 2,
            launch: None,
            reservation: Some(LaunchIdentity::new("launch-2", "cn-coordinator")),
            copies: Vec::new(),
            copy_change: None,
            launch_copies: Vec::new(),
            lease_query: Ok(None),
            outcome: Err("query timed out".to_string()),
        };

        let text = render_stack_json(&[healthy, failed]);
        let doc: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");

        let first = &doc["core_nodes"][0];
        assert_eq!(first["core_node"], "core-a");
        assert_eq!(first["instance_id"], "gen-1");
        assert_eq!(first["host_name"], "host-a");
        assert_eq!(first["live_claimants"], 1);
        assert_eq!(first["launch"]["launch_id"], "launch-1");
        assert_eq!(first["launch"]["coordinator_core_node"], "cn-coordinator");
        assert!(first["reservation"].is_null());
        assert!(first["error"].is_null());
        assert_eq!(first["stack"]["nodes"][0]["stage"], "Root");
        assert_eq!(first["stack"]["nodes"][1]["name"], "worker");
        assert_eq!(
            first["stack"]["nodes"][1]["instances"][0]["state"],
            "running"
        );
        assert_eq!(first["stack"]["nodes"][1]["instances"][0]["healthy"], true);
        assert_eq!(
            first["stack"]["nodes"][1]["instances"][0]["health"],
            "healthy"
        );
        assert_eq!(
            first["stack"]["nodes"][1]["instances"][0]["flagged_topics"],
            serde_json::json!([])
        );
        assert_eq!(first["stack"]["edges"], serde_json::json!([]));

        let second = &doc["core_nodes"][1];
        assert_eq!(second["core_node"], "core-b");
        assert!(second["instance_id"].is_null());
        assert_eq!(second["live_claimants"], 2);
        assert!(second["launch"].is_null());
        assert_eq!(second["reservation"]["launch_id"], "launch-2");
        assert!(second["stack"].is_null());
        assert_eq!(second["error"], "query timed out");
    }

    /// The slice line attributes a stack to the launch that produced it, and
    /// the reservation line shows a machine currently held: which launch,
    /// which coordinator, and the exact command that clears THIS machine.
    /// Without that line a stale reservation is invisible everywhere, and the
    /// operator has no way to aim the escape hatch.
    #[test]
    fn launch_slice_and_reservation_are_reported_with_the_clearing_command() {
        let sections = vec![StackSection {
            launch: Some(LaunchIdentity::new("launch-old", "cn-coordinator")),
            reservation: Some(LaunchIdentity::new("launch-held", "cn-coordinator")),
            ..successful_section("cn-participant", "robo-a")
        }];
        let out = format_stack_list(&sections, false, None);
        assert!(
            out.contains("Slice of launch launch-old (coordinator: cn-coordinator)"),
            "the slice must name its launch:\n{out}"
        );
        assert!(
            out.contains("Reserved for launch launch-held driven by cn-coordinator"),
            "the reservation must name the launch holding the machine:\n{out}"
        );
        assert!(
            out.contains("`peppy stack reset --core-node cn-participant`"),
            "the reservation line must spell the command that clears THIS machine:\n{out}"
        );
    }

    #[test]
    fn copies_are_listed_with_option_machine_selection_and_instances() {
        let sections = vec![StackSection {
            lease_query: Ok(Some(LeaseStatus {
                halted: false,
                halted_by: String::new(),
                leases: vec![FleetLease {
                    open: true,
                    receiver: "viewer".into(),
                    receiver_core_node: "remote".into(),
                    ..lease("alpha")
                }],
            })),
            copies: vec![
                core_node_api::encoding::CopyInfo {
                    name: config::runtime::CopyName::new("alpha").unwrap(),
                    option: "openarm_v2".to_string(),
                    core_node: config::runtime::CoreNodeName::new("jetson-1").unwrap(),
                    instance_ids: vec![
                        config::runtime::Name::new("alpha_arm_inst").unwrap(),
                        config::runtime::Name::new("alpha_commander_inst").unwrap(),
                        config::runtime::Name::new("alpha_brain_inst").unwrap(),
                    ],
                    selections: vec![
                        "commander=web_commander".parse().unwrap(),
                        "brain=ai_brain_vla@cn-gpu-box".parse().unwrap(),
                    ],
                    set_members: ["sim_inst/cams/alpha.wrist_left", "alpha_chest"]
                        .into_iter()
                        .map(|target| core_node_api::encoding::SetMember {
                            instance_id: config::runtime::Name::new("panel_inst").unwrap(),
                            link_id: "cameras".to_string(),
                            target: target.parse().unwrap(),
                        })
                        .chain([core_node_api::encoding::SetMember {
                            instance_id: config::runtime::Name::new("monitor_inst").unwrap(),
                            link_id: "robots".to_string(),
                            target: "alpha_arm_inst".parse().unwrap(),
                        }])
                        .collect(),
                },
                core_node_api::encoding::CopyInfo {
                    name: config::runtime::CopyName::new("bravo").unwrap(),
                    option: "openarm_v2".to_string(),
                    core_node: config::runtime::CoreNodeName::new("jetson-2").unwrap(),
                    instance_ids: vec![config::runtime::Name::new("bravo_arm_inst").unwrap()],
                    selections: Vec::new(),
                    set_members: Vec::new(),
                },
            ],
            ..successful_section("cn-coordinator", "robo-a")
        }];
        let out = format_stack_list(&sections, false, None);
        let position = out
            .find("  Lease: director on desk for `pick` (open: true), offered to viewer on remote")
            .unwrap();
        assert!(
            out.find("Copy alpha").unwrap() < position
                && position < out.find("Copy bravo").unwrap()
        );
        assert_eq!(out.matches("Lease:").count(), 1);
        assert!(!out.contains("HALTED"));
        assert!(
            out.contains(
                "Copy alpha of openarm_v2 on jetson-1: \
                 commander=web_commander,brain=ai_brain_vla@cn-gpu-box"
            ),
            "the copy names its option, machine and selections, as words that paste into \
             --with:\n{out}"
        );
        assert!(
            out.contains("Instances: alpha_arm_inst, alpha_commander_inst, alpha_brain_inst"),
            "the copy lists its minted instances:\n{out}"
        );
        let json: serde_json::Value = serde_json::from_str(&render_stack_json(&sections)).unwrap();
        let node = &json["core_nodes"][0];
        assert_eq!(node["halted"], false);
        assert_eq!(node["halted_by"], "");
        assert_eq!(
            node["leases"],
            serde_json::json!([{
                "robot": "alpha", "holder": "director", "holder_core_node": "desk",
                "name": "pick", "open": true, "giver": "", "giver_core_node": "",
                "receiver": "viewer", "receiver_core_node": "remote"
            }])
        );
        assert_eq!(
            json["core_nodes"][0]["copies"][0]["selections"],
            serde_json::json!([
                { "axis": "commander", "option": "web_commander" },
                { "axis": "brain", "option": "ai_brain_vla", "core_node": "cn-gpu-box" },
            ]),
            "a part on another machine names it, a part with the copy names none"
        );
        assert_eq!(json["core_nodes"][0]["copies"][0]["core_node"], "jetson-1");
        assert!(
            out.contains("    monitor_inst.links.robots → alpha_arm_inst"),
            "the copy lists the set members it added:\n{out}"
        );
        assert!(
            out.contains(
                "    panel_inst.links.cameras → sim_inst/cams/alpha.wrist_left, alpha_chest"
            ),
            "every member of one slot shares that slot's row:\n{out}"
        );
        assert!(
            out.find("panel_inst.links.cameras") < out.find("monitor_inst.links.robots"),
            "the slots keep the record's order, not alphabetical order:\n{out}"
        );
        assert_eq!(
            out.matches("Set members:").count(),
            1,
            "one label per copy, and none for a copy that added no member:\n{out}"
        );
        assert!(
            out.contains("Copy bravo of openarm_v2 on jetson-2") && !out.contains("jetson-2:"),
            "a copy with no selection of its own ends at its machine:\n{out}"
        );
        assert!(!out.contains("the stack now"), "no change runs:\n{out}");
        assert!(
            !out.contains("Launch cop"),
            "a stack with no launch copy prints no launch copies section:\n{out}"
        );
    }

    /// The launch copies print after the copies, each in the form of a copy
    /// line under `Launch copies`, as the daemon lists them, and `--json`
    /// carries them under `launch_copies` in the form of `copies`.
    #[test]
    fn launch_copies_are_listed_after_the_copies_as_the_launch_started_them() {
        let copy = |name: &str, option: &str, machine: &str, selections: &[&str]| {
            core_node_api::encoding::CopyInfo {
                name: config::runtime::CopyName::new(name).unwrap(),
                option: option.to_string(),
                core_node: config::runtime::CoreNodeName::new(machine).unwrap(),
                instance_ids: vec![config::runtime::Name::new(format!("{name}_arm_inst")).unwrap()],
                selections: selections
                    .iter()
                    .map(|selection| selection.parse().unwrap())
                    .collect(),
                set_members: Vec::new(),
            }
        };
        let sections = vec![StackSection {
            copies: vec![
                copy("alpha", "openarm_v2", "jetson-1", &[]),
                copy(
                    "bravo",
                    "openarm_sim",
                    "jetson-2",
                    &["brain=ai_brain_vla@cn-gpu-box"],
                ),
            ],
            copy_change: Some(CopyChange {
                action: CopyAction::Join,
                name: config::runtime::CopyName::new("charlie").unwrap(),
                option: "openarm_v2".to_string(),
            }),
            launch_copies: vec![
                copy("alpha", "openarm_v2", "jetson-1", &[]),
                copy(
                    "bravo",
                    "openarm_v2",
                    "jetson-2",
                    &["brain=ai_brain_vla@cn-gpu-box"],
                ),
            ],
            ..successful_section("cn-coordinator", "robo-a")
        }];
        let out = format_stack_list(&sections, false, None);
        let launch_copies = out
            .find("│ Launch copies ")
            .expect("the launch copies have their heading");
        assert!(
            launch_copies
                > out
                    .find("Copy charlie of openarm_v2 joins the stack now")
                    .unwrap(),
            "the launch copies come after the copies and the change:\n{out}"
        );
        let section = &out[launch_copies..];
        let alpha = section
            .find("│   Launch copy alpha of openarm_v2 on jetson-1 ")
            .expect("a launch copy with no selection ends at its machine");
        let bravo = section
            .find("│   Launch copy bravo of openarm_v2 on jetson-2: brain=ai_brain_vla@cn-gpu-box ")
            .expect("a launch copy line names its option, machine and selections");
        assert!(alpha < bravo, "the daemon's order:\n{out}");

        let json: serde_json::Value = serde_json::from_str(&render_stack_json(&sections)).unwrap();
        assert_eq!(
            json["core_nodes"][0]["launch_copies"],
            serde_json::to_value(&sections[0].launch_copies).unwrap()
        );
        assert_eq!(
            json["core_nodes"][0]["launch_copies"][1]["selections"],
            serde_json::json!([
                { "axis": "brain", "option": "ai_brain_vla", "core_node": "cn-gpu-box" },
            ])
        );

        let removed_all = vec![StackSection {
            launch_copies: vec![copy("alpha", "openarm_v2", "jetson-1", &[])],
            ..successful_section("cn-coordinator", "robo-a")
        }];
        let out = format_stack_list(&removed_all, false, None);
        assert!(
            out.contains("│ Launch copies ")
                && out.contains("│   Launch copy alpha of openarm_v2 on jetson-1 "),
            "a launch whose every copy was removed still lists its launch copies:\n{out}"
        );
        assert!(!out.contains("│ Copy "), "{out}");
    }

    #[test]
    fn the_copy_change_names_its_copy_and_what_it_does() {
        for (action, line) in [
            (
                CopyAction::Join,
                "Copy charlie of so101_sim joins the stack now",
            ),
            (
                CopyAction::Remove,
                "Copy charlie of so101_sim leaves the stack now",
            ),
        ] {
            let section = StackSection {
                copy_change: Some(CopyChange {
                    action,
                    name: config::runtime::CopyName::new("charlie").unwrap(),
                    option: "so101_sim".to_string(),
                }),
                ..successful_section("cn-coordinator", "robo-a")
            };
            let out = format_stack_list(std::slice::from_ref(&section), false, None);
            assert!(out.contains(line), "got:\n{out}");
            let json: serde_json::Value =
                serde_json::from_str(&render_stack_json(&[section])).unwrap();
            assert_eq!(
                json["core_nodes"][0]["copy_change"],
                serde_json::json!({ "action": action.as_str(), "name": "charlie", "option": "so101_sim" })
            );
        }
    }

    #[test]
    fn a_standalone_stack_reports_no_launch_ownership() {
        let out = format_stack_list(&[successful_section("cn-solo", "robo-a")], false, None);
        assert!(!out.contains("Slice of launch"), "got:\n{out}");
        assert!(!out.contains("Reserved for launch"), "got:\n{out}");
    }

    /// A width limit caps the whole panel: the nested tables shrink and
    /// wrap first, prose lines wrap inside the panel, and no line of the
    /// output exceeds the limit.
    #[test]
    fn a_width_limit_caps_every_panel_and_table_line() {
        let long = "a_node_with_a_very_long_name_that_overruns_any_narrow_terminal_width";
        let sections = vec![StackSection {
            outcome: Ok((
                vec![serialized_node(
                    long,
                    "v1",
                    NodeStage::Ready,
                    &[("inst-1", InstanceState::Running)],
                )],
                Vec::new(),
            )),
            ..successful_section("cn-solo", "robo-a")
        }];

        let wide = format_stack_list(&sections, false, None);
        assert!(
            wide.lines().any(|line| UnicodeWidthStr::width(line) > 60),
            "the fixture must overrun 60 columns unfitted:\n{wide}"
        );

        let narrow = format_stack_list(&sections, false, Some(60));
        for line in narrow.lines() {
            assert!(UnicodeWidthStr::width(line) <= 60, "{line}\n{narrow}");
        }
    }

    #[test]
    fn multi_daemon_sections_keep_input_order_and_are_individually_boxed() {
        let sections = vec![
            successful_section("z-local", "robot-local"),
            successful_section("a-remote", "robot-remote"),
        ];
        let out = format_stack_list(&sections, false, None);

        let local = out
            .find("Core node: z-local (host: robot-local)")
            .expect("local section header");
        let remote = out
            .find("Core node: a-remote (host: robot-remote)")
            .expect("remote section header");
        assert!(
            local < remote,
            "formatter must preserve caller ordering:\n{out}"
        );

        let panels: Vec<&str> = out.trim_end().split("\n\n").collect();
        assert_eq!(panels.len(), 2, "one outer panel per core node:\n{out}");
        for (panel, core_node) in panels.iter().zip(["z-local", "a-remote"]) {
            let lines: Vec<&str> = panel.lines().collect();
            assert!(
                lines
                    .first()
                    .is_some_and(|line| line.starts_with('┌') && line.ends_with('┐')),
                "panel for {core_node} is missing its top border:\n{panel}"
            );
            assert!(
                lines.get(1).is_some_and(|line| line
                    .starts_with(&format!("│ Core node: {core_node} "))
                    && line.ends_with(" │")),
                "panel for {core_node} is missing its header row:\n{panel}"
            );
            assert!(
                lines
                    .get(2)
                    .is_some_and(|line| line.starts_with('├') && line.ends_with('┤')),
                "panel for {core_node} is missing its header divider:\n{panel}"
            );
            assert!(
                lines
                    .last()
                    .is_some_and(|line| line.starts_with('└') && line.ends_with('┘')),
                "panel for {core_node} is missing its bottom border:\n{panel}"
            );
            assert!(
                lines.iter().any(|line| line.starts_with("│ Node stack")),
                "node stack escaped the panel for {core_node}:\n{panel}"
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.starts_with("│ Instance bindings")),
                "instance bindings escaped the panel for {core_node}:\n{panel}"
            );
            assert!(
                lines.iter().any(|line| line.starts_with("│ Dependencies")),
                "dependencies escaped the panel for {core_node}:\n{panel}"
            );

            let widths: Vec<usize> = lines
                .iter()
                .map(|line| UnicodeWidthStr::width(*line))
                .collect();
            assert!(
                widths.iter().all(|width| *width == widths[0]),
                "panel for {core_node} has mismatched display widths {widths:?}:\n{panel}"
            );
        }
    }

    #[test]
    fn duplicate_and_failed_sections_remain_visible() {
        let sections = vec![StackSection {
            core_node: "claimed".to_string(),
            instance_id: None,
            host_name: "unknown".to_string(),
            live_claimants: 3,
            launch: None,
            reservation: None,
            copies: Vec::new(),
            copy_change: None,
            launch_copies: Vec::new(),
            lease_query: Ok(None),
            outcome: Err("daemon disappeared".to_string()),
        }];
        let out = format_stack_list(&sections, false, None);
        assert!(out.contains("Core node: claimed (host: unknown)"));
        assert!(out.contains("warning: 3 live daemons currently claim this name"));
        assert!(out.contains("error: daemon disappeared"));
    }

    #[test]
    fn collision_warning_names_the_answering_instance() {
        let sections = vec![StackSection {
            live_claimants: 2,
            ..successful_section("claimed", "robo-a")
        }];
        let out = format_stack_list(&sections, false, None);
        assert!(
            out.contains(
                "warning: 2 live daemons currently claim this name; answered by instance gen-1"
            ),
            "collision warning should attribute the answering claimant:\n{out}"
        );
    }

    #[test]
    fn target_order_is_local_first_then_lexicographic_and_deduplicated() {
        let targets = ordered_targets(
            "z-local",
            vec![
                pmi::CoreNodePresence::new("b-remote", "b1"),
                pmi::CoreNodePresence::new("z-local", "local"),
                pmi::CoreNodePresence::new("a-remote", "a1"),
                pmi::CoreNodePresence::new("a-remote", "a2"),
            ],
        );
        assert_eq!(
            targets,
            vec![
                ("z-local".to_string(), 1),
                ("a-remote".to_string(), 2),
                ("b-remote".to_string(), 1),
            ]
        );
    }

    #[test]
    fn explicit_target_counts_distinct_live_instances_for_requested_name() {
        let count = live_instance_count(
            "requested",
            vec![
                pmi::CoreNodePresence::new("requested", "instance-a"),
                pmi::CoreNodePresence::new("requested", "instance-a"),
                pmi::CoreNodePresence::new("requested", "instance-b"),
                pmi::CoreNodePresence::new("other", "instance-c"),
            ],
        );
        assert_eq!(count, 2);
    }

    #[test]
    fn table_renders_headers_and_rows() {
        let nodes = vec![
            serialized_node("sensor", "v1", NodeStage::Added, &[]),
            serialized_node(
                "brain",
                "v1",
                NodeStage::Ready,
                &[("i1", InstanceState::Running)],
            ),
        ];
        let out = format_stack_body(&nodes, &[], false, None);

        for header in HEADERS {
            assert!(out.contains(header), "missing header {header}:\n{out}");
        }
        assert!(out.contains("sensor:v1"), "missing sensor row:\n{out}");
        assert!(out.contains("brain:v1"), "missing brain row:\n{out}");
        assert!(
            out.contains("1 running"),
            "instances column missing:\n{out}"
        );
        // Never prefix table output with [INFO].
        assert!(
            !out.contains("[INFO]"),
            "output must not contain [INFO]:\n{out}"
        );
    }

    #[test]
    fn mixed_running_and_starting_instances_render_with_breakdown() {
        let nodes = vec![serialized_node(
            "brain",
            "v1",
            NodeStage::Ready,
            &[
                ("r1", InstanceState::Running),
                ("s1", InstanceState::Starting),
            ],
        )];
        let out = format_stack_body(&nodes, &[], false, None);
        assert!(
            out.contains("2 (1 running, 1 starting)"),
            "mixed breakdown missing:\n{out}"
        );
    }

    #[test]
    fn instances_compact_counts_a_finished_one_shot_instance() {
        // A one-shot node whose only instance has finished must still appear in
        // the INSTANCES column, not read as "0 running".
        let nodes = vec![serialized_node(
            "recorder",
            "v1",
            NodeStage::Ready,
            &[("rec-1", InstanceState::Finished)],
        )];
        let out = format_stack_body(&nodes, &[], false, None);
        assert!(
            out.contains("1 finished"),
            "finished instance missing from compact count:\n{out}"
        );
    }

    #[test]
    fn instances_compact_breaks_down_a_mix_with_terminal_states() {
        let nodes = vec![serialized_node(
            "mix",
            "v1",
            NodeStage::Ready,
            &[
                ("r1", InstanceState::Running),
                ("f1", InstanceState::Finished),
                ("x1", InstanceState::Failed),
            ],
        )];
        let out = format_stack_body(&nodes, &[], false, None);
        assert!(
            out.contains("3 (1 running, 1 finished, 1 failed)"),
            "mixed terminal breakdown missing:\n{out}"
        );
    }

    #[test]
    fn bindings_table_renders_terminal_state_with_neutral_health() {
        // A finished instance shows its terminal status and a neutral `-` for
        // health (no live probe), never a stale healthy/unhealthy verdict; a
        // failed instance reads as "failed", not "unhealthy".
        let nodes = vec![binding_node(
            "recorder",
            vec![
                ("rec-1", InstanceState::Finished, vec![]),
                ("rec-2", InstanceState::Failed, vec![]),
            ],
        )];
        let out = format_stack_body(&nodes, &[], false, None);
        let section = bindings_section(&out);

        let finished_line = section
            .lines()
            .find(|l| l.contains("rec-1"))
            .expect("finished instance row missing");
        assert!(
            finished_line.contains("finished"),
            "finished status missing:\n{out}"
        );
        assert!(
            !finished_line.contains("healthy"),
            "a finished instance must not render a health verdict:\n{out}"
        );

        let failed_line = section
            .lines()
            .find(|l| l.contains("rec-2"))
            .expect("failed instance row missing");
        assert!(
            failed_line.contains("failed"),
            "failed status missing:\n{out}"
        );
        assert!(
            !failed_line.contains("unhealthy"),
            "a failed instance must read as failed, not unhealthy:\n{out}"
        );
    }

    #[test]
    fn empty_stack_renders_empty_marker() {
        let out = format_stack_body(&[], &[], false, None);
        assert!(out.contains("(empty)"), "empty marker missing:\n{out}");
        assert!(out.contains("Dependencies"), "deps heading missing:\n{out}");
        assert!(out.contains("(none)"), "deps none marker missing:\n{out}");
    }

    #[test]
    fn edges_render_as_arrows() {
        let from = serialized_node("brain", "v1", NodeStage::Ready, &[]);
        let to = serialized_node("sensor", "v1", NodeStage::Ready, &[]);
        let edges = vec![SerializedEdge {
            from: from.clone(),
            to: to.clone(),
            via_contract: None,
        }];
        let out = format_stack_body(&[from, to], &edges, false, None);
        assert!(
            out.contains("brain:v1 ➔ sensor:v1"),
            "edge line missing:\n{out}"
        );
    }

    /// The daemon's own Root node leads the table, and every other node and
    /// edge follows in the byte order of its `name:tag` label, so `a-b:v1`
    /// sorts before `a:v1` (`-` is below `:`).
    #[test]
    fn sort_graph_puts_the_root_first_then_orders_by_label() {
        let short = serialized_node("a", "v1", NodeStage::Ready, &[]);
        let dashed = serialized_node("a-b", "v1", NodeStage::Ready, &[]);
        let root = serialized_node("z", "v1", NodeStage::Root, &[]);
        let edge = |from: &SerializedNode, to: &SerializedNode| SerializedEdge {
            from: from.clone(),
            to: to.clone(),
            via_contract: None,
        };
        let mut nodes = vec![short.clone(), dashed.clone(), root.clone()];
        let mut edges = vec![
            edge(&short, &root),
            edge(&root, &short),
            edge(&dashed, &root),
            edge(&dashed, &short),
        ];

        sort_graph(&mut nodes, &mut edges);

        let node_labels: Vec<String> = nodes.iter().map(SerializedNode::label).collect();
        assert_eq!(node_labels, ["z:v1", "a-b:v1", "a:v1"]);
        let edge_labels: Vec<(String, String)> = edges
            .iter()
            .map(|edge| (edge.from.label(), edge.to.label()))
            .collect();
        assert_eq!(
            edge_labels,
            [
                ("a-b:v1".to_string(), "a:v1".to_string()),
                ("a-b:v1".to_string(), "z:v1".to_string()),
                ("a:v1".to_string(), "z:v1".to_string()),
                ("z:v1".to_string(), "a:v1".to_string()),
            ]
        );
    }

    #[test]
    fn contract_implementation_edge_renders_annotation() {
        let consumer = serialized_node("brain", "v1", NodeStage::Ready, &[]);
        let provider = serialized_node("camera_mock", "v1", NodeStage::Ready, &[]);
        let edges = vec![SerializedEdge {
            from: consumer.clone(),
            to: provider.clone(),
            via_contract: Some("uvc_camera:v1".to_string()),
        }];
        let out = format_stack_body(&[consumer, provider], &edges, false, None);
        assert!(
            out.contains("brain:v1 ➔ camera_mock:v1 (via uvc_camera:v1 contract implementation)"),
            "contract-implementation edge annotation missing:\n{out}"
        );
    }

    /// Slice of the rendered output covering only the "Instance bindings"
    /// section, so assertions don't accidentally match the node table, the
    /// pairings table, or the dependency list.
    fn bindings_section(out: &str) -> &str {
        let start = out
            .find("Instance bindings")
            .expect("Instance bindings heading missing");
        let rest = &out[start..];
        let end = rest
            .find("Instance pairings")
            .or_else(|| rest.find("Dependencies"))
            .unwrap_or(rest.len());
        &rest[..end]
    }

    /// Slice covering only the "Instance pairings" section, mirroring
    /// [`bindings_section`].
    fn pairings_section(out: &str) -> &str {
        let start = out
            .find("Instance pairings")
            .expect("Instance pairings heading missing");
        let rest = &out[start..];
        let end = rest.find("Dependencies").unwrap_or(rest.len());
        &rest[..end]
    }

    #[test]
    fn bindings_table_renders_headers_and_per_instance_binding() {
        let nodes = vec![binding_node(
            "backbone",
            vec![(
                "bk-1",
                InstanceState::Running,
                vec![("arm", vec![ProducerRef::new("core_a", "arm-1")])],
            )],
        )];
        let out = format_stack_body(&nodes, &[], false, None);
        let section = bindings_section(&out);

        for header in BINDING_HEADERS {
            assert!(section.contains(header), "missing header {header}:\n{out}");
        }
        assert!(
            section.contains("backbone:v1"),
            "node label missing:\n{out}"
        );
        assert!(section.contains("bk-1"), "instance id missing:\n{out}");
        assert!(
            section.contains("arm → arm-1@core_a"),
            "binding line missing:\n{out}"
        );
    }

    /// Two links to one instance are told apart by their endpoints.
    #[test]
    fn a_binding_shows_the_endpoint_that_it_names() {
        let camera = |endpoint: &str| {
            ProducerRef::new("core_a", "rig-1").at(endpoint.parse().expect("an endpoint"))
        };
        let nodes = vec![binding_node(
            "viewer",
            vec![(
                "viewer-1",
                InstanceState::Running,
                vec![(
                    "cameras",
                    vec![camera("cameras/left"), camera("cameras/alpha.right")],
                )],
            )],
        )];

        let out = format_stack_body(&nodes, &[], false, None);

        assert!(
            bindings_section(&out)
                .contains("cameras → rig-1/cameras/left@core_a, rig-1/cameras/alpha.right@core_a"),
            "{out}"
        );
    }

    /// The RESTARTS column carries the count of times a restarted process of
    /// the instance reached running, under its header and on the instance's
    /// first row only.
    #[test]
    fn bindings_table_renders_the_restart_count() {
        let mut nodes = vec![binding_node(
            "backbone",
            vec![(
                "bk-1",
                InstanceState::Restarting,
                vec![
                    ("arm", vec![ProducerRef::new("core_a", "arm-1")]),
                    ("cam", vec![ProducerRef::new("core_a", "cam-1")]),
                ],
            )],
        )];
        nodes[0].instances[0].restart_status.restart_count = 3;
        let out = format_stack_body(&nodes, &[], false, None);
        let section = bindings_section(&out);
        let cells = |line: &str| -> Vec<String> {
            line.split('│').map(|cell| cell.trim().to_owned()).collect()
        };
        let header = section
            .lines()
            .find(|line| line.contains("RESTARTS"))
            .map(cells)
            .expect("the header row");
        let column = |name: &str| {
            header
                .iter()
                .position(|cell| cell == name)
                .unwrap_or_else(|| panic!("`{name}` in {header:?}"))
        };
        let rows: Vec<Vec<String>> = section
            .lines()
            .filter(|line| line.contains("arm-1") || line.contains("cam-1"))
            .map(cells)
            .collect();
        assert_eq!(rows.len(), 2, "one row per binding:\n{section}");
        assert_eq!(rows[0][column("STATUS")], "restarting");
        assert_eq!(rows[0][column("HEALTH")], "-");
        assert_eq!(rows[0][column("RESTARTS")], "3");
        assert_eq!(rows[1][column("RESTARTS")], "", "the count prints once");
    }

    /// The node summary counts restarting instances alone and beside
    /// others.
    #[test]
    fn compact_instance_counts_name_restarting_instances() {
        let restarting = binding_node(
            "arm",
            vec![
                ("arm-1", InstanceState::Restarting, vec![]),
                ("arm-2", InstanceState::Restarting, vec![]),
            ],
        );
        assert_eq!(format_instances_compact(&restarting), "2 restarting");
        let mixed = binding_node(
            "arm",
            vec![
                ("arm-1", InstanceState::Running, vec![]),
                ("arm-2", InstanceState::Restarting, vec![]),
                ("arm-3", InstanceState::Failed, vec![]),
            ],
        );
        assert_eq!(
            format_instances_compact(&mixed),
            "3 (1 running, 1 restarting, 1 failed)"
        );
    }

    /// The node summary names every state an instance can be in, in one
    /// order, whatever the order of the instances.
    #[test]
    fn compact_instance_counts_name_every_state_in_one_order() {
        let every_state = binding_node(
            "arm",
            vec![
                ("arm-1", InstanceState::Failed, vec![]),
                ("arm-2", InstanceState::Finished, vec![]),
                ("arm-3", InstanceState::Restarting, vec![]),
                ("arm-4", InstanceState::Starting, vec![]),
                ("arm-5", InstanceState::Running, vec![]),
                ("arm-6", InstanceState::Running, vec![]),
            ],
        );
        assert_eq!(
            format_instances_compact(&every_state),
            "6 (2 running, 1 starting, 1 restarting, 1 finished, 1 failed)"
        );
    }

    #[test]
    fn compact_instance_counts_show_zero_for_a_node_without_instance() {
        assert_eq!(format_instances_compact(&binding_node("arm", vec![])), "0");
    }

    #[test]
    fn bindings_table_renders_status_column() {
        let nodes = vec![
            binding_node("arm", vec![("starting-1", InstanceState::Starting, vec![])]),
            binding_node(
                "brain",
                vec![(
                    "br-1",
                    InstanceState::Running,
                    vec![
                        ("camera", vec![ProducerRef::new("core_a", "cam-1")]),
                        ("controller", vec![ProducerRef::new("core_a", "ctl-1")]),
                    ],
                )],
            ),
        ];
        let out = format_stack_body(&nodes, &[], false, None);
        let section = bindings_section(&out);

        assert!(section.contains("STATUS"), "STATUS header missing:\n{out}");
        assert!(
            section.contains("starting"),
            "starting status missing:\n{out}"
        );
        // The status renders once per instance: br-1 has two binding rows but
        // its "running" status sits on the first only, blanked thereafter.
        assert_eq!(
            section.matches("running").count(),
            1,
            "status should appear once per instance:\n{out}"
        );
    }

    #[test]
    fn bindings_table_renders_health_column() {
        // A node with one healthy and one unhealthy instance, so both
        // `SerializedInstance::healthy` values are exercised.
        let nodes = vec![SerializedNode {
            instances: vec![
                SerializedInstance::of("healthy-1".to_string(), InstanceState::Running),
                SerializedInstance {
                    healthy: false,
                    ..SerializedInstance::of("down-1".to_string(), InstanceState::Running)
                },
            ],
            ..serialized_node("arm", "v1", NodeStage::Ready, &[])
        }];
        let out = format_stack_body(&nodes, &[], false, None);
        let section = bindings_section(&out);

        assert!(section.contains("HEALTH"), "HEALTH header missing:\n{out}");

        // Each instance reports its own health on its row: the healthy one reads
        // "healthy" (and not "unhealthy"), the failing one "unhealthy".
        let healthy_line = section
            .lines()
            .find(|l| l.contains("healthy-1"))
            .expect("healthy instance row missing");
        assert!(
            healthy_line.contains("healthy") && !healthy_line.contains("unhealthy"),
            "healthy instance should report healthy:\n{out}"
        );
        let down_line = section
            .lines()
            .find(|l| l.contains("down-1"))
            .expect("unhealthy instance row missing");
        assert!(
            down_line.contains("unhealthy"),
            "failing instance should report unhealthy:\n{out}"
        );
    }

    fn flagged(topic: &str, measured_hz: f64) -> core_node_api::FlaggedTopic {
        core_node_api::FlaggedTopic {
            topic: topic.to_string(),
            declared_hz: config::rate::RateHz::new(100.0).unwrap(),
            measured_hz: config::rate::MeasuredHz::new(measured_hz).unwrap(),
        }
    }

    /// An arm with one instance at its rates, one that publishes two topics
    /// below their declared rate, and one that answers no health check while
    /// a topic of it is flagged.
    fn node_with_a_degraded_instance() -> SerializedNode {
        SerializedNode {
            instances: vec![
                SerializedInstance::of("steady-1".to_string(), InstanceState::Running),
                SerializedInstance {
                    flagged_topics: vec![
                        flagged("joint_state (contract arm:v1)", 31.24),
                        flagged("wrench", 0.0),
                    ],
                    ..SerializedInstance::of("slow-1".to_string(), InstanceState::Running)
                },
                SerializedInstance {
                    healthy: false,
                    flagged_topics: vec![flagged("wrench", 0.0)],
                    ..SerializedInstance::of("down-1".to_string(), InstanceState::Running)
                },
            ],
            ..serialized_node("arm", "v1", NodeStage::Ready, &[])
        }
    }

    /// The HEALTH cell of the row of `instance_id` in `out`.
    fn health_cell(out: &str, instance_id: &str) -> String {
        let section = bindings_section(out);
        let row = section
            .lines()
            .find(|line| line.contains(instance_id))
            .unwrap_or_else(|| panic!("no row for {instance_id}:\n{out}"));
        let column = BINDING_HEADERS
            .iter()
            .position(|header| *header == "HEALTH")
            .expect("a HEALTH column");
        row.split('│')
            .nth(column + 1)
            .expect("a HEALTH cell")
            .trim()
            .to_string()
    }

    #[test]
    fn an_instance_with_a_flagged_topic_is_degraded_and_a_silent_one_stays_unhealthy() {
        let out = format_stack_body(&[node_with_a_degraded_instance()], &[], false, None);
        assert_eq!(health_cell(&out, "steady-1"), "healthy");
        assert_eq!(health_cell(&out, "slow-1"), "degraded");
        assert_eq!(
            health_cell(&out, "down-1"),
            "unhealthy",
            "liveness comes first"
        );
    }

    #[test]
    fn the_degraded_health_is_yellow() {
        let out = format_stack_body(&[node_with_a_degraded_instance()], &[], true, None);
        assert!(
            out.contains(&paint(true, HEALTH_DEGRADED_COLOR, "degraded")),
            "{out}"
        );
        assert_eq!(HEALTH_DEGRADED_COLOR, "\x1b[33m");
        // Colorizing adds codes and changes no other byte.
        assert_eq!(
            strip_ansi(&out),
            format_stack_body(&[node_with_a_degraded_instance()], &[], false, None)
        );
    }

    /// The flagged topics of each degraded instance are listed under their
    /// own heading, with the measured and the declared rate. An unhealthy
    /// instance is not listed: its health already says the worse fault.
    #[test]
    fn the_panel_lists_the_flagged_topics_of_each_degraded_instance() {
        let out = format_stack_body(&[node_with_a_degraded_instance()], &[], false, None);
        let listed: Vec<&str> = out
            .lines()
            .skip_while(|line| *line != "Flagged topics")
            .skip(2)
            .take_while(|line| !line.is_empty())
            .collect();
        assert_eq!(
            listed,
            vec![
                "  slow-1",
                "    joint_state (contract arm:v1) at 31.2 Hz, declared 100 Hz",
                "    wrench at 0 Hz, declared 100 Hz",
            ]
        );
    }

    #[test]
    fn an_instance_whose_link_waits_is_not_ready_with_the_reason() {
        let mut node = node_with_a_degraded_instance();
        for instance in &mut node.instances {
            instance.unready_links = vec![core_node_api::UnreadyLink {
                link_id: "source".to_string(),
                reason: "`simulation` offers no `wrist` at `cameras`: it offers `head`".to_string(),
            }];
        }
        node.instances
            .retain(|instance| instance.instance_id != "steady-1");
        let out = format_stack_body(std::slice::from_ref(&node), &[], false, None);
        assert_eq!(health_cell(&out, "slow-1"), "not_ready");
        assert_eq!(health_cell(&out, "down-1"), "unhealthy");
        assert!(!out.contains("Flagged topics"), "{out}");
        let listed: Vec<&str> = out
            .lines()
            .skip_while(|line| *line != "Links not ready")
            .skip(2)
            .take_while(|line| !line.is_empty())
            .collect();
        assert_eq!(
            listed,
            [
                "  slow-1",
                "    source: `simulation` offers no `wrist` at `cameras`: it offers `head`",
            ]
        );
        let json = nodes_json(&[node]);
        assert_eq!(json[0]["instances"][0]["health"], "not_ready");
        assert_eq!(
            json[0]["instances"][0]["unready_links"][0]["link_id"],
            "source"
        );
    }

    #[test]
    fn a_stack_with_no_flagged_topic_has_no_flagged_topics_section() {
        let node = serialized_node(
            "arm",
            "v1",
            NodeStage::Ready,
            &[("arm-1", InstanceState::Running)],
        );
        let out = format_stack_body(&[node], &[], false, None);
        assert!(!out.contains("Flagged topics"), "{out}");
    }

    #[test]
    fn the_json_carries_the_health_and_the_flagged_topics_of_each_instance() {
        let mut section = successful_section("core-a", "host-a");
        if let Ok((nodes, _)) = &mut section.outcome {
            nodes.clear();
            nodes.push(SerializedNode {
                instances: vec![
                    SerializedInstance::of("done-1".to_string(), InstanceState::Finished),
                    SerializedInstance::of("steady-1".to_string(), InstanceState::Running),
                ],
                ..node_with_a_degraded_instance()
            });
            nodes.push(node_with_a_degraded_instance());
        }
        let doc: serde_json::Value =
            serde_json::from_str(&render_stack_json(&[section])).expect("valid JSON");
        let nodes = &doc["core_nodes"][0]["stack"]["nodes"];
        assert!(nodes[0]["instances"][0]["health"].is_null(), "no process");
        assert_eq!(nodes[0]["instances"][1]["health"], "healthy");

        let slow = &nodes[1]["instances"][1];
        assert_eq!(slow["instance_id"], "slow-1");
        assert_eq!(slow["health"], "degraded");
        assert_eq!(slow["healthy"], true, "the health checks alone");
        assert_eq!(
            slow["flagged_topics"],
            serde_json::json!([
                { "topic": "joint_state (contract arm:v1)", "declared_hz": 100.0, "measured_hz": 31.24 },
                { "topic": "wrench", "declared_hz": 100.0, "measured_hz": 0.0 },
            ])
        );
        let down = &nodes[1]["instances"][2];
        assert_eq!(down["health"], "unhealthy");
        assert_eq!(down["healthy"], false);
    }

    #[test]
    fn bindings_table_lists_each_binding_on_its_own_row_under_one_instance() {
        let nodes = vec![binding_node(
            "brain",
            vec![(
                "br-1",
                InstanceState::Running,
                // Inserted out of sorted order so the assertion below fails if
                // the BTreeMap link-id sort is ever dropped.
                vec![
                    ("clock", vec![ProducerRef::new("core_a", "clk-1")]),
                    ("backbone", vec![ProducerRef::new("core_a", "bb-1")]),
                ],
            )],
        )];
        let out = format_stack_body(&nodes, &[], false, None);
        let section = bindings_section(&out);

        // Both slots render, sorted by link id (BTreeMap order) regardless of
        // insertion order: "backbone" precedes "clock".
        let backbone_at = section
            .find("backbone → bb-1@core_a")
            .expect("first binding missing");
        let clock_at = section
            .find("clock → clk-1@core_a")
            .expect("second binding missing");
        assert!(
            backbone_at < clock_at,
            "bindings should be sorted by link id:\n{out}"
        );
        // The instance id appears once: subsequent binding rows reuse a blank
        // continuation cell rather than repeating the id.
        assert_eq!(
            section.matches("br-1").count(),
            1,
            "instance id should appear on exactly one row:\n{out}"
        );
    }

    #[test]
    fn bindings_table_renders_none_for_instance_without_bindings() {
        let nodes = vec![binding_node(
            "camera",
            vec![("cam-1", InstanceState::Running, vec![])],
        )];
        let out = format_stack_body(&nodes, &[], false, None);
        let section = bindings_section(&out);

        assert!(section.contains("cam-1"), "instance id missing:\n{out}");
        assert!(
            section.contains("(none)"),
            "bindless instance should render (none):\n{out}"
        );
    }

    #[test]
    fn bindings_table_renders_slots_sorted_by_link_id() {
        let nodes = vec![binding_node(
            "nav",
            vec![(
                "nav-1",
                InstanceState::Running,
                vec![
                    ("sensors", vec![ProducerRef::new("core_a", "cam-1")]),
                    ("extra", vec![ProducerRef::new("core_a", "lidar-1")]),
                ],
            )],
        )];
        let out = format_stack_body(&nodes, &[], false, None);
        let section = bindings_section(&out);

        let sensors_at = section
            .find("sensors → cam-1@core_a")
            .expect("a slot should render its one producer's wire address");
        let extra_at = section
            .find("extra → lidar-1@core_a")
            .expect("a slot should render its one producer's wire address");
        // Sorted by link id regardless of insertion order: "extra" < "sensors".
        assert!(
            extra_at < sensors_at,
            "bindings should be sorted by link id:\n{out}"
        );
    }

    /// A slot of the `arm_link:v1` pairing playing `role`.
    fn arm_link_slot(
        role: &str,
        cardinality: config::node::Cardinality,
        peers: Vec<config::runtime::PairedPeer>,
    ) -> core_node_api::SerializedPairingSlot {
        core_node_api::SerializedPairingSlot {
            pairing_name: "arm_link".to_string(),
            pairing_tag: "v1".to_string(),
            role: role.to_string(),
            cardinality,
            peers,
        }
    }

    #[test]
    fn pairings_table_renders_paired_and_unpaired_rows() {
        let mut arm = serialized_node(
            "robot_arm",
            "v1",
            NodeStage::Ready,
            &[("arm_1", InstanceState::Running)],
        );
        arm.instances[0].pairing_slots.insert(
            "controller".to_string(),
            arm_link_slot(
                "arm",
                config::node::Cardinality::One,
                vec![config::runtime::PairedPeer {
                    peer: ProducerRef::new("core_a", "ctrl_1"),
                    peer_link_id: "arm".to_string(),
                    copy: None,
                }],
            ),
        );
        let mut ctrl = serialized_node(
            "arm_controller",
            "v1",
            NodeStage::Ready,
            &[("ctrl_2", InstanceState::Running)],
        );
        ctrl.instances[0].pairing_slots.insert(
            "arm".to_string(),
            arm_link_slot("controller", config::node::Cardinality::One, Vec::new()),
        );

        let out = format_stack_body(&[arm, ctrl], &[], false, None);
        assert!(
            out.contains("Instance pairings"),
            "missing Instance pairings section:\n{out}"
        );
        // The paired peer carries its core_node, matching the bindings
        // table's `instance@node` producer style.
        assert!(
            out.contains("controller ⇌ ctrl_1:arm@core_a (arm_link:v1)"),
            "paired row should name the peer slot with its node:\n{out}"
        );
        assert!(
            out.contains("arm ⇌ (unpaired) [role controller of arm_link:v1]"),
            "an unpaired row should carry the role and contract:\n{out}"
        );
    }

    /// A slot holding several pairs renders one row per pair, in the order
    /// the slot holds them, so an operator reading the listing sees each peer.
    #[test]
    fn pairings_table_renders_one_row_per_pair_of_a_multi_slot() {
        let peer = |instance: &str| config::runtime::PairedPeer {
            peer: ProducerRef::new("core_a", instance),
            peer_link_id: "arm".to_string(),
            copy: None,
        };
        let mut engine = serialized_node(
            "sim_engine",
            "v1",
            NodeStage::Ready,
            &[("engine_1", InstanceState::Running)],
        );
        engine.instances[0].pairing_slots.insert(
            "limbs".to_string(),
            arm_link_slot(
                "arm",
                config::node::Cardinality::ZeroOrMore,
                vec![peer("ctrl_1"), peer("ctrl_2"), peer("ctrl_3")],
            ),
        );

        let out = format_stack_body(&[engine], &[], false, None);
        let rows: Vec<usize> = ["ctrl_1", "ctrl_2", "ctrl_3"]
            .iter()
            .map(|instance| {
                out.find(&format!("limbs ⇌ {instance}:arm@core_a (arm_link:v1)"))
                    .unwrap_or_else(|| panic!("no row for {instance}:\n{out}"))
            })
            .collect();
        assert!(
            rows[0] < rows[1] && rows[1] < rows[2],
            "rows should follow the slot's order:\n{out}"
        );
    }

    /// The empty row says which kind of empty it is: a `zero_or_more` slot
    /// holding nothing is its steady state, while any other cardinality is
    /// missing the peer it expects. A pair names the copy its peer belongs to,
    /// which is what tells one robot's limb from another's.
    #[test]
    fn pairings_table_separates_an_empty_multi_slot_and_names_each_copy() {
        let mut engine = serialized_node(
            "sim_engine",
            "v1",
            NodeStage::Ready,
            &[("engine_1", InstanceState::Running)],
        );
        engine.instances[0].pairing_slots.insert(
            "limbs".to_string(),
            arm_link_slot("arm", config::node::Cardinality::ZeroOrMore, Vec::new()),
        );
        engine.instances[0].pairing_slots.insert(
            "governor".to_string(),
            arm_link_slot("arm", config::node::Cardinality::One, Vec::new()),
        );
        let mut robot = serialized_node(
            "backbone",
            "v1",
            NodeStage::Ready,
            &[("alpha_backbone", InstanceState::Running)],
        );
        robot.instances[0].pairing_slots.insert(
            "engine".to_string(),
            arm_link_slot(
                "controller",
                config::node::Cardinality::One,
                vec![config::runtime::PairedPeer {
                    peer: ProducerRef::new("core_a", "engine_1"),
                    peer_link_id: "limbs".to_string(),
                    copy: Some(config::runtime::Name::new("alpha").expect("a name")),
                }],
            ),
        );

        let out = format_stack_body(&[engine, robot], &[], false, None);
        assert!(
            out.contains("limbs ⇌ (no pairs) [role arm of arm_link:v1]"),
            "a zero_or_more slot holding nothing is not an unpaired slot:\n{out}"
        );
        assert!(
            out.contains("governor ⇌ (unpaired) [role arm of arm_link:v1]"),
            "a one slot holding nothing is still missing its peer:\n{out}"
        );
        assert!(
            out.contains("engine ⇌ engine_1:limbs@core_a [copy alpha] (arm_link:v1)"),
            "a pair should name the copy its peer belongs to:\n{out}"
        );
    }

    #[test]
    fn pairings_section_is_omitted_when_no_instance_declares_slots() {
        let nodes = vec![serialized_node(
            "sensor",
            "v1",
            NodeStage::Ready,
            &[("s-1", InstanceState::Running)],
        )];
        let out = format_stack_body(&nodes, &[], false, None);
        assert!(
            !out.contains("Instance pairings"),
            "Instance pairings section must be omitted for pairing-free stacks:\n{out}"
        );
    }

    #[test]
    fn bindings_section_renders_none_when_no_node_has_instances() {
        let nodes = vec![serialized_node("sensor", "v1", NodeStage::Added, &[])];
        let out = format_stack_body(&nodes, &[], false, None);
        let section = bindings_section(&out);
        assert!(
            section.contains("(none)"),
            "bindings section should be (none) when no instances exist:\n{out}"
        );
        // The bindings table headers must not appear when there is nothing to show.
        assert!(
            !section.contains("BINDINGS"),
            "no bindings table should render when no instances exist:\n{out}"
        );
    }

    #[test]
    fn bindings_table_groups_multiple_nodes_with_separators_and_drops_instanceless_nodes() {
        let nodes = vec![
            binding_node(
                "alpha",
                vec![
                    (
                        "alpha-1",
                        InstanceState::Running,
                        vec![("dep", vec![ProducerRef::new("core_a", "beta-1")])],
                    ),
                    // Second instance, no bindings: stays inside alpha's group
                    // with no separator before it.
                    ("alpha-2", InstanceState::Running, vec![]),
                ],
            ),
            // No instances -> must be filtered out of the bindings table.
            serialized_node("ghost", "v1", NodeStage::Added, &[]),
            binding_node("beta", vec![("beta-1", InstanceState::Running, vec![])]),
        ];
        let out = format_stack_body(&nodes, &[], false, None);
        let section = bindings_section(&out);

        // Instance-less node never appears in the bindings table.
        assert!(
            !section.contains("ghost:v1"),
            "instance-less node should be filtered out:\n{out}"
        );

        // Each present node label appears exactly once, on its group's first
        // row, proving the node-cell continuation blanking across a real group
        // boundary (not just within a single node).
        assert_eq!(
            section.matches("alpha:v1").count(),
            1,
            "alpha label should appear once:\n{out}"
        );
        assert_eq!(
            section.matches("beta:v1").count(),
            1,
            "beta label should appear once:\n{out}"
        );

        // Two instance-bearing groups -> the header rule plus exactly one
        // inter-group rule: two lines beginning with the left-tee `├`. (The
        // two instance rows within alpha's group get no rule between them.)
        let rule_lines = section.lines().filter(|l| l.starts_with('├')).count();
        assert_eq!(
            rule_lines, 2,
            "expected exactly one separator between the two node groups:\n{out}"
        );
    }

    #[test]
    fn tables_stay_aligned_with_wide_glyph_cells() {
        // Double-width CJK glyphs span two display columns but more than two
        // bytes, so a byte-length or `char`-count measure would skew the box.
        // Every box-drawing line within a table must share one display width.
        let mut nodes = vec![binding_node(
            "机器人",
            vec![(
                "实例-uno",
                InstanceState::Running,
                vec![("传感器", vec![ProducerRef::new("core_a", "相机-1")])],
            )],
        )];
        // A pairing row mixes the `⇌` separator with CJK link and peer ids,
        // exercising the same width computation for the Pairings table.
        nodes[0].instances[0].pairing_slots.insert(
            "机械臂".to_string(),
            core_node_api::SerializedPairingSlot {
                pairing_name: "臂链".to_string(),
                pairing_tag: "v1".to_string(),
                role: "控制器".to_string(),
                cardinality: config::node::Cardinality::One,
                peers: vec![config::runtime::PairedPeer {
                    peer: ProducerRef::new("core_a", "机械臂-1"),
                    peer_link_id: "控制".to_string(),
                    copy: None,
                }],
            },
        );
        let out = format_stack_body(&nodes, &[], false, None);

        fn box_line_widths(block: &str) -> Vec<usize> {
            block
                .lines()
                .filter(|l| matches!(l.chars().next(), Some('┌' | '├' | '└' | '│')))
                .map(UnicodeWidthStr::width)
                .collect()
        }
        fn assert_uniform(label: &str, widths: &[usize]) {
            assert!(
                widths.len() >= 2 && widths.iter().all(|w| *w == widths[0]),
                "{label} box lines have mismatched display widths {widths:?}"
            );
        }

        // Node table region (between the "Node stack" and "Instance bindings"
        // headings), the bindings table region, and the pairings table region
        // must each be internally aligned.
        let node_region = &out[..out.find("Instance bindings").expect("bindings heading")];
        assert_uniform("node table", &box_line_widths(node_region));
        assert_uniform("bindings table", &box_line_widths(bindings_section(&out)));
        assert_uniform("pairings table", &box_line_widths(pairings_section(&out)));
    }

    #[test]
    fn shorten_home_collapses_only_the_home_prefix() {
        let home = "/home/user";
        // Exact home and a child both collapse.
        assert_eq!(shorten_home_with(home, home), "~");
        assert_eq!(
            shorten_home_with("/home/user/.peppy/built_nodes/x.sif", home),
            "~/.peppy/built_nodes/x.sif"
        );
        // A sibling that merely shares the prefix text must not be rewritten.
        assert_eq!(shorten_home_with("/home/user2/x", home), "/home/user2/x");
        // Unrelated paths and a degenerate `/` home are left untouched.
        assert_eq!(shorten_home_with("/etc/passwd", home), "/etc/passwd");
        assert_eq!(shorten_home_with("/etc/passwd", "/"), "/etc/passwd");
        // A trailing slash on the resolved home is tolerated.
        assert_eq!(shorten_home_with("/home/user/x", "/home/user/"), "~/x");
    }

    /// A built node is located by its artifact, a node that is not built by
    /// its config file.
    #[test]
    fn display_path_prefers_the_artifact_over_the_config_path() {
        let unbuilt = serialized_node("arm", "v1", NodeStage::Ready, &[]);
        assert_eq!(display_path(&unbuilt), shorten_home("/tmp/arm.json5"));

        let built = SerializedNode {
            artifact_path: Some("/opt/artifacts/arm.sif".to_string()),
            ..unbuilt
        };
        assert_eq!(display_path(&built), shorten_home("/opt/artifacts/arm.sif"));
    }

    #[test]
    fn colorize_is_purely_additive() {
        // Colorizing must only inject SGR codes; it must never move a column.
        // Stripping the codes back out has to reproduce the plain render byte
        // for byte, which also exercises the ANSI-aware `col_width`.
        let nodes = vec![binding_node(
            "backbone",
            vec![(
                "bk-1",
                InstanceState::Running,
                vec![("arm", vec![ProducerRef::new("core_a", "arm-1")])],
            )],
        )];
        let from = serialized_node("brain", "v1", NodeStage::Ready, &[]);
        let to = serialized_node("sensor", "v1", NodeStage::Ready, &[]);
        let edges = vec![SerializedEdge {
            from,
            to,
            via_contract: None,
        }];

        let plain = format_stack_body(&nodes, &edges, false, None);
        let colored = format_stack_body(&nodes, &edges, true, None);

        assert!(
            colored.contains('\x1b'),
            "colorized output should carry ANSI codes:\n{colored:?}"
        );
        assert!(
            !plain.contains('\x1b'),
            "plain output must stay free of ANSI codes:\n{plain:?}"
        );
        assert_eq!(
            strip_ansi(&colored),
            plain,
            "stripping colors must reproduce the plain layout exactly"
        );

        // The enclosing core-node panel performs its own width calculation,
        // including the colored node name in the header.
        let sections = [successful_section("core-a", "robot-a")];
        let plain_panel = format_stack_list(&sections, false, None);
        let colored_panel = format_stack_list(&sections, true, None);
        assert_eq!(
            strip_ansi(&colored_panel),
            plain_panel,
            "colors must not shift the outer panel border"
        );

        // The two relationships use distinct arrows so they never read alike:
        // `→` for bindings, `➔` for dependencies.
        assert!(
            bindings_section(&plain).contains("arm → arm-1@core_a"),
            "bindings should use the light arrow:\n{plain}"
        );
        assert!(
            plain.contains("brain:v1 ➔ sensor:v1"),
            "dependencies should use the heavy arrow:\n{plain}"
        );
    }
}
