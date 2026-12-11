//! The launch checks of daemon scopes: every daemon target of an instance
//! takes a scope that parses into its interface's type and holds against the
//! launcher, except a target of `robot_leases:v1` through which a node calls
//! only members that read the fleet, which needs no scope; no instance links
//! a daemon target or has two of one interface, and no other instance
//! declares a scope. A daemon target that changes the stack runs on the
//! coordinator, outside every copy. A daemon target of `robot_leases:v1`
//! that reads the fleet alone (with no scope, vacant, or with a scope that
//! names only `list`, `contract`, `check_move` and `changes`) runs on any
//! machine, in a copy too: the daemon answers these members for every
//! sender, and a node of a robot reads the fleet through them.
//!
//! An instance has the daemon targets of its deployment: those of the
//! exposures of a built-in MCP deployment, and those that the manifest of a
//! node lists in `depends_on.daemon`. When a launcher is read, a scope is a
//! free value, because only the resolution of the deployments knows which
//! targets are daemon targets. The launch, each join and `peppy stack
//! resolve` run these checks once that resolution is done and before
//! anything starts. They read the flat launcher and the targets of each
//! deployment alone.
//!
//! The launch and `peppy stack resolve` also hold each scope against the
//! launcher and the stack selection ([`ScopeCheck::Launch`]), which gives what
//! the joins of the launch can start: its joinable nodes, and the instances
//! of these joins that take launch variables. A join runs the rules of each
//! instance alone
//! ([`ScopeCheck::Join`]): the launcher and the stack selection of a launch
//! do not change, so a join cannot change that verdict.

use super::compose::{CopyMembership, PreparedLauncher, UnitSelection};
use super::joinable::Joinable;
use super::types::{Deployment, DeploymentInstance, DeploymentSource};
use crate::internal::daemon_interface::robot_leases::RobotLeasesMember;
use crate::internal::daemon_interface::{
    DaemonInterface, DaemonScope, TargetScope, served_targets,
};
use config::node::{InterfaceKind, Interfaces, NodeConfig};
use config::runtime::Name;
use std::collections::{BTreeMap, BTreeSet};

/// The targets of one deployment, by name: each target that the launcher's
/// `links` fill, and each daemon target with the interface this peppy serves
/// for it, which takes no link and which the launcher scopes with
/// `daemon_scopes`, and the daemon targets that need no scope. For a
/// built-in MCP deployment, the targets of its exposures
/// ([`DeploymentTargets::of_exposures`]); for a node, its slots
/// ([`DeploymentTargets::of_node`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeploymentTargets {
    pub linked: BTreeSet<String>,
    pub daemon: BTreeMap<String, DaemonInterface>,
    /// Each daemon target of `robot_leases:v1` through which a node calls
    /// only members that read the fleet, which the daemon answers for every
    /// sender: the target needs no scope. A built-in MCP server serves the
    /// tools of its scope, so each of its targets takes one.
    pub unscoped: BTreeSet<String>,
}

impl DeploymentTargets {
    /// The targets of the node that `config` declares: each slot of its
    /// `depends_on`, and each daemon target, a `depends_on.daemon` entry,
    /// named by its `link_id`. Every daemon target must name an interface this
    /// peppy serves at the tag it names; every one that does not is reported
    /// at once.
    pub fn of_node(config: &NodeConfig) -> Result<Self, Vec<String>> {
        let Some(depends_on) = &config.manifest.depends_on else {
            return Ok(Self::default());
        };
        let daemon: BTreeMap<String, DaemonInterface> =
            served_targets(depends_on)?.into_iter().collect();
        let linked = depends_on
            .link_ids()
            .filter(|link_id| !daemon.contains_key(*link_id))
            .map(str::to_owned)
            .collect();
        let unscoped = daemon
            .iter()
            .filter(|(link_id, interface)| {
                **interface == DaemonInterface::RobotLeases
                    && reads_the_fleet_alone(&config.interfaces, link_id)
            })
            .map(|(link_id, _)| link_id.clone())
            .collect();
        Ok(Self {
            linked,
            daemon,
            unscoped,
        })
    }
}

/// Whether each service and action that `interfaces` consumes through the
/// slot `link_id` is a member of `robot_leases:v1` that reads the fleet.
fn reads_the_fleet_alone(interfaces: &Interfaces, link_id: &str) -> bool {
    [InterfaceKind::Service, InterfaceKind::Action]
        .into_iter()
        .flat_map(|kind| interfaces.consumed(kind))
        .filter(|(slot, _, _)| *slot == link_id)
        .all(|(_, name, _)| {
            RobotLeasesMember::named(name).is_some_and(RobotLeasesMember::reads_only)
        })
}

