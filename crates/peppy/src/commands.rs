mod action_poll;
pub mod clock;
mod colors;
mod confirm;
pub mod container;
pub mod hardware;
pub mod info;
pub mod mcp;
mod menu;
pub mod node;
pub mod platform;
mod prose;
pub mod repo;
mod robot_leases;
pub mod service;
pub mod stack;
mod table;
pub mod update;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use config::node::EndpointKind;
use config::runtime::{ClockDomainId, ClockIncarnation};
#[cfg(test)]
use core_node_api::InstanceState;
use core_node_api::encoding::InstanceEndpoints;
use core_node_api::{
    DaemonFailure, FlaggedTopic, InstanceEndpoint, InstanceHealth, SerializedNodeGraph, UnreadyLink,
};
use peppy_codec::consumer::ConsumerIdentity;

use crate::{
    context::{AppContext, DaemonConnection},
    error::{CallEnd, Error, Result},
};

/// The instance id the command line sends its requests and goals as. Each
/// process advertises a presence of its own generation with it, so two
/// processes are two senders: the daemon ends the goals of a process that
/// stops, and of no other.
pub(crate) const CALLER_INSTANCE_ID: &str = core_node_api::names::COMMAND_LINE_INSTANCE_ID;

/// Calls always identify the local command line, even with a remote target.
pub(crate) fn command_line_caller(conn: &DaemonConnection<'_>) -> ConsumerIdentity {
    ConsumerIdentity {
        core_node: conn.core_node_name.clone(),
        instance_id: CALLER_INSTANCE_ID.to_owned(),
    }
}

/// The error of a request to the daemon that did not give its response,
/// `doing` naming the request ("Failed to add repository"): the daemon's
/// error reply with its failure kind, which is a refusal, or why the request
/// did not reach the daemon, which is an error of the command.
pub(crate) fn request_error(doing: &str, error: &peppylib::PeppyError) -> Error {
    let text = request_failure_text(doing, error);
    match error.failure() {
        Some(_) => Error::ended(CallEnd::Refused, text),
        None => Error::ExecutionFailed(text),
    }
}

/// How the command line says that the request `doing` got no response: the
/// [`reply_failure_text`] of the daemon's error reply, or why the request did
/// not reach the daemon.
pub(crate) fn request_failure_text(doing: &str, error: &peppylib::PeppyError) -> String {
    match error.failure() {
        Some(failure) => reply_failure_text(doing, failure),
        None => format!("{doing}: {error}"),
    }
}

/// How the command line says that `doing` ended with `failure`, a failure of
/// the daemon: its failure kind, then its message, which can span lines.
pub(crate) fn failure_text(doing: &str, failure: &DaemonFailure) -> String {
    format!("{doing} ({}): {}", failure.kind, failure.message)
}

/// How the command line says that `doing` ended with `failure`, the failure
/// of a daemon reply: the [`failure_text`] of the failure read into a kind of
/// the daemon, or the error of a kind that the daemon does not give, with
/// the message of the failure.
pub(crate) fn reply_failure_text(doing: &str, failure: &peppylib::messaging::Failure) -> String {
    match DaemonFailure::parse(failure.kind().as_str(), failure.message()) {
        Ok(failure) => failure_text(doing, &failure),
        Err(unknown) => format!("{doing}: {unknown}"),
    }
}

/// Timeout for action goals to be accepted by the daemon (should be fast).
pub(crate) const GOAL_TIMEOUT: Duration = Duration::from_secs(30);

/// Number of lines to display in the scrolling output region.
pub(crate) const SCROLLING_OUTPUT_LINES: usize = 10;

/// How many leading hex digits of an incarnation tell two lifetimes of one
/// domain apart in a listing.
pub(crate) const INCARNATION_LABEL_DIGITS: usize = 8;

