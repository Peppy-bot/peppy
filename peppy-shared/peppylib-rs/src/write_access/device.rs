//! The endpoints that this node implements.

use super::daemon::OwnDaemon;
use super::gate::WriteGate;
use super::group::EndpointGroup;
use super::watch::{LinkWatch, WriterWatch};
use crate::error::{Error, Result};
use crate::messaging::Lifetime;
use config::node::{Cardinality, ImplementsEntry, WriteAccess};
use config::runtime::{EndpointMember, EndpointRef, Name, ProducerRef};
use config::write_access::{ContractEndpoint, ContractKey, WriterRef};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

type Admission = dyn Fn(&WriterRef, WriteAccess) -> std::result::Result<(), String> + Send + Sync;

/// One endpoint of this node: a contract that it implements under one name.
/// Clones share one endpoint.
#[derive(Clone)]
pub struct DeviceEndpoint {
    name: EndpointRef,
    contract: ContractKey,
    gate: WriteGate,
    admission: Arc<Mutex<Option<Arc<Admission>>>>,
    /// `None` for the endpoint of a slot that offers one, which lasts as long
    /// as the process.
    lifetime: Option<Lifetime>,
}

impl std::fmt::Debug for DeviceEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceEndpoint")
            .field("name", &self.name)
            .field("contract", &self.contract)
            .field("gate", &self.gate)
            .finish_non_exhaustive()
    }
}

impl DeviceEndpoint {
    fn of_slot(slot: Name, contract: ContractKey, linked: bool) -> Self {
        Self {
            name: EndpointRef::of_slot(slot),
            contract,
            gate: WriteGate::of_group(None, linked),
            admission: Arc::default(),
            lifetime: None,
        }
    }

    /// An endpoint of a mock, which lasts as long as the test wants.
    #[cfg(feature = "testing")]
    pub(crate) fn of_mock(name: EndpointRef, contract: ContractKey) -> Self {
        Self {
            name,
            contract,
            gate: WriteGate::default(),
            admission: Arc::default(),
            lifetime: None,
        }
    }

    fn of_group(
        device: &ProducerRef,
        name: EndpointRef,
        contract: ContractKey,
        group: u64,
        linked: bool,
    ) -> Self {
        let shown = ContractEndpoint::new(device.clone(), name.clone(), contract.clone());
        Self {
            name,
            contract,
            gate: WriteGate::of_group(Some(group), linked),
            admission: Arc::default(),
            lifetime: Some(Lifetime::of(shown.to_string())),
        }
    }

    /// The name of the endpoint on this node.
    pub fn name(&self) -> &EndpointRef {
        &self.name
    }

    pub fn contract(&self) -> &ContractKey {
        &self.contract
    }

    /// Whether a consumer is linked to the endpoint: a node that reads its
    /// topics, writes to it or calls it. A device does the work of an endpoint,
    /// such as rendering a camera, only while one is. `false` once the endpoint
    /// is withdrawn, and always `true` in a node that runs with no daemon.
    pub fn is_linked(&self) -> bool {
        *self.gate.linked().borrow()
    }

    /// Whether a consumer is linked to the endpoint, and every change of it.
    pub fn watch_links(&self) -> LinkWatch {
        LinkWatch::new(self.gate.linked())
    }

