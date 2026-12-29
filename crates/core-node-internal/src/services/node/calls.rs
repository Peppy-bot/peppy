//! The calls between the instances of the federation. An instance that calls a
//! service or runs an action of another one waits for it, so instances that call
//! each other in a circle can all wait for ever. The check is on the links of the
//! instances and not on their nodes: a node may call the contract that it
//! implements, on another instance. A topic makes nobody wait, so the links that
//! carry topics only are no part of it.

use super::NodeRunActionContext;
use crate::Result;
use crate::services::response::failure;
use config::failure_kind::PeppyFailureKind;
use config::node::{InterfaceKind, NodeConfig};
use config::runtime::{ProducerRef, SlotBindings};
use core_node_api::encoding::{CallLink, CallLinksRequest, CallLinksResponse};
use core_node_api::{InstanceState, ServiceId, names};
use futures::future::try_join_all;
use node_stack::NodeStack;
use peppylib::core_node::transport::poll;
use peppylib::messaging::{
    CoreNodePresenceMessenger, SenderTarget, ServiceAnswer, ServiceRequestContext,
};
use peppylib::{MessengerHandle, ServiceMessenger};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::debug;

/// How long the daemon of another machine has to list the calls of its instances.
const CALL_LINKS_TIMEOUT: Duration = Duration::from_secs(10);

/// The links in `bindings` over which `caller`, an instance of `node`, calls
/// services or runs actions of other instances. A daemon calls none of its
/// callers back, so the links to its interfaces are left out.
pub(crate) fn calls_of(
    caller: &ProducerRef,
    node: &NodeConfig,
    bindings: &SlotBindings,
) -> Vec<CallLink> {
    let called: BTreeSet<&str> = [InterfaceKind::Service, InterfaceKind::Action]
        .into_iter()
        .flat_map(|kind| node.interfaces.consumed(kind))
        .map(|(link_id, _, _)| link_id)
        .collect();
    let depends_on = node.manifest.depends_on.iter();
    depends_on
        .flat_map(|depends_on| {
            let contracts = depends_on.contracts.iter().map(|slot| &slot.link_id);
            contracts.chain(depends_on.nodes.iter().map(|slot| &slot.link_id))
        })
        .filter(|link_id| called.contains(link_id.as_str()))
        .filter_map(|link_id| Some((link_id, bindings.get(link_id)?)))
        .flat_map(|(link_id, bound)| {
            bound.producers().map(|callee| CallLink {
                caller: caller.clone(),
                link_id: link_id.clone(),
                callee: callee.clone(),
            })
        })
        .collect()
}

/// Calls that lead from an instance back to it, each made by the instance that
/// the one before it calls.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CallCircle(Vec<CallLink>);

impl fmt::Display for CallCircle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "these links let instances call each other in a circle, in which each can wait for \
             the next one for ever: ",
        )?;
        for (index, link) in self.0.iter().enumerate() {
            let CallLink {
                caller,
                link_id,
                callee,
            } = link;
            let separator = if index == 0 { "" } else { ", " };
            write!(
                f,
                "{separator}`{}.links.{link_id}` calls `{}`",
                caller.instance_id, callee.instance_id
            )?;
            if caller.core_node != callee.core_node {
                write!(f, " on `{}`", callee.core_node)?;
            }
        }
        f.write_str(". Remove one of these links")
    }
}

/// A circle among `calls`, or `None` when no instance waits for itself.
pub(crate) fn find_call_circle(calls: &[CallLink]) -> Option<CallCircle> {
    let callers: BTreeSet<&ProducerRef> = calls.iter().map(|link| &link.caller).collect();
    callers
        .into_iter()
        .find_map(|caller| circle_through(caller, calls))
}

/// The shortest circle of `calls` that `start` is part of.
fn circle_through(start: &ProducerRef, calls: &[CallLink]) -> Option<CallCircle> {
    let reached = reached_from(start, calls);
    let mut last = reached.get(start).copied()?;
    let mut circle = vec![last.clone()];
    while last.caller != *start {
        last = reached[&last.caller];
        circle.push(last.clone());
    }
    circle.reverse();
    Some(CallCircle(circle))
}

/// Each instance that `calls` lead to from `start`, with the first call that
/// reaches it on a shortest way.
fn reached_from<'a>(
    start: &ProducerRef,
    calls: &'a [CallLink],
) -> BTreeMap<ProducerRef, &'a CallLink> {
    let mut reached = BTreeMap::new();
    let mut callers = VecDeque::from([start.clone()]);
    while let Some(caller) = callers.pop_front() {
        for link in calls.iter().filter(|link| link.caller == caller) {
            if let Entry::Vacant(entry) = reached.entry(link.callee.instance()) {
                callers.push_back(entry.key().clone());
                entry.insert(link);
            }
        }
    }
    reached
}

