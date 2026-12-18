//! The daemon's authority for observer-slot delivery: it holds the observer
//! registry and pushes each observer slot its whole member set over the
//! `observation_update` service, following each member source's lifecycle.
//!
//! Observation is not a registry commit like pairing, so there is nothing to
//! reserve or revert: an observer passively taps a producer's role topics
//! without joining the pairing and without claiming any slot. The coordinator
//! only tracks who observes whom (so a source coming up can notify its
//! observers) and a per-source incarnation generation (so an observer drops and
//! redeclares one member's wire subscription when that member's source
//! restarts). Delivery is best-effort: a push that fails is logged, never fatal,
//! because an observer that misses an update simply stays on its last state
//! until the next lifecycle notify.
//!
//! Delivery is per SLOT, never per member: a slot's update carries its complete
//! ordered member set, so the node replaces the slot wholesale and the plan's
//! order is the order it holds. One member's transition therefore re-sends its
//! slot's whole set, each member stamped with its own current generation and
//! liveness.
//!
//! Two counters ride each update, exactly as the wire type documents:
//! `sequence` (strictly increasing, seeded from unix-millis at daemon start)
//! rejects stale re-deliveries; a member's `source_generation` advances only
//! when that source's incarnation changes (it reaches Running again) and is the
//! sole discriminator between old-source and new-source messages on the wire.

use config::runtime::Name;
use core_node_api::encoding::{ObservationTarget, ObservationTargets};
use daemon_config::launcher::PlannedObservation;
use futures::future::join_all;
use node_stack::NodeStack;
use peppylib::MessengerHandle;
use peppylib::encoding::observation_update::ObservationUpdateRequest;
use peppylib::messaging::{
    OBSERVATION_UPDATE_SERVICE, ObservedMemberState, ObservedSource, PeerInfo, ProducerRef,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use tracing::warn;

use super::common::{SlotUpdateClient, SlotUpdateTarget};

/// A source instance's full address. Two daemons can host same-named
/// instances, so the pair is the identity: keying the registry on the instance
/// id alone would let a local `wrist_cam_inst` and a remote one share an
/// incarnation counter and cross-deliver each other's pins.
///
/// Deliberately coarser than the [`ObservedSource`] it is derived from, which
/// also carries the producer-side `link_id`: an incarnation counter belongs to
/// the source instance, so an instance observed through two of its own pairing
/// slots must advance one counter, not two.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SourceKey {
    core_node: String,
    instance_id: String,
}

impl SourceKey {
    fn new(core_node: impl Into<String>, instance_id: impl Into<String>) -> Self {
        Self {
            core_node: core_node.into(),
            instance_id: instance_id.into(),
        }
    }

    fn from_producer(producer: &ProducerRef) -> Self {
        Self::new(&producer.core_node, &producer.instance_id)
    }
}

/// One member of one observer slot, as the daemon holds it: a slot with N
/// members holds N records, in plan order.
///
/// The source address is read from `pin.producer` rather than duplicated
/// alongside it: the pin is what goes on the wire, so deriving the registry key
/// from it means the two can never disagree about which instance is observed.
#[derive(Debug, Clone)]
struct ObserverRecord {
    observer_link_id: String,
    pin: ObservedSource,
}

impl ObserverRecord {
    /// The record of slot `observer_link_id` observing `target`.
    fn observing(observer_link_id: &str, target: &ObservationTarget) -> Self {
        Self {
            observer_link_id: observer_link_id.to_string(),
            pin: ObservedSource {
                producer: target.source.clone(),
                source_link_id: target.source_link_id.clone(),
                peer: target.peer.as_ref().map(PeerInfo::from),
            },
        }
    }

    fn source(&self) -> SourceKey {
        SourceKey::from_producer(&self.pin.producer)
    }

    /// Whether this record observes the `source` instance. Compares the
    /// address in place instead of building the record's key, because the
    /// registry scans ask it of every record on every lifecycle event.
    fn observes(&self, source: &SourceKey) -> bool {
        self.pin.producer.core_node == source.core_node
            && self.pin.producer.instance_id == source.instance_id
    }
    /// The member as a plan names it, the inverse of [`Self::observing`].
    fn target(&self) -> ObservationTarget {
        ObservationTarget {
            source: self.pin.producer.clone(),
            source_link_id: self.pin.source_link_id.clone(),
            peer: self
                .pin
                .peer
                .as_ref()
                .map(config::runtime::ObservedPeer::from),
        }
    }
}

/// The records of one observer as its plan names them: one entry per slot,
/// in record order, each member once.
fn slots_of_records(records: &[ObserverRecord]) -> BTreeMap<String, ObservationTargets> {
    let mut members: BTreeMap<String, Vec<ObservationTarget>> = BTreeMap::new();
    for record in records {
        let targets = members.entry(record.observer_link_id.clone()).or_default();
        let target = record.target();
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    ObservationTargets::slots_from_plan(members)
}

/// One observer slot: the instance that declares it and its own `link_id`. The
/// unit of delivery, since a slot's update always carries its whole member set.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SlotKey {
    observer_instance_id: String,
    observer_link_id: String,
}

