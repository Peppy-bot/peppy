//! The record of links and turns that the daemon of a device keeps for the
//! endpoints of its instances. It decides and records in one step, holds no
//! clock and does no I/O; [`super::authority::WriteAuthority`] drives it and
//! talks to the devices and the writers.

use config::node::WriteAccess;
use config::write_access::{ProcessId, TurnId, WriteEndpoint, WriteState, WriteTurn, WriterRef};
use core_node_api::encoding::WriteAcquireResponse;
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Link {
    pub(super) writer: WriterRef,
    pub(super) access: WriteAccess,
}

impl Link {
    /// Whether this link and a link of another slot with `access` cannot
    /// exist on one endpoint: an endpoint takes one `while_linked` writer or
    /// any number of `on_demand` writers.
    fn excludes(&self, access: WriteAccess) -> bool {
        self.access == WriteAccess::WhileLinked || access == WriteAccess::WhileLinked
    }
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

#[derive(Debug)]
struct Endpoint {
    sequence: u64,
    device_runs: bool,
    /// In the order they were made.
    links: Vec<Link>,
    held: Option<Held>,
    attempts: HashMap<WriterRef, Attempts>,
}

impl Endpoint {
    fn end_turn_if(&mut self, ends: impl FnOnce(&Held) -> bool) -> bool {
        if !self.held.as_ref().is_some_and(ends) {
            return false;
        }
        self.held = None;
        self.sequence += 1;
        true
    }

    fn link_of(&self, writer: &WriterRef) -> Option<&Link> {
        self.links.iter().find(|link| link.writer == *writer)
    }
}

/// The links and turns of the endpoints of one daemon.
#[derive(Debug)]
pub(super) struct WriteBook {
    epoch: u64,
    last_turn: u64,
    endpoints: BTreeMap<WriteEndpoint, Endpoint>,
}

impl WriteBook {
    /// An empty record of the daemon that started at `epoch`, in milliseconds
    /// since the Unix epoch. The turns count up from it, so a turn of this
    /// daemon is larger than each turn of its earlier starts.
    pub(super) fn new(epoch: u64) -> Self {
        Self {
            epoch,
            last_turn: epoch,
            endpoints: BTreeMap::new(),
        }
    }

    fn entry(&mut self, endpoint: &WriteEndpoint) -> &mut Endpoint {
        self.endpoints
            .entry(endpoint.clone())
            .or_insert_with(|| Endpoint {
                sequence: 0,
                device_runs: false,
                links: Vec::new(),
                held: None,
                attempts: HashMap::new(),
            })
    }

    fn get(&self, endpoint: &WriteEndpoint) -> Option<&Endpoint> {
        self.endpoints.get(endpoint)
    }

    pub(super) fn state(&self, endpoint: &WriteEndpoint) -> WriteState {
        let entry = self.get(endpoint);
        WriteState {
            epoch: self.epoch,
            sequence: entry.map_or(0, |entry| entry.sequence),
            turn: entry
                .and_then(|entry| entry.held.as_ref())
                .map(|held| held.turn.clone()),
        }
    }

    pub(super) fn device_runs(&self, endpoint: &WriteEndpoint) -> bool {
        self.get(endpoint).is_some_and(|entry| entry.device_runs)
    }

    pub(super) fn endpoints(&self) -> Vec<WriteEndpoint> {
        self.endpoints.keys().cloned().collect()
    }

    pub(super) fn endpoints_of(&self, instance_id: &str) -> Vec<WriteEndpoint> {
        self.endpoints
            .keys()
            .filter(|endpoint| endpoint.device.instance_id == instance_id)
            .cloned()
            .collect()
    }

    /// Every link of a writer that runs on `core_node`.
    pub(super) fn links_from(&self, core_node: &str) -> Vec<(WriteEndpoint, WriterRef)> {
        self.endpoints
            .iter()
            .flat_map(|(endpoint, entry)| {
                entry
                    .links
                    .iter()
                    .filter(|link| link.writer.instance.core_node == core_node)
                    .map(|link| (endpoint.clone(), link.writer.clone()))
            })
            .collect()
    }

    pub(super) fn links(&self, endpoint: &WriteEndpoint) -> Vec<Link> {
        self.get(endpoint)
            .map(|entry| entry.links.clone())
            .unwrap_or_default()
    }

    pub(super) fn is_linked(&self, endpoint: &WriteEndpoint, writer: &WriterRef) -> bool {
        self.get(endpoint)
            .is_some_and(|entry| entry.link_of(writer).is_some())
    }

    /// The link of another slot that excludes a link of `writer` with
    /// `access`.
    pub(super) fn blocker(
        &self,
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
        access: WriteAccess,
    ) -> Option<Link> {
        self.get(endpoint)?
            .links
            .iter()
            .find(|link| !link.writer.is_same_slot(writer) && link.excludes(access))
            .cloned()
    }

