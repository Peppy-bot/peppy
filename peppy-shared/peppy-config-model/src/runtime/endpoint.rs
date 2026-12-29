use super::{CopyTag, Name};
use crate::error::ParsingError;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Separates the copy from the part in the name of a member, and the slot from
/// the member in a wire segment. No [`Name`] holds it, so both split in one way.
const MEMBER_SEPARATOR: char = '.';
/// Separates the instance, the slot and the member of a link target.
const TARGET_SEPARATOR: char = '/';

/// The name of one endpoint of an implementation slot that offers several:
/// `wrist_left`, or `alpha.wrist_left` for the part of a robot that runs as the
/// copy `alpha`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EndpointMember {
    copy: Option<Name>,
    part: Name,
}

impl EndpointMember {
    pub fn new(copy: Option<Name>, part: Name) -> Self {
        Self { copy, part }
    }

    /// The robot copy that the endpoint belongs to.
    pub fn copy(&self) -> Option<&Name> {
        self.copy.as_ref()
    }

    pub fn part(&self) -> &Name {
        &self.part
    }

    /// This endpoint as a link that the fragment of `copy` writes: a part names
    /// one of the copy's own endpoints, and a name with a copy stays as it is.
    #[must_use]
    pub fn in_copy(self, copy: &Name) -> Self {
        Self {
            copy: Some(self.copy.unwrap_or_else(|| copy.clone())),
            part: self.part,
        }
    }
}

impl fmt::Display for EndpointMember {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(copy) = &self.copy {
            write!(f, "{copy}{MEMBER_SEPARATOR}")?;
        }
        write!(f, "{}", self.part)
    }
}

impl FromStr for EndpointMember {
    type Err = ParsingError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (copy, part) = match raw.split_once(MEMBER_SEPARATOR) {
            Some((copy, part)) => (Some(copy), part),
            None => (None, raw),
        };
        let name = |text: &str| {
            Name::new(text).map_err(|_| ParsingError::InvalidEndpointMember(raw.to_owned()))
        };
        Ok(Self {
            copy: copy.map(name).transpose()?,
            part: name(part)?,
        })
    }
}

impl TryFrom<String> for EndpointMember {
    type Error = ParsingError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        raw.parse()
    }
}

impl From<EndpointMember> for String {
    fn from(member: EndpointMember) -> Self {
        member.to_string()
    }
}

/// One endpoint that an instance offers: the `link_id` of its implementation
/// slot, and the member of the slot when the slot offers several. It reads and
/// prints as the end of a link target does: `leader_left_arm`,
/// `rgb_cameras/alpha.wrist_left`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EndpointRef {
    slot: Name,
    member: Option<EndpointMember>,
}

impl EndpointRef {
    /// The one endpoint of a slot that offers one.
    pub fn of_slot(slot: Name) -> Self {
        Self { slot, member: None }
    }

    /// The endpoint at which each daemon serves the daemon interface `name`.
    pub fn of_daemon_interface(name: Name) -> Self {
        Self::of_slot(name)
    }

    /// The endpoint `member` of a slot that offers several.
    pub fn of_member(slot: Name, member: EndpointMember) -> Self {
        Self {
            slot,
            member: Some(member),
        }
    }

    pub fn slot(&self) -> &Name {
        &self.slot
    }

    pub fn member(&self) -> Option<&EndpointMember> {
        self.member.as_ref()
    }

    /// The robot copy that the endpoint belongs to.
    pub fn copy(&self) -> Option<&Name> {
        self.member.as_ref()?.copy()
    }

    /// The tag of a producer that this endpoint is, when it is a part of a
    /// robot copy: the part stands for the instance that the copy has not.
    pub fn copy_tag(&self) -> Option<CopyTag> {
        let member = self.member.as_ref()?;
        Some(CopyTag {
            name: member.copy()?.clone(),
            instance_id: member.part().clone(),
        })
    }

    /// The endpoint as the one wire segment that carries it.
    pub fn to_wire_segment(&self) -> String {
        match &self.member {
            Some(member) => format!("{}{MEMBER_SEPARATOR}{member}", self.slot),
            None => self.slot.to_string(),
        }
    }

