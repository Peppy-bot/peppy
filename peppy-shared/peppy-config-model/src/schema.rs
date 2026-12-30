use crate::consts::PAIRING_REPLACEMENT;
use serde::{
    Deserialize, Serialize, Serializer,
    de::{
        self, Deserializer, IntoDeserializer,
        value::{self, StrDeserializer},
    },
};
use std::fmt;

/// The tag of the pairing documents, which Peppy refuses by name.
pub const PAIRING_TAG: &str = "pairing/v1";

/// Schema identifier embedded at the root of every Peppy `.json5` document.
/// The schema tag tells the daemon which document shape it is reading so the
/// strict deserializer can reject mixed-up files (e.g. a launcher that claims
/// to be a node config). Node files are always named `peppy.json5`; launcher
/// files conventionally use `peppy_launcher.json5` for standalone projects but
/// may use any `.json5` filename when listed in a repository index. Contract
/// and MCP exposure files are filename-agnostic and identified solely by their
/// schema tag. `launcher_fragment/v1` tags a fragment file: a piece
/// of a composed launcher (deployments, adjustments, core node links) that a
/// launcher's `components` reference by path and that never launches on its
/// own. `hardware/v1` tags the devices that a robot's launcher opens on the
/// computer the robot is wired to. `repository/v1` is the odd one out: it tags a repository's
/// `peppy_repository.json5` index, which declares no item of its own and
/// instead states which identities the repository publishes and where each is
/// declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(remote = "Self")]
pub enum PeppySchema {
    #[serde(rename = "node/v1")]
    NodeV1,
    #[serde(rename = "launcher/v1")]
    LauncherV1,
    #[serde(rename = "launcher_fragment/v1")]
    LauncherFragmentV1,
    #[serde(rename = "contract/v1")]
    ContractV1,
    #[serde(rename = "mcp_exposure/v1")]
    McpExposureV1,
    #[serde(rename = "hardware/v1")]
    HardwareV1,
    #[serde(rename = "repository/v1")]
    RepositoryV1,
}

impl fmt::Display for PeppySchema {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::NodeV1 => "node/v1",
            Self::LauncherV1 => "launcher/v1",
            Self::LauncherFragmentV1 => "launcher_fragment/v1",
            Self::ContractV1 => "contract/v1",
            Self::McpExposureV1 => "mcp_exposure/v1",
            Self::HardwareV1 => "hardware/v1",
            Self::RepositoryV1 => "repository/v1",
        };
        f.write_str(s)
    }
}

impl Serialize for PeppySchema {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for PeppySchema {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let tag = String::deserialize(deserializer)?;
        if tag == PAIRING_TAG {
            return Err(de::Error::custom(format!(
                "Peppy has no '{PAIRING_TAG}' documents: {PAIRING_REPLACEMENT}"
            )));
        }
        // The inherent function that `#[serde(remote = "Self")]` derives.
        Self::deserialize(tag.into_deserializer())
    }
}

impl PeppySchema {
    /// The schema that `tag` names, or `None` when Peppy reads no document of
    /// that tag.
    pub fn from_tag(tag: &str) -> Option<Self> {
        let deserializer: StrDeserializer<'_, value::Error> = tag.into_deserializer();
        <Self as Deserialize>::deserialize(deserializer).ok()
    }

    /// Deserialize a `peppy_schema` field and reject any value other
    /// than `expected`. Used as the core of the strict per-document-shape
    /// `#[serde(deserialize_with = ...)]` guards, both here and in
    /// daemon-side document parsers (peppy `daemon-config`); public so
    /// every parser shares this one guard and its error text.
    pub fn deserialize_expecting<'de, D>(deserializer: D, expected: Self) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let schema = <Self as Deserialize>::deserialize(deserializer)?;
        if schema != expected {
            return Err(de::Error::custom(format!(
                "expected peppy_schema '{expected}', got '{schema}'"
            )));
        }
        Ok(schema)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERY_SCHEMA: &[PeppySchema] = &[
        PeppySchema::NodeV1,
        PeppySchema::LauncherV1,
        PeppySchema::LauncherFragmentV1,
        PeppySchema::ContractV1,
        PeppySchema::McpExposureV1,
        PeppySchema::HardwareV1,
        PeppySchema::RepositoryV1,
    ];

    /// `Display` and the serde rename are written out separately, so this
    /// pins them to each other: a variant added to one and not the other
    /// would make a document's tag and its error text disagree.
    #[test]
    fn display_matches_the_wire_tag_for_every_variant() {
        for schema in EVERY_SCHEMA {
            let wire = serde_json::to_string(schema).expect("serializes");
            assert_eq!(wire, format!("\"{schema}\""));
            let parsed: PeppySchema = serde_json::from_str(&wire).expect("round trips");
            assert_eq!(parsed, *schema);
        }
    }

    #[test]
    fn a_tag_names_a_schema_only_when_peppy_reads_its_documents() {
        for schema in EVERY_SCHEMA {
            assert_eq!(PeppySchema::from_tag(&schema.to_string()), Some(*schema));
        }
        for tag in ["repository/v2", PAIRING_TAG] {
            assert_eq!(PeppySchema::from_tag(tag), None);
        }
    }

    #[test]
    fn rejects_an_unknown_schema_tag() {
        let error = serde_json::from_str::<PeppySchema>("\"repository/v2\"").unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("unknown variant `repository/v2`, expected one of `node/v1`"),
            "{error}"
        );
    }

    #[test]
    fn a_pairing_document_is_refused_and_sent_to_two_way_contracts() {
        let error = serde_json::from_str::<PeppySchema>("\"pairing/v1\"").unwrap_err();
        let expected = format!("Peppy has no 'pairing/v1' documents: {PAIRING_REPLACEMENT}");
        assert!(error.to_string().starts_with(&expected), "{error}");
    }
}
