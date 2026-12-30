//! The record of links, offers and turns that the daemon of a device keeps for
//! the endpoints of its instances. It decides and records in one step, holds no
//! clock and does no I/O; [`super::authority::WriteAuthority`] drives it and
//! talks to the devices and the consumers.

use config::node::WriteAccess;
use config::runtime::{EndpointMember, EndpointRef, Name};
use config::write_access::{
    ConsumerRef, ContractEndpoint, EndpointState, LinkAccess, ProcessId, Standing, TurnId,
    WriteTurn, WriterRef,
};
use core_node_api::encoding::{EndpointOfferRequest, OfferedSlot, WriteAcquireResponse};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU32, Ordering};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Link {
    pub(super) consumer: ConsumerRef,
    pub(super) access: LinkAccess,
}

#[derive(Debug)]
struct Held {
    turn: WriteTurn,
    /// The attempt that acquired the turn; `None` for a turn that came with
    /// its link.
    attempt: Option<u64>,
}

/// The attempts of one writer process on one endpoint.
#[derive(Debug, Default)]
struct Attempts {
    /// The highest attempt the writer released. An acquire at or below it
    /// grants nothing, however late it arrives.
    released: u64,
    last: Option<(u64, WriteAcquireResponse)>,
}

#[derive(Debug, Default)]
struct Endpoint {
    sequence: u64,
    /// The sequence that the last start or end of an offer gave.
    renewed_at: u64,
    /// In the order they were made.
    links: Vec<Link>,
    held: Option<Held>,
    attempts: HashMap<WriterRef, Attempts>,
}

impl Endpoint {
    fn end_turn_if(&mut self, ends: impl FnOnce(&Held) -> bool) -> bool {
        self.held.take_if(|held| ends(held)).is_some()
    }

    fn link_of(&self, consumer: &ConsumerRef) -> Option<&Link> {
        self.links.iter().find(|link| link.consumer == *consumer)
    }

    /// Whether a consumer that runs on none of the `lost` machines is linked.
    fn is_linked(&self, lost: &BTreeSet<String>) -> bool {
        self.links
            .iter()
            .any(|link| !lost.contains(&link.consumer.instance.core_node))
    }
}

/// The endpoints that one instance offers for one robot copy, or for none, at
/// its slots that offer several.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointGroupOffer {
    /// Which group of the process this is, counted from 1.
    pub id: u64,
    pub copy: Option<Name>,
    pub slots: BTreeMap<Name, BTreeSet<Name>>,
}

impl From<EndpointOfferRequest> for EndpointGroupOffer {
    fn from(request: EndpointOfferRequest) -> Self {
        Self {
            id: request.group,
            copy: request.copy,
            slots: request
                .slots
                .into_iter()
                .map(|OfferedSlot { slot, parts }| (slot, parts.into_iter().collect()))
                .collect(),
        }
    }
}

type GroupKey = (String, Option<Name>);

/// The endpoints of one daemon.
#[derive(Debug)]
pub(super) struct WriteBook {
    epoch: WriteEpoch,
    last_turn: u32,
    /// Counts the changes of every endpoint together.
    last_sequence: u64,
    endpoints: BTreeMap<ContractEndpoint, Endpoint>,
    /// The instances whose process runs, which offer each of their slots of one
    /// endpoint.
    running: BTreeSet<String>,
    offers: BTreeMap<GroupKey, EndpointGroupOffer>,
    /// The machines whose daemon cannot be reached.
    lost: BTreeSet<String>,
}

impl WriteBook {
    pub(super) fn new(epoch: WriteEpoch) -> Self {
        Self {
            epoch,
            last_turn: 0,
            last_sequence: 0,
            endpoints: BTreeMap::new(),
            running: BTreeSet::new(),
            offers: BTreeMap::new(),
            lost: BTreeSet::new(),
        }
    }

    fn get(&self, endpoint: &ContractEndpoint) -> Option<&Endpoint> {
        self.endpoints.get(endpoint)
    }

    /// Changes the record of `endpoint`, and gives its state the next sequence
    /// when the change shows in it.
    fn update<R>(
        &mut self,
        endpoint: &ContractEndpoint,
        change: impl FnOnce(&mut Endpoint) -> R,
    ) -> R {
        let shown = |entry: &Endpoint, lost: &BTreeSet<String>| {
            (
                entry.held.as_ref().map(|held| held.turn.id),
                entry.is_linked(lost),
            )
        };
        let entry = self.endpoints.entry(endpoint.clone()).or_default();
        let before = shown(entry, &self.lost);
        let answer = change(entry);
        if shown(entry, &self.lost) != before {
            self.last_sequence += 1;
            entry.sequence = self.last_sequence;
        }
        answer
    }