/// The health cell for an instance. An instance without a process
/// (`restarting`, `finished`, `failed`) has no health and renders a neutral
/// `-`. A live one renders the word of its health: `healthy`, `not_ready` when
/// a device does not offer an endpoint it is linked to, `degraded` when it
/// publishes a topic below its declared rate, or `unhealthy` when it answers no
/// health check. Shared by `stack list` and `node info`, which
/// both take the health from [`InstanceHealth::of`], so the two never
/// diverge.
pub(crate) fn instance_health_label(health: Option<InstanceHealth>) -> &'static str {
    health.map_or("-", InstanceHealth::as_str)
}

/// The flagged topics `stack list` and `node info` show under an instance
/// with `health`: the ones that make it `degraded`. An instance that answers
/// no health check shows none, as its health already says the worse fault,
/// and an instance with no process has none.
pub(crate) fn shown_flagged_topics(
    health: Option<InstanceHealth>,
    flagged_topics: &[FlaggedTopic],
) -> &[FlaggedTopic] {
    match health {
        Some(InstanceHealth::Degraded) => flagged_topics,
        Some(InstanceHealth::Healthy | InstanceHealth::NotReady | InstanceHealth::Unhealthy)
        | None => &[],
    }
}

/// The links `stack list` and `node info` show under an instance with `health`:
/// the ones that make it `not_ready`.
pub(crate) fn shown_unready_links(
    health: Option<InstanceHealth>,
    unready_links: &[UnreadyLink],
) -> &[UnreadyLink] {
    match health {
        Some(InstanceHealth::NotReady) => unready_links,
        Some(InstanceHealth::Healthy | InstanceHealth::Degraded | InstanceHealth::Unhealthy)
        | None => &[],
    }
}

/// One line for each link of an instance that is not ready, as `stack list` and
/// `node info` list them under the instance.
pub(crate) fn unready_link_line(link: &UnreadyLink) -> String {
    format!("{}: {}", link.link_id, link.reason)
}

/// One line for each topic an instance publishes below its declared rate, as
/// `stack list` and `node info` list them under the instance.
pub(crate) fn flagged_topic_line(flagged: &FlaggedTopic) -> String {
    format!(
        "{} at {}, declared {}",
        flagged.topic, flagged.measured_hz, flagged.declared_hz
    )
}

/// How one listing names the clock domains in it, so that every row is
/// distinguishable.
///
/// A domain reads as `name@core_node`, which two lifetimes of one name on one
/// machine share: a publisher that stopped leaves its consumers reading the
/// instant it froze on, and a replacement under that name is a second timeline
/// beside it. An incarnation is minted and never typed, so it earns a place in
/// output only where it is what tells two rows apart. Shared by `clock list`
/// and `stack list` so the two name a domain the same way.
pub(crate) struct DomainLabels {
    /// The `name@core_node` renderings this listing holds more than one
    /// lifetime of.
    ambiguous: BTreeSet<String>,
}

impl DomainLabels {
    /// Reads the whole listing up front, which is what lets [`Self::label`]
    /// know what else is in it.
    pub(crate) fn of<'a>(domains: impl IntoIterator<Item = &'a ClockDomainId>) -> Self {
        let mut lifetimes: BTreeMap<String, BTreeSet<ClockIncarnation>> = BTreeMap::new();
        for domain in domains {
            lifetimes
                .entry(domain.to_string())
                .or_default()
                .insert(domain.incarnation);
        }
        Self {
            ambiguous: lifetimes
                .into_iter()
                .filter(|(_, incarnations)| incarnations.len() > 1)
                .map(|(rendered, _)| rendered)
                .collect(),
        }
    }

    /// `name@core_node`, carrying the incarnation's leading digits after a `#`
    /// where the listing holds another lifetime of that name on that machine.
    pub(crate) fn label(&self, domain: &ClockDomainId) -> String {
        let rendered = domain.to_string();
        if !self.ambiguous.contains(rendered.as_str()) {
            return rendered;
        }
        let digits = format!("{:016x}", domain.incarnation.get());
        format!("{rendered}#{}", &digits[..INCARNATION_LABEL_DIGITS])
    }
}

