//! The endpoints that a device offers for one robot copy.

use super::daemon::OwnDaemon;
use super::device::{DeviceEndpoint, DeviceEndpoints};
use super::writer::ReleaseDelay;
use crate::error::{Error, Result};
use config::runtime::{EndpointRef, Name};
use core_node_api::encoding::{EndpointOfferRequest, EndpointWithdrawRequest, OfferedSlot};
use futures::future::join_all;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::watch;

/// The named endpoints that this node offers for one robot copy, or for no
/// copy, at its slots that offer several. They are offered and withdrawn
/// together: a simulator opens one group for each robot that attaches to it.
///
/// The endpoints exist from [`NodeRunner::open_endpoints`] on, so that the node
/// can declare what it serves at them. Their consumers reach them once the
/// group is offered. The end of the group ends all of it: the turns of the
/// writers, the publishers, the services and the actions. Dropping the group
/// withdraws it.
///
/// [`NodeRunner::open_endpoints`]: crate::runtime::NodeRunner::open_endpoints
#[derive(Debug)]
pub struct EndpointGroup {
    group: Arc<Group>,
    runtime: tokio::runtime::Handle,
    withdrawn: AtomicBool,
}

#[derive(Debug)]
struct Group {
    id: u64,
    copy: Option<Name>,
    slots: BTreeMap<Name, BTreeSet<Name>>,
    endpoints: BTreeMap<EndpointRef, DeviceEndpoint>,
    device: DeviceEndpoints,
    /// Whether the daemon may know the group.
    told: AtomicBool,
}

impl EndpointGroup {
    pub(super) fn new(
        id: u64,
        copy: Option<Name>,
        slots: BTreeMap<Name, BTreeSet<Name>>,
        endpoints: BTreeMap<EndpointRef, DeviceEndpoint>,
        device: DeviceEndpoints,
    ) -> Self {
        Self {
            group: Arc::new(Group {
                id,
                copy,
                slots,
                endpoints,
                device,
                told: AtomicBool::new(false),
            }),
            runtime: tokio::runtime::Handle::current(),
            withdrawn: AtomicBool::new(false),
        }
    }

    /// The robot copy of the group, or `None` for the group of no copy.
    pub fn copy(&self) -> Option<&str> {
        self.group.copy.as_ref().map(Name::as_str)
    }

    /// The endpoint `part` of the slot `slot`.
    pub fn endpoint(&self, slot: &str, part: &str) -> Result<DeviceEndpoint> {
        self.endpoints()
            .find(|endpoint| {
                endpoint.name().slot().as_str() == slot
                    && endpoint
                        .name()
                        .member()
                        .is_some_and(|member| member.part().as_str() == part)
            })
            .cloned()
            .ok_or_else(|| Error::UnknownEndpoint {
                slot: slot.to_owned(),
                part: part.to_owned(),
            })
    }

    /// Every endpoint of the group, by slot and name.
    pub fn endpoints(&self) -> impl Iterator<Item = &DeviceEndpoint> {
        self.group.endpoints.values()
    }

    /// Offers the endpoints to their consumers, once the node serves them. A
    /// writer that waited for one of them has its turn when the call returns.
    /// Offering the group again changes nothing.
    pub async fn offer(&self) -> Result<()> {
        if self.withdrawn.load(Ordering::Relaxed) {
            return Err(Error::EndpointsRefused {
                copy: self.copy().map(str::to_owned),
                reason: "they are withdrawn".to_owned(),
            });
        }
        let group = &self.group;
        if let Some(daemon) = group.device.daemon() {
            group.told.store(true, Ordering::Relaxed);
            daemon.offer(&group.offer()).await?;
        }
        group.device.mark_offered(group.copy.as_ref(), group.id);
        Ok(())
    }

    /// Withdraws the endpoints, and waits until nothing is served at them, no
    /// command to them can have an effect, and the daemon knows it. The copy
    /// can be opened again from then on. The withdrawal goes on without the
    /// caller when the call is dropped. Only the first call waits.
    pub async fn withdraw(&self) {
        let mut done = self.start_to_withdraw();
        // The task that withdraws never sends: it closes the channel when it is
        // done.
        let _ = done.changed().await;
    }

    fn start_to_withdraw(&self) -> watch::Receiver<()> {
        let (done, wait) = watch::channel(());
        if !self.withdrawn.swap(true, Ordering::Relaxed) {
            let group = Arc::clone(&self.group);
            self.runtime.spawn(async move {
                let _done = done;
                group.end().await;
            });
        }
        wait
    }
}

impl Drop for EndpointGroup {
    fn drop(&mut self) {
        self.start_to_withdraw();
    }
}

impl Group {
    fn offer(&self) -> EndpointOfferRequest {
        EndpointOfferRequest {
            group: self.id,
            copy: self.copy.clone(),
            slots: self
                .slots
                .iter()
                .map(|(slot, parts)| OfferedSlot {
                    slot: slot.clone(),
                    parts: parts.iter().cloned().collect(),
                })
                .collect(),
        }
    }

    async fn end(&self) {
        join_all(self.endpoints.values().map(DeviceEndpoint::end)).await;
        self.device.remove(self.copy.as_ref(), &self.endpoints);
        if let Some(daemon) = self.device.daemon()
            && self.told.load(Ordering::Relaxed)
        {
            self.tell_the_end_to(daemon).await;
        }
    }

    /// Tells the daemon until it confirms, or until the node stops: the end of
    /// the process ends its offers too.
    async fn tell_the_end_to(&self, daemon: &OwnDaemon) {
        let request = EndpointWithdrawRequest {
            group: self.id,
            copy: self.copy.clone(),
        };
        let mut delay = ReleaseDelay::default();
        while let Err(error) = daemon.withdraw(&request).await {
            tracing::debug!("the withdrawal of endpoints is not confirmed: {error}");
            if !delay.wait_unless(daemon.shutdown()).await {
                return;
            }
        }
    }
}