    /// The device of `endpoint` started or ended a lifetime of it: a turn of
    /// the lifetime before is over.
    fn renew(&mut self, endpoint: &ContractEndpoint) {
        let entry = self.endpoints.entry(endpoint.clone()).or_default();
        entry.held = None;
        self.last_sequence += 1;
        entry.sequence = self.last_sequence;
        entry.renewed_at = self.last_sequence;
    }

    pub(super) fn state(&self, endpoint: &ContractEndpoint) -> EndpointState {
        let entry = self.get(endpoint);
        EndpointState {
            epoch: self.epoch.base(),
            sequence: entry.map_or(0, |entry| entry.sequence),
            group: self.offer_of(endpoint).map_or(0, |offer| offer.id),
            standing: self.standing(endpoint),
            linked: entry.is_some_and(|entry| entry.is_linked(&self.lost)),
            turn: entry
                .and_then(|entry| entry.held.as_ref())
                .map(|held| held.turn.clone()),
        }
    }

    /// The named endpoints that `instance_id` offers, sorted.
    pub(super) fn offered_members_of(&self, instance_id: &str) -> Vec<EndpointRef> {
        let mut offered: Vec<EndpointRef> = self
            .offers
            .iter()
            .filter(|((device, _), _)| device == instance_id)
            .flat_map(|(_, offer)| {
                offer.slots.iter().flat_map(|(slot, parts)| {
                    parts.iter().map(|part| {
                        let member = EndpointMember::new(offer.copy.clone(), part.clone());
                        EndpointRef::of_member(slot.clone(), member)
                    })
                })
            })
            .collect();
        offered.sort();
        offered
    }

    /// The offered group that a member endpoint belongs to.
    fn offer_of(&self, endpoint: &ContractEndpoint) -> Option<&EndpointGroupOffer> {
        let member = endpoint.name().member()?;
        self.offers.get(&(
            endpoint.device().instance_id.clone(),
            member.copy().cloned(),
        ))
    }

    pub(super) fn standing(&self, endpoint: &ContractEndpoint) -> Standing {
        let name = endpoint.name();
        let Some(member) = name.member() else {
            return if self.running.contains(&endpoint.device().instance_id) {
                Standing::Offered
            } else {
                Standing::Waiting
            };
        };
        let Some(offer) = self.offer_of(endpoint) else {
            return Standing::Waiting;
        };
        match offer.slots.get(name.slot()) {
            Some(parts) if parts.contains(member.part()) => Standing::Offered,
            parts => Standing::Missing {
                offered: parts.into_iter().flatten().cloned().collect(),
            },
        }
    }

    pub(super) fn is_offered(&self, endpoint: &ContractEndpoint) -> bool {
        self.standing(endpoint) == Standing::Offered
    }

    /// Which offer of an endpoint stands now: each later withdrawal and offer
    /// changes it. `None` while the device offers none.
    pub(super) fn offered_at(&mut self, endpoint: &ContractEndpoint) -> Option<u64> {
        // Only an endpoint on record is renewed with an offer.
        let renewed_at = self
            .endpoints
            .entry(endpoint.clone())
            .or_default()
            .renewed_at;
        self.is_offered(endpoint).then_some(renewed_at)
    }

    fn endpoints(&self) -> Vec<ContractEndpoint> {
        self.endpoints.keys().cloned().collect()
    }

    pub(super) fn endpoints_of(&self, instance_id: &str) -> Vec<ContractEndpoint> {
        self.endpoints_where(|endpoint| endpoint.device().instance_id == instance_id)
    }

    fn endpoints_where(&self, wanted: impl Fn(&ContractEndpoint) -> bool) -> Vec<ContractEndpoint> {
        self.endpoints
            .keys()
            .filter(|endpoint| wanted(endpoint))
            .cloned()
            .collect()
    }

