//! The authority on the links to the endpoints of one daemon and on who writes
//! to them: the daemon that runs a device holds one, and the test harness of a
//! node runs the same one in the place of that daemon.
//!
//! Each change of an endpoint is decided in the [`WriteBook`] at once, then
//! brought to the device in order. A turn is installed at its device before its
//! writer learns of it, and the end of a turn is confirmed only once the
//! device has answered that no command of it can have an effect any more. A
//! reader waits for none of that: [`WriteAuthority::keep_settled`] tells the
//! device that it has a reader.

use super::book::{EndpointGroupOffer, Link, WriteBook, WriteEpoch, turn_ended};
use config::node::WriteAccess;
use config::runtime::{EndpointRef, Name};
use config::write_access::{
    ConsumerRef, ContractEndpoint, EndpointState, LinkAccess, Standing, WriterRef,
};
use core_node_api::encoding::WriteAcquireResponse;
use futures::StreamExt;
use futures::future::join_all;
use futures::stream::FuturesUnordered;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;

/// The wait before a device that did not confirm a state is told it again.
const SETTLE_AGAIN: Duration = Duration::from_secs(1);

/// What the daemon of a consumer says about one link of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsumerStanding {
    /// The process runs and is bound to the endpoint.
    Linked,
    /// The process ended, or is not bound to the endpoint any more.
    Gone,
    /// Nobody can tell: the daemon of the consumer does not answer, for this
    /// reason.
    Unknown(String),
}

/// How a [`WriteAuthority`] reaches the devices, the daemons of the consumers
/// and the followers of its endpoints.
pub trait WritePorts: Send + Sync + 'static {
    /// Replaces the state that the device holds with `state`. `Ok` says that no
    /// command of an earlier turn can have an effect any more, and that the
    /// device takes the commands of the new one.
    fn install(
        &self,
        endpoint: &ContractEndpoint,
        state: &EndpointState,
    ) -> impl Future<Output = Result<(), String>> + Send;

    /// Asks the device whether it takes `writer`; the error is its reason.
    fn admit(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        access: WriteAccess,
    ) -> impl Future<Output = Result<(), String>> + Send;

    /// Asks the daemon of `consumer`, the only one that knows its process.
    fn standing(
        &self,
        endpoint: &ContractEndpoint,
        consumer: &ConsumerRef,
    ) -> impl Future<Output = ConsumerStanding> + Send;

    /// Tells every follower of the endpoint its new state.
    fn announce(
        &self,
        endpoint: &ContractEndpoint,
        state: &EndpointState,
    ) -> impl Future<Output = ()> + Send;
}

/// A writer that was removed from an endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Freed {
    pub endpoint: ContractEndpoint,
    pub writer: WriterRef,
    /// Whether the writer had the turn of the endpoint.
    pub held: bool,
}

/// A link that waited for its device and that the device did not take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedLink {
    pub endpoint: ContractEndpoint,
    pub writer: WriterRef,
    pub reason: String,
}

/// How far the device and the followers of one endpoint are. Its lock orders
/// the calls to the device.
#[derive(Debug, Default)]
struct Progress {
    /// The last state the device confirmed.
    confirmed: Option<u64>,
    /// The last state the followers were told, which a query answers with.
    announced: Option<EndpointState>,
}

/// See the module documentation.
#[derive(Debug)]
pub struct WriteAuthority<P> {
    ports: P,
    book: Mutex<WriteBook>,
    progress: Mutex<BTreeMap<ContractEndpoint, Arc<tokio::sync::Mutex<Progress>>>>,
    unsettled: Unsettled,
}

/// The endpoints whose device or followers have to be told their state by
/// [`WriteAuthority::keep_settled`].
#[derive(Debug, Default)]
struct Unsettled {
    endpoints: Mutex<BTreeSet<ContractEndpoint>>,
    added: Notify,
}

impl Unsettled {
    fn add(&self, endpoints: impl IntoIterator<Item = ContractEndpoint>) {
        self.endpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(endpoints);
        self.added.notify_one();
    }

    /// Takes each endpoint that is not one of `busy`.
    fn take_except(&self, busy: &BTreeSet<ContractEndpoint>) -> BTreeSet<ContractEndpoint> {
        self.endpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extract_if(.., |endpoint| !busy.contains(endpoint))
            .collect()
    }
}