    /// Decides which writers may be linked to this endpoint, also while it has
    /// no writer: `admit` answers `Ok` or the reason that the writer is refused
    /// with. It is asked for each link, not for each turn. Every writer is
    /// taken until it is set.
    ///
    /// Set it during setup, or before the group of the endpoint is offered: a
    /// writer that waits for the endpoint is asked about right after.
    pub fn admit_writers(
        &self,
        admit: impl Fn(&WriterRef, WriteAccess) -> std::result::Result<(), String>
        + Send
        + Sync
        + 'static,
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

    /// The writer of the endpoint and every change of it.
    pub fn watch_writer(&self) -> WriterWatch {
        WriterWatch::new(self.gate.watch(), None)
    }

    /// The endpoint itself when it is one of the slot `link_id`. The error says
    /// that the generated module of another slot got it.
    pub fn at_slot(&self, link_id: &str) -> Result<&Self> {
        if self.name.slot().as_str() == link_id {
            return Ok(self);
        }
        Err(Error::WrongSlot {
            link_id: link_id.to_owned(),
            reason: format!("`{}` is no endpoint of it", self.name),
        })
    }

    pub(crate) fn gate(&self) -> &WriteGate {
        &self.gate
    }

    pub(crate) fn lifetime(&self) -> Option<&Lifetime> {
        self.lifetime.as_ref()
    }

    pub(crate) fn admits(
        &self,
        writer: &WriterRef,
        access: WriteAccess,
    ) -> std::result::Result<(), String> {
        let admit = self
            .admission
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        admit.map_or(Ok(()), |admit| admit(writer, access))
    }

    /// Ends the endpoint: nothing is served at it, and no command to it has an
    /// effect, once the call returns.
    pub(super) async fn end(&self) {
        let lifetime = async {
            if let Some(lifetime) = &self.lifetime {
                lifetime.end().await;
            }
        };
        tokio::join!(lifetime, self.gate.close());
    }
}

/// Every [`DeviceEndpoint`] of a node. Clones share one record.
#[derive(Debug, Clone)]
pub(crate) struct DeviceEndpoints {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    device: ProducerRef,
    slots: BTreeMap<Name, Slot>,
    /// `None` in a node that runs with no daemon.
    daemon: Option<OwnDaemon>,
    open: Mutex<Open>,
}

#[derive(Debug)]
struct Slot {
    contract: ContractKey,
    cardinality: Cardinality,
}

#[derive(Debug, Default)]
struct Open {
    last_group: u64,
    groups: BTreeMap<Option<Name>, OpenGroup>,
    endpoints: BTreeMap<EndpointRef, DeviceEndpoint>,
}

#[derive(Debug)]
struct OpenGroup {
    id: u64,
    offered: bool,
}

impl DeviceEndpoints {
    /// The endpoints of a node that declares `implements` and runs as
    /// `device`. `daemon` tells which of them are linked; without one, each of
    /// them counts as linked.
    pub(crate) fn of(
        implements: &[ImplementsEntry],
        device: ProducerRef,
        daemon: Option<OwnDaemon>,
    ) -> Self {
        let contract_of =
            |slot: &ImplementsEntry| ContractKey::new(slot.name.as_str(), slot.tag.as_str());
        let endpoints = implements
            .iter()
            .filter(|slot| !slot.has_members())
            .map(|slot| {
                let endpoint = DeviceEndpoint::of_slot(
                    slot.link_id.clone(),
                    contract_of(slot),
                    daemon.is_none(),
                );
                (endpoint.name.clone(), endpoint)
            })
            .collect();
        let slots = implements
            .iter()
            .map(|slot| {
                let declared = Slot {
                    contract: contract_of(slot),
                    cardinality: slot.cardinality,
                };
                (slot.link_id.clone(), declared)
            })
            .collect();
        Self {
            shared: Arc::new(Shared {
                device,
                slots,
                daemon,
                open: Mutex::new(Open {
                    endpoints,
                    ..Open::default()
                }),
            }),
        }
    }

    /// Whether the node implements no contract.
    pub(crate) fn is_empty(&self) -> bool {
        self.shared.slots.is_empty()
    }

    /// The endpoint of the slot `link_id`, which offers one.
    pub(crate) fn at_slot(&self, link_id: &str) -> Result<DeviceEndpoint> {
        let refused = |reason: &str| Error::WrongSlot {
            link_id: link_id.to_owned(),
            reason: reason.to_owned(),
        };
        let (name, slot) = self
            .shared
            .slots
            .iter()
            .find(|(name, _)| name.as_str() == link_id)
            .ok_or_else(|| refused("this node implements no contract at it"))?;
        if !slot.cardinality.is_scalar() {
            return Err(refused(
                "it offers named endpoints, which `NodeRunner::open_endpoints` opens",
            ));
        }
        Ok(self
            .find(&EndpointRef::of_slot(name.clone()))
            .expect("the endpoint of a slot that offers one lasts as long as the node"))
    }