    /// Every link of a consumer that runs on `core_node`.
    pub(super) fn links_from(&self, core_node: &str) -> Vec<(ContractEndpoint, ConsumerRef)> {
        self.endpoints
            .iter()
            .flat_map(|(endpoint, entry)| {
                entry
                    .links
                    .iter()
                    .filter(|link| link.consumer.instance.core_node == core_node)
                    .map(|link| (endpoint.clone(), link.consumer.clone()))
            })
            .collect()
    }

    pub(super) fn links(&self, endpoint: &ContractEndpoint) -> Vec<Link> {
        self.get(endpoint)
            .map_or_default(|entry| entry.links.clone())
    }

    pub(super) fn has_link(&self, endpoint: &ContractEndpoint, consumer: &ConsumerRef) -> bool {
        self.get(endpoint)
            .is_some_and(|entry| entry.link_of(consumer).is_some())
    }

    pub(super) fn is_reader(&self, endpoint: &ContractEndpoint, consumer: &ConsumerRef) -> bool {
        self.get(endpoint)
            .and_then(|entry| entry.link_of(consumer))
            .is_some_and(|link| link.access == LinkAccess::Read)
    }

    pub(super) fn has_writer(&self, endpoint: &ContractEndpoint) -> bool {
        self.get(endpoint).is_some_and(|entry| {
            entry
                .links
                .iter()
                .any(|link| link.access != LinkAccess::Read)
        })
    }

    /// The link of another slot that excludes a link of `consumer` with
    /// `access`.
    pub(super) fn blocker(
        &self,
        endpoint: &ContractEndpoint,
        consumer: &ConsumerRef,
        access: LinkAccess,
    ) -> Option<Link> {
        self.get(endpoint)?
            .links
            .iter()
            .find(|link| !link.consumer.is_same_slot(consumer) && link.access.excludes(access))
            .cloned()
    }

    /// The writer that holds the endpoint and is not `writer`.
    pub(super) fn holder_other_than(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
    ) -> Option<WriterRef> {
        self.get(endpoint)?
            .held
            .as_ref()
            .map(|held| &held.turn.writer)
            .filter(|holder| *holder != writer)
            .cloned()
    }

    /// Records the link of `consumer`, which takes the place of the link that
    /// an earlier process of the same slot left and ends the turn of that
    /// process. The caller has checked [`Self::blocker`].
    pub(super) fn link(
        &mut self,
        endpoint: &ContractEndpoint,
        consumer: &ConsumerRef,
        access: LinkAccess,
    ) {
        let is_earlier =
            |other: &ConsumerRef| other.is_same_slot(consumer) && other.process != consumer.process;
        self.update(endpoint, |entry| {
            entry.end_turn_if(|held| is_earlier(&held.turn.writer));
            entry.attempts.retain(|other, _| !is_earlier(other));
            entry
                .links
                .retain(|link| !link.consumer.is_same_slot(consumer));
            entry.links.push(Link {
                consumer: consumer.clone(),
                access,
            });
        });
    }

    /// Records the link as [`Self::link`] does, when the offer `offered_at`
    /// still stands, or still none does. Answers whether that is so.
    pub(super) fn link_at(
        &mut self,
        endpoint: &ContractEndpoint,
        consumer: &ConsumerRef,
        access: LinkAccess,
        offered_at: Option<u64>,
    ) -> bool {
        let is_as_it_was = self.offered_at(endpoint) == offered_at;
        if is_as_it_was {
            self.link(endpoint, consumer, access);
        }
        is_as_it_was
    }

    /// Removes the link of `consumer` and ends its turn. Answers whether it
    /// held the endpoint. The attempts of the process stay recorded, so that an
    /// acquire it sent before cannot arrive late and grant.
    pub(super) fn unlink(&mut self, endpoint: &ContractEndpoint, consumer: &ConsumerRef) -> bool {
        self.update(endpoint, |entry| {
            entry.links.retain(|link| link.consumer != *consumer);
            entry.end_turn_if(|held| held.turn.writer == *consumer)
        })
    }

    /// The answer to `attempt` that is known without a grant: the one an
    /// earlier request of the attempt got, or a refusal of an attempt that the
    /// writer has let go of or passed, or whose turn ended.
    pub(super) fn answered(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        attempt: u64,
    ) -> Option<WriteAcquireResponse> {
        let entry = self.get(endpoint)?;
        let attempts = entry.attempts.get(writer)?;
        if attempt <= attempts.released {
            return Some(WriteAcquireResponse::Refused(format!(
                "attempt {attempt} was released before it was answered"
            )));
        }
        match &attempts.last {
            Some((last, WriteAcquireResponse::Granted(granted)))
                if *last == attempt
                    && granted.turn_id() != entry.held.as_ref().map(|held| held.turn.id) =>
            {
                Some(turn_ended(attempt))
            }
            Some((last, answer)) if *last == attempt => Some(answer.clone()),
            Some((last, _)) if *last > attempt => Some(WriteAcquireResponse::Refused(format!(
                "attempt {attempt} is older than attempt {last}"
            ))),
            _ => None,
        }
    }