/// Renders the endpoints of started instances the way every command that
/// starts or inspects instances prints them: one block per declared kind,
/// `Web pages:` before `MCP endpoints:`, each printed only when it has an
/// entry. Within a block the instances come in instance id order, each as
/// `instance_id (node_label) @core_node`, their endpoints in label order
/// with the label column padded to the longest label of the block and the
/// URLs under it in the order the daemon expanded them. Empty input renders
/// nothing.
///
/// With `colorize` set, every field carries the tint its kind has in the
/// tables (instance ids magenta, node labels cyan, core nodes blue, endpoint
/// labels yellow) so one instance's lines read as a group at a glance, and
/// the headings turn bold. The URLs stay in the terminal's plain foreground:
/// they are what an operator reads off the block, so they keep the highest
/// contrast. Coloring is purely additive, the padding is measured on the
/// plain labels, so a colored block lines up exactly like its plain form.
fn render_endpoints(entries: &[InstanceEndpoints], colorize: bool) -> String {
    let mut out = String::new();
    let mut ordered: Vec<&InstanceEndpoints> = entries.iter().collect();
    ordered.sort_by(|a, b| a.instance_id.cmp(&b.instance_id));

    for (kind, heading) in [
        (EndpointKind::Page, "Web pages:"),
        (EndpointKind::Mcp, "MCP endpoints:"),
    ] {
        let block = endpoints_of_kind(&ordered, kind);
        if block.is_empty() {
            continue;
        }
        write_endpoint_block(&mut out, colorize, heading, &block);
    }
    out
}

/// The instances of `ordered` that declare at least one endpoint of `kind`,
/// in their given order, each with its endpoints of that kind in label order.
fn endpoints_of_kind<'a>(
    ordered: &[&'a InstanceEndpoints],
    kind: EndpointKind,
) -> Vec<(&'a InstanceEndpoints, Vec<&'a InstanceEndpoint>)> {
    ordered
        .iter()
        .map(|entry| {
            let mut endpoints: Vec<&InstanceEndpoint> = entry
                .endpoints
                .iter()
                .filter(|endpoint| endpoint.kind == kind)
                .collect();
            endpoints.sort_by(|a, b| a.label.cmp(&b.label));
            (*entry, endpoints)
        })
        .filter(|(_, endpoints)| !endpoints.is_empty())
        .collect()
}

/// Writes one block of [`render_endpoints`]: its heading, then each instance
/// with its endpoints under it, the label column padded to the longest label
/// of the block.
fn write_endpoint_block(
    out: &mut String,
    colorize: bool,
    heading: &str,
    block: &[(&InstanceEndpoints, Vec<&InstanceEndpoint>)],
) {
    use colors::{CORE_NODE_COLOR, HEADING_STYLE, INSTANCE_COLOR, NODE_COLOR, paint};

    let label_width = block
        .iter()
        .flat_map(|(_, endpoints)| endpoints.iter().map(|endpoint| endpoint.label.len()))
        .max()
        .unwrap_or(0);
    let _ = writeln!(out, "{}", paint(colorize, HEADING_STYLE, heading));
    for (entry, endpoints) in block {
        let _ = writeln!(
            out,
            "  {} ({}) @{}",
            paint(colorize, INSTANCE_COLOR, &entry.instance_id),
            paint(colorize, NODE_COLOR, &entry.node_label),
            paint(colorize, CORE_NODE_COLOR, &entry.core_node)
        );
        for endpoint in endpoints {
            write_endpoint_urls(out, colorize, endpoint, label_width);
        }
    }
}