    /// Whether `segment` is the one that [`Self::to_wire_segment`] writes, told
    /// without writing it: a subscription asks for each of its messages.
    pub fn is_wire_segment(&self, segment: &str) -> bool {
        let member = self
            .member
            .iter()
            .flat_map(|member| member.copy.iter().chain([&member.part]));
        std::iter::once(&self.slot)
            .chain(member)
            .map(Name::as_str)
            .eq(segment.split(MEMBER_SEPARATOR))
    }

    /// The endpoint that [`Self::to_wire_segment`] wrote.
    pub fn from_wire_segment(segment: &str) -> Result<Self, ParsingError> {
        Self::split_at(segment, MEMBER_SEPARATOR)
    }

    /// The text that carries the endpoint of an address in a message: empty for
    /// the address of an instance alone.
    pub fn to_wire(endpoint: Option<&Self>) -> String {
        endpoint.map_or_default(Self::to_string)
    }

    /// The endpoint that [`Self::to_wire`] wrote.
    pub fn from_wire(text: &str) -> Result<Option<Self>, ParsingError> {
        (!text.is_empty()).then(|| text.parse()).transpose()
    }

    fn split_at(raw: &str, separator: char) -> Result<Self, ParsingError> {
        let (slot, member) = match raw.split_once(separator) {
            Some((slot, member)) => (slot, Some(member.parse()?)),
            None => (raw, None),
        };
        Ok(Self {
            slot: Name::new(slot)?,
            member,
        })
    }
}

impl fmt::Display for EndpointRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.slot)?;
        if let Some(member) = &self.member {
            write!(f, "{TARGET_SEPARATOR}{member}")?;
        }
        Ok(())
    }
}

impl FromStr for EndpointRef {
    type Err = ParsingError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::split_at(raw, TARGET_SEPARATOR)
    }
}

impl TryFrom<String> for EndpointRef {
    type Error = ParsingError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        raw.parse()
    }
}

impl From<EndpointRef> for String {
    fn from(endpoint: EndpointRef) -> Self {
        endpoint.to_string()
    }
}

/// What a link to a producer names, as a launcher file, a `--link` flag or a
/// command writes it: `arm_1`, `backbone_inst/leader_left_arm` or
/// `simulation_inst/rgb_cameras/alpha.wrist_left`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct LinkTarget {
    pub instance_id: Name,
    /// `None` leaves the slot open: the one slot of the instance that
    /// implements the contract of the link.
    pub endpoint: Option<EndpointRef>,
}

impl LinkTarget {
    /// This target as a link that the fragment of `copy` writes, with
    /// `instance_id` as the launch runs the instance it names.
    #[must_use]
    pub fn in_copy(self, instance_id: Name, copy: &Name) -> Self {
        Self {
            instance_id,
            endpoint: self
                .endpoint
                .map(|EndpointRef { slot, member }| EndpointRef {
                    slot,
                    member: member.map(|member| member.in_copy(copy)),
                }),
        }
    }
}

impl fmt::Display for LinkTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.instance_id)?;
        if let Some(endpoint) = &self.endpoint {
            write!(f, "{TARGET_SEPARATOR}{endpoint}")?;
        }
        Ok(())
    }
}

impl FromStr for LinkTarget {
    type Err = ParsingError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (instance_id, endpoint) = match raw.split_once(TARGET_SEPARATOR) {
            Some((instance_id, endpoint)) => (instance_id, Some(endpoint.parse()?)),
            None => (raw, None),
        };
        Ok(Self {
            instance_id: Name::new(instance_id)?,
            endpoint,
        })
    }
}

impl TryFrom<String> for LinkTarget {
    type Error = ParsingError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        raw.parse()
    }
}

