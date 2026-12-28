//! The endpoints that this node implements.

use super::gate::WriteGate;
use super::watch::WriterWatch;
use config::node::{NodeConfig, WriteAccess, device_slots};
use config::write_access::{ContractKey, WriterRef};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

type Admission = dyn Fn(&WriterRef, WriteAccess) -> Result<(), String> + Send + Sync;

/// One contract that this node implements and whose commands it consumes.
/// Clones share one endpoint.
#[derive(Clone)]
pub struct DeviceEndpoint {
    contract: ContractKey,
    gate: WriteGate,
    admission: Arc<Mutex<Option<Arc<Admission>>>>,
}

impl std::fmt::Debug for DeviceEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceEndpoint")
            .field("contract", &self.contract)
            .field("gate", &self.gate)
            .finish_non_exhaustive()
    }
}

impl DeviceEndpoint {
    pub(crate) fn new(contract: ContractKey) -> Self {
        Self {
            contract,
            gate: WriteGate::default(),
            admission: Arc::default(),
        }
    }

    /// Decides which writers may be linked to this node, also while it has no
    /// writer: `admit` answers `Ok` or the reason that the writer is refused
    /// with. It is asked for each link, not for each turn. Every writer is
    /// taken until it is set.
    ///
    /// Set it during setup: a writer that waits for this node is asked about
    /// as soon as setup returns.
    pub fn admit_writers(
        &self,
        admit: impl Fn(&WriterRef, WriteAccess) -> Result<(), String> + Send + Sync + 'static,
    ) {
        *self
            .admission
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(admit));
    }

    /// The writer whose commands this node takes now, or `None`.
    pub fn writer(&self) -> Option<WriterRef> {
        self.gate.writer()
    }

    /// The writer of this node and every change of it.
    pub fn watch_writer(&self) -> WriterWatch {
        WriterWatch::new(self.gate.watch(), None)
    }

    pub fn contract(&self) -> &ContractKey {
        &self.contract
    }

    pub(crate) fn gate(&self) -> &WriteGate {
        &self.gate
    }

    pub(crate) fn admits(&self, writer: &WriterRef, access: WriteAccess) -> Result<(), String> {
        let admit = self
            .admission
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        admit.map_or(Ok(()), |admit| admit(writer, access))
    }
}

/// Every [`DeviceEndpoint`] of a node, by the `link_id` of its implementation
/// slot.
#[derive(Debug, Clone, Default)]
pub(crate) struct DeviceEndpoints(Arc<BTreeMap<String, DeviceEndpoint>>);

impl DeviceEndpoints {
    pub(crate) fn of(node: &NodeConfig) -> Self {
        let slots = device_slots(&node.manifest.implements, node.interfaces.consumed_topics());
        Self(Arc::new(
            slots
                .map(|slot| {
                    let contract = ContractKey::new(slot.name.as_str(), slot.tag.as_str());
                    (slot.link_id.clone(), DeviceEndpoint::new(contract))
                })
                .collect(),
        ))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn at(&self, link_id: &str) -> Option<&DeviceEndpoint> {
        self.0.get(link_id)
    }

    pub(crate) fn implementing(&self, contract: &ContractKey) -> Option<&DeviceEndpoint> {
        self.0
            .values()
            .find(|endpoint| endpoint.contract == *contract)
    }
}