/// The observer registry. Observer records are the source of truth; source
/// fan-out is derived from them in one pass when a lifecycle event arrives.
#[derive(Default)]
struct Registry {
    /// observer instance id → its observer-slot records, in plan order (one per
    /// member, so a multi-member slot appears several times). Observers are
    /// always local: delivery to an observer node stays on the daemon that owns
    /// it, even when the source is remote.
    by_observer: BTreeMap<String, Vec<ObserverRecord>>,
    /// source → its current incarnation generation, drawn from
    /// [`Self::last_generation`] each time the source reaches Running. Kept
    /// across the source's own down/up, and drawn fresh from the daemon-wide
    /// counter, so every incarnation is strictly newer than any generation the
    /// source held before, including after a removal forgot it and a join
    /// brought it back under the same instance id.
    ///
    /// A remote source's transitions arrive as notifications from its own
    /// daemon and feed exactly this map, which is what makes an observer drop
    /// and redeclare across a remote restart the same way it does across a
    /// local one.
    source_generation: BTreeMap<SourceKey, u64>,
    /// The last generation handed to any source; zero before any source ran,
    /// which is the boot sentinel a member stamped before its source ran
    /// carries.
    last_generation: u64,
    /// Sources on OTHER daemons currently reported up.
    ///
    /// Tracked separately from [`Self::source_generation`] because the two
    /// answer different questions: the generation is an incarnation counter
    /// that is deliberately RETAINED across a source's own down/up (so a
    /// restart is strictly newer), while this is the up/down state itself.
    /// Liveness cannot be read off the retained generation: that would report
    /// a remote source live for as long as anything still observes it,
    /// including after it went down. A local source needs no entry here: the
    /// node stack is the authority for instances this daemon runs.
    remote_live: BTreeSet<SourceKey>,
}

/// One slot's pending `observation_update`: its complete ordered member set,
/// each member stamped with its own generation and liveness at assembly time.
#[derive(Debug)]
struct Delivery {
    slot: SlotKey,
    members: Vec<ObservedMemberState>,
}

/// The event's own verdict about one source, which supersedes the generic
/// liveness lookup while assembling that event's deliveries.
///
/// A lifecycle hook knows something the authorities do not yet agree on: the
/// instance that just reached Running may not be in the stack's live set at the
/// instant this runs, and the one going down may still be in it. Stamping the
/// event's own source from the event itself is what keeps "came up" and "went
/// down" from ever disagreeing with the transition that triggered them.
#[derive(Clone, Copy)]
struct LivenessVerdict<'a> {
    source: &'a SourceKey,
    live: bool,
}

pub(crate) struct ObservationCoordinator {
    updates: SlotUpdateClient,
    /// Serializes lifecycle notifications so a source's generation bump and its
    /// fan-out delivery cannot interleave with a concurrent notify.
    op_lock: tokio::sync::Mutex<()>,
    registry: std::sync::Mutex<Registry>,
}

impl ObservationCoordinator {
    pub(crate) fn new(
        node_stack: Arc<NodeStack>,
        messenger: MessengerHandle,
        core_node_name: impl Into<String>,
        caller_instance_id: impl Into<String>,
    ) -> Self {
        Self {
            updates: SlotUpdateClient::new(
                node_stack,
                messenger,
                core_node_name,
                caller_instance_id,
            ),
            op_lock: tokio::sync::Mutex::new(()),
            registry: std::sync::Mutex::new(Registry::default()),
        }
    }

    pub(crate) fn snapshot(&self) -> BTreeMap<String, BTreeMap<String, ObservationTargets>> {
        self.registry
            .lock()
            .unwrap()
            .by_observer
            .iter()
            .map(|(instance, records)| (instance.clone(), slots_of_records(records)))
            .collect()
    }

    /// Drops the entire observer registry. The observation twin of
    /// `node_stack.reset()` clearing the pairing registry: `stack reset` tears
    /// the whole stack down at once, so without this a re-run of the same
    /// instance ids inherits stale observations and a source coming back up
    /// would deliver a pin the user never linked this time. `stack launch` does
    /// not need it because [`Self::register_planned`] already replaces the registry.
    pub(crate) fn clear(&self) {
        *self.registry.lock().unwrap() = Registry::default();
    }

    /// Records every planned observation so later lifecycle notifications can
    /// find them. Called once by the launcher before any instance starts, so a
    /// source that comes up first still finds its waiting observers. A launch
    /// replaces the whole stack, so this replaces the registry too (the
    /// previous stack's observers are gone); passing an empty slice clears it.
    pub(crate) fn register_planned(&self, planned: &[PlannedObservation]) {
        let mut registry = self.registry.lock().unwrap();
        *registry = Registry::default();
        Self::insert_planned(&mut registry, planned);
    }

    /// Adds a join's observers while retaining existing registrations and source generations.
    pub(crate) fn extend_planned(&self, planned: &[PlannedObservation]) {
        Self::insert_planned(&mut self.registry.lock().unwrap(), planned);
    }

    fn insert_planned(registry: &mut Registry, planned: &[PlannedObservation]) {
        for obs in planned {
            Self::insert_record(
                registry,
                &obs.observer_instance_id,
                ObserverRecord::observing(&obs.observer_link_id, &obs.target()),
            );
        }
    }

    /// Registers ONE `node run` instance's observer slots into the live
    /// registry without disturbing the rest of it. Unlike [`Self::register_planned`]
    /// (which replaces the whole stack at launch), a `node run` adds a single
    /// instance to an already-running stack, so any prior records for this same
    /// observer id (a re-run) are cleared and its new ones merged in.
    ///
    /// The source's core node comes from the request rather than being assumed
    /// to be this daemon's: every message a daemon acts on is self-describing
    /// about placement, so a remote source registers here exactly like a local
    /// one and differs only in where its lifecycle transitions come from.
    ///
    /// Register BEFORE the instance reaches Running: the daemon's
    /// `on_instance_running` hook then finds these records and delivers each
    /// source pin whose source is already live, matching the launcher path.
    pub(crate) fn register_instance(
        &self,
        observer_instance_id: &str,
        observations: &BTreeMap<String, ObservationTargets>,
    ) {
        let mut registry = self.registry.lock().unwrap();
        // A re-run replaces its records rather than accumulating them.
        registry.by_observer.remove(observer_instance_id);
        for (observer_link_id, targets) in observations {
            for target in targets {
                Self::insert_record(
                    &mut registry,
                    observer_instance_id,
                    ObserverRecord::observing(observer_link_id, target),
                );
            }
        }
    }