impl<P: WritePorts> WriteAuthority<P> {
    pub fn new(epoch: WriteEpoch, ports: P) -> Self {
        Self {
            ports,
            book: Mutex::new(WriteBook::new(epoch)),
            progress: Mutex::default(),
            unsettled: Unsettled::default(),
        }
    }

    /// Links `consumer` to `endpoint`, and gives a `while_linked` writer its
    /// turn. A link to an endpoint that the device does not offer waits for it,
    /// and one that the consumer has already stays as it is. A reader is linked
    /// at once. The error is the reason of the refusal of a writer, and leaves
    /// the endpoint as it was.
    pub async fn link(
        &self,
        endpoint: &ContractEndpoint,
        consumer: &ConsumerRef,
        access: LinkAccess,
    ) -> Result<(), String> {
        match access {
            LinkAccess::Read => {
                self.link_reader(endpoint, consumer);
                Ok(())
            }
            LinkAccess::Write(access) => self.link_writer(endpoint, consumer, access).await,
        }
    }

    /// Links a reader, which [`Self::link`] does for one too.
    pub fn link_reader(&self, endpoint: &ContractEndpoint, reader: &ConsumerRef) {
        {
            let mut book = self.book();
            if book.has_link(endpoint, reader) {
                return;
            }
            book.link(endpoint, reader, LinkAccess::Read);
        }
        self.unsettled.add([endpoint.clone()]);
    }

    /// Removes the link of a reader, which [`Self::unlink`] does for one too.
    pub fn unlink_reader(&self, endpoint: &ContractEndpoint, reader: &ConsumerRef) {
        self.book().unlink(endpoint, reader);
        self.unsettled.add([endpoint.clone()]);
    }

    async fn link_writer(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        access: WriteAccess,
    ) -> Result<(), String> {
        let link = LinkAccess::Write(access);
        loop {
            let blocker = self.book().blocker(endpoint, writer, link);
            let Some(blocker) = blocker else {
                break;
            };
            self.remove_if_gone(endpoint, &blocker.consumer)
                .await
                .map_err(|doubt| exclusion(endpoint, &blocker, access) + &doubt)?;
        }
        let progress = self.progress_of(endpoint);
        let mut progress = progress.lock().await;
        if self.book().has_link(endpoint, writer) {
            return Ok(());
        }
        if let Some(blocker) = self.book().blocker(endpoint, writer, link) {
            return Err(exclusion(endpoint, &blocker, access));
        }
        // A link is recorded together with the check of the offer that its
        // admission belongs to: an offer that comes later finds the link.
        let mut admitted_at = None;
        while !self.book().link_at(endpoint, writer, link, admitted_at) {
            admitted_at = self.book().offered_at(endpoint);
            if admitted_at.is_some() {
                self.ports.admit(endpoint, writer, access).await?;
            }
        }
        if access == WriteAccess::WhileLinked
            && let Some(admitted_at) = admitted_at
        {
            return self
                .grant_with_link(&mut progress, endpoint, writer, admitted_at)
                .await;
        }
        // A turn is given only once the device confirmed what came before it.
        self.settle_or_warn(&mut progress, endpoint).await;
        Ok(())
    }

    /// Removes the link of `consumer` and ends its turn. The error says why the
    /// device did not confirm the end; the link is gone either way, and no
    /// writer gets a turn before the device confirms. The end of a reader waits
    /// for no device.
    pub async fn unlink(
        &self,
        endpoint: &ContractEndpoint,
        consumer: &ConsumerRef,
    ) -> Result<(), String> {
        if self.book().is_reader(endpoint, consumer) {
            self.unlink_reader(endpoint, consumer);
            return Ok(());
        }
        self.book().unlink(endpoint, consumer);
        let progress = self.progress_of(endpoint);
        let mut progress = progress.lock().await;
        // A link of the consumer that was being made when the call came is made
        // by now.
        self.book().unlink(endpoint, consumer);
        self.settle_or_later(&mut progress, endpoint).await
    }