impl From<LinkTarget> for String {
    fn from(target: LinkTarget) -> Self {
        target.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    fn name(raw: &str) -> Name {
        Name::new(raw).unwrap()
    }

    #[test]
    fn a_member_splits_into_its_copy_and_its_part() {
        let of_copy: EndpointMember = "alpha.wrist_left".parse().unwrap();
        assert_eq!(of_copy.copy(), Some(&name("alpha")));
        assert_eq!(of_copy.part(), &name("wrist_left"));
        assert_eq!(of_copy.to_string(), "alpha.wrist_left");

        let alone: EndpointMember = "wrist_left".parse().unwrap();
        assert_eq!(alone.copy(), None);
        assert_eq!(alone.part(), &name("wrist_left"));
        assert_eq!(alone.to_string(), "wrist_left");
    }

    #[test]
    fn a_member_with_a_blank_or_a_second_separator_is_refused() {
        for raw in [
            "",
            ".",
            "alpha.",
            ".wrist",
            "alpha.wrist.left",
            "a b",
            "a/b",
        ] {
            assert_matches!(
                raw.parse::<EndpointMember>(),
                Err(ParsingError::InvalidEndpointMember(refused)) if refused == raw
            );
        }
    }

    #[test]
    fn a_fragment_names_the_parts_of_its_own_copy() {
        let alpha = name("alpha");
        let own: EndpointMember = "wrist_left".parse().unwrap();
        assert_eq!(own.in_copy(&alpha).to_string(), "alpha.wrist_left");
        let of_another: EndpointMember = "beta.wrist_left".parse().unwrap();
        assert_eq!(of_another.in_copy(&alpha).to_string(), "beta.wrist_left");
    }

    #[test]
    fn an_endpoint_reads_back_from_its_wire_segment_and_its_text() {
        for (text, segment) in [
            ("leader_left_arm", "leader_left_arm"),
            ("rgb_cameras/wrist", "rgb_cameras.wrist"),
            ("rgb_cameras/alpha.wrist", "rgb_cameras.alpha.wrist"),
        ] {
            let endpoint: EndpointRef = text.parse().unwrap();
            assert_eq!(endpoint.to_string(), text);
            assert_eq!(endpoint.to_wire_segment(), segment);
            assert_eq!(EndpointRef::from_wire_segment(segment).unwrap(), endpoint);
        }
    }

    #[test]
    fn an_endpoint_matches_its_own_wire_segment_alone() {
        let segments = [
            "arm",
            "arm.left",
            "arm.alpha.left",
            "arm.beta.left",
            "arm.alpha.right",
            "arm2",
        ];
        for own in segments {
            let endpoint = EndpointRef::from_wire_segment(own).unwrap();
            for segment in segments.into_iter().chain(["", "_", "arm."]) {
                assert_eq!(
                    endpoint.is_wire_segment(segment),
                    segment == own,
                    "`{own}` and `{segment}`"
                );
            }
        }
    }

    #[test]
    fn a_message_carries_no_endpoint_as_an_empty_text() {
        assert_eq!(EndpointRef::to_wire(None), "");
        assert_eq!(EndpointRef::from_wire("").unwrap(), None);
        let endpoint: EndpointRef = "rgb_cameras/alpha.wrist".parse().unwrap();
        let text = EndpointRef::to_wire(Some(&endpoint));
        assert_eq!(EndpointRef::from_wire(&text).unwrap(), Some(endpoint));
        EndpointRef::from_wire("rgb_cameras/").expect_err("an empty member");
    }

    #[test]
    fn a_link_target_has_one_to_three_parts() {
        let alone: LinkTarget = "arm_1".parse().unwrap();
        assert_eq!(alone.instance_id, name("arm_1"));
        assert_eq!(alone.endpoint, None);
        for raw in [
            "arm_1",
            "backbone_inst/leader_left_arm",
            "simulation_inst/rgb_cameras/alpha.wrist_left",
        ] {
            assert_eq!(raw.parse::<LinkTarget>().unwrap().to_string(), raw);
        }
        for raw in [
            "",
            "/slot",
            "inst/",
            "inst/slot/",
            "inst/slot/a/b",
            "inst//a",
        ] {
            assert!(raw.parse::<LinkTarget>().is_err(), "`{raw}` is no target");
        }
    }

    #[test]
    fn a_target_in_a_copy_prefixes_the_member_and_never_the_slot() {
        let alpha = name("alpha");
        let shared: LinkTarget = "simulation_inst/rgb_cameras/wrist_left".parse().unwrap();
        assert_eq!(
            shared.in_copy(name("simulation_inst"), &alpha).to_string(),
            "simulation_inst/rgb_cameras/alpha.wrist_left"
        );
        let owned: LinkTarget = "backbone_inst/leader_left_arm".parse().unwrap();
        assert_eq!(
            owned
                .in_copy(name("alpha_backbone_inst"), &alpha)
                .to_string(),
            "alpha_backbone_inst/leader_left_arm"
        );
    }
}
