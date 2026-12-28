//! The authority on who writes to the endpoints of one daemon: the daemon that
//! runs a device holds one, and the test harness of a node runs the same one
//! in the place of that daemon.
//!
//! Each change of an endpoint is decided in the [`WriteBook`] at once, then
//! brought to the device in order. A turn is installed at its device before its
//! writer learns of it, and the end of a turn is confirmed only once the
//! device has answered that no command of it can have an effect any more.

use super::book::{WriteBook, turn_ended};
use config::node::WriteAccess;
use config::write_access::{WriteEndpoint, WriteState, WriterRef};
use core_node_api::encoding::WriteAcquireResponse;
use futures::future::join_all;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// What the daemon of a writer says about one link of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriterStanding {
    /// The process runs and is bound to the endpoint.
    Linked,
    /// The process ended, or is not bound to the endpoint any more.
    Gone,
    /// Nobody can tell: the daemon of the writer does not answer, for this
    /// reason.
    Unknown(String),
}

/// How a [`WriteAuthority`] reaches the devices, the daemons of the writers
/// and the followers of its endpoints.
pub trait WritePorts: Send + Sync + 'static {
    /// Replaces the turn that the device holds with the one of `state`. `Ok`
    /// says that no command of an earlier turn can have an effect any more,
    /// and that the device takes the commands of the new one.
    fn install(
        &self,
        endpoint: &WriteEndpoint,
        state: &WriteState,
    ) -> impl Future<Output = Result<(), String>> + Send;

    /// Asks the device whether it takes `writer`; the error is its reason.
    fn admit(
        &self,
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
        access: WriteAccess,
    ) -> impl Future<Output = Result<(), String>> + Send;

    /// Asks the daemon of `writer`, the only one that knows its process.
    fn standing(
        &self,
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
    ) -> impl Future<Output = WriterStanding> + Send;

    /// Tells every follower of the endpoint its new state.
    fn announce(
        &self,
        endpoint: &WriteEndpoint,
        state: &WriteState,
    ) -> impl Future<Output = ()> + Send;
}

/// A writer that was removed from an endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Freed {
    pub endpoint: WriteEndpoint,
    pub writer: WriterRef,
    /// Whether the writer had the turn of the endpoint.
    pub held: bool,
}

/// A link that waited for its device and that the device did not take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedLink {
    pub endpoint: WriteEndpoint,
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
    announced: Option<WriteState>,
}

/// See the module documentation.
#[derive(Debug)]
pub struct WriteAuthority<P> {
    ports: P,
    book: Mutex<WriteBook>,
    progress: Mutex<BTreeMap<WriteEndpoint, Arc<tokio::sync::Mutex<Progress>>>>,
}

impl<P: WritePorts> WriteAuthority<P> {
    /// The authority of the daemon that started at `epoch`, in milliseconds
    /// since the Unix epoch.
    pub fn new(epoch: u64, ports: P) -> Self {
        Self {
            ports,
            book: Mutex::new(WriteBook::new(epoch)),
            progress: Mutex::default(),
        }
    }

    /// Links `writer` to `endpoint`, and gives a `while_linked` writer its
    /// turn. A link to a device that does not run waits for it, and one that
    /// the writer has already stays as it is. The error is the reason of the
    /// refusal, and leaves the endpoint as it was.
    pub async fn link(
        &self,
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
        access: WriteAccess,
    ) -> Result<(), String> {
        loop {
            let blocker = self.book().blocker(endpoint, writer, access);
            let Some(blocker) = blocker else {
                break;
            };
            self.remove_if_gone(endpoint, &blocker.writer)
                .await
                .map_err(|doubt| {
                    exclusion(endpoint, &blocker.writer, blocker.access, access) + &doubt
                })?;
        }
        let progress = self.progress_of(endpoint);
        let mut progress = progress.lock().await;
        if self.book().is_linked(endpoint, writer) {
            return Ok(());
        }
        if let Some(blocker) = self.book().blocker(endpoint, writer, access) {
            return Err(exclusion(endpoint, &blocker.writer, blocker.access, access));
        }
        let device_runs = self.book().device_runs(endpoint);
        if device_runs {
            self.ports.admit(endpoint, writer, access).await?;
        }
        self.book().link(endpoint, writer, access);
        if !device_runs {
            return Ok(());
        }
        if access == WriteAccess::WhileLinked {
            return self.grant_with_link(&mut progress, endpoint, writer).await;
        }
        self.settle(&mut progress, endpoint).await
    }

    /// Removes the link of `writer` and ends its turn. The error says why the
    /// device did not confirm the end; the link is gone either way, and no
    /// writer gets a turn before the device confirms.
    pub async fn unlink(&self, endpoint: &WriteEndpoint, writer: &WriterRef) -> Result<(), String> {
        self.book().unlink(endpoint, writer);
        let progress = self.progress_of(endpoint);
        let mut progress = progress.lock().await;
        // A link of the writer that was being made when the call came is made
        // by now.
        self.book().unlink(endpoint, writer);
        self.settle(&mut progress, endpoint).await
    }