    /// The endpoints of the slots that offer one.
    #[cfg(feature = "testing")]
    pub(crate) fn of_scalar_slots(&self) -> Vec<DeviceEndpoint> {
        self.open()
            .endpoints
            .values()
            .filter(|endpoint| endpoint.name.member().is_none())
            .cloned()
            .collect()
    }

    /// The contract of the slot that `name` is an endpoint of, unless the slot
    /// offers no endpoint of this shape.
    #[cfg(feature = "testing")]
    pub(crate) fn contract_of(&self, name: &EndpointRef) -> Option<ContractKey> {
        self.shared
            .slots
            .get(name.slot())
            .filter(|slot| slot.cardinality.is_scalar() == name.member().is_none())
            .map(|slot| slot.contract.clone())
    }

    pub(crate) fn find(&self, name: &EndpointRef) -> Option<DeviceEndpoint> {
        self.open().endpoints.get(name).cloned()
    }

    /// Opens `parts` for `copy`, as [`NodeRunner::open_endpoints`] describes.
    ///
    /// [`NodeRunner::open_endpoints`]: crate::runtime::NodeRunner::open_endpoints
    pub(crate) fn open_group(
        &self,
        copy: Option<Name>,
        parts: &BTreeMap<String, Vec<String>>,
    ) -> Result<EndpointGroup> {
        let slots = self
            .offered_slots(parts)
            .map_err(|reason| refused(copy.as_ref(), reason))?;
        let mut open = self.open();
        if open.groups.contains_key(&copy) {
            return Err(refused(
                copy.as_ref(),
                "they are open already, and are opened again once they are withdrawn".to_owned(),
            ));
        }
        open.last_group += 1;
        let id = open.last_group;
        let endpoints: BTreeMap<EndpointRef, DeviceEndpoint> = slots
            .iter()
            .flat_map(|(slot, parts)| parts.iter().map(move |part| (slot, part)))
            .map(|(slot, part)| {
                let name = EndpointRef::of_member(
                    slot.clone(),
                    EndpointMember::new(copy.clone(), part.clone()),
                );
                let endpoint = DeviceEndpoint::of_group(
                    &self.shared.device,
                    name.clone(),
                    self.shared.slots[slot].contract.clone(),
                    id,
                    self.shared.daemon.is_none(),
                );
                (name, endpoint)
            })
            .collect();
        open.endpoints.extend(endpoints.clone());
        open.groups
            .insert(copy.clone(), OpenGroup { id, offered: false });
        drop(open);
        Ok(EndpointGroup::new(id, copy, slots, endpoints, self.clone()))
    }

    /// Every slot of the node that offers named endpoints, with its `parts`.
    /// The error is the reason that these cannot be offered.
    fn offered_slots(
        &self,
        parts: &BTreeMap<String, Vec<String>>,
    ) -> std::result::Result<BTreeMap<Name, BTreeSet<Name>>, String> {
        let mut slots: BTreeMap<Name, BTreeSet<Name>> = self
            .shared
            .slots
            .iter()
            .filter(|(_, slot)| !slot.cardinality.is_scalar())
            .map(|(name, _)| (name.clone(), BTreeSet::new()))
            .collect();
        for (slot, parts) in parts {
            let offered = slots
                .iter_mut()
                .find(|(name, _)| name.as_str() == slot)
                .map(|(_, offered)| offered)
                .ok_or_else(|| {
                    format!("`{slot}` is no implementation slot that offers named endpoints")
                })?;
            for part in parts {
                let name = Name::new(part.as_str())
                    .map_err(|error| format!("`{part}` names no endpoint of `{slot}`: {error}"))?;
                if !offered.insert(name) {
                    return Err(format!("`{slot}` offers `{part}` twice"));
                }
            }
        }
        Ok(slots)
    }