/// Writes the lines of one endpoint. The label heads its first URL; the rest
/// sit under it in a blank column. An endpoint the daemon expanded to no URL
/// at all contributes no line.
fn write_endpoint_urls(
    out: &mut String,
    colorize: bool,
    endpoint: &InstanceEndpoint,
    label_width: usize,
) {
    use colors::{ENDPOINT_LABEL_COLOR, paint};

    for (index, url) in endpoint.urls.iter().enumerate() {
        let label = if index == 0 {
            endpoint.label.as_str()
        } else {
            ""
        };
        // The column is padded on the plain label and the tint applied to it
        // alone: padding a painted label would count its zero-width escapes
        // as columns and pull the URLs out of line.
        let padding = " ".repeat(label_width - label.len());
        let _ = writeln!(
            out,
            "    {}{padding}  {url}",
            paint(colorize, ENDPOINT_LABEL_COLOR, label)
        );
    }
}

/// The blocks [`render_endpoints`] produces, on the node log, for the
/// commands that start instances. The one place the rendered block reaches
/// an operator, so a change to how it is delivered is made once. Colored
/// under the CLI's shared color gate, the same one the log formatter and the
/// tables read, so a `NO_COLOR` or non-interactive run prints the plain
/// block. That one gate is also what tells the log formatter to write a
/// message's control characters through rather than escape them, so the
/// tints painted here are the tints an operator sees.
pub(crate) fn log_endpoints(entries: &[InstanceEndpoints]) {
    for line in render_endpoints(entries, crate::terminal::colors_enabled()).lines() {
        tracing::info!("{line}");
    }
}

/// Trait for executable commands
pub trait Command {
    /// Execute the command
    fn execute(self, ctx: &Arc<AppContext>) -> Result<()>;
}

/// Parses the daemon's serialized stack graph from its JSON payload. Single
/// owner of the parse and its error message so the commands that read the stack
/// snapshot (stack list, node run, and the restart prompt of platform enroll
/// and unenroll) cannot drift on it.
pub(crate) fn parse_stack_graph(graph_json: &str) -> Result<SerializedNodeGraph> {
    serde_json::from_str(graph_json)
        .map_err(|e| Error::ExecutionFailed(format!("failed to parse stack graph JSON: {e}")))
}

/// Shared core of the remote-target gates below: refuses a `--core-node`
/// override naming anything but the local daemon. `reason` explains, in terms
/// of the failing command, why its request cannot cross machines; it is built
/// lazily so the happy path allocates nothing.
fn reject_remote_target(
    conn: &DaemonConnection<'_>,
    command: &str,
    reason: impl FnOnce(&str) -> String,
) -> Result<()> {
    if conn.target_core_node != conn.core_node_name {
        return Err(Error::ExecutionFailed(format!(
            "`{command}` does not support --core-node: {} \
             Run the command on that daemon's machine instead.",
            reason(&conn.target_core_node)
        )));
    }
    Ok(())
}

/// Guards the commands that route every request to the LOCAL daemon regardless
/// of `--core-node`.
///
/// `node run` is the shape: its preflight lookup, its build, and its start all
/// address `conn.core_node_name`, so accepting an override would report success
/// against the machine the operator did not name. The goal itself is
/// host-independent (the daemon assembles the runtime config from its own
/// state); only the routing ignores the override, so the command refuses it.
pub(crate) fn reject_remote_target_for_local_routing(
    conn: &DaemonConnection<'_>,
    command: &str,
) -> Result<()> {
    reject_remote_target(conn, command, |target| {
        format!(
            "it addresses this machine's daemon for every step, so it would not run on \
             daemon '{target}' even though you named it."
        )
    })
}

/// Guards the commands whose request embeds a **caller-local filesystem path**
/// that the daemon resolves on its own machine (e.g. `node init`'s scaffold
/// dir, defaulting to the caller's cwd): sent to a remote daemon, the path
/// would silently be read or created on that machine's filesystem while the
/// CLI reports success with a local-looking path. These commands refuse a
/// `--core-node` override naming anything but the local daemon. Sibling of
/// [`reject_remote_target_for_local_routing`].
pub(crate) fn reject_remote_target_for_local_path(
    conn: &DaemonConnection<'_>,
    command: &str,
) -> Result<()> {
    reject_remote_target(conn, command, |target| {
        format!(
            "it operates on a filesystem path from this machine, which would instead \
             be resolved on daemon '{target}''s filesystem."
        )
    })
}