/// One reason the daemon scopes of a launch do not hold.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DaemonScopeError {
    #[error(
        "instance `{instance}` declares `daemon_scopes`, but it has no daemon target; a scope \
         belongs to an instance of a node whose manifest lists `depends_on.daemon`, or of an \
         exposure deployment whose target names `daemon: {{ name, tag }}`"
    )]
    ScopesWithoutDaemonTarget { instance: String },
    #[error(
        "`daemon_scopes.{key}` of instance `{instance}` names none of its daemon targets{}; its \
         daemon targets: {daemon_targets}",
        linked_hint(.key, *.linked_target)
    )]
    UnknownScopeKey {
        instance: String,
        key: String,
        linked_target: bool,
        daemon_targets: String,
    },
    #[error(
        "daemon target `{daemon_target}` ({interface}) of instance `{instance}` has no scope; {}",
        scope_remedy(.instance, .copy.as_deref())
    )]
    MissingScope {
        instance: String,
        daemon_target: String,
        interface: String,
        /// The copy of the instance, `None` for an instance outside every
        /// copy.
        copy: Option<String>,
    },
    #[error(
        "the scope of daemon target `{daemon_target}` ({interface}) on instance `{instance}` does \
         not parse: {reason}"
    )]
    InvalidScope {
        instance: String,
        daemon_target: String,
        interface: String,
        reason: String,
    },
    #[error(
        "the scope of daemon target `{daemon_target}` ({interface}) on instance `{instance}` \
         does not hold against the launcher: {reason}"
    )]
    ScopeRefusedByLauncher {
        instance: String,
        daemon_target: String,
        interface: String,
        reason: String,
    },
    #[error(
        "instance `{instance}` has daemon target `{daemon_target}` ({interface}) and declares \
         `core_node: \"{core_node}\"`; a daemon target that changes the stack runs on the \
         coordinator, the daemon whose stack it changes, so remove `core_node`{}",
        reads_anywhere_hint(.interface)
    )]
    PlacedOffCoordinator {
        instance: String,
        daemon_target: String,
        interface: String,
        core_node: String,
    },
    #[error(
        "instance `{instance}` of copy `{copy}` has daemon target `{daemon_target}` \
         ({interface}), which changes the stack and runs on the coordinator, so deploy the \
         instance outside the options of an axis that runs as copies"
    )]
    InCopy {
        instance: String,
        copy: String,
        daemon_target: String,
        interface: String,
    },
    #[error(
        "the scope of daemon target `{daemon_target}` (robot_leases:v1) on instance `{instance}` \
         of copy `{copy}` names {members}; an instance of a copy reads the fleet alone, {}. A \
         node that leases a robot or halts the stack runs outside the options of an axis that \
         runs as copies",
        copy_reads_remedy(.daemon_target, *.mcp_server)
    )]
    CopyChangesFleet {
        instance: String,
        copy: String,
        daemon_target: String,
        members: String,
        /// Whether the instance is a built-in MCP server, which serves the
        /// tools of its scope; else it is a node.
        mcp_server: bool,
    },
    #[error(
        "`links.{daemon_target}` of instance `{instance}` names daemon target \
         `{daemon_target}`, which takes no link: the daemon that runs the instance serves it, \
         and the target takes a scope instead, in `daemon_scopes` or with `set_daemon_scopes`"
    )]
    LinkToDaemonTarget {
        instance: String,
        daemon_target: String,
    },
    #[error(
        "instance `{instance}` has daemon targets {daemon_targets} of one interface, \
         `{interface}`; a call names no daemon target, so the daemon reads each call of an \
         interface against the one scope of that interface that its sender has: give the \
         instance one daemon target of each interface"
    )]
    TargetsOfOneInterface {
        instance: String,
        interface: String,
        daemon_targets: String,
    },
}

fn linked_hint(key: &str, linked_target: bool) -> String {
    if linked_target {
        format!(" (`{key}` takes `links`, not a scope)")
    } else {
        String::new()
    }
}

/// Where the instance `instance` of `copy` takes the scope that its daemon
/// target lacks. In a copy the target is one of `robot_leases:v1`: a copy
/// refuses a target of another interface whatever its scope
/// ([`DaemonScopeError::InCopy`]), and that refusal goes alone. A scope of
/// `robot_leases:v1` in a copy names members that read the fleet alone, so
/// an instance of a copy that calls another member runs outside the copies.
fn scope_remedy(instance: &str, copy: Option<&str>) -> String {
    const VACANT: &str =
        "or give it `{ vacant: \"<why>\" }`, which grants its client no member that needs a scope";
    match copy {
        None => format!(
            "give it one in the instance's `daemon_scopes`, or with a `set_daemon_scopes` \
             adjustment on `{instance}` in the launcher, {VACANT}"
        ),
        Some(copy) => format!(
            "give it one in the instance's own `daemon_scopes`, where the option of copy \
             `{copy}` deploys it, {VACANT}. A scope of robot_leases:v1 in a copy names only {}: \
             deploy an instance that leases a robot or halts the stack outside the options of an \
             axis that runs as copies",
            read_members()
        ),
    }
}