    pub(super) fn daemon(&self) -> Option<&OwnDaemon> {
        self.shared.daemon.as_ref()
    }

    pub(super) fn mark_offered(&self, copy: Option<&Name>, id: u64) {
        if let Some(group) = self.open().groups.get_mut(&copy.cloned())
            && group.id == id
        {
            group.offered = true;
        }
    }

    /// Forgets the group of `copy` and its `endpoints`, which ended.
    pub(super) fn remove(
        &self,
        copy: Option<&Name>,
        endpoints: &BTreeMap<EndpointRef, DeviceEndpoint>,
    ) {
        let mut open = self.open();
        open.groups.remove(&copy.cloned());
        open.endpoints
            .retain(|name, _| !endpoints.contains_key(name));
    }

    /// Checks at the end of setup that each slot with an endpoint at least
    /// offers one.
    pub(crate) fn check_offered(&self) -> Result<()> {
        let open = self.open();
        let is_offered = |slot: &Name| {
            open.endpoints.keys().any(|name| {
                let group = name
                    .member()
                    .and_then(|member| open.groups.get(&member.copy().cloned()));
                name.slot() == slot && group.is_some_and(|group| group.offered)
            })
        };
        self.shared
            .slots
            .iter()
            .filter(|(_, slot)| slot.cardinality == Cardinality::OneOrMore)
            .find(|(name, _)| !is_offered(name))
            .map_or(Ok(()), |(name, _)| {
                Err(Error::NoEndpointOffered {
                    link_id: name.to_string(),
                })
            })
    }

