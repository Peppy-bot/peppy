//! The processes that this daemon runs, and the links of their contract slots.

use super::ContractLink;
use config::node::{NodeConfig, writer_slots};
use config::write_access::{ContractKey, LinkAccess, ProcessId};
use parking_lot::Mutex;
use std::collections::BTreeMap;

/// One slot of `depends_on.contracts` of a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Slot {
    pub(super) contract: ContractKey,
    pub(super) access: LinkAccess,
}

/// The slots of `depends_on.contracts` of `node`, by their `link_id`.
pub(super) fn slots_of(node: &NodeConfig) -> BTreeMap<String, Slot> {
    let contracts = node
        .manifest
        .depends_on
        .as_ref()
        .map_or_default(|depends_on| depends_on.contracts.as_slice());
    let writers: BTreeMap<&str, LinkAccess> =
        writer_slots(contracts, node.interfaces.emitted_topics())
            .map(|slot| (slot.link_id, LinkAccess::Write(slot.write_access)))
            .collect();
    contracts
        .iter()
        .map(|contract| {
            let slot = Slot {
                contract: ContractKey::new(contract.name.as_str(), &contract.tag),
                access: writers
                    .get(contract.link_id.as_str())
                    .copied()
                    .unwrap_or(LinkAccess::Read),
            };
            (contract.link_id.clone(), slot)
        })
        .collect()
}

/// The process of one instance.
#[derive(Debug)]
struct Process {
    id: ProcessId,
    slots: BTreeMap<String, Slot>,
    links: BTreeMap<ContractLink, LinkProgress>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkProgress {
    /// The daemon of the device was asked for the link, or is going to be.
    Asked,
    /// The daemon of the device did not answer, or started again since, and is
    /// asked once it is reachable.
    Unanswered,
}

/// The processes that this daemon runs, by instance id.
#[derive(Debug, Default)]
pub(super) struct LocalProcesses(Mutex<BTreeMap<String, Process>>);

impl LocalProcesses {
    pub(super) fn start(&self, instance_id: &str, id: ProcessId, slots: BTreeMap<String, Slot>) {
        let process = Process {
            id,
            slots,
            links: BTreeMap::new(),
        };
        self.0.lock().insert(instance_id.to_owned(), process);
    }

    pub(super) fn is_running(&self, instance_id: &str) -> bool {
        self.0.lock().contains_key(instance_id)
    }

    /// Forgets the process of `instance_id` and answers its links.
    pub(super) fn end(&self, instance_id: &str) -> Vec<ContractLink> {
        self.0
            .lock()
            .remove(instance_id)
            .map_or_default(|process| process.links.into_keys().collect())
    }

    /// Forgets every process and answers their links.
    pub(super) fn end_all(&self) -> Vec<ContractLink> {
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

    /// Every link of `instance_id`.
    pub(super) fn links_of(&self, instance_id: &str) -> Vec<ContractLink> {
        self.0
            .lock()
            .get(instance_id)
            .map_or_default(|process| process.links.keys().cloned().collect())
    }

    /// Records `link`. Answers `false` when the process of the consumer ended.
    pub(super) fn link(&self, link: &ContractLink) -> bool {
        self.edit(link, |process| {
            process.links.insert(link.clone(), LinkProgress::Asked);
        })
        .is_some()
    }

    pub(super) fn unlink(&self, link: &ContractLink) {
        self.edit(link, |process| {
            process.links.remove(link);
        });
    }

    /// Whether the process of the consumer runs and is linked, or is going to be
    /// linked.
    pub(super) fn is_linked(&self, link: &ContractLink) -> bool {
        self.edit(link, |process| process.links.contains_key(link))
            .unwrap_or(false)
    }

    /// Records that the daemon of the device has to be asked for `link` again.
    /// Nothing changes when the link was removed meanwhile.
    pub(super) fn keep_unanswered(&self, link: &ContractLink) {
        self.edit(link, |process| {
            if let Some(progress) = process.links.get_mut(link) {
                *progress = LinkProgress::Unanswered;
            }
        });
    }

    /// Records that the daemon of `core_node` has to be asked for every link to
    /// one of its devices again.
    pub(super) fn keep_all_unanswered(&self, core_node: &str) {
        for process in self.0.lock().values_mut() {
            for (link, progress) in &mut process.links {
                if link.endpoint.device().core_node == core_node {
                    *progress = LinkProgress::Unanswered;
                }
            }
        }
    }

    /// The links that the daemon of `core_node` did not answer about, which the
    /// caller asks it for again.
    pub(super) fn take_unanswered(&self, core_node: &str) -> Vec<(ContractLink, LinkAccess)> {
        let mut processes = self.0.lock();
        let mut unanswered = Vec::new();
        for process in processes.values_mut() {
            for (link, progress) in &mut process.links {
                if *progress != LinkProgress::Unanswered
                    || link.endpoint.device().core_node != core_node
                {
                    continue;
                }
                let Some(slot) = process.slots.get(&link.consumer.link_id) else {
                    continue;
                };
                *progress = LinkProgress::Asked;
                unanswered.push((link.clone(), slot.access));
            }
        }
        unanswered
    }

    fn edit<T>(&self, link: &ContractLink, edit: impl FnOnce(&mut Process) -> T) -> Option<T> {
        let mut processes = self.0.lock();
        processes
            .get_mut(&link.consumer.instance.instance_id)
            .filter(|process| process.id == link.consumer.process)
            .map(edit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::node::WriteAccess;

    #[test]
    fn a_slot_that_emits_a_topic_writes_and_every_other_one_reads() {
        let node = config::node::NodeConfigParser::from_content(
            r#"{
                peppy_schema: "node/v1",
                manifest: {
                    name: "commander", tag: "v1", description: ["A test node."],
                    depends_on: { contracts: [
                        { name: "drive_link", tag: "v1", link_id: "base", write_access: "on_demand" },
                        { name: "drive_link", tag: "v1", link_id: "watched" },
                    ] },
                },
                interfaces: { topics: {
                    emits: [{ link_id: "base", name: "drive_setpoints" }],
                    consumes: [{ link_id: "watched", name: "drive_states" }],
                } },
                execution: { language: "rust", run_cmd: ["true"] },
            }"#,
        )
        .expect("a node");
        let slot = |access| Slot {
            contract: ContractKey::new("drive_link", "v1"),
            access,
        };
        assert_eq!(
            slots_of(&node),
            BTreeMap::from([
                (
                    "base".to_owned(),
                    slot(LinkAccess::Write(WriteAccess::OnDemand))
                ),
                ("watched".to_owned(), slot(LinkAccess::Read)),
            ])
        );
    }
}