    /// The writer that holds the endpoint and is not `writer`.
    pub(super) fn holder_other_than(
        &self,
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
    ) -> Option<WriterRef> {
        self.get(endpoint)?
            .held
            .as_ref()
            .map(|held| &held.turn.writer)
            .filter(|holder| *holder != writer)
            .cloned()
    }

    /// Records the link of `writer`, which takes the place of the link that an
    /// earlier process of the same slot left and ends the turn of that
    /// process. The caller has checked [`Self::blocker`].
    pub(super) fn link(
        &mut self,
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
        access: WriteAccess,
    ) {
        let is_earlier =
            |other: &WriterRef| other.is_same_slot(writer) && other.process != writer.process;
        let entry = self.entry(endpoint);
        entry.end_turn_if(|held| is_earlier(&held.turn.writer));
        entry.attempts.retain(|other, _| !is_earlier(other));
        entry.links.retain(|link| !link.writer.is_same_slot(writer));
        entry.links.push(Link {
            writer: writer.clone(),
            access,
        });
    }

    /// Removes the link of `writer` and ends its turn. Answers whether it held
    /// the endpoint. The attempts of the process stay recorded, so that an
    /// acquire it sent before cannot arrive late and grant.
    pub(super) fn unlink(&mut self, endpoint: &WriteEndpoint, writer: &WriterRef) -> bool {
        let entry = self.entry(endpoint);
        entry.links.retain(|link| link.writer != *writer);
        entry.end_turn_if(|held| held.turn.writer == *writer)
    }

    /// The answer to `attempt` that is known without a grant: the one an
    /// earlier request of the attempt got, or a refusal of an attempt that the
    /// writer has let go of or passed, or whose turn ended.
    pub(super) fn answered(
        &self,
        endpoint: &WriteEndpoint,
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
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
        attempt: u64,
        answer: WriteAcquireResponse,
    ) -> WriteAcquireResponse {
        if let Some(answered) = self.answered(endpoint, writer, attempt) {
            return answered;
        }
        let attempts = self
            .entry(endpoint)
            .attempts
            .entry(writer.clone())
            .or_default();
        attempts.last = Some((attempt, answer.clone()));
        answer
    }

    /// Gives `writer` a fresh turn, which takes the place of a turn that the
    /// same process still holds. The caller has checked that no other writer
    /// holds the endpoint.
    pub(super) fn grant(
        &mut self,
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
        access: WriteAccess,
        attempt: Option<u64>,
    ) -> TurnId {
        self.last_turn += 1;
        let id = TurnId::new(self.last_turn).expect("the turns count up from above zero");
        let entry = self.entry(endpoint);
        entry.sequence += 1;
        entry.held = Some(Held {
            turn: WriteTurn {
                id,
                writer: writer.clone(),
                access,
            },
            attempt,
        });
        id
    }

    /// Ends the turn `id` alone.
    pub(super) fn end_turn(&mut self, endpoint: &WriteEndpoint, id: TurnId) -> bool {
        self.entry(endpoint).end_turn_if(|held| held.turn.id == id)
    }

    /// Records that `writer` let go of `attempt` and of each attempt before
    /// it, and ends the turn that one of them acquired.
    pub(super) fn release(
        &mut self,
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
        attempt: u64,
    ) -> bool {
        let entry = self.entry(endpoint);
        let attempts = entry.attempts.entry(writer.clone()).or_default();
        attempts.released = attempts.released.max(attempt);
        entry.end_turn_if(|held| {
            held.turn.writer == *writer && held.attempt.is_some_and(|held| held <= attempt)
        })
    }

    /// A process of the device started: it holds no turn yet.
    pub(super) fn device_up(&mut self, endpoint: &WriteEndpoint) {
        let entry = self.entry(endpoint);
        entry.device_runs = true;
        entry.held = None;
        entry.sequence += 1;
    }

    /// Removes every link of the endpoint.
    pub(super) fn unlink_all(&mut self, endpoint: &WriteEndpoint) {
        self.entry(endpoint).links.clear();
    }

    /// The process of the device ended, and its turns with it. The links wait
    /// for its next start.
    pub(super) fn device_down(&mut self, endpoint: &WriteEndpoint) {
        let entry = self.entry(endpoint);
        entry.device_runs = false;
        entry.held = None;
        entry.sequence += 1;
    }
}

/// The refusal of an attempt whose turn ended before its writer got it.
pub(super) fn turn_ended(attempt: u64) -> WriteAcquireResponse {
    WriteAcquireResponse::Refused(format!("the turn of attempt {attempt} ended"))
}

/// The processes that one daemon starts, each counted once.
#[derive(Debug)]
pub struct ProcessCounter(std::sync::atomic::AtomicU64);

impl ProcessCounter {
    /// Counts up from `epoch`, the start of the daemon in milliseconds since
    /// the Unix epoch, so that a process of this daemon differs from each one
    /// of its earlier starts.
    pub fn starting_at(epoch: u64) -> Self {
        Self(std::sync::atomic::AtomicU64::new(epoch))
    }

    pub fn next(&self) -> ProcessId {
        ProcessId(
            self.0
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                .wrapping_add(1),
        )
    }
}