/// Refuses the start of `instance` when `own`, its call links, close a circle
/// with the calls of the instances that they lead to, on every machine. The
/// error is the kind of the refusal and its message.
///
/// The instances of a launch are checked with its plan, and a restart keeps the
/// links of the instance.
pub(super) async fn check_calls(
    ctx: &NodeRunActionContext,
    instance: &ProducerRef,
    own: Vec<CallLink>,
) -> std::result::Result<(), (PeppyFailureKind, String)> {
    let mut calls = own;
    let mut known = BTreeSet::new();
    let mut live = None;
    loop {
        if let Some(circle) = circle_through(instance, &calls) {
            return Err((PeppyFailureKind::PreconditionFailed, circle.to_string()));
        }
        let unknown: BTreeSet<String> = reached_from(instance, &calls)
            .into_keys()
            .map(|callee| callee.core_node)
            .filter(|core_node| !known.contains(core_node))
            .collect();
        if unknown.is_empty() {
            return Ok(());
        }
        let only_own = unknown.iter().all(|name| *name == ctx.core_node_name);
        if !only_own && live.is_none() {
            live = Some(live_core_nodes(ctx).await?);
        }
        // An instance on a machine that is gone waits for nobody.
        let asked = unknown.iter().filter(|core_node| {
            live.as_ref()
                .is_none_or(|live| live.contains(core_node.as_str()))
        });
        let listed = try_join_all(asked.map(|core_node| calls_on(ctx, core_node))).await?;
        let of_others = listed.into_iter().flatten();
        calls.extend(of_others.filter(|link| link.caller != *instance));
        known.extend(unknown);
    }
}

async fn live_core_nodes(
    ctx: &NodeRunActionContext,
) -> std::result::Result<BTreeSet<String>, (PeppyFailureKind, String)> {
    CoreNodePresenceMessenger::live_core_node_names(
        &ctx.messenger,
        &ctx.core_node_name,
        CoreNodePresenceMessenger::LIST_TIMEOUT,
    )
    .await
    .map_err(|error| {
        let message = format!(
            "could not list the machines whose instances this one calls, so it is not known \
             whether they call it back: {error}"
        );
        (PeppyFailureKind::ResourceUnavailable, message)
    })
}

/// The calls of the instances of `core_node`.
async fn calls_on(
    ctx: &NodeRunActionContext,
    core_node: &str,
) -> std::result::Result<Vec<CallLink>, (PeppyFailureKind, String)> {
    if core_node == ctx.core_node_name {
        return Ok(calls_of_stack(core_node, &ctx.node_stack));
    }
    poll(
        &CallLinksRequest,
        &ctx.messenger,
        &ctx.core_node_name,
        &ctx.caller_instance_id,
        core_node,
        CALL_LINKS_TIMEOUT,
    )
    .await
    .map(|response| response.links)
    .map_err(|error| {
        let message = format!(
            "the daemon of `{core_node}` did not list the calls of its instances, so it is not \
             known whether they call this one back: {error}. Run this again once it answers"
        );
        (PeppyFailureKind::ResourceUnavailable, message)
    })
}

/// The calls of the instances of `node_stack` that have a process, or that get
/// one again.
fn calls_of_stack(core_node: &str, node_stack: &NodeStack) -> Vec<CallLink> {
    let mut calls = Vec::new();
    for handle in node_stack.snapshot() {
        let entity = handle.read();
        for instance in entity.instances() {
            match instance.state() {
                InstanceState::Starting | InstanceState::Running | InstanceState::Restarting => {}
                InstanceState::Finished | InstanceState::Failed => continue,
            }
            let caller = ProducerRef::new(core_node, instance.instance_id().as_str());
            calls.extend(calls_of(&caller, entity.config(), instance.slot_bindings()));
        }
    }
    calls
}

pub(crate) async fn listen_for_call_links(
    messenger: &MessengerHandle,
    core_node_name: &str,
    instance_id: &str,
    node_name: &str,
    node_stack: Arc<NodeStack>,
) -> Result<JoinHandle<Result<()>>> {
    let mut service = ServiceMessenger::listen(
        messenger,
        core_node_name,
        instance_id,
        SenderTarget::node(node_name, names::CORE_NODE_TAG)?,
        ServiceId::CallLinks.name(),
    )
    .await?;
    let core_node = core_node_name.to_owned();
    Ok(tokio::spawn(async move {
        service
            .handle_requests(|context| {
                std::future::ready(answer(&core_node, &node_stack, &context))
            })
            .await
            .map_err(Into::into)
    }))
}

fn answer(
    core_node: &str,
    node_stack: &NodeStack,
    context: &ServiceRequestContext,
) -> ServiceAnswer {
    CallLinksRequest::decode(context.message().payload_bytes().as_ref())
        .map_err(|error| failure(PeppyFailureKind::Rejected, error))?;
    debug!(
        "Received `call_links` request from {}",
        context.message().instance_id()
    );
    CallLinksResponse {
        links: calls_of_stack(core_node, node_stack),
    }
    .encode()
    .map_err(|error| failure(PeppyFailureKind::AttemptFailed, error))
}

#[cfg(test)]
mod tests;