    /// Records `answer` as the answer to `attempt` and returns it. An attempt
    /// that the writer released meanwhile is refused instead.
    pub(super) fn answer(
        &mut self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        attempt: u64,
        answer: WriteAcquireResponse,
    ) -> WriteAcquireResponse {
        if let Some(answered) = self.answered(endpoint, writer, attempt) {
            return answered;
        }
        self.update(endpoint, |entry| {
            let attempts = entry.attempts.entry(writer.clone()).or_default();
            attempts.last = Some((attempt, answer.clone()));
        });
        answer
    }

    fn next_turn(&mut self) -> Result<TurnId, String> {
        self.last_turn = self.last_turn.checked_add(1).ok_or_else(|| {
            "The daemon has used all its turns. Run `peppy service stop` then `peppy service serve`.".to_owned()
        })?;
        Ok(TurnId::new(self.epoch.id(self.last_turn)).expect("turns start at one"))
    }

    /// Gives `writer` a fresh turn, which takes the place of a turn that the
    /// same process still holds. The caller has checked that no other writer
    /// holds the endpoint.
    pub(super) fn grant(
        &mut self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        access: WriteAccess,
        attempt: Option<u64>,
    ) -> Result<TurnId, String> {
        let id = self.next_turn()?;
        self.update(endpoint, |entry| {
            entry.held = Some(Held {
                turn: WriteTurn {
                    id,
                    writer: writer.clone(),
                    access,
                },
                attempt,
            });
        });
        Ok(id)
    }

    /// Ends the turn `id` alone.
    pub(super) fn end_turn(&mut self, endpoint: &ContractEndpoint, id: TurnId) -> bool {
        self.update(endpoint, |entry| {
            entry.end_turn_if(|held| held.turn.id == id)
        })
    }

    /// Records that `writer` let go of `attempt` and of each attempt before
    /// it, and ends the turn that one of them acquired.
    pub(super) fn release(
        &mut self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        attempt: u64,
    ) -> bool {
        self.update(endpoint, |entry| {
            let attempts = entry.attempts.entry(writer.clone()).or_default();
            attempts.released = attempts.released.max(attempt);
            entry.end_turn_if(|held| {
                held.turn.writer == *writer && held.attempt.is_some_and(|held| held <= attempt)
            })
        })
    }

    /// A process of the device started and offers each of `endpoints`, the ones
    /// of its slots of one endpoint.
    pub(super) fn device_up(&mut self, instance_id: &str, endpoints: &[ContractEndpoint]) {
        self.running.insert(instance_id.to_owned());
        for endpoint in endpoints {
            self.renew(endpoint);
        }
    }

    /// The process of the device ended, and its turns and offers with it. The
    /// links wait for its next start. Answers the endpoints of the instance.
    pub(super) fn device_down(&mut self, instance_id: &str) -> Vec<ContractEndpoint> {
        self.running.remove(instance_id);
        self.offers.retain(|(device, _), _| device != instance_id);
        self.renew_each(self.endpoints_of(instance_id))
    }

    /// `instance_id` offers `offer`, which takes the place of an earlier group
    /// of the same copy. Answers the endpoints of the copy that a link named,
    /// missing ones included: none for a repeat of the offer.
    pub(super) fn offer(
        &mut self,
        instance_id: &str,
        offer: EndpointGroupOffer,
    ) -> Vec<ContractEndpoint> {
        let key = (instance_id.to_owned(), offer.copy.clone());
        if self
            .offers
            .get(&key)
            .is_some_and(|held| held.id == offer.id)
        {
            return Vec::new();
        }
        let endpoints = self.endpoints_of_group(&key);
        self.offers.insert(key, offer);
        self.renew_each(endpoints)
    }