    fn open(&self) -> MutexGuard<'_, Open> {
        self.shared
            .open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

fn refused(copy: Option<&Name>, reason: String) -> Error {
    Error::EndpointsRefused {
        copy: copy.map(Name::to_string),
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::node::NodeConfigParser;
    use std::assert_matches;

    /// A simulator with one scalar slot, `scene`, and two slots of named
    /// endpoints: `cameras` with at least one, and `lidars` with any number.
    fn simulator() -> DeviceEndpoints {
        let node = NodeConfigParser::from_content(
            r#"{
                peppy_schema: "node/v1",
                manifest: {
                    name: "simulation", tag: "v1", description: ["A simulator."],
                    implements: [
                        { name: "scene", tag: "v1", link_id: "scene" },
                        { name: "camera", tag: "v1", link_id: "cameras",
                          cardinality: "one_or_more" },
                        { name: "lidar", tag: "v1", link_id: "lidars",
                          cardinality: "zero_or_more" },
                    ],
                },
                execution: { language: "rust", run_cmd: ["simulation"] },
            }"#,
        )
        .expect("the manifest parses");
        let device = ProducerRef::new("cn-robot", "simulation");
        DeviceEndpoints::of(&node.manifest.implements, device, None)
    }

    fn parts(slots: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        slots
            .iter()
            .map(|(slot, parts)| {
                let parts = parts.iter().map(|part| (*part).to_owned()).collect();
                ((*slot).to_owned(), parts)
            })
            .collect()
    }

    fn copy(name: &str) -> Name {
        Name::new(name).expect("a name")
    }

    fn reason(refused: Result<EndpointGroup>) -> String {
        match refused {
            Err(Error::EndpointsRefused { reason, .. }) => reason,
            other => panic!("not refused: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_slot_of_one_endpoint_is_found_by_its_link_id_alone() {
        let device = simulator();
        assert_eq!(device.at_slot("scene").unwrap().name().to_string(), "scene");
        for slot in ["cameras", "arms"] {
            assert_matches!(
                device.at_slot(slot),
                Err(Error::WrongSlot { link_id, .. }) if link_id == slot
            );
        }
    }

    #[tokio::test]
    async fn an_open_group_holds_the_named_endpoints_of_its_copy() {
        let device = simulator();
        let alpha = device
            .open_group(
                Some(copy("alpha")),
                &parts(&[("cameras", &["wrist", "chest"])]),
            )
            .unwrap();
        assert_eq!(alpha.copy(), Some("alpha"));
        let names: Vec<_> = alpha
            .endpoints()
            .map(|open| open.name().to_string())
            .collect();
        assert_eq!(names, ["cameras/alpha.chest", "cameras/alpha.wrist"]);
        let wrist = alpha.endpoint("cameras", "wrist").unwrap();
        assert_eq!(wrist.contract(), &ContractKey::new("camera", "v1"));
        wrist.at_slot("cameras").unwrap();
        assert_matches!(wrist.at_slot("lidars"), Err(Error::WrongSlot { .. }));
        assert_matches!(
            alpha.endpoint("lidars", "wrist"),
            Err(Error::UnknownEndpoint { .. })
        );
        assert!(device.find(wrist.name()).is_some());
        assert!(
            wrist.is_linked(),
            "a node with no daemon does the work of every endpoint"
        );
    }

    #[tokio::test]
    async fn parts_that_name_no_endpoint_are_refused() {
        let device = simulator();
        for (named, expected) in [
            (parts(&[("scene", &["wrist"])]), "`scene`"),
            (parts(&[("arms", &["wrist"])]), "`arms`"),
            (parts(&[("cameras", &["alpha.wrist"])]), "`alpha.wrist`"),
            (parts(&[("cameras", &["wrist", "wrist"])]), "twice"),
        ] {
            let reason = reason(device.open_group(Some(copy("alpha")), &named));
            assert!(reason.contains(expected), "{reason}");
        }
    }

    #[tokio::test]
    async fn a_copy_is_open_once_until_its_withdrawal_ends() {
        let device = simulator();
        let cameras = parts(&[("cameras", &["wrist"])]);
        let first = device.open_group(Some(copy("alpha")), &cameras).unwrap();
        let _beta = device.open_group(Some(copy("beta")), &cameras).unwrap();
        let _alone = device.open_group(None, &cameras).unwrap();
        let refused = reason(device.open_group(Some(copy("alpha")), &cameras));
        assert!(refused.contains("open already"), "{refused}");

        let wrist = first.endpoint("cameras", "wrist").unwrap();
        first.withdraw().await;
        assert!(!wrist.is_linked());
        assert!(wrist.lifetime().expect("a part has one").has_ended());
        assert_matches!(first.offer().await, Err(Error::EndpointsRefused { .. }));
        assert!(device.find(wrist.name()).is_none());
        device.open_group(Some(copy("alpha")), &cameras).unwrap();
    }

    #[tokio::test]
    async fn a_group_that_is_dropped_is_withdrawn() {
        let device = simulator();
        let group = device
            .open_group(Some(copy("alpha")), &parts(&[("cameras", &["wrist"])]))
            .unwrap();
        let wrist = group.endpoint("cameras", "wrist").unwrap();
        drop(group);
        wrist.lifetime().expect("a part has one").ended().await;
    }

    #[tokio::test]
    async fn setup_ends_with_an_endpoint_at_each_slot_that_needs_one() {
        let device = simulator();
        let missing = |device: &DeviceEndpoints| match device.check_offered() {
            Err(Error::NoEndpointOffered { link_id }) => link_id,
            other => panic!("not missing: {other:?}"),
        };
        assert_eq!(missing(&device), "cameras");
        let lidars = device
            .open_group(Some(copy("beta")), &parts(&[("lidars", &["base"])]))
            .unwrap();
        lidars.offer().await.unwrap();
        assert_eq!(missing(&device), "cameras");
        let cameras = device
            .open_group(Some(copy("alpha")), &parts(&[("cameras", &["wrist"])]))
            .unwrap();
        assert_eq!(missing(&device), "cameras", "open and not offered");
        cameras.offer().await.unwrap();
        device.check_offered().unwrap();
        cameras.withdraw().await;
        assert_eq!(missing(&device), "cameras");
    }
}