    /// Answers `attempt` of `writer` to acquire the endpoint: a turn that the
    /// device takes commands of already, or a refusal at once.
    pub async fn acquire(
        &self,
        endpoint: &WriteEndpoint,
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
            } else if !book.is_linked(endpoint, writer) {
                Some(WriteAcquireResponse::Refused(format!(
                    "the link to {endpoint} was removed"
                )))
            } else if !book.device_runs(endpoint) {
                Some(WriteAcquireResponse::Refused(format!(
                    "`{}` does not run",
                    endpoint.device.instance_id
                )))
            } else {
                None
            };
            if let Some(refusal) = refusal {
                return book.answer(endpoint, writer, attempt, refusal);
            }
            book.grant(endpoint, writer, WriteAccess::OnDemand, Some(attempt))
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
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
        attempt: u64,
    ) -> Result<(), String> {
        self.book().release(endpoint, writer, attempt);
        let progress = self.progress_of(endpoint);
        let mut progress = progress.lock().await;
        self.settle(&mut progress, endpoint).await
    }

    /// Who writes to the endpoint, as its followers were last told.
    pub async fn state(&self, endpoint: &WriteEndpoint) -> WriteState {
        let progress = self.progress_of(endpoint);
        let announced = progress.lock().await.announced.clone();
        announced.unwrap_or_else(|| WriteState {
            turn: None,
            ..self.book().state(endpoint)
        })
    }

    /// A process of the device of `endpoints` runs: each link that waited for
    /// it is made, in the order of the links. Answers the links that the
    /// device does not take, which are removed.
    pub async fn device_up(&self, endpoints: &[WriteEndpoint]) -> Vec<RefusedLink> {
        let mut refused = Vec::new();
        for endpoint in endpoints {
            let progress = self.progress_of(endpoint);
            let mut progress = progress.lock().await;
            progress.confirmed = None;
            self.book().device_up(endpoint);
            let links = self.book().links(endpoint);
            for link in links {
                let admitted = self.ports.admit(endpoint, &link.writer, link.access).await;
                if !self.book().is_linked(endpoint, &link.writer) {
                    continue;
                }
                let taken = match admitted {
                    Ok(()) if link.access == WriteAccess::WhileLinked => {
                        self.grant_with_link(&mut progress, endpoint, &link.writer)
                            .await
                    }
                    taken => taken,
                };
                if let Err(reason) = taken {
                    self.book().unlink(endpoint, &link.writer);
                    refused.push(RefusedLink {
                        endpoint: endpoint.clone(),
                        writer: link.writer,
                        reason,
                    });
                }
            }
            self.settle_or_warn(&mut progress, endpoint).await;
        }
        refused
    }

    /// The process of the instance ended. Its links wait for its next start.
    pub async fn device_down(&self, instance_id: &str) {
        let endpoints = self.book().endpoints_of(instance_id);
        for endpoint in endpoints {
            let progress = self.progress_of(&endpoint);
            let mut progress = progress.lock().await;
            self.book().device_down(&endpoint);
            self.announce(&mut progress, &endpoint).await;
        }
    }

    /// Removes from each of `endpoints` the writer that holds it and every
    /// writer whose daemon does not say that it is linked.
    pub async fn free(&self, endpoints: &[WriteEndpoint]) -> Vec<Freed> {
        let freed = join_all(endpoints.iter().map(|endpoint| self.free_one(endpoint))).await;
        freed.into_iter().flatten().collect()
    }

    async fn free_one(&self, endpoint: &WriteEndpoint) -> Vec<Freed> {
        let holder = self.book().state(endpoint).turn.map(|turn| turn.writer);
        let links = self.book().links(endpoint);
        let unwanted = join_all(links.into_iter().map(async |link| {
            let stays = holder.as_ref() != Some(&link.writer)
                && self.ports.standing(endpoint, &link.writer).await == WriterStanding::Linked;
            (!stays).then_some(link.writer)
        }))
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

    /// The daemon of `core_node` is reachable again: each of its writers that
    /// is gone loses its link. Answers whether that daemon said so about every
    /// one of them.
    pub async fn writers_returned(&self, core_node: &str) -> bool {
        let mut all_known = true;
        let links = self.book().links_from(core_node);
        for (endpoint, writer) in links {
            if let Err(doubt) = self.remove_if_gone(&endpoint, &writer).await
                && !doubt.is_empty()
            {
                tracing::debug!("{writer} keeps its link to {endpoint}{doubt}");
                all_known = false;
            }
        }
        all_known
    }

    /// Every instance of this daemon ended, and nothing links to one of them
    /// any more.
    pub async fn clear(&self) {
        let endpoints = self.book().endpoints();
        for endpoint in endpoints {
            let progress = self.progress_of(&endpoint);
            let mut progress = progress.lock().await;
            {
                let mut book = self.book();
                book.unlink_all(&endpoint);
                book.device_down(&endpoint);
            }
            self.announce(&mut progress, &endpoint).await;
        }
    }

    /// The endpoints of an instance that a link or a start named.
    pub fn endpoints_of(&self, instance_id: &str) -> Vec<WriteEndpoint> {
        self.book().endpoints_of(instance_id)
    }

    pub fn ports(&self) -> &P {
        &self.ports
    }

    fn book(&self) -> MutexGuard<'_, WriteBook> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn progress_of(&self, endpoint: &WriteEndpoint) -> Arc<tokio::sync::Mutex<Progress>> {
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
    async fn link_again(&self, endpoint: &WriteEndpoint, writer: &WriterRef) -> Result<(), String> {
        if self.book().is_linked(endpoint, writer) {
            return Ok(());
        }
        match self.ports.standing(endpoint, writer).await {
            WriterStanding::Linked => self.link(endpoint, writer, WriteAccess::OnDemand).await,
            WriterStanding::Gone => Err(format!("{writer} is not linked to {endpoint}")),
            WriterStanding::Unknown(reason) => Err(format!(
                "{writer} is not linked to {endpoint}, and its daemon does not answer: {reason}"
            )),
        }
    }

    /// Links `writer` when it has no link, and removes another holder that is
    /// gone. The error is the reason to refuse the writer.
    async fn clear_the_way(
        &self,
        endpoint: &WriteEndpoint,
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

    /// Removes the link of `writer` once its daemon confirms that it is gone.
    /// The error is the doubt about a writer that keeps its link, to add to
    /// a refusal: empty when its daemon says that it is linked.
    async fn remove_if_gone(
        &self,
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
    ) -> Result<(), String> {
        match self.ports.standing(endpoint, writer).await {
            WriterStanding::Gone => {
                if let Err(reason) = self.unlink(endpoint, writer).await {
                    tracing::warn!("{writer} is gone: {reason}");
                }
                Ok(())
            }
            WriterStanding::Linked => Err(String::new()),
            WriterStanding::Unknown(reason) => Err(format!(
                ", and its daemon does not answer: {reason}. If that writer no longer runs, free \
                 the endpoint with `peppy node free {}`",
                endpoint.device.instance_id
            )),
        }
    }

    /// Gives a `while_linked` writer the turn that comes with its link, and
    /// removes the link when the device does not take the turn.
    async fn grant_with_link(
        &self,
        progress: &mut Progress,
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
    ) -> Result<(), String> {
        self.book()
            .grant(endpoint, writer, WriteAccess::WhileLinked, None);
        let installed = self.settle(progress, endpoint).await;
        if installed.is_err() {
            self.book().unlink(endpoint, writer);
            self.settle_or_warn(progress, endpoint).await;
        }
        installed
    }

    async fn settle_or_warn(&self, progress: &mut Progress, endpoint: &WriteEndpoint) {
        if let Err(reason) = self.settle(progress, endpoint).await {
            tracing::warn!("{endpoint}: {reason}");
        }
    }

    /// Brings the device and the followers to the state of the book. A turn is
    /// announced once the device took it, and its end before the device
    /// confirms it.
    async fn settle(
        &self,
        progress: &mut Progress,
        endpoint: &WriteEndpoint,
    ) -> Result<(), String> {
        let state = self.book().state(endpoint);
        if state.turn.is_none() {
            self.announce(progress, endpoint).await;
        }
        if self.book().device_runs(endpoint) && progress.confirmed != Some(state.sequence) {
            self.ports
                .install(endpoint, &state)
                .await
                .map_err(|reason| {
                    format!(
                        "`{}` did not confirm that the turn before this one ended: {reason}",
                        endpoint.device.instance_id
                    )
                })?;
            progress.confirmed = Some(state.sequence);
        }
        self.announce(progress, endpoint).await;
        Ok(())
    }

    /// Tells the followers the state of the book when it changed.
    async fn announce(&self, progress: &mut Progress, endpoint: &WriteEndpoint) {
        let state = self.book().state(endpoint);
        if progress.announced.as_ref() == Some(&state) {
            return;
        }
        self.ports.announce(endpoint, &state).await;
        progress.announced = Some(state);
    }
}

/// Why `existing` keeps a writer that wants `access` from `endpoint`.
fn exclusion(
    endpoint: &WriteEndpoint,
    existing: &WriterRef,
    existing_access: WriteAccess,
    access: WriteAccess,
) -> String {
    format!(
        "{existing} is linked to {endpoint} with `write_access: \"{existing_access}\"`, which \
         excludes a writer with `write_access: \"{access}\"`"
    )
}