    /// `instance_id` withdraws the group `id` of `copy`. Answers the endpoints
    /// that a link named: none when the group is not the one that is offered.
    pub(super) fn withdraw(
        &mut self,
        instance_id: &str,
        copy: Option<&Name>,
        id: u64,
    ) -> Vec<ContractEndpoint> {
        let key = (instance_id.to_owned(), copy.cloned());
        if self.offers.get(&key).is_none_or(|held| held.id != id) {
            return Vec::new();
        }
        self.offers.remove(&key);
        self.renew_each(self.endpoints_of_group(&key))
    }

    fn endpoints_of_group(&self, (instance_id, copy): &GroupKey) -> Vec<ContractEndpoint> {
        let is_in_group = |name: &EndpointRef| {
            name.member()
                .is_some_and(|member| member.copy() == copy.as_ref())
        };
        self.endpoints_where(|endpoint| {
            endpoint.device().instance_id == *instance_id && is_in_group(endpoint.name())
        })
    }

    fn renew_each(&mut self, endpoints: Vec<ContractEndpoint>) -> Vec<ContractEndpoint> {
        for endpoint in &endpoints {
            self.renew(endpoint);
        }
        endpoints
    }

    /// Records whether the daemon of `core_node` can be reached: the links of
    /// its consumers count only while it can. Answers the endpoints that gained
    /// their first consumer or lost their last one by it.
    pub(super) fn reach(&mut self, core_node: &str, reachable: bool) -> Vec<ContractEndpoint> {
        let was_lost = self.lost.clone();
        let changed = if reachable {
            self.lost.remove(core_node)
        } else {
            self.lost.insert(core_node.to_owned())
        };
        if !changed {
            return Vec::new();
        }
        let mut turned = Vec::new();
        for (endpoint, entry) in &mut self.endpoints {
            if entry.is_linked(&was_lost) != entry.is_linked(&self.lost) {
                self.last_sequence += 1;
                entry.sequence = self.last_sequence;
                turned.push(endpoint.clone());
            }
        }
        turned
    }

    /// Every instance ended, and every link with it. Answers the endpoints.
    pub(super) fn clear(&mut self) -> Vec<ContractEndpoint> {
        self.running.clear();
        self.offers.clear();
        for entry in self.endpoints.values_mut() {
            entry.links.clear();
        }
        self.renew_each(self.endpoints())
    }

    /// Removes every link of the endpoint.
    pub(super) fn unlink_all(&mut self, endpoint: &ContractEndpoint) {
        self.update(endpoint, |entry| {
            entry.links.clear();
            entry.held = None;
        });
    }
}

/// The refusal of an attempt whose turn ended before its writer got it.
pub(super) fn turn_ended(attempt: u64) -> WriteAcquireResponse {
    WriteAcquireResponse::Refused(format!("the turn of attempt {attempt} ended"))
}

/// One daemon start owns the high word of each turn and process ID.
/// The low word counts from one and cannot carry into the next start.
#[derive(Debug, Clone, Copy)]
pub struct WriteEpoch(pub u32);

impl WriteEpoch {
    pub fn base(self) -> u64 {
        u64::from(self.0) << u32::BITS
    }

    fn id(self, count: u32) -> u64 {
        self.base() | u64::from(count)
    }

    pub(super) fn contains(base: u64, turn: TurnId) -> bool {
        (turn.get() & !u64::from(u32::MAX)) == base
    }
}

/// The processes that one daemon starts, each counted once.
#[derive(Debug)]
pub struct ProcessCounter {
    epoch: WriteEpoch,
    last: AtomicU32,
}

impl ProcessCounter {
    pub const fn new(epoch: WriteEpoch) -> Self {
        Self {
            epoch,
            last: AtomicU32::new(0),
        }
    }

    pub fn next(&self) -> Option<ProcessId> {
        let previous = self
            .last
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                count.checked_add(1)
            })
            .ok()?;
        Some(ProcessId(self.epoch.id(previous + 1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_and_process_counters_stop_at_the_end_of_their_range() {
        let epoch = WriteEpoch(u32::MAX);
        let mut book = WriteBook::new(epoch);
        book.last_turn = u32::MAX - 1;
        assert_eq!(book.next_turn().unwrap().get(), u64::MAX);
        book.next_turn().unwrap_err();

        let mut counter = ProcessCounter::new(epoch);
        *counter.last.get_mut() = u32::MAX - 1;
        assert_eq!(counter.next(), Some(ProcessId(u64::MAX)));
        assert_eq!(counter.next(), None);
    }
}
