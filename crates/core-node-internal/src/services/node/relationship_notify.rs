//! Telling other daemons what happened to an instance this one owns.
//!
//! # Why this exists at all
//!
//! The daemon that owns an instance sees its process reach Running and sees it
//! die. No other daemon sees anything, because a lifecycle transition is a
//! local event on the machine it happens on. The daemon that coordinates a
//! launch needs both events of each instance it placed on another machine: its
//! fleet reads the software state of each robot from them.
//!
//! # Who gets told
//!
//! Only the planner sees the whole graph, so the planner names the daemons that
//! watch an instance on its `NodeRunGoal`, and [`WatcherRegistry`] records them.
//! A stop of an instance whose exit already emptied the registry reads them off
//! the slot it removes.
//!
//! # Best-effort on purpose
//!
//! A notification reports what has ALREADY happened on the authoritative side,
//! so a duplicate changes nothing and a lost one leaves the receiver stale
//! rather than in disagreement. Failures are logged, never propagated: a launch
//! must not fail because a peer was slow to acknowledge something that is
//! already true.
//!
//! # The fleet of this daemon
//!
//! Each start and each end of a process of this machine also goes to the
//! fleet of the launch that this daemon coordinates
//! ([`crate::services::fleet::note_process`]), which reads the software
//! state of each robot from them. The coordinator of a launch watches each
//! instance on another machine, so the daemon of that machine tells the
//! coordinator each start and each end of its processes too.

use crate::services::federation::SliceOwnership;
use crate::services::fleet::note_process;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use core_node_api::ServiceRequest;
use core_node_api::encoding::{RelationshipEvent, RelationshipNotification};
use parking_lot::Mutex;
use peppylib::MessengerHandle;
use peppylib::core_node::transport::poll;

use super::common::unanswered;
use node_stack::TimeSource;

/// Which daemons the planner said watch each local instance.
///
/// Pure, and separate from the messenger for the same reason `SliceOwnership`
/// is: the interesting rules here (replace rather than merge, never notify
/// yourself) are decidable without any I/O, so they are tested without any.
#[derive(Debug, Default)]
pub(crate) struct WatcherRegistry {
    by_instance: Mutex<BTreeMap<String, BTreeSet<String>>>,
}

impl WatcherRegistry {
    /// Records the daemons that watch `instance_id`.
    ///
    /// Replaces any previous set rather than merging: a re-run of the same
    /// instance id is a NEW instance with a new plan, and carrying the old
    /// plan's watchers forward would keep notifying a daemon that no longer
    /// watches it.
    pub(crate) fn set(&self, instance_id: &str, core_nodes: &[String], self_core_node: &str) {
        let recipients: BTreeSet<String> = core_nodes
            .iter()
            .filter(|core_node| core_node.as_str() != self_core_node)
            .cloned()
            .collect();
        let mut by_instance = self.by_instance.lock();
        if recipients.is_empty() {
            by_instance.remove(instance_id);
        } else {
            by_instance.insert(instance_id.to_owned(), recipients);
        }
    }

    /// Takes the watchers of `instance_id` out of the registry.
    fn take(&self, instance_id: &str) -> Vec<String> {
        self.by_instance
            .lock()
            .remove(instance_id)
            .map_or_default(|watchers| watchers.into_iter().collect())
    }

    /// The watchers of `instance_id`.
    pub(crate) fn watchers_of(&self, instance_id: &str) -> BTreeSet<String> {
        self.by_instance
            .lock()
            .get(instance_id)
            .cloned()
            .unwrap_or_default()
    }
}

/// Announces local instance lifecycle transitions to the daemons that watch
/// them.
pub(crate) struct RelationshipNotifier {
    messenger: MessengerHandle,
    core_node_name: String,
    caller_instance_id: String,
    watchers: WatcherRegistry,
    /// The bound on a daemon's acknowledgement of one notification, on
    /// `time`.
    reply_bound: Duration,
    time: TimeSource,
    /// The launch this daemon coordinates, whose fleet reads the start and
    /// the end of each process of this machine.
    ownership: Arc<SliceOwnership>,
}

impl RelationshipNotifier {
    pub(crate) fn new(
        messenger: MessengerHandle,
        core_node_name: impl Into<String>,
        caller_instance_id: impl Into<String>,
        reply_bound: Duration,
        time: TimeSource,
        ownership: Arc<SliceOwnership>,
    ) -> Self {
        Self {
            messenger,
            core_node_name: core_node_name.into(),
            caller_instance_id: caller_instance_id.into(),
            watchers: WatcherRegistry::default(),
            reply_bound,
            time,
            ownership,
        }
    }