    /// Replaces the member sets of the named observer slots of one instance, the
    /// way a join grows them and a removal shrinks them, then delivers each
    /// replaced slot whole while the observer is live; an observer that is not
    /// running takes its whole set when it next reaches Running. Slots the map
    /// does not name keep their records, and a slot mapped to an empty set
    /// observes nothing from here on. Source generations are kept, so a member
    /// whose source already ran is stamped with its current incarnation; a
    /// source that is down and no slot observes any more is forgotten.
    ///
    /// Returns one line per slot the observer refused or missed, naming it and
    /// why.
    pub(crate) async fn replace_slots(
        &self,
        observer: &Name,
        slots: &BTreeMap<String, ObservationTargets>,
    ) -> Vec<String> {
        let observer_instance_id = observer.as_str();
        let _guard = self.op_lock.lock().await;
        let live_instances = self.updates.node_stack().live_instance_ids_for_pairing();
        let deliveries = {
            let mut registry = self.registry.lock().unwrap();
            let records = registry
                .by_observer
                .entry(observer_instance_id.to_string())
                .or_default();
            let (dropped, kept): (Vec<ObserverRecord>, Vec<ObserverRecord>) = records
                .drain(..)
                .partition(|record| slots.contains_key(&record.observer_link_id));
            *records = kept;
            for (observer_link_id, targets) in slots {
                records.extend(
                    targets
                        .iter()
                        .map(|target| ObserverRecord::observing(observer_link_id, target)),
                );
            }
            for record in &dropped {
                self.forget_unneeded_generation_locked(
                    &mut registry,
                    &record.source(),
                    &live_instances,
                );
            }
            // The records are the observer's next convergence, so they stand
            // whether or not it is running to take this delivery.
            if !live_instances.contains(observer_instance_id) {
                return slots
                    .keys()
                    .map(|observer_link_id| {
                        format!(
                            "`{observer_instance_id}.links.{observer_link_id}`: the instance is \
                             not running"
                        )
                    })
                    .collect();
            }
            let replaced = slots
                .keys()
                .map(|observer_link_id| SlotKey {
                    observer_instance_id: observer_instance_id.to_string(),
                    observer_link_id: observer_link_id.clone(),
                })
                .collect();
            self.assemble_deliveries(&registry, replaced, &live_instances, None)
        };
        self.deliver_many(deliveries)
            .await
            .into_iter()
            .map(|(slot, reason)| {
                format!(
                    "`{}.links.{}`: {reason}",
                    slot.observer_instance_id, slot.observer_link_id
                )
            })
            .collect()
    }

    /// Inserts one resolved observer record. Shared by
    /// [`Self::register_planned`] and [`Self::register_instance`].
    fn insert_record(registry: &mut Registry, observer_instance_id: &str, record: ObserverRecord) {
        registry
            .by_observer
            .entry(observer_instance_id.to_string())
            .or_default()
            .push(record);
    }

    /// The boot seed for one spawning observer instance: each planned slot's
    /// complete member set, stamped through the same [`Self::stamp_source`]
    /// rule as a live update. Rides the instance's boot config, so the node's
    /// `sources()` answers the plan's membership from its first instruction
    /// (setup included) instead of waiting for the on-Running delivery, which
    /// then normally repeats this state and replaces it without redeclaring
    /// anything. A source that has not run yet seeds `live: false` at
    /// generation 0: membership is launch-time configuration, liveness is not.
    ///
    /// The on-Running delivery is best-effort; if it is lost, the node keeps
    /// this seed until the next lifecycle event re-delivers. Messages still
    /// flow either way (subscriptions key on the wire address; the generation
    /// only keys redeclares), so a lost delivery costs staleness-filter
    /// precision across a concurrent source restart, not data.
    pub(crate) fn seed_for_spawn(
        &self,
        observations: &BTreeMap<String, ObservationTargets>,
    ) -> config::runtime::ObservationSeeds {
        // A non-observer spawn has nothing to stamp, and the live-instance scan
        // below is not free. Owned here rather than at the call site so every
        // caller gets the cheap path without knowing this.
        if observations.is_empty() {
            return config::runtime::ObservationSeeds::new();
        }
        let live_instances = self.updates.node_stack().live_instance_ids_for_pairing();
        let registry = self.registry.lock().unwrap();
        observations
            .iter()
            .map(|(link_id, targets)| {
                let members = targets
                    .into_iter()
                    .map(|target| {
                        let source = SourceKey::from_producer(&target.source);
                        let (source_generation, source_live) =
                            self.stamp_source(&registry, &source, &live_instances, None);
                        config::runtime::ObservationSeedMember {
                            source: target.source.clone(),
                            source_link_id: target.source_link_id.clone(),
                            peer: target.peer.clone(),
                            source_generation,
                            source_live,
                        }
                    })
                    .collect();
                (link_id.clone(), members)
            })
            .collect()
    }

    /// An instance reached Running. If it is a source, its incarnation
    /// generation advances and every slot observing it is re-delivered whole.
    /// If it is itself an observer, every slot it declares is delivered, so it
    /// learns its member set even while some members are still down. Both can
    /// hold for one instance.
    pub(crate) async fn on_instance_running(&self, instance_id: &str) {
        let source = SourceKey::new(self.updates.core_node_name(), instance_id);
        self.source_reached_running(&source, Some(instance_id))
            .await;
    }