    /// Answers `attempt` of `writer` to acquire the endpoint: a turn that the
    /// device takes commands of already, or a refusal at once.
    pub async fn acquire(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        attempt: u64,
    ) -> WriteAcquireResponse {
        if let Some(answer) = self.book().answered(endpoint, writer, attempt) {
            return answer;
        }
        let cleared = self.clear_the_way(endpoint, writer).await;
        // Every answer is recorded under this lock, so two requests of one
        // attempt get one answer.
        let progress = self.progress_of(endpoint);
        let mut progress = progress.lock().await;
        let turn = {
            let mut book = self.book();
            if let Some(answer) = book.answered(endpoint, writer, attempt) {
                return answer;
            }
            let refusal = if let Err(reason) = cleared {
                Some(WriteAcquireResponse::Refused(reason))
            } else if let Some(holder) = book.holder_other_than(endpoint, writer) {
                Some(WriteAcquireResponse::Held(holder))
            } else if !book.has_link(endpoint, writer) {
                Some(WriteAcquireResponse::Refused(format!(
                    "the link to {endpoint} was removed"
                )))
            } else {
                book.standing(endpoint)
                    .why_not_ready(endpoint)
                    .map(WriteAcquireResponse::Refused)
            };
            if let Some(refusal) = refusal {
                return book.answer(endpoint, writer, attempt, refusal);
            }
            match book.grant(endpoint, writer, WriteAccess::OnDemand, Some(attempt)) {
                Ok(turn) => turn,
                Err(reason) => {
                    return book.answer(
                        endpoint,
                        writer,
                        attempt,
                        WriteAcquireResponse::Refused(reason),
                    );
                }
            }
        };

        let installed = self.settle(&mut progress, endpoint).await;
        let answer = {
            let mut book = self.book();
            match installed {
                // The writer may have released the attempt, or lost its link,
                // while the device took the turn.
                Ok(()) => {
                    let state = book.state(endpoint);
                    let answer = if state.turn_id() == Some(turn) {
                        WriteAcquireResponse::Granted(state)
                    } else {
                        turn_ended(attempt)
                    };
                    book.answer(endpoint, writer, attempt, answer)
                }
                Err(reason) => {
                    book.end_turn(endpoint, turn);
                    book.answer(
                        endpoint,
                        writer,
                        attempt,
                        WriteAcquireResponse::Refused(reason),
                    )
                }
            }
        };
        if !matches!(answer, WriteAcquireResponse::Granted(_)) {
            self.settle_or_warn(&mut progress, endpoint).await;
        }
        answer
    }

    /// Ends the turn that `attempt` of `writer`, or one before it, acquired.
    /// The error says why the device did not confirm the end; the writer asks
    /// again until it does.
    pub async fn release(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        attempt: u64,
    ) -> Result<(), String> {
        self.book().release(endpoint, writer, attempt);
        let progress = self.progress_of(endpoint);
        let mut progress = progress.lock().await;
        self.settle(&mut progress, endpoint).await
    }

    /// The state of the endpoint, as its followers were last told.
    pub async fn state(&self, endpoint: &ContractEndpoint) -> EndpointState {
        let progress = self.progress_of(endpoint);
        let announced = progress.lock().await.announced.clone();
        announced.unwrap_or_else(|| EndpointState {
            turn: None,
            ..self.book().state(endpoint)
        })
    }

    /// Whether the device offers the endpoint now.
    pub fn standing(&self, endpoint: &ContractEndpoint) -> Standing {
        self.book().standing(endpoint)
    }

    /// The process of `instance_id` runs and offers `endpoints`, the ones of its
    /// slots of one endpoint: each link that waited for one of them is made, in
    /// the order of the links. Answers the writers that the device does not
    /// take, whose links are removed.
    pub async fn device_up(
        &self,
        instance_id: &str,
        endpoints: &[ContractEndpoint],
    ) -> Vec<RefusedLink> {
        self.book().device_up(instance_id, endpoints);
        self.bring_up(endpoints).await
    }

    /// The process of the instance ended. Its links wait for its next start.
    pub async fn device_down(&self, instance_id: &str) {
        let endpoints = self.book().device_down(instance_id);
        self.tell_the_end_of(&endpoints).await;
    }

    /// `instance_id` offers a group of endpoints: each link that waited for one
    /// of them is made, as [`Self::device_up`] does.
    pub async fn offer(&self, instance_id: &str, offer: EndpointGroupOffer) -> Vec<RefusedLink> {
        let endpoints = self.book().offer(instance_id, offer);
        self.bring_up(&endpoints).await
    }

    /// `instance_id` withdraws the group `id` of `copy`. Its links wait for the
    /// next offer of the copy.
    pub async fn withdraw(&self, instance_id: &str, copy: Option<&Name>, id: u64) {
        let endpoints = self.book().withdraw(instance_id, copy, id);
        self.tell_the_end_of(&endpoints).await;
    }

