//! The processes of the writers that this daemon runs, and their links.

use super::WriterLink;
use config::node::{NodeConfig, WriteAccess, writer_slots};
use config::write_access::{ContractKey, ProcessId, ContractEndpoint, WriterRef};
use parking_lot::Mutex;
use std::collections::BTreeMap;

/// One writer slot of a node.
#[derive(Debug, Clone)]
pub(super) struct Slot {
    pub(super) contract: ContractKey,
    pub(super) access: WriteAccess,
}

/// The writer slots of `node`, by their `link_id`.
pub(super) fn slots_of(node: &NodeConfig) -> BTreeMap<String, Slot> {
    let contracts = node
        .manifest
        .depends_on
        .as_ref()
        .map_or_default(|depends_on| depends_on.contracts.as_slice());
    writer_slots(contracts, node.interfaces.emitted_topics())
        .map(|slot| {
            let writer = Slot {
                contract: ContractKey::new(slot.contract_name, slot.contract_tag),
                access: slot.write_access,
            };
            (slot.link_id.to_owned(), writer)
        })
        .collect()
}

/// The process of one instance that has a writer slot.
#[derive(Debug)]
struct Process {
    id: ProcessId,
    slots: BTreeMap<String, Slot>,
    links: BTreeMap<WriterLink, LinkProgress>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkProgress {
    /// The daemon of the device was asked for the link, or is going to be.
    Asked,
    /// The daemon of the device did not answer, and is asked again once it is
    /// reachable.
    Unanswered,
}

/// The running processes with a writer slot, by instance id.
#[derive(Debug, Default)]
pub(super) struct LocalWriters(Mutex<BTreeMap<String, Process>>);

impl LocalWriters {
    pub(super) fn start(&self, instance_id: &str, id: ProcessId, slots: BTreeMap<String, Slot>) {
        if slots.is_empty() {
            return;
        }
        let process = Process {
            id,
            slots,
            links: BTreeMap::new(),
        };
        self.0.lock().insert(instance_id.to_owned(), process);
    }

    /// Forgets the process of `instance_id` and answers its links.
    pub(super) fn end(&self, instance_id: &str) -> Vec<WriterLink> {
        self.0
            .lock()
            .remove(instance_id)
            .map_or_default(|process| process.links.into_keys().collect())
    }

    /// Forgets every process and answers their links.
    pub(super) fn end_all(&self) -> Vec<WriterLink> {
        std::mem::take(&mut *self.0.lock())
            .into_values()
            .flat_map(|process| process.links.into_keys())
            .collect()
    }

    pub(super) fn slot(&self, instance_id: &str, link_id: &str) -> Option<(ProcessId, Slot)> {
        let processes = self.0.lock();
        let process = processes.get(instance_id)?;
        Some((process.id, process.slots.get(link_id)?.clone()))
    }

    pub(super) fn links_of(&self, instance_id: &str, link_id: &str) -> Vec<WriterLink> {
        self.0
            .lock()
            .get(instance_id)
            .into_iter()
            .flat_map(|process| process.links.keys())
            .filter(|link| link.writer.link_id == link_id)
            .cloned()
            .collect()
    }

    /// Records the link of `writer` to `endpoint`. Answers `false` when the
    /// process of the writer ended.
    pub(super) fn link(&self, writer: &WriterRef, endpoint: &ContractEndpoint) -> bool {
        self.edit(writer, |process| {
            process
                .links
                .insert(link_of(writer, endpoint), LinkProgress::Asked);
        })
        .is_some()
    }

    pub(super) fn unlink(&self, writer: &WriterRef, endpoint: &ContractEndpoint) {
        self.edit(writer, |process| {
            process.links.remove(&link_of(writer, endpoint));
        });
    }

    /// Whether the process of `writer` runs and is linked to `endpoint`, or is
    /// going to be linked to it.
    pub(super) fn is_linked(&self, writer: &WriterRef, endpoint: &ContractEndpoint) -> bool {
        self.edit(writer, |process| {
            process.links.contains_key(&link_of(writer, endpoint))
        })
        .unwrap_or(false)
    }

    /// Records that the daemon of the device did not answer about `link`.
    /// Nothing changes when the link was removed meanwhile.
    pub(super) fn keep_unanswered(&self, link: &WriterLink) {
        self.edit(&link.writer, |process| {
            if let Some(progress) = process.links.get_mut(link) {
                *progress = LinkProgress::Unanswered;
            }
        });
    }

    /// The links that the daemon of `core_node` did not answer about, which the
    /// caller asks it for again.
    pub(super) fn take_unanswered(&self, core_node: &str) -> Vec<(WriterLink, WriteAccess)> {
        let mut processes = self.0.lock();
        let mut unanswered = Vec::new();
        for process in processes.values_mut() {
            for (link, progress) in &mut process.links {
                if *progress != LinkProgress::Unanswered
                    || link.endpoint.device.core_node != core_node
                {
                    continue;
                }
                let Some(slot) = process.slots.get(&link.writer.link_id) else {
                    continue;
                };
                *progress = LinkProgress::Asked;
                unanswered.push((link.clone(), slot.access));
            }
        }
        unanswered
    }

    fn edit<T>(&self, writer: &WriterRef, edit: impl FnOnce(&mut Process) -> T) -> Option<T> {
        let mut processes = self.0.lock();
        processes
            .get_mut(&writer.instance.instance_id)
            .filter(|process| process.id == writer.process)
            .map(edit)
    }
}

fn link_of(writer: &WriterRef, endpoint: &ContractEndpoint) -> WriterLink {
    WriterLink {
        endpoint: endpoint.clone(),
        writer: writer.clone(),
    }
}