    /// A source on ANOTHER daemon reached Running, as reported by that daemon.
    ///
    /// An observing daemon cannot see a remote source's lifecycle: the
    /// incarnation counter is what makes an observer drop and redeclare its
    /// subscription across a source restart, and locally it only advances from
    /// local lifecycle events. Feeding the notification into the same fan-out
    /// is what makes a remote restart indistinguishable from a local one to
    /// the observer node.
    ///
    /// Idempotent in the sense that matters: a duplicate notification advances
    /// the generation again and redelivers, which the observer treats as a
    /// newer absolute state and converges on.
    pub(crate) async fn remote_source_reached_running(&self, core_node: &str, instance_id: &str) {
        self.source_reached_running(&SourceKey::new(core_node, instance_id), None)
            .await;
    }

    /// A source on another daemon stopped or died. Its observers are told the
    /// source went down; the generation is retained so a later restart is a
    /// strictly newer incarnation, exactly as for a local source.
    pub(crate) async fn remote_source_stopped(&self, core_node: &str, instance_id: &str) {
        let _guard = self.op_lock.lock().await;
        self.mark_source_down(&SourceKey::new(core_node, instance_id))
            .await;
    }

    /// Shared body of the local and remote "source reached Running" paths.
    ///
    /// `local_observer_instance` is `Some` only for a local instance, which may
    /// ALSO be an observer whose own sources are already live. A remote source
    /// is never an observer on this daemon, so that half is skipped.
    async fn source_reached_running(
        &self,
        source: &SourceKey,
        local_observer_instance: Option<&str>,
    ) {
        let _guard = self.op_lock.lock().await;

        // As a source: every time an instance reaches Running is a new
        // incarnation, so advance its generation unconditionally, the documented
        // "incarnation counter" semantics. Bumping even when no observer is
        // registered yet is what lets a source that started BEFORE its observer
        // (the `node run` ordering, where the source is an already-live instance
        // and the observer registers itself later) still hand that observer a
        // generation >= 1, distinct from the boot sentinel 0, when the observer
        // comes up and reads it. Under `stack launch` observers are registered
        // first; bumping unconditionally makes the two orderings deliver
        // identically.
        let is_local_source = source.core_node == self.updates.core_node_name();
        let live_instances = self.updates.node_stack().live_instance_ids_for_pairing();
        let deliveries = {
            let mut registry = self.registry.lock().unwrap();
            registry.last_generation += 1;
            let generation = registry.last_generation;
            registry
                .source_generation
                .insert(source.clone(), generation);
            // A remote source has no local authority to ask, so its report of
            // reaching Running IS the record that it is up.
            if !is_local_source {
                registry.remote_live.insert(source.clone());
            }

            // Every slot observing this source, plus (when this instance is
            // itself an observer) every slot it declares, so it learns its whole
            // member set on the way up.
            let mut slots = Self::slots_observing(&registry, source);
            slots.extend(
                local_observer_instance
                    .into_iter()
                    .flat_map(|instance_id| Self::slots_of_observer(&registry, instance_id)),
            );

            self.assemble_deliveries(
                &registry,
                slots,
                &live_instances,
                Some(LivenessVerdict { source, live: true }),
            )
        };
        self.deliver_many(deliveries.into_iter().filter(|delivery| {
            // The instance this hook fires for is up by definition: it committed
            // to Running, which is why we are here. Reading its liveness off the
            // stack instead would make its own slots' delivery depend on when
            // the stack's live set happens to catch up.
            local_observer_instance == Some(delivery.slot.observer_instance_id.as_str())
                || live_instances.contains(&delivery.slot.observer_instance_id)
        }))
        .await;
    }

    /// One source's `(generation, liveness)` stamp. The single stamping rule
    /// for live deliveries and spawn seeds, so the two cannot drift.
    ///
    /// Generation and liveness come from different authorities (the registry
    /// and the node stack), which can momentarily disagree: a source can
    /// commit to Running before its transition notify records the
    /// incarnation. An unrecorded incarnation therefore stamps down, so the
    /// pair can never claim a live source that has not run; the notify that
    /// records it re-delivers the true state moments later. The mirror-image
    /// window (a restart exposing the previous generation as live) is
    /// likewise transient and healed by the same notify.
    fn stamp_source(
        &self,
        registry: &Registry,
        source: &SourceKey,
        live_local_instances: &HashSet<String>,
        verdict: Option<&LivenessVerdict<'_>>,
    ) -> (u64, bool) {
        let generation = registry.source_generation.get(source).copied().unwrap_or(0);
        let live =
            generation > 0 && self.source_is_live(registry, source, live_local_instances, verdict);
        (generation, live)
    }

    /// Whether a source is currently up, from whichever authority owns it: the
    /// local node stack for a local source, and the last notification its
    /// owning daemon sent for a remote one. `verdict`, when it names this
    /// source, is the triggering event's own answer and wins over both.
    fn source_is_live(
        &self,
        registry: &Registry,
        source: &SourceKey,
        live_local_instances: &HashSet<String>,
        verdict: Option<&LivenessVerdict<'_>>,
    ) -> bool {
        if let Some(verdict) = verdict
            && verdict.source == source
        {
            return verdict.live;
        }
        if source.core_node == self.updates.core_node_name() {
            return live_local_instances.contains(&source.instance_id);
        }
        registry.remote_live.contains(source)
    }

    /// Takes the observations of `instance_id`, slot by slot, out of the
    /// registry as the instance ends, returning them for its next process.
    /// Only a local instance can be an observer here. Synchronous, so a
    /// slot's state flip can take them under its own lock.
    pub(crate) fn take_observations(
        &self,
        instance_id: &str,
    ) -> BTreeMap<String, ObservationTargets> {
        let removed = self
            .registry
            .lock()
            .unwrap()
            .by_observer
            .remove(instance_id)
            .unwrap_or_default();
        slots_of_records(&removed)
    }