    async fn bring_up(&self, endpoints: &[ContractEndpoint]) -> Vec<RefusedLink> {
        let refused = join_all(endpoints.iter().map(|endpoint| self.make_waiting(endpoint))).await;
        refused.into_iter().flatten().collect()
    }

    /// Makes each link that waited for `endpoint`, once its device offers it. An
    /// endpoint with no writer holds nothing up.
    async fn make_waiting(&self, endpoint: &ContractEndpoint) -> Vec<RefusedLink> {
        if !self.book().has_writer(endpoint) {
            self.unsettled.add([endpoint.clone()]);
            return Vec::new();
        }
        let mut refused = Vec::new();
        let progress = self.progress_of(endpoint);
        let mut progress = progress.lock().await;
        let links = self.book().links(endpoint);
        for Link { consumer, access } in links {
            let LinkAccess::Write(access) = access else {
                continue;
            };
            let offered_at = self.book().offered_at(endpoint);
            let Some(offered_at) = offered_at else {
                break;
            };
            let admitted = self.ports.admit(endpoint, &consumer, access).await;
            if !self.book().has_link(endpoint, &consumer) {
                continue;
            }
            let taken = match admitted {
                Ok(()) if access == WriteAccess::WhileLinked => {
                    self.grant_with_link(&mut progress, endpoint, &consumer, offered_at)
                        .await
                }
                taken => taken,
            };
            if let Err(reason) = taken {
                self.book().unlink(endpoint, &consumer);
                refused.push(RefusedLink {
                    endpoint: endpoint.clone(),
                    writer: consumer,
                    reason,
                });
            }
        }
        self.settle_or_warn(&mut progress, endpoint).await;
        refused
    }

    /// Tells the followers of `endpoints` that the device offers them no more.
    async fn tell_the_end_of(&self, endpoints: &[ContractEndpoint]) {
        join_all(endpoints.iter().map(async |endpoint| {
            let progress = self.progress_of(endpoint);
            let mut progress = progress.lock().await;
            let state = self.book().state(endpoint);
            self.announce(&mut progress, endpoint, &state).await;
        }))
        .await;
    }

    /// Tells each device whether its endpoints are linked, and each device that
    /// did not confirm a state that state again. Runs until it is dropped.
    pub async fn keep_settled(&self) {
        let mut settling = FuturesUnordered::new();
        let mut busy = BTreeSet::new();
        loop {
            for endpoint in self.unsettled.take_except(&busy) {
                busy.insert(endpoint.clone());
                settling.push(self.settle_until_confirmed(endpoint));
            }
            tokio::select! {
                () = self.unsettled.added.notified() => {}
                Some(settled) = settling.next(), if !settling.is_empty() => {
                    busy.remove(&settled);
                }
            }
        }
    }

    async fn settle_until_confirmed(&self, endpoint: ContractEndpoint) -> ContractEndpoint {
        loop {
            let settled = {
                let progress = self.progress_of(&endpoint);
                let mut progress = progress.lock().await;
                self.settle(&mut progress, &endpoint).await
            };
            let Err(reason) = settled else {
                return endpoint;
            };
            tracing::debug!("{endpoint}: {reason}");
            tokio::time::sleep(SETTLE_AGAIN).await;
        }
    }

    /// Removes from each of `endpoints` the writer that holds it and every
    /// writer whose daemon does not say that it is linked.
    pub async fn free(&self, endpoints: &[ContractEndpoint]) -> Vec<Freed> {
        let freed = join_all(endpoints.iter().map(|endpoint| self.free_one(endpoint))).await;
        freed.into_iter().flatten().collect()
    }

    async fn free_one(&self, endpoint: &ContractEndpoint) -> Vec<Freed> {
        let holder = self.book().state(endpoint).turn.map(|turn| turn.writer);
        let links = self.book().links(endpoint);
        let writers = links
            .into_iter()
            .filter(|link| link.access.write().is_some());
        let unwanted = join_all(writers.map(
            async |Link {
                       consumer: writer, ..
                   }| {
                let stays = holder.as_ref() != Some(&writer)
                    && self.ports.standing(endpoint, &writer).await == ConsumerStanding::Linked;
                (!stays).then_some(writer)
            },
        ))
        .await;
        let progress = self.progress_of(endpoint);
        let mut progress = progress.lock().await;
        let freed = unwanted
            .into_iter()
            .flatten()
            .map(|writer| Freed {
                endpoint: endpoint.clone(),
                held: self.book().unlink(endpoint, &writer),
                writer,
            })
            .collect();
        self.settle_or_warn(&mut progress, endpoint).await;
        freed
    }