/// The members of `robot_leases:v1` that read the fleet, as a refusal lists
/// them.
fn read_members() -> String {
    crate::error::format_quoted_list(RobotLeasesMember::READS.map(RobotLeasesMember::name))
}

/// How a target of `interface`, which changes the stack off the coordinator,
/// can run there instead: a target of `robot_leases:v1` that reads the fleet
/// alone runs on any machine. Empty for a target of another interface.
fn reads_anywhere_hint(interface: &str) -> String {
    if interface != DaemonInterface::RobotLeases.label() {
        return String::new();
    }
    format!(
        ". A daemon target of robot_leases:v1 whose scope names only {}, or that a node uses \
         to call them alone with no scope, runs on any machine",
        read_members()
    )
}

/// What the scope of the target `daemon_target` of an instance of a copy
/// names: a built-in MCP server serves the tools of the read members that
/// its scope names, and a node calls them with no scope.
fn copy_reads_remedy(daemon_target: &str, mcp_server: bool) -> String {
    if mcp_server {
        format!(
            "so the scope of a built-in MCP server of a copy names only {}",
            read_members()
        )
    } else {
        format!(
            "with {}, which need no scope, so a node of a copy takes no `daemon_scopes` entry for \
             `{daemon_target}`",
            read_members()
        )
    }
}

/// Every reason the daemon scopes of a launch do not hold, at once.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "the launcher's daemon scopes do not hold:{}",
    crate::error::format_bulleted(.0)
)]
pub struct DaemonScopeRefusals(pub Vec<DaemonScopeError>);

/// Which checks a run holds each scope to.
#[derive(Debug, Clone, Copy)]
pub enum ScopeCheck<'a> {
    /// A launch, or `peppy stack resolve`, of the stack this selection
    /// resolves: the rules of each instance, and each scope against the
    /// launcher and the stack.
    Launch(&'a UnitSelection),
    /// A join: the rules of each instance alone.
    Join,
}

/// What the checks of the daemon scopes of one run gather: every refusal,
/// and what the joins of the scopes that hold can start.
#[derive(Default)]
struct ScopeVerdicts {
    refusals: Vec<DaemonScopeError>,
    joinable: Joinable,
}

/// Checks the daemon scopes of the flat launcher whose deployments
/// `deployments` lists, each beside its targets. `prepared` is the launcher
/// the stack was composed
/// from, which a scope's own checks read (the options of the axes that run
/// as copies and the copies they compose, for `robot_membership`); `copies`
/// tells which instances belong to a copy. Every refusal is reported at
/// once.
///
/// When the scopes hold, returns what the joins of the launch can start: the
/// union of the nodes that a join each scope allows can bring, and of the
/// instances of these joins that take launch variables, each with the scopes
/// that offer it. A join runs no check against the launcher, so it gets
/// nothing.
pub fn check_daemon_scopes<'a>(
    prepared: &PreparedLauncher,
    deployments: impl IntoIterator<Item = (&'a Deployment, &'a DeploymentTargets)>,
    copies: &CopyMembership,
    check: ScopeCheck<'_>,
) -> Result<Joinable, DaemonScopeRefusals> {
    let mut verdicts = ScopeVerdicts::default();
    for (deployment, targets) in deployments {
        for instance in &deployment.instances {
            check_instance(
                prepared,
                deployment,
                instance,
                targets,
                copies,
                check,
                &mut verdicts,
            );
        }
    }
    if verdicts.refusals.is_empty() {
        Ok(verdicts.joinable)
    } else {
        Err(DaemonScopeRefusals(verdicts.refusals))
    }
}