    /// An instance exited, stopped or was removed: every slot observing it is
    /// re-delivered with that member's `source_live` cleared (its pin stays
    /// in the set, at its position). The generation of a source a slot still
    /// observes is retained, so a later restart is a strictly newer
    /// incarnation; one no slot observes is forgotten.
    pub(crate) async fn announce_source_down(&self, instance_id: &str) {
        let _guard = self.op_lock.lock().await;
        let source = SourceKey::new(self.updates.core_node_name(), instance_id);
        self.mark_source_down(&source).await;
    }

    /// Records that a source went down and tells its live observers. Shared by
    /// the local down path and the remote notification. Caller holds
    /// `op_lock`.
    async fn mark_source_down(&self, source: &SourceKey) {
        let live_instances = self.updates.node_stack().live_instance_ids_for_pairing();
        let deliveries = {
            let mut registry = self.registry.lock().unwrap();
            // Assembled before the cleanup below, so the down source's members
            // still carry the generation they last ran under.
            let deliveries = self.assemble_deliveries(
                &registry,
                Self::slots_observing(&registry, source),
                &live_instances,
                Some(LivenessVerdict {
                    source,
                    live: false,
                }),
            );
            // Unconditionally, unlike the generation: whether anything still
            // observes this source has no bearing on whether it is up. A
            // no-op for a local source, which never gets a marker.
            registry.remote_live.remove(source);
            self.forget_unneeded_generation_locked(&mut registry, source, &live_instances);
            deliveries
        };
        self.deliver_many(
            deliveries
                .into_iter()
                .filter(|delivery| live_instances.contains(&delivery.slot.observer_instance_id)),
        )
        .await;
    }

    /// Every slot with a member observing `source`.
    ///
    /// One function for the up and down paths because they must reach exactly
    /// the same slots: a "went down" addressed to fewer slots than the matching
    /// "came up" leaves the difference permanently stale.
    ///
    /// A set, not a list: one slot may observe a source through several of the
    /// source's own participant slots, and it is still one delivery. Collecting
    /// into a `BTreeSet` is what makes that true here and at every caller, so
    /// unioning two of these needs no second deduplication.
    fn slots_observing(registry: &Registry, source: &SourceKey) -> BTreeSet<SlotKey> {
        registry
            .by_observer
            .iter()
            .flat_map(|(observer_id, records)| {
                records
                    .iter()
                    .filter(|record| record.observes(source))
                    .map(move |record| SlotKey {
                        observer_instance_id: observer_id.clone(),
                        observer_link_id: record.observer_link_id.clone(),
                    })
            })
            .collect()
    }

    /// Every slot one observer instance declares a member for.
    fn slots_of_observer(registry: &Registry, observer_instance_id: &str) -> BTreeSet<SlotKey> {
        registry
            .by_observer
            .get(observer_instance_id)
            .into_iter()
            .flatten()
            .map(|record| SlotKey {
                observer_instance_id: observer_instance_id.to_string(),
                observer_link_id: record.observer_link_id.clone(),
            })
            .collect()
    }

    /// Materializes each slot's complete ordered member set, stamping every
    /// member with its own current generation and liveness. Registry order is
    /// plan order, so the set the node receives is the set the deployment
    /// wrote.
    fn assemble_deliveries(
        &self,
        registry: &Registry,
        slots: BTreeSet<SlotKey>,
        live_local_instances: &HashSet<String>,
        verdict: Option<LivenessVerdict<'_>>,
    ) -> Vec<Delivery> {
        slots
            .into_iter()
            .map(|slot| {
                let members = registry
                    .by_observer
                    .get(&slot.observer_instance_id)
                    .into_iter()
                    .flatten()
                    .filter(|record| record.observer_link_id == slot.observer_link_id)
                    .map(|record| {
                        let source = record.source();
                        let (source_generation, source_live) = self.stamp_source(
                            registry,
                            &source,
                            live_local_instances,
                            verdict.as_ref(),
                        );
                        ObservedMemberState {
                            source_generation,
                            source_live,
                            source: record.pin.clone(),
                        }
                    })
                    .collect();
                Delivery { slot, members }
            })
            .collect()
    }

    /// Forgets the generation of `source` once no observer records it and
    /// the source is down. A generation is kept while the source is up, so
    /// an observer whose records wait on its slot for its restart is stamped
    /// with the incarnation of a source that stayed up; forgetting the rest
    /// bounds the registry on churny daemons.
    fn forget_unneeded_generation_locked(
        &self,
        registry: &mut Registry,
        source: &SourceKey,
        live_local_instances: &HashSet<String>,
    ) {
        let still_observed = registry
            .by_observer
            .values()
            .flatten()
            .any(|record| record.observes(source));
        if !still_observed && !self.source_is_live(registry, source, live_local_instances, None) {
            registry.source_generation.remove(source);
        }
    }