pub(crate) fn block_on<F, T>(future: F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        tokio::task::block_in_place(|| handle.block_on(future))
    } else {
        let runtime = tokio::runtime::Runtime::new()?;
        runtime.block_on(future)
    }
}

/// True when `input` syntactically looks like a filesystem path: it carries a path separator
/// or a `.json5` extension. Such inputs never fall back to repository lookup so a typoed file
/// path surfaces a precise file-not-found error instead of a confusing "not found in
/// the cache".
pub(crate) fn looks_like_fs_path(input: &Path) -> bool {
    let s = input.as_os_str().to_string_lossy();
    if s.contains('/') || s.contains('\\') {
        return true;
    }
    input.extension().is_some_and(|ext| ext == "json5")
}

/// Shows a step a repository resolution reports.
pub(crate) fn report_as_info(report: core_node::Report<'_>) {
    tracing::info!("{}", report.text());
}

/// A node of a stack graph as the daemon lists it, for a test: `name:tag`
/// on `core-a` in `stage`, holding `instances` in their states.
#[cfg(test)]
pub(crate) fn serialized_node(
    name: &str,
    tag: &str,
    stage: core_node_api::NodeStage,
    instances: &[(&str, InstanceState)],
) -> core_node_api::SerializedNode {
    core_node_api::SerializedNode {
        name: name.to_owned(),
        tag: tag.to_owned(),
        core_node: "core-a".to_owned(),
        config_path: format!("/tmp/{name}.json5"),
        artifact_path: None,
        stage,
        instances: instances
            .iter()
            .map(|(id, state)| core_node_api::SerializedInstance::of((*id).to_owned(), *state))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_like_fs_path_detects_separators() {
        assert!(looks_like_fs_path(Path::new("./foo")));
        assert!(looks_like_fs_path(Path::new("../foo")));
        assert!(looks_like_fs_path(Path::new("/abs/foo")));
        assert!(looks_like_fs_path(Path::new("dir/foo")));
    }

    #[test]
    fn looks_like_fs_path_detects_json5_extension() {
        assert!(looks_like_fs_path(Path::new("foo.json5")));
    }

    #[test]
    fn looks_like_fs_path_treats_bare_name_as_non_path() {
        assert!(!looks_like_fs_path(Path::new("openarm01_sim_teleop")));
        assert!(!looks_like_fs_path(Path::new("foo_bar")));
    }

    /// A refusal of the daemon reads with its kind, `busy` as each kind of
    /// peppy does.
    #[test]
    fn a_daemon_failure_reads_with_its_kind() {
        let busy = peppylib::messaging::Failure::new(
            core_node_api::DaemonFailureKind::Busy,
            "a stack launch is in progress on this daemon; run this again once it ends",
        );
        assert_eq!(
            reply_failure_text("Join refused", &busy),
            "Join refused (busy): a stack launch is in progress on this daemon; run this again \
             once it ends"
        );
        let exists = peppylib::messaging::Failure::new(
            config::failure_kind::PeppyFailureKind::PreconditionFailed,
            "copy `alpha` already exists; choose another name",
        );
        assert_eq!(
            reply_failure_text("Join refused", &exists),
            "Join refused (precondition_failed): copy `alpha` already exists; choose another name"
        );
    }

    /// A kind that the daemon does not give reads as an error of its own,
    /// with the message of the failure, never as a failure of another kind.
    #[test]
    fn a_reply_failure_with_a_kind_outside_the_daemon_names_that_kind() {
        let unknown = peppylib::messaging::Failure::new(
            config::failure_kind::FailureKindName::parse("unreachable").unwrap(),
            "no plan",
        );
        assert_eq!(
            reply_failure_text("Join refused", &unknown),
            "Join refused: the daemon gave the failure kind `unreachable`, which is not a kind of \
             the daemon (message: \"no plan\")"
        );
    }

    fn flagged_joint_state() -> FlaggedTopic {
        FlaggedTopic {
            topic: "joint_state (contract arm:v1)".to_string(),
            declared_hz: config::rate::RateHz::new(100.0).unwrap(),
            measured_hz: config::rate::MeasuredHz::new(31.24).unwrap(),
        }
    }

    /// `stack list` and `node info` both render these words; pin them so they
    /// cannot drift apart.
    #[test]
    fn instance_health_label_is_the_word_of_the_health() {
        let label = |state, healthy, unready: &[UnreadyLink], flagged: &[FlaggedTopic]| {
            instance_health_label(InstanceHealth::of(state, healthy, unready, flagged))
        };
        let unready = [UnreadyLink {
            link_id: "simulation".to_string(),
            reason: "`alpha` is not attached to `simulation_inst` yet".to_string(),
        }];
        let flagged = [flagged_joint_state()];
        assert_eq!(label(InstanceState::Running, true, &[], &[]), "healthy");
        assert_eq!(
            label(InstanceState::Running, true, &[], &flagged),
            "degraded"
        );
        assert_eq!(
            label(InstanceState::Running, true, &unready, &flagged),
            "not_ready",
            "a link comes before a topic"
        );
        assert_eq!(label(InstanceState::Starting, false, &[], &[]), "unhealthy");
        assert_eq!(
            label(InstanceState::Running, false, &unready, &flagged),
            "unhealthy",
            "liveness comes first"
        );
    }

    #[test]
    fn instance_health_label_neutralizes_terminal_states() {
        // Terminal instances have exited, so health is not applicable; the
        // stale `healthy` flag must never surface as a verdict.
        for state in [InstanceState::Finished, InstanceState::Failed] {
            for healthy in [true, false] {
                assert_eq!(
                    instance_health_label(InstanceHealth::of(state, healthy, &[], &[])),
                    "-"
                );
            }
        }
    }

    #[test]
    fn a_flagged_topic_line_names_the_topic_and_its_two_rates() {
        assert_eq!(
            flagged_topic_line(&flagged_joint_state()),
            "joint_state (contract arm:v1) at 31.2 Hz, declared 100 Hz"
        );
    }

    fn endpoint(label: &str, kind: EndpointKind, urls: &[&str]) -> InstanceEndpoint {
        InstanceEndpoint {
            label: label.to_string(),
            kind,
            urls: urls.iter().map(ToString::to_string).collect(),
        }
    }

    fn instance(
        instance_id: &str,
        node_label: &str,
        endpoints: Vec<InstanceEndpoint>,
    ) -> InstanceEndpoints {
        InstanceEndpoints {
            instance_id: instance_id.to_string(),
            node_label: node_label.to_string(),
            core_node: "cn-sweet-edison".to_string(),
            endpoints,
        }
    }

    /// Pages and MCP endpoints land under their own headings, pages first,
    /// with per-block label padding and every URL under its label.
    #[test]
    fn render_endpoints_groups_kinds_under_their_headings_in_order() {
        let out = render_endpoints(
            &[
                instance(
                    "alpha_commander_inst",
                    "mcp_openarm_v2_v1_scene_lighting_v1:builtin",
                    vec![
                        endpoint(
                            "scene_lighting_v1",
                            EndpointKind::Mcp,
                            &["http://127.0.0.1:8900/scene_lighting/v1/mcp"],
                        ),
                        endpoint(
                            "openarm_v2_v1",
                            EndpointKind::Mcp,
                            &["http://127.0.0.1:8900/openarm_v2/v1/mcp"],
                        ),
                    ],
                ),
                instance(
                    "simulation_inst",
                    "waldo:v1",
                    vec![endpoint(
                        "viewer",
                        EndpointKind::Page,
                        &["https://127.0.0.1:8080/", "https://100.123.58.116:8080/"],
                    )],
                ),
            ],
            false,
        );
        assert_eq!(
            out,
            "\
Web pages:
  simulation_inst (waldo:v1) @cn-sweet-edison
    viewer  https://127.0.0.1:8080/
            https://100.123.58.116:8080/
MCP endpoints:
  alpha_commander_inst (mcp_openarm_v2_v1_scene_lighting_v1:builtin) @cn-sweet-edison
    openarm_v2_v1      http://127.0.0.1:8900/openarm_v2/v1/mcp
    scene_lighting_v1  http://127.0.0.1:8900/scene_lighting/v1/mcp
"
        );
    }

    /// An input with one kind prints one heading, and instances of that kind
    /// come in instance id order whatever order they arrived in.
    #[test]
    fn render_endpoints_prints_one_heading_for_one_kind_and_orders_instances() {
        let out = render_endpoints(
            &[
                instance(
                    "simulation_inst",
                    "waldo:v1",
                    vec![endpoint(
                        "viewer",
                        EndpointKind::Page,
                        &["https://127.0.0.1:8080/"],
                    )],
                ),
                instance(
                    "alpha_commander_inst",
                    "openarm_web_commander:v1",
                    vec![endpoint(
                        "panel",
                        EndpointKind::Page,
                        &["http://127.0.0.1:8765", "http://100.123.58.116:8765"],
                    )],
                ),
            ],
            false,
        );
        assert_eq!(
            out,
            "\
Web pages:
  alpha_commander_inst (openarm_web_commander:v1) @cn-sweet-edison
    panel   http://127.0.0.1:8765
            http://100.123.58.116:8765
  simulation_inst (waldo:v1) @cn-sweet-edison
    viewer  https://127.0.0.1:8080/
"
        );
        assert!(!out.contains("MCP endpoints:"));
    }

    /// Padding is per block: a long MCP label does not widen the page block,
    /// and an instance serving both kinds appears in both blocks.
    #[test]
    fn render_endpoints_pads_labels_per_block() {
        let out = render_endpoints(
            &[instance(
                "hybrid_inst",
                "hybrid:v1",
                vec![
                    endpoint("ui", EndpointKind::Page, &["http://127.0.0.1:8000"]),
                    endpoint(
                        "a_very_long_exposure_label_v1",
                        EndpointKind::Mcp,
                        &["http://127.0.0.1:8900/a/v1/mcp"],
                    ),
                ],
            )],
            false,
        );
        assert_eq!(
            out,
            "\
Web pages:
  hybrid_inst (hybrid:v1) @cn-sweet-edison
    ui  http://127.0.0.1:8000
MCP endpoints:
  hybrid_inst (hybrid:v1) @cn-sweet-edison
    a_very_long_exposure_label_v1  http://127.0.0.1:8900/a/v1/mcp
"
        );
    }

    /// Colorizing tints each field with its kind's color and nothing else:
    /// stripping the codes back out has to reproduce the plain block byte for
    /// byte, which is what keeps the URL column aligned under a padded label.
    #[test]
    fn render_endpoints_colorize_is_purely_additive() {
        use crate::commands::colors::{
            CORE_NODE_COLOR, ENDPOINT_LABEL_COLOR, HEADING_STYLE, INSTANCE_COLOR, NODE_COLOR, RESET,
        };
        use crate::commands::table::strip_ansi;

        let entries = [instance(
            "simulation_inst",
            "waldo:v1",
            vec![
                endpoint(
                    "viewer",
                    EndpointKind::Page,
                    &["https://127.0.0.1:8080/", "https://100.123.58.116:8080/"],
                ),
                endpoint(
                    "a_much_longer_label",
                    EndpointKind::Page,
                    &["https://127.0.0.1:8081/"],
                ),
            ],
        )];
        let plain = render_endpoints(&entries, false);
        let colored = render_endpoints(&entries, true);

        assert!(
            !plain.contains('\x1b'),
            "plain output must stay free of ANSI codes:\n{plain:?}"
        );
        assert_eq!(
            strip_ansi(&colored),
            plain,
            "stripping colors must reproduce the plain block exactly"
        );
        for (code, field) in [
            (HEADING_STYLE, "Web pages:"),
            (INSTANCE_COLOR, "simulation_inst"),
            (NODE_COLOR, "waldo:v1"),
            (CORE_NODE_COLOR, "cn-sweet-edison"),
            (ENDPOINT_LABEL_COLOR, "viewer"),
        ] {
            assert!(
                colored.contains(&format!("{code}{field}{RESET}")),
                "{field} should carry its own color:\n{colored:?}"
            );
        }
        // The URLs are the block's payload and stay in the plain foreground,
        // and a continuation line's empty label column carries no codes.
        let continuation = colored
            .lines()
            .find(|line| line.contains("100.123.58.116"))
            .expect("the second URL sits on a continuation line");
        assert!(
            !continuation.contains('\x1b'),
            "a continuation URL and its blank label column stay plain:\n{continuation:?}"
        );
        assert_eq!(
            continuation.trim_start(),
            "https://100.123.58.116:8080/",
            "the continuation line carries the URL alone"
        );
    }

    #[test]
    fn render_endpoints_renders_nothing_for_empty_input() {
        assert_eq!(render_endpoints(&[], false), "");
        assert_eq!(
            render_endpoints(&[instance("silent_inst", "silent:v1", Vec::new())], false),
            ""
        );
    }

    #[test]
    fn block_on_runs_a_future_without_an_ambient_runtime() {
        // The no-current-handle branch builds a fresh runtime.
        let value = block_on(async { Ok::<_, Error>(7) }).expect("future resolves");
        assert_eq!(value, 7);
    }

    #[test]
    fn remote_target_gate_rejects_only_a_differing_target() {
        use peppylib::MessengerHandle;
        use pmi::MessengerBackend as _;
        block_on(async {
            let mut instance = pmi::MockAdapter::start_router()
                .await
                .expect("mock router should start");
            instance
                .messenger()
                .start_session()
                .await
                .expect("mock session should start");
            let handle = MessengerHandle::from_shared(Arc::new(tokio::sync::Mutex::new(
                instance.take_messenger(),
            )));
            let conn = |target: &str| DaemonConnection {
                messenger: &handle,
                core_node_name: "local-daemon".to_string(),
                target_core_node: target.to_string(),
                target_is_override: target != "local-daemon",
                git_hash: "test-git-hash".to_string(),
                shutdown_grace_secs: 5,
            };

            // Target == local (the no-override shape): allowed.
            reject_remote_target_for_local_routing(&conn("local-daemon"), "peppy node run")
                .expect("a local target must pass the gate");

            // A differing target is refused with an actionable message.
            let err = reject_remote_target_for_local_routing(&conn("robot-7"), "peppy node run")
                .expect_err("a remote target must be refused");
            let msg = err.to_string();
            assert!(msg.contains("--core-node"), "names the flag: {msg}");
            assert!(msg.contains("peppy node run"), "names the command: {msg}");
            assert!(msg.contains("robot-7"), "names the target daemon: {msg}");

            // The local-path sibling gate behaves identically: local target
            // passes, a remote target is refused naming flag/command/target.
            reject_remote_target_for_local_path(&conn("local-daemon"), "peppy node init")
                .expect("a local target must pass the path gate");
            let err = reject_remote_target_for_local_path(&conn("robot-7"), "peppy node init")
                .expect_err("a remote target must be refused by the path gate");
            let msg = err.to_string();
            assert!(msg.contains("--core-node"), "names the flag: {msg}");
            assert!(msg.contains("peppy node init"), "names the command: {msg}");
            assert!(msg.contains("robot-7"), "names the target daemon: {msg}");
            Ok(())
        })
        .expect("gate test future resolves");
    }
}