fn check_instance(
    prepared: &PreparedLauncher,
    deployment: &Deployment,
    instance: &DeploymentInstance,
    targets: &DeploymentTargets,
    copies: &CopyMembership,
    check: ScopeCheck<'_>,
    verdicts: &mut ScopeVerdicts,
) {
    let refusals = &mut verdicts.refusals;
    let id = instance.instance_id.as_str();
    if targets.daemon.is_empty() {
        if !instance.daemon_scopes.is_empty() {
            refusals.push(DaemonScopeError::ScopesWithoutDaemonTarget {
                instance: id.to_owned(),
            });
        }
        return;
    }

    refusals.extend(targets_of_one_interface(id, targets));

    for daemon_target in instance
        .links
        .keys()
        .filter(|key| targets.daemon.contains_key(key.as_str()))
    {
        refusals.push(DaemonScopeError::LinkToDaemonTarget {
            instance: id.to_owned(),
            daemon_target: daemon_target.clone(),
        });
    }

    for key in instance
        .daemon_scopes
        .keys()
        .filter(|key| !targets.daemon.contains_key(key.as_str()))
    {
        refusals.push(DaemonScopeError::UnknownScopeKey {
            instance: id.to_owned(),
            key: key.clone(),
            linked_target: targets.linked.contains(key),
            daemon_targets: crate::error::format_quoted_list(targets.daemon.keys()),
        });
    }

    let placement = Placement::of(instance, copies);
    for (daemon_target, interface) in &targets.daemon {
        check_scope(
            prepared,
            ScopedTarget {
                instance: id,
                daemon_target,
                interface: *interface,
                placement,
                takes_scope: !targets.unscoped.contains(daemon_target),
                mcp_server: matches!(deployment.source, DeploymentSource::Exposures { .. }),
            },
            instance.daemon_scopes.get(daemon_target),
            check,
            verdicts,
        );
    }
}

/// Where an instance runs, as the rules of its daemon targets read it.
#[derive(Debug, Clone, Copy)]
enum Placement<'a> {
    /// On the coordinator: outside every copy, with no `core_node`.
    Coordinator,
    /// Outside every copy, on the machine of this `core_node`.
    CoreNode(&'a str),
    /// In this copy, on the machine of the copy.
    Copy(&'a Name),
}

impl<'a> Placement<'a> {
    /// Where `instance` runs, its copy read from `copies`.
    fn of(instance: &'a DeploymentInstance, copies: &'a CopyMembership) -> Self {
        if let Some(copy) = copies.copy_of(instance.instance_id.as_str()) {
            return Self::Copy(copy);
        }
        instance
            .core_node
            .as_deref()
            .map_or(Self::Coordinator, Self::CoreNode)
    }

    /// The copy of the instance, `None` outside every copy.
    fn copy(self) -> Option<String> {
        match self {
            Self::Copy(copy) => Some(copy.to_string()),
            Self::Coordinator | Self::CoreNode(_) => None,
        }
    }
}

/// What a daemon target lets its client do to the stack.
#[derive(Debug, PartialEq, Eq)]
enum TargetReach {
    /// A target of `robot_leases:v1`, vacant or with a scope that names only
    /// members that read the fleet.
    ReadsFleet,
    /// A target of `robot_leases:v1` whose scope names these members, which
    /// change the fleet.
    ChangesFleet(Vec<RobotLeasesMember>),
    /// A target of another interface, whatever its scope.
    ChangesStack,
}

impl TargetReach {
    /// The reach of a target of `interface` given `scope`, or `None` for a
    /// target of `robot_leases:v1` with no scope that parses, whose reach its
    /// scope decides once it parses.
    fn of(interface: DaemonInterface, scope: Option<&TargetScope>) -> Option<Self> {
        match (interface, scope) {
            (_, Some(TargetScope::Scoped(DaemonScope::RobotLeases(scope)))) => {
                let changing = scope.changing_members();
                Some(if changing.is_empty() {
                    Self::ReadsFleet
                } else {
                    Self::ChangesFleet(changing)
                })
            }
            (_, Some(TargetScope::Scoped(DaemonScope::RobotMembership(_))))
            | (DaemonInterface::RobotMembership, Some(TargetScope::Vacant(_)) | None) => {
                Some(Self::ChangesStack)
            }
            (DaemonInterface::RobotLeases, Some(TargetScope::Vacant(_))) => Some(Self::ReadsFleet),
            (DaemonInterface::RobotLeases, None) => None,
        }
    }
}

/// The refusal of where `target` runs, if any: a target that reads the fleet
/// runs on any machine, and every other target on the coordinator.
fn placement_refusal(
    target: ScopedTarget<'_>,
    scope: Option<&TargetScope>,
) -> Option<DaemonScopeError> {
    let reach = TargetReach::of(target.interface, scope)?;
    let ScopedTarget {
        instance,
        daemon_target,
        interface,
        placement,
        ..
    } = target;
    match (placement, reach) {
        (Placement::Coordinator, _) | (_, TargetReach::ReadsFleet) => None,
        (Placement::CoreNode(core_node), _) => Some(DaemonScopeError::PlacedOffCoordinator {
            instance: instance.to_owned(),
            daemon_target: daemon_target.to_owned(),
            interface: interface.label(),
            core_node: core_node.to_owned(),
        }),
        (Placement::Copy(copy), TargetReach::ChangesFleet(members)) => {
            Some(DaemonScopeError::CopyChangesFleet {
                instance: instance.to_owned(),
                copy: copy.to_string(),
                daemon_target: daemon_target.to_owned(),
                members: crate::error::format_quoted_list(
                    members.into_iter().map(RobotLeasesMember::name),
                ),
                mcp_server: target.mcp_server,
            })
        }
        (Placement::Copy(copy), TargetReach::ChangesStack) => Some(DaemonScopeError::InCopy {
            instance: instance.to_owned(),
            copy: copy.to_string(),
            daemon_target: daemon_target.to_owned(),
            interface: interface.label(),
        }),
    }
}

/// One refusal for each interface that two daemon targets of `targets` or
/// more name, on the instance `instance`.
fn targets_of_one_interface(
    instance: &str,
    targets: &DeploymentTargets,
) -> impl Iterator<Item = DaemonScopeError> {
    let mut by_interface: BTreeMap<DaemonInterface, Vec<&str>> = BTreeMap::new();
    for (daemon_target, interface) in &targets.daemon {
        by_interface
            .entry(*interface)
            .or_default()
            .push(daemon_target);
    }
    by_interface
        .into_iter()
        .filter(|(_, daemon_targets)| daemon_targets.len() > 1)
        .map(
            move |(interface, daemon_targets)| DaemonScopeError::TargetsOfOneInterface {
                instance: instance.to_owned(),
                interface: interface.label(),
                daemon_targets: crate::error::format_quoted_list(daemon_targets),
            },
        )
}

/// One daemon target of an instance: the instance, the target, its
/// interface, where the instance runs, whether the target takes a scope, and
/// whether the instance is a built-in MCP server.
#[derive(Debug, Clone, Copy)]
struct ScopedTarget<'a> {
    instance: &'a str,
    daemon_target: &'a str,
    interface: DaemonInterface,
    placement: Placement<'a>,
    takes_scope: bool,
    mcp_server: bool,
}