    /// Delivers independent absolute-state updates concurrently, returning each
    /// slot it could not reach with the reason, every one of them logged too.
    /// Entity labels are resolved once per observer, even when it owns several
    /// slots.
    async fn deliver_many(
        &self,
        deliveries: impl IntoIterator<Item = Delivery>,
    ) -> Vec<(SlotKey, String)> {
        let mut by_observer: BTreeMap<String, Vec<Delivery>> = BTreeMap::new();
        for delivery in deliveries {
            by_observer
                .entry(delivery.slot.observer_instance_id.clone())
                .or_default()
                .push(delivery);
        }

        let mut resolved = Vec::new();
        let mut failed = Vec::new();
        for (observer_id, deliveries) in by_observer {
            match self.updates.resolve_target(&observer_id) {
                Ok(target) => resolved.push((target, deliveries)),
                Err(reason) => {
                    for delivery in deliveries {
                        Self::warn_delivery_failure(&delivery, &reason);
                        failed.push((delivery.slot, reason.clone()));
                    }
                }
            }
        }

        let futures = resolved.iter().flat_map(|(target, deliveries)| {
            deliveries
                .iter()
                .map(move |delivery| self.deliver(target, delivery))
        });
        failed.extend(join_all(futures).await.into_iter().flatten());
        failed
    }

    /// One `observation_update` service call carrying the absolute state of one
    /// observer slot: its complete ordered member set. A stale reply is success
    /// (a newer absolute state already landed); any other failure is logged and
    /// returned with the slot.
    async fn deliver(
        &self,
        target: &SlotUpdateTarget,
        delivery: &Delivery,
    ) -> Option<(SlotKey, String)> {
        let reason = self.send_observation_update(target, delivery).await.err()?;
        Self::warn_delivery_failure(delivery, &reason);
        Some((delivery.slot.clone(), reason))
    }

    fn warn_delivery_failure(delivery: &Delivery, reason: &str) {
        warn!(
            "Best-effort observation delivery to '{}' slot `{}` ({} member(s)) failed: {reason}",
            delivery.slot.observer_instance_id,
            delivery.slot.observer_link_id,
            delivery.members.len(),
        );
    }