    /// The daemon of `core_node` is reachable again: its consumers count as
    /// linked, and each of them that is gone loses its link. Answers whether
    /// that daemon said so about every one of them.
    pub async fn consumers_returned(&self, core_node: &str) -> bool {
        let turned = self.book().reach(core_node, true);
        self.unsettled.add(turned);
        let links = self.book().links_from(core_node);
        let known = join_all(links.iter().map(async |(endpoint, consumer)| {
            let Err(doubt) = self.remove_if_gone(endpoint, consumer).await else {
                return true;
            };
            if doubt.is_empty() {
                return true;
            }
            tracing::debug!("{consumer} keeps its link to {endpoint}{doubt}");
            false
        }))
        .await;
        known.into_iter().all(|known| known)
    }

    /// The daemon of `core_node` cannot be reached any more: a device works for
    /// none of its consumers. A writer of it keeps its turn, because it may
    /// still command the device.
    pub fn consumers_lost(&self, core_node: &str) {
        let turned = self.book().reach(core_node, false);
        self.unsettled.add(turned);
    }

    /// Every instance of this daemon ended, and nothing links to one of them
    /// any more.
    pub async fn clear(&self) {
        let endpoints = self.book().clear();
        join_all(endpoints.iter().map(async |endpoint| {
            let progress = self.progress_of(endpoint);
            let mut progress = progress.lock().await;
            // A link that was being made when the call came is made by now.
            self.book().unlink_all(endpoint);
            let state = self.book().state(endpoint);
            self.announce(&mut progress, endpoint, &state).await;
        }))
        .await;
    }

    /// The endpoints of an instance that a link or a start named.
    pub fn endpoints_of(&self, instance_id: &str) -> Vec<ContractEndpoint> {
        self.book().endpoints_of(instance_id)
    }

    /// The named endpoints that an instance offers, sorted.
    pub fn offered_members_of(&self, instance_id: &str) -> Vec<EndpointRef> {
        self.book().offered_members_of(instance_id)
    }

    /// The named endpoints that an instance offers and that something is linked
    /// to.
    pub fn linked_members_of(&self, instance_id: &str) -> Vec<EndpointRef> {
        let book = self.book();
        book.endpoints_of(instance_id)
            .into_iter()
            .filter(|endpoint| endpoint.name().member().is_some())
            .filter(|endpoint| book.is_offered(endpoint) && book.state(endpoint).linked)
            .map(|endpoint| endpoint.name().clone())
            .collect()
    }

    pub fn ports(&self) -> &P {
        &self.ports
    }