/// One daemon target's scope: present, a vacancy or parsed into its
/// interface's type, held to where the instance runs, and, at a launch, held
/// to the interface's checks against the launcher, whose joins start what
/// the joins of the other scopes start, offered by the instance.
fn check_scope(
    prepared: &PreparedLauncher,
    target: ScopedTarget<'_>,
    scope: Option<&serde_json::Value>,
    check: ScopeCheck<'_>,
    verdicts: &mut ScopeVerdicts,
) {
    let ScopedTarget {
        instance,
        daemon_target,
        interface,
        placement,
        takes_scope,
        ..
    } = target;
    let refusals = &mut verdicts.refusals;
    let parsed = match scope.map(|scope| interface.parse_target_scope(scope)) {
        None => None,
        Some(Err(reason)) => {
            refusals.push(DaemonScopeError::InvalidScope {
                instance: instance.to_owned(),
                daemon_target: daemon_target.to_owned(),
                interface: interface.label(),
                reason,
            });
            None
        }
        Some(Ok(parsed)) => Some(parsed),
    };
    let placement_refused = placement_refusal(target, parsed.as_ref());
    // A copy refuses a target that changes the stack whatever its scope, and
    // the remedy of a missing scope in a copy names where the copy takes one,
    // so the refusal of the copy goes alone.
    let refused_in_copy = matches!(placement_refused, Some(DaemonScopeError::InCopy { .. }));
    if scope.is_none() && takes_scope && !refused_in_copy {
        refusals.push(DaemonScopeError::MissingScope {
            instance: instance.to_owned(),
            daemon_target: daemon_target.to_owned(),
            interface: interface.label(),
            copy: placement.copy(),
        });
    }
    refusals.extend(placement_refused);
    // A vacant target is served to no client, so nothing of the launcher
    // holds it, and it brings no node to join.
    let (Some(TargetScope::Scoped(parsed)), ScopeCheck::Launch(selection)) = (parsed, check) else {
        return;
    };
    match parsed.check_launch(prepared, selection, instance) {
        Ok(joinable) => verdicts.joinable.merge(joinable),
        Err(reasons) => refusals.extend(reasons.into_iter().map(|reason| {
            DaemonScopeError::ScopeRefusedByLauncher {
                instance: instance.to_owned(),
                daemon_target: daemon_target.to_owned(),
                interface: interface.label(),
                reason,
            }
        })),
    }
}