    async fn send_observation_update(
        &self,
        target: &SlotUpdateTarget,
        delivery: &Delivery,
    ) -> Result<(), String> {
        let request = ObservationUpdateRequest {
            link_id: delivery.slot.observer_link_id.clone(),
            sequence: self.updates.next_sequence(),
            members: delivery.members.clone(),
        };
        let payload = request.encode().map_err(|e| e.to_string())?;

        self.updates
            .send_to(
                target,
                OBSERVATION_UPDATE_SERVICE,
                payload,
                self.updates.node_stack().reply_bounds().observation_update,
                "observation_update rejected",
            )
            .await
            .map(|_delivery| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pmi::{Messenger, MessengerAdapter, MockAdapter};

    /// Minimal root manifest for a stack whose root instance doubles as the
    /// observed source.
    const ROOT_CONFIG: &str = r#"{
        peppy_schema: "node/v1",
        manifest: { name: "core_a", tag: "v1", description: ["A test node."] },
        interfaces: {},
        execution: {
            language: "rust",
            parameters: {},
            build_cmd: ["true"],
            run_cmd: ["true"],
        },
    }"#;

    const SOURCE_INSTANCE: &str = "arm_1";
    const OBSERVER_INSTANCE: &str = "obs_1";

    /// A coordinator over a stack whose root instance is `arm_1`, Running
    /// from construction, with `obs_1` registered to observe it. The stack
    /// (liveness authority) reports the source live the whole time, while
    /// the incarnation counter starts unrecorded: exactly the two-authority
    /// disagreement `stamp_source` must never surface as a torn stamp.
    fn coordinator_observing_the_root(temp_dir: &tempfile::TempDir) -> ObservationCoordinator {
        let root_config = config::node::NodeConfigParser::from_content(ROOT_CONFIG)
            .expect("test root config parses");
        let stack = Arc::new(NodeStack::new(
            root_config,
            Some(Name::new(SOURCE_INSTANCE).expect("valid test instance id")),
            temp_dir.path(),
        ));
        let messenger = MessengerHandle::from_shared(Arc::new(tokio::sync::Mutex::new(
            Messenger::new(MessengerAdapter::Mock(MockAdapter::default())),
        )));
        let coordinator = ObservationCoordinator::new(stack, messenger, "core_a", "core_root_inst");
        coordinator.register_instance(OBSERVER_INSTANCE, &planned_observations());
        coordinator
    }

    fn planned_observations() -> BTreeMap<String, ObservationTargets> {
        ObservationTargets::slots_from_plan(
            [(
                "sole_arm".to_string(),
                vec![ObservationTarget {
                    source: ProducerRef::new("core_a", SOURCE_INSTANCE),
                    source_link_id: "controller".to_string(),
                    peer: None,
                }],
            )]
            .into_iter()
            .collect(),
        )
    }

    #[tokio::test]
    async fn joining_preserves_existing_observers_and_source_generations() {
        let directory = tempfile::tempdir().unwrap();
        let coordinator = coordinator_observing_the_root(&directory);
        coordinator.on_instance_running(SOURCE_INSTANCE).await;
        let source = SourceKey::new("core_a", SOURCE_INSTANCE);
        let joined = PlannedObservation {
            observer_instance_id: "bravo_panel_inst".into(),
            observer_link_id: "arm".into(),
            pairing_name: "joint_link".into(),
            pairing_tag: "v1".into(),
            observed_role: "follower".into(),
            source: ProducerRef::new("core_a", SOURCE_INSTANCE),
            source_link_id: "controller".into(),
            peer: None,
        };
        for additions in [vec![joined], Vec::new()] {
            coordinator.extend_planned(&additions);
            let registry = coordinator.registry.lock().unwrap();
            assert_eq!(registry.by_observer.len(), 2);
            assert_eq!(
                ObservationCoordinator::slots_observing(&registry, &source).len(),
                2
            );
        }
        let seeds = coordinator.seed_for_spawn(&planned_observations());
        assert_eq!(seeds["sole_arm"][0].source_generation, 1);

        coordinator.take_observations("bravo_panel_inst");
        coordinator.announce_source_down("bravo_panel_inst").await;
        let registry = coordinator.registry.lock().unwrap();
        assert!(registry.by_observer.contains_key(OBSERVER_INSTANCE));
        assert!(!registry.by_observer.contains_key("bravo_panel_inst"));
    }

    #[tokio::test]
    async fn a_launch_replaces_the_observer_registry() {
        let directory = tempfile::tempdir().unwrap();
        let coordinator = coordinator_observing_the_root(&directory);
        coordinator.register_planned(&[]);
        assert!(coordinator.registry.lock().unwrap().by_observer.is_empty());
    }

    /// A join grows a slot and a removal shrinks it: each replacement leaves
    /// the slot holding exactly its set, in the order given, and never touches
    /// a slot it does not name.
    #[tokio::test]
    async fn replacing_a_slot_follows_the_new_set_and_keeps_other_slots() {
        let directory = tempfile::tempdir().unwrap();
        let coordinator = coordinator_observing_the_root(&directory);
        let target = |instance: &str| ObservationTarget {
            source: ProducerRef::new("core_a", instance),
            source_link_id: "controller".into(),
            peer: None,
        };
        let members_of = |slot: &str| -> Vec<String> {
            coordinator.registry.lock().unwrap().by_observer[OBSERVER_INSTANCE]
                .iter()
                .filter(|record| record.observer_link_id == slot)
                .map(|record| record.pin.producer.instance_id.clone())
                .collect()
        };
        let observer = Name::new(OBSERVER_INSTANCE).unwrap();
        let replace = |members: Vec<ObservationTarget>| {
            BTreeMap::from([(
                "fleet".to_string(),
                ObservationTargets::new("fleet", members).expect("distinct members"),
            )])
        };

        coordinator
            .replace_slots(
                &observer,
                &replace(vec![target("alpha_arm"), target("bravo_arm")]),
            )
            .await;
        assert_eq!(members_of("fleet"), ["alpha_arm", "bravo_arm"]);

        coordinator
            .replace_slots(&observer, &replace(vec![target("bravo_arm")]))
            .await;
        assert_eq!(members_of("fleet"), ["bravo_arm"]);

        coordinator
            .replace_slots(&observer, &replace(Vec::new()))
            .await;
        assert!(members_of("fleet").is_empty());
        assert_eq!(
            members_of("sole_arm"),
            [SOURCE_INSTANCE],
            "a slot the replacement does not name keeps its records"
        );
    }

    /// A member a join adds is stamped like one the launch wrote: with the
    /// incarnation its source reached before the join and live while it runs,
    /// then not live, at its position, once the source stops, and with a newer
    /// incarnation when the source runs again.
    #[tokio::test]
    async fn a_joined_member_follows_its_sources_incarnation_and_liveness() {
        let directory = tempfile::tempdir().unwrap();
        let coordinator = coordinator_observing_the_root(&directory);
        let joined = ProducerRef::new("core_b", "alpha_arm");
        coordinator
            .remote_source_reached_running(&joined.core_node, &joined.instance_id)
            .await;
        coordinator
            .replace_slots(
                &Name::new(OBSERVER_INSTANCE).unwrap(),
                &BTreeMap::from([(
                    "fleet".to_string(),
                    ObservationTargets::new(
                        "fleet",
                        vec![ObservationTarget {
                            source: joined.clone(),
                            source_link_id: "controller".into(),
                            peer: None,
                        }],
                    )
                    .expect("one member is distinct"),
                )]),
            )
            .await;
        let stamped = || -> Vec<(String, u64, bool)> {
            let registry = coordinator.registry.lock().unwrap();
            let [delivery]: [Delivery; 1] = coordinator
                .assemble_deliveries(
                    &registry,
                    BTreeSet::from([SlotKey {
                        observer_instance_id: OBSERVER_INSTANCE.into(),
                        observer_link_id: "fleet".into(),
                    }]),
                    &HashSet::new(),
                    None,
                )
                .try_into()
                .expect("one slot assembles one delivery");
            delivery
                .members
                .iter()
                .map(|member| {
                    (
                        member.source.producer.instance_id.clone(),
                        member.source_generation,
                        member.source_live,
                    )
                })
                .collect()
        };

        assert_eq!(stamped(), [("alpha_arm".to_string(), 1, true)]);
        coordinator
            .remote_source_stopped(&joined.core_node, &joined.instance_id)
            .await;
        assert_eq!(stamped(), [("alpha_arm".to_string(), 1, false)]);
        coordinator
            .remote_source_reached_running(&joined.core_node, &joined.instance_id)
            .await;
        assert_eq!(stamped(), [("alpha_arm".to_string(), 2, true)]);
    }

    /// A source a removal took out of every slot keeps its generation while it
    /// is up and is forgotten once it is down; brought back by a join under
    /// the same instance id, it carries a generation strictly newer than the
    /// one it held before, so the observer tells the two incarnations apart.
    #[tokio::test]
    async fn a_source_rejoining_under_its_old_id_is_a_newer_incarnation() {
        let directory = tempfile::tempdir().unwrap();
        let coordinator = coordinator_observing_the_root(&directory);
        let joined = ProducerRef::new("core_b", "alpha_arm");
        let observer = Name::new(OBSERVER_INSTANCE).unwrap();
        let fleet = |members: Vec<ObservationTarget>| {
            BTreeMap::from([(
                "fleet".to_string(),
                ObservationTargets::new("fleet", members).expect("distinct members"),
            )])
        };
        let member = ObservationTarget {
            source: joined.clone(),
            source_link_id: "controller".into(),
            peer: None,
        };
        let generation = || {
            coordinator
                .registry
                .lock()
                .unwrap()
                .source_generation
                .get(&SourceKey::new(&joined.core_node, &joined.instance_id))
                .copied()
        };

        coordinator
            .remote_source_reached_running(&joined.core_node, &joined.instance_id)
            .await;
        coordinator
            .replace_slots(&observer, &fleet(vec![member.clone()]))
            .await;
        let before = generation().expect("an observed source keeps its generation");
        coordinator
            .replace_slots(&observer, &fleet(Vec::new()))
            .await;
        assert_eq!(
            generation(),
            Some(before),
            "a source that is up keeps its generation"
        );
        coordinator
            .remote_source_stopped(&joined.core_node, &joined.instance_id)
            .await;
        assert_eq!(
            generation(),
            None,
            "a source no slot observes is forgotten once it is down"
        );

        coordinator
            .remote_source_reached_running(&joined.core_node, &joined.instance_id)
            .await;
        coordinator
            .replace_slots(&observer, &fleet(vec![member]))
            .await;
        let after = generation().expect("the rejoined source is observed again");
        assert!(after > before, "{after} must exceed {before}");
    }

    /// An observer's records as its plan names them: one slot per link, its
    /// members in record order, a member recorded twice kept once.
    #[test]
    fn slots_of_records_keep_record_order_and_each_member_once() {
        let target = |instance: &str| ObservationTarget {
            source: ProducerRef::new("core_a", instance),
            source_link_id: "controller".into(),
            peer: None,
        };
        let records = [
            ObserverRecord::observing("fleet", &target("bravo_arm")),
            ObserverRecord::observing("fleet", &target("alpha_arm")),
            ObserverRecord::observing("fleet", &target("bravo_arm")),
        ];
        assert_eq!(
            slots_of_records(&records),
            BTreeMap::from([(
                "fleet".to_string(),
                ObservationTargets::new("fleet", vec![target("bravo_arm"), target("alpha_arm")])
                    .expect("distinct members"),
            )])
        );
    }

    /// An observer whose records wait on its slot for its restart is seeded
    /// with the incarnation of a source that stayed up, after a removal took
    /// that source out of every slot the registry still holds.
    #[tokio::test]
    async fn a_restarting_observer_keeps_the_incarnation_of_a_source_that_stayed_up() {
        let directory = tempfile::tempdir().unwrap();
        let coordinator = coordinator_observing_the_root(&directory);
        let other = Name::new("obs_2").unwrap();
        coordinator.register_instance(other.as_str(), &planned_observations());
        coordinator.on_instance_running(SOURCE_INSTANCE).await;

        let kept = coordinator.take_observations(OBSERVER_INSTANCE);
        assert_eq!(kept, planned_observations());
        coordinator
            .replace_slots(
                &other,
                &BTreeMap::from([(
                    "sole_arm".to_string(),
                    ObservationTargets::new("sole_arm", Vec::new()).expect("an empty set"),
                )]),
            )
            .await;

        let seeds = coordinator.seed_for_spawn(&kept);
        let member = &seeds["sole_arm"][0];
        assert_eq!(
            (member.source_generation, member.source_live),
            (1, true),
            "the source never went down"
        );
    }

    /// The seed-stamping invariants under a concurrent source lifecycle: an
    /// observer spawning while its source restarts in a loop. Generation and
    /// liveness come from different authorities (the registry and the node
    /// stack), so this hammers the window between them and asserts what a
    /// seed is never allowed to say, on every interleaving reached:
    ///
    /// - membership is always exactly the registered plan;
    /// - no member ever claims a live source that has not run
    ///   (`generation == 0 && live`), the invariant `stamp_source` clamps;
    /// - a member's generation never decreases between successive seeds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_source_lifecycle_never_produces_a_torn_seed_stamp() {
        const RESTARTS: u64 = 200;

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let coordinator = Arc::new(coordinator_observing_the_root(&temp_dir));

        let lifecycle = {
            let coordinator = Arc::clone(&coordinator);
            tokio::spawn(async move {
                for _ in 0..RESTARTS {
                    coordinator.on_instance_running(SOURCE_INSTANCE).await;
                    coordinator.take_observations(SOURCE_INSTANCE);
                    coordinator.announce_source_down(SOURCE_INSTANCE).await;
                    tokio::task::yield_now().await;
                }
            })
        };

        // A fixed budget of concurrent spawns rather than a wait-for-the-other
        // loop, so both sides run to completion and every interleaving the
        // scheduler reaches is asserted the same way.
        let observations = planned_observations();
        let mut last_generation = 0u64;
        for _ in 0..RESTARTS {
            let seeds = coordinator.seed_for_spawn(&observations);
            let members = seeds
                .get("sole_arm")
                .expect("the registered slot is always seeded");
            assert_eq!(members.len(), 1, "membership is the plan, always");
            let member = &members[0];
            assert_eq!(member.source.instance_id, SOURCE_INSTANCE);
            assert_eq!(member.source_link_id, "controller");
            assert!(
                !(member.source_generation == 0 && member.source_live),
                "a seed claimed a live source that has not run"
            );
            assert!(
                member.source_generation >= last_generation,
                "a member's generation went backwards: {} -> {}",
                last_generation,
                member.source_generation
            );
            last_generation = member.source_generation;
            tokio::task::yield_now().await;
        }
        lifecycle.await.expect("lifecycle task");

        // Quiesced: the counter recorded every Running transition, and the
        // registrations survived the churn.
        let final_seed = coordinator.seed_for_spawn(&observations);
        assert_eq!(final_seed.get("sole_arm").expect("slot seeded").len(), 1);
        assert_eq!(
            final_seed.get("sole_arm").expect("slot seeded")[0].source_generation,
            RESTARTS,
            "every Running transition advances the incarnation exactly once"
        );
    }
}