    /// Records the daemons that watch `instance_id`, as named by the planner on
    /// that instance's `NodeRunGoal`.
    pub(crate) fn set_watchers(&self, instance_id: &str, core_nodes: &[String]) {
        self.watchers
            .set(instance_id, core_nodes, &self.core_node_name);
    }

    /// Reports that `instance_id` reached Running under a fresh incarnation.
    pub(crate) async fn announce_running(&self, instance_id: &str) {
        note_process(&self.ownership, &self.core_node_name, instance_id, true);
        let watchers = self.watchers.watchers_of(instance_id);
        self.announce_to(instance_id, RelationshipEvent::ReachedRunning, watchers)
            .await;
    }

    /// Takes the watchers of `instance_id`, for the announcement of its end
    /// and for its next process.
    pub(crate) fn take_watchers(&self, instance_id: &str) -> Vec<String> {
        self.watchers.take(instance_id)
    }

    /// Reports that the process of `instance_id` ended to the daemons in
    /// `told`: its watchers and those its slot kept.
    pub(crate) async fn announce_end(
        &self,
        instance_id: &str,
        told: impl IntoIterator<Item = String>,
    ) {
        note_process(&self.ownership, &self.core_node_name, instance_id, false);
        self.announce_to(
            instance_id,
            RelationshipEvent::Ended,
            told.into_iter().collect(),
        )
        .await;
    }

    async fn announce_to(
        &self,
        instance_id: &str,
        event: RelationshipEvent,
        recipients: BTreeSet<String>,
    ) {
        if recipients.is_empty() {
            return;
        }

        let notification = RelationshipNotification::new(instance_id, &self.core_node_name, event);
        futures::future::join_all(recipients.iter().map(|core_node| {
            let notification = &notification;
            async move {
                let outcome = self
                    .time
                    .bounded(
                        self.reply_bound,
                        |bound| {
                            poll(
                                notification,
                                &self.messenger,
                                &self.core_node_name,
                                &self.caller_instance_id,
                                core_node,
                                bound,
                            )
                        },
                        unanswered(None, RelationshipNotification::ID.name()),
                    )
                    .await;
                if let Err(e) = outcome {
                    tracing::warn!(
                        "could not tell `{core_node}` that `{instance_id}` {} ({e}); that \
                         daemon's view of this instance is stale until its next update",
                        match event {
                            RelationshipEvent::ReachedRunning => "reached Running",
                            RelationshipEvent::Ended => "ended",
                        }
                    );
                }
            }
        }))
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn daemons(core_nodes: &[&str]) -> BTreeSet<String> {
        core_nodes.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn an_instance_nobody_watches_has_no_watchers() {
        let registry = WatcherRegistry::default();
        assert!(registry.watchers_of("wrist_cam_inst").is_empty());
    }

    #[test]
    fn the_planner_named_watchers_are_recorded() {
        let registry = WatcherRegistry::default();
        registry.set("arm_inst", &["cn-atlas".to_owned()], "cn-robot");
        assert_eq!(registry.watchers_of("arm_inst"), daemons(&["cn-atlas"]));
    }

    /// A daemon telling itself something it already knows is noise, and on a
    /// single-machine launch it would be every notification.
    #[test]
    fn this_daemon_never_notifies_itself() {
        let registry = WatcherRegistry::default();
        registry.set(
            "arm_inst",
            &["cn-robot".to_owned(), "cn-atlas".to_owned()],
            "cn-robot",
        );
        assert_eq!(registry.watchers_of("arm_inst"), daemons(&["cn-atlas"]));
    }

    /// A re-run of the same instance id is a NEW instance with a new plan.
    /// Merging would keep notifying a daemon that no longer watches it.
    #[test]
    fn re_running_an_instance_replaces_its_watchers_rather_than_adding_to_them() {
        let registry = WatcherRegistry::default();
        registry.set("arm_inst", &["cn-atlas".to_owned()], "cn-robot");
        registry.set("arm_inst", &["cn-edge".to_owned()], "cn-robot");
        assert_eq!(registry.watchers_of("arm_inst"), daemons(&["cn-edge"]));

        registry.set("arm_inst", &[], "cn-robot");
        assert!(registry.watchers_of("arm_inst").is_empty());
    }

    /// A stopped instance's watchers go with it: the next instance to take that
    /// id gets its own plan, and until then there is nothing to report.
    #[test]
    fn taking_an_instances_watchers_drops_them() {
        let registry = WatcherRegistry::default();
        registry.set("arm_inst", &["cn-atlas".to_owned()], "cn-robot");
        assert_eq!(registry.take("arm_inst"), ["cn-atlas"]);
        assert!(registry.watchers_of("arm_inst").is_empty());
    }
}