    fn book(&self) -> MutexGuard<'_, WriteBook> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn progress_of(&self, endpoint: &ContractEndpoint) -> Arc<tokio::sync::Mutex<Progress>> {
        Arc::clone(
            self.progress
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(endpoint.clone())
                .or_default(),
        )
    }

    /// Makes the link of a writer that acquires without one: an operator
    /// removed the link, or the endpoint took the writer for gone. The daemon
    /// of the writer says whether it may have it.
    async fn link_again(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
    ) -> Result<(), String> {
        if self.book().has_link(endpoint, writer) {
            return Ok(());
        }
        match self.ports.standing(endpoint, writer).await {
            ConsumerStanding::Linked => {
                self.link_writer(endpoint, writer, WriteAccess::OnDemand)
                    .await
            }
            ConsumerStanding::Gone => Err(format!("{writer} is not linked to {endpoint}")),
            ConsumerStanding::Unknown(reason) => Err(format!(
                "{writer} is not linked to {endpoint}, and its daemon does not answer: {reason}"
            )),
        }
    }

    /// Links `writer` when it has no link, and removes another holder that is
    /// gone. The error is the reason to refuse the writer.
    async fn clear_the_way(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
    ) -> Result<(), String> {
        self.link_again(endpoint, writer).await?;
        let Some(holder) = self.book().holder_other_than(endpoint, writer) else {
            return Ok(());
        };
        match self.remove_if_gone(endpoint, &holder).await {
            Err(doubt) if !doubt.is_empty() => Err(format!("{holder} writes to {endpoint}{doubt}")),
            _ => Ok(()),
        }
    }

    /// Removes the link of `consumer` once its daemon confirms that it is gone.
    /// The error is the doubt about a consumer that keeps its link, to add to
    /// a refusal: empty when its daemon says that it is linked.
    async fn remove_if_gone(
        &self,
        endpoint: &ContractEndpoint,
        consumer: &ConsumerRef,
    ) -> Result<(), String> {
        match self.ports.standing(endpoint, consumer).await {
            ConsumerStanding::Gone => {
                if let Err(reason) = self.unlink(endpoint, consumer).await {
                    tracing::warn!("{consumer} is gone: {reason}");
                }
                Ok(())
            }
            ConsumerStanding::Linked => Err(String::new()),
            ConsumerStanding::Unknown(reason) => Err(format!(
                ", and its daemon does not answer: {reason}. If that writer no longer runs, free \
                 the endpoint with `peppy node free {}`",
                endpoint.device().link_target()
            )),
        }
    }

    /// Gives a `while_linked` writer the turn that comes with its link, and
    /// removes the link when the device does not take the turn. The device
    /// admitted the writer for the offer `admitted_at`: once that offer is over,
    /// the link waits for its turn, which the next offer gives.
    async fn grant_with_link(
        &self,
        progress: &mut Progress,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        admitted_at: u64,
    ) -> Result<(), String> {
        let grant = {
            let mut book = self.book();
            if book.offered_at(endpoint) == Some(admitted_at) {
                book.grant(endpoint, writer, WriteAccess::WhileLinked, None)
                    .map(|_| ())
            } else {
                Ok(())
            }
        };
        let installed = match grant {
            Ok(()) => self.settle(progress, endpoint).await,
            Err(reason) => Err(reason),
        };
        if installed.is_err() {
            self.book().unlink(endpoint, writer);
            self.settle_or_warn(progress, endpoint).await;
        }
        installed
    }

    /// [`Self::settle`], which [`Self::keep_settled`] repeats when the device
    /// does not confirm.
    async fn settle_or_later(
        &self,
        progress: &mut Progress,
        endpoint: &ContractEndpoint,
    ) -> Result<(), String> {
        let settled = self.settle(progress, endpoint).await;
        if settled.is_err() {
            self.unsettled.add([endpoint.clone()]);
        }
        settled
    }

    async fn settle_or_warn(&self, progress: &mut Progress, endpoint: &ContractEndpoint) {
        if let Err(reason) = self.settle_or_later(progress, endpoint).await {
            tracing::warn!("{endpoint}: {reason}");
        }
    }

    /// Brings the device and the followers to the state of the book. A turn is
    /// announced once the device took it, and its end before the device
    /// confirms it. A change of the book that comes meanwhile is left to the
    /// call that made it, so that nobody hears of an end before the device is
    /// told of it.
    async fn settle(
        &self,
        progress: &mut Progress,
        endpoint: &ContractEndpoint,
    ) -> Result<(), String> {
        let state = self.book().state(endpoint);
        if state.turn.is_none() {
            self.announce(progress, endpoint, &state).await;
        }
        if self.book().is_offered(endpoint) && progress.confirmed != Some(state.sequence) {
            self.ports
                .install(endpoint, &state)
                .await
                .map_err(|reason| {
                    format!(
                        "`{}` did not confirm that the turn before this one ended: {reason}",
                        endpoint.device().instance_id
                    )
                })?;
            progress.confirmed = Some(state.sequence);
        }
        self.announce(progress, endpoint, &state).await;
        Ok(())
    }

    /// Tells the followers `state` when it is not what they were told last.
    async fn announce(
        &self,
        progress: &mut Progress,
        endpoint: &ContractEndpoint,
        state: &EndpointState,
    ) {
        if progress.announced.as_ref() == Some(state) {
            return;
        }
        self.ports.announce(endpoint, state).await;
        progress.announced = Some(state.clone());
    }
}

/// Why the link `existing` keeps a writer that wants `access` from `endpoint`.
fn exclusion(endpoint: &ContractEndpoint, existing: &Link, access: WriteAccess) -> String {
    let held = existing
        .access
        .write()
        .map_or_default(|held| format!(" with `write_access: \"{held}\"`"));
    format!(
        "{} is linked to {endpoint}{held}, which excludes a writer with `write_access: \"{access}\"`",
        existing.consumer
    )
}
