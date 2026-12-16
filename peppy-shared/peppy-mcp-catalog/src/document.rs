//! The `mcp_exposure/v1` document model: what an author writes to publish
//! selected members of pinned contracts and of daemon interfaces over MCP.
//!
//! Parsing establishes every document-level rule (a non-empty target set,
//! one source per target, per-target member selection, unique public names,
//! policy cross-field rules), so a value of [`McpExposure`] is coherent on
//! its own. Checking it against the contracts and interfaces it names is
//! [`build_exposure_bundle`]'s job.
//!
//! [`build_exposure_bundle`]: crate::build_exposure_bundle

use crate::policy::{
    ActionOperation, ContentPolicies, FreshnessPolicy, GoalBound, ImageCodec, ImageRepresentation,
    OversizePolicy, ServiceOperation, UpdatePolicy,
};
use indexmap::IndexMap;
use peppy_config_model::fingerprint::ManifestFingerprint;
use peppy_config_model::repo_node_id::{validate_repo_node_name, validate_repo_node_tag};
use peppy_config_model::runtime::Name;
use peppy_config_model::schema::PeppySchema;
use serde::{
    Deserialize, Serialize,
    de::{self, Deserializer},
};
use std::collections::HashSet;
use std::num::NonZeroU64;

/// The argument every tool of a per-robot surface takes: the robot's name,
/// as the listing tool reports it under this key.
pub const ROBOT_ARGUMENT: &str = "robot";

/// The fields every robot's listing entry carries, which a `describe` key
/// cannot take.
pub const LISTING_FIELDS: [&str; 5] = [ROBOT_ARGUMENT, "tools", "resources", "members", "notes"];

/// Reject any `peppy_schema` value other than `mcp_exposure/v1` so a node,
/// launcher, or contract document cannot parse as an exposure.
fn deserialize_mcp_exposure_v1_schema<'de, D>(deserializer: D) -> Result<PeppySchema, D::Error>
where
    D: Deserializer<'de>,
{
    PeppySchema::deserialize_expecting(deserializer, PeppySchema::McpExposureV1)
}

/// An MCP exposure document (`peppy_schema: "mcp_exposure/v1"`): the
/// allowlist that turns selected members of pinned Peppy contracts and of
/// daemon interfaces into a public MCP surface. The document carries
/// selection, public naming, prose, and operational policy only; every
/// request and response shape is derived from the referenced contracts and
/// interfaces, so the internal and external definitions cannot drift apart.
/// Anything not named here stays private.
///
/// Exposure documents take the contract shape in the repository: a tagged
/// manifest, indexed by name and tag, sha256-pinned wherever referenced.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(try_from = "RawMcpExposure", into = "RawMcpExposure")]
pub struct McpExposure {
    pub peppy_schema: PeppySchema,
    pub manifest: ExposureManifest,
    pub server: ServerIdentity,
    pub surface: ExposureSurface,
    /// The record of the state-changing calls the endpoint takes, when the
    /// document declares one.
    pub call_record: Option<CallRecord>,
}

/// A tool that answers the last calls of every tool of the exposure that is
/// not read-only, newest first: who called what, with what, and how it
/// ended. The endpoint keeps the record in memory for the life of the
/// process, and the tool itself leaves no entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CallRecord {
    pub tool: PublicName,
    #[serde(deserialize_with = "deserialize_prose")]
    pub description: String,
    /// How many calls the endpoint keeps, 1 to [`CALL_RECORD_MAX_KEEP`].
    #[serde(deserialize_with = "deserialize_keep")]
    pub keep: u32,
}

/// The most calls a record keeps.
pub const CALL_RECORD_MAX_KEEP: u32 = 1000;

fn deserialize_keep<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let keep = u32::deserialize(deserializer)?;
    if keep == 0 || keep > CALL_RECORD_MAX_KEEP {
        return Err(de::Error::custom(format!(
            "`keep` must be between 1 and {CALL_RECORD_MAX_KEEP}, got {keep}"
        )));
    }
    Ok(keep)
}

/// What an exposure publishes: the targets a launcher fills, or the robots
/// of a stack, each filling every target.
#[derive(Debug, Clone, PartialEq)]
pub enum ExposureSurface {
    /// Each contract target is filled by the instance a launcher binds to
    /// its contract slot, each daemon target by the daemon that started the
    /// server, and a call carries the member's own request alone.
    Fixed {
        targets: IndexMap<String, ExposureTarget>,
    },
    /// Every target is a contract target filled by the robots of the
    /// stack, and every call names its robot with [`ROBOT_ARGUMENT`].
    PerRobot {
        robots: RobotSurface,
        targets: IndexMap<String, RobotTarget>,
    },
}

impl ExposureSurface {
    /// Every target in document order, each with the argument a call names
    /// its member by on a target a robot fills any number of times.
    pub fn targets(&self) -> Vec<(&String, &ExposureTarget, Option<&ArgumentName>)> {
        match self {
            Self::Fixed { targets } => targets
                .iter()
                .map(|(target_name, selection)| (target_name, selection, None))
                .collect(),
            Self::PerRobot { targets, .. } => targets
                .iter()
                .map(|(target_name, target)| {
                    (target_name, &target.selection, target.argument.as_ref())
                })
                .collect(),
        }
    }
}

/// One target of a per-robot surface: the members it selects, and how a
/// robot fills it.
#[derive(Debug, Clone, PartialEq)]
pub struct RobotTarget {
    pub selection: ExposureTarget,
    /// The argument that names the member a call addresses on a target a
    /// robot fills any number of times (a camera). A target without one is
    /// filled at most once per robot.
    pub argument: Option<ArgumentName>,
}

/// Wire shape of [`McpExposure`]. Deserialization funnels through
/// `TryFrom<RawMcpExposure>` so the document-level coherence rules (non-empty
/// target set, per-target member selection, unique public names, policy
/// cross-field rules) hold on every parsed value, and a target's `argument`
/// reaches the parsed document on a per-robot surface alone.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMcpExposure {
    #[serde(deserialize_with = "deserialize_mcp_exposure_v1_schema")]
    peppy_schema: PeppySchema,
    manifest: ExposureManifest,
    server: ServerIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    robots: Option<RobotSurface>,
    #[serde(deserialize_with = "deserialize_targets")]
    targets: IndexMap<String, RawExposureTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    call_record: Option<CallRecord>,
}

impl TryFrom<RawMcpExposure> for McpExposure {
    type Error = String;

    fn try_from(raw: RawMcpExposure) -> Result<Self, String> {
        if raw.targets.is_empty() {
            return Err("an MCP exposure must select at least one target".to_string());
        }
        let mut public_names: HashSet<String> = HashSet::new();
        let mut claim = |name: &str| -> Result<(), String> {
            if !public_names.insert(name.to_owned()) {
                return Err(format!(
                    "public name `{name}` is declared more than once; resource and tool \
                     names share one namespace across the exposure"
                ));
            }
            Ok(())
        };
        let surface = match raw.robots {
            None => ExposureSurface::Fixed {
                targets: fixed_targets(raw.targets)?,
            },
            Some(robots) => {
                let targets = per_robot_targets(raw.targets)?;
                robots.check_coherence(&targets)?;
                claim(robots.list.tool.as_str())?;
                ExposureSurface::PerRobot { robots, targets }
            }
        };
        for (_, selection, _) in surface.targets() {
            for name in selection.public_names() {
                claim(name)?;
            }
        }
        if let Some(record) = &raw.call_record {
            claim(record.tool.as_str())?;
        }
        Ok(Self {
            peppy_schema: raw.peppy_schema,
            manifest: raw.manifest,
            server: raw.server,
            surface,
            call_record: raw.call_record,
        })
    }
}

impl From<McpExposure> for RawMcpExposure {
    fn from(exposure: McpExposure) -> Self {
        let (robots, targets) = match exposure.surface {
            ExposureSurface::Fixed { targets } => (
                None,
                targets
                    .into_iter()
                    .map(|(target_name, selection)| {
                        (target_name, RawExposureTarget::new(selection, None))
                    })
                    .collect(),
            ),
            ExposureSurface::PerRobot { robots, targets } => (
                Some(robots),
                targets
                    .into_iter()
                    .map(|(target_name, target)| {
                        (
                            target_name,
                            RawExposureTarget::new(target.selection, target.argument),
                        )
                    })
                    .collect(),
            ),
        };
        Self {
            peppy_schema: exposure.peppy_schema,
            manifest: exposure.manifest,
            server: exposure.server,
            robots,
            targets,
            call_record: exposure.call_record,
        }
    }
}

/// The targets of a fixed surface, each held to the rules a target follows.
fn fixed_targets(
    raw: IndexMap<String, RawExposureTarget>,
) -> Result<IndexMap<String, ExposureTarget>, String> {
    raw.into_iter()
        .map(|(target_name, target)| {
            let (selection, argument) = target.split(&target_name)?;
            if argument.is_some() {
                return Err(format!(
                    "target `{target_name}` declares `argument`, which names the member a call \
                     addresses on a per-robot surface; declare `robots` or remove it"
                ));
            }
            selection.check_coherence(&target_name)?;
            Ok((target_name, selection))
        })
        .collect()
}

/// The targets of a per-robot surface, each held to the rules a target
/// follows and to the name the robot's own argument takes.
fn per_robot_targets(
    raw: IndexMap<String, RawExposureTarget>,
) -> Result<IndexMap<String, RobotTarget>, String> {
    raw.into_iter()
        .map(|(target_name, target)| {
            let (selection, argument) = target.split(&target_name)?;
            if let TargetSource::Daemon(interface) = &selection.source {
                return Err(format!(
                    "target `{target_name}` names daemon interface `{interface}` on a per-robot \
                     surface, where every tool is routed by `{ROBOT_ARGUMENT}`; a daemon target \
                     belongs in an exposure without `robots`"
                ));
            }
            if argument
                .as_ref()
                .is_some_and(|argument| argument.as_str() == ROBOT_ARGUMENT)
            {
                return Err(format!(
                    "target `{target_name}` declares `argument: \"{ROBOT_ARGUMENT}\"`, the name \
                     every call names its robot with; give the target's argument another name"
                ));
            }
            selection.check_coherence(&target_name)?;
            Ok((
                target_name,
                RobotTarget {
                    selection,
                    argument,
                },
            ))
        })
        .collect()
}

/// Deserialize the target map, rejecting duplicate target names and names
/// that could not serve as the `link_id` of a contract slot.
fn deserialize_targets<'de, D>(
    deserializer: D,
) -> Result<IndexMap<String, RawExposureTarget>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_unique_map(
        deserializer,
        "a map of target names to exposure targets",
        "target",
        |name| validate_repo_node_name(name, "target name"),
    )
}

/// Deserialize a document-order map, running `check_key` on each key and
/// rejecting duplicates as ``duplicate {key_label} `{key}` ``.
fn deserialize_unique_map<'de, D, V>(
    deserializer: D,
    expecting: &'static str,
    key_label: &'static str,
    check_key: impl Fn(&str) -> Result<(), String>,
) -> Result<IndexMap<String, V>, D::Error>
where
    D: Deserializer<'de>,
    V: Deserialize<'de>,
{
    struct UniqueMapVisitor<F, V> {
        expecting: &'static str,
        key_label: &'static str,
        check_key: F,
        value: std::marker::PhantomData<V>,
    }

    impl<'de, F, V> de::Visitor<'de> for UniqueMapVisitor<F, V>
    where
        F: Fn(&str) -> Result<(), String>,
        V: Deserialize<'de>,
    {
        type Value = IndexMap<String, V>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(self.expecting)
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: de::MapAccess<'de>,
        {
            let mut entries = IndexMap::new();
            while let Some((key, value)) = map.next_entry::<String, V>()? {
                (self.check_key)(&key).map_err(de::Error::custom)?;
                if entries.insert(key.clone(), value).is_some() {
                    return Err(de::Error::custom(format!(
                        "duplicate {} `{key}`",
                        self.key_label
                    )));
                }
            }
            Ok(entries)
        }
    }

    deserializer.deserialize_map(UniqueMapVisitor {
        expecting,
        key_label,
        check_key,
        value: std::marker::PhantomData,
    })
}

/// Identity of an exposure document: the `name:tag` a launcher lists it by,
/// plus descriptive labels for discovery and filtering.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExposureManifest {
    pub name: Name,
    #[serde(deserialize_with = "deserialize_tag")]
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
}

/// Enforce the repo-ID tag rules on a tag at parse time, so a `name`/`tag`
/// pair from an exposure or one of its contract references matches
/// repository items the same way everywhere.
fn deserialize_tag<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let tag = String::deserialize(deserializer)?;
    validate_repo_node_tag(&tag, "tag").map_err(de::Error::custom)?;
    Ok(tag)
}

/// Server-level identity advertised to MCP clients through `server/discover`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ServerIdentity {
    #[serde(deserialize_with = "deserialize_prose")]
    pub title: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_prose"
    )]
    pub instructions: Option<String>,
}

/// A reference to the contract a target draws its members from. Contract
/// membership is frozen per tag, so `name:tag` identifies the members the
/// target selects. The `sha256` is an author pin with the semantics pins have
/// elsewhere in peppy: when present, the resolved document's bytes must
/// fingerprint to it; when absent, the bytes the deployment pins are the
/// ones the exposure is validated against.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PinnedContractRef {
    pub name: Name,
    #[serde(deserialize_with = "deserialize_tag")]
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<ManifestFingerprint>,
}

/// A reference to an interface of the peppy daemon a target draws its
/// members from. The interface is compiled into peppy, which serves one tag
/// of it, so the reference names it by `name:tag` and is never pinned.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DaemonInterfaceRef {
    pub name: Name,
    pub tag: String,
}

impl std::fmt::Display for DaemonInterfaceRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.name, self.tag)
    }
}

/// Wire shape of [`DaemonInterfaceRef`]: a `sha256` is read so that its
/// refusal names the target and says why, rather than reading as an
/// unknown field.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDaemonInterfaceRef {
    name: Name,
    #[serde(deserialize_with = "deserialize_tag")]
    tag: String,
    #[serde(default, skip_serializing)]
    sha256: Option<de::IgnoredAny>,
}

/// Where a target draws its members from: a contract that node instances
/// implement, or an interface that the peppy daemon serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetSource {
    /// A contract slot of the deployment, which the launcher fills.
    Contract(PinnedContractRef),
    /// An interface of the daemon that started the server. It takes no
    /// slot: the launcher gives the target a scope instead.
    Daemon(DaemonInterfaceRef),
}

impl TargetSource {
    /// The contract the target names, for a contract target.
    pub fn contract(&self) -> Option<&PinnedContractRef> {
        match self {
            Self::Contract(contract) => Some(contract),
            Self::Daemon(_) => None,
        }
    }

    /// The daemon interface the target names, for a daemon target.
    pub fn daemon(&self) -> Option<&DaemonInterfaceRef> {
        match self {
            Self::Contract(_) => None,
            Self::Daemon(interface) => Some(interface),
        }
    }
}

/// The source as messages name it: ``contract `name:tag` `` or
/// ``daemon interface `name:tag` ``.
impl std::fmt::Display for TargetSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Contract(contract) => {
                write!(f, "contract `{}:{}`", contract.name, contract.tag)
            }
            Self::Daemon(interface) => write!(f, "daemon interface `{interface}`"),
        }
    }
}

/// One logical target: the source it draws from and the members it makes
/// public. The key of a contract target in the surface's target map becomes
/// the `link_id` of the contract slot a deployment serving the exposure
/// declares, so the launcher decides which concrete instance fills it. The
/// key of a daemon target names the scope the launcher gives it.
#[derive(Debug, Clone, PartialEq)]
pub struct ExposureTarget {
    pub source: TargetSource,
    pub topics: Vec<TopicExposure>,
    pub services: Vec<ServiceExposure>,
    pub actions: Vec<ActionExposure>,
}

/// Wire shape of one target: an [`ExposureTarget`] with its source as the
/// two keys an author writes, plus the `argument` a per-robot surface's
/// target takes.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExposureTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    contract: Option<PinnedContractRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daemon: Option<RawDaemonInterfaceRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    argument: Option<ArgumentName>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    topics: Vec<TopicExposure>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    services: Vec<ServiceExposure>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    actions: Vec<ActionExposure>,
}

impl RawExposureTarget {
    fn new(selection: ExposureTarget, argument: Option<ArgumentName>) -> Self {
        let (contract, daemon) = match selection.source {
            TargetSource::Contract(contract) => (Some(contract), None),
            TargetSource::Daemon(interface) => (
                None,
                Some(RawDaemonInterfaceRef {
                    name: interface.name,
                    tag: interface.tag,
                    sha256: None,
                }),
            ),
        };
        Self {
            contract,
            daemon,
            argument,
            topics: selection.topics,
            services: selection.services,
            actions: selection.actions,
        }
    }

    /// The members the target selects from its one source, apart from the
    /// argument a call names one of them by, which only a per-robot surface
    /// takes.
    fn split(self, target_name: &str) -> Result<(ExposureTarget, Option<ArgumentName>), String> {
        let source = match (self.contract, self.daemon) {
            (Some(contract), None) => TargetSource::Contract(contract),
            (None, Some(daemon)) => {
                if daemon.sha256.is_some() {
                    return Err(format!(
                        "target `{target_name}` pins daemon interface `{}:{}` with `sha256`; a \
                         daemon interface is compiled into peppy and is never pinned, so remove \
                         `sha256`",
                        daemon.name, daemon.tag
                    ));
                }
                TargetSource::Daemon(DaemonInterfaceRef {
                    name: daemon.name,
                    tag: daemon.tag,
                })
            }
            (Some(_), Some(_)) => {
                return Err(format!(
                    "target `{target_name}` names both `contract` and `daemon`; a target draws \
                     its members from one source: a contract that node instances implement, or a \
                     daemon interface that peppy serves"
                ));
            }
            (None, None) => {
                return Err(format!(
                    "target `{target_name}` names no source; give it `contract: {{ name, tag }}` \
                     for the members of a contract, or `daemon: {{ name, tag }}` for the members \
                     of a daemon interface"
                ));
            }
        };
        Ok((
            ExposureTarget {
                source,
                topics: self.topics,
                services: self.services,
                actions: self.actions,
            },
            self.argument,
        ))
    }
}

impl ExposureTarget {
    /// The document-level rules a single target must satisfy, with
    /// `target_name` naming the target in every error.
    fn check_coherence(&self, target_name: &str) -> Result<(), String> {
        if self.topics.is_empty() && self.services.is_empty() && self.actions.is_empty() {
            return Err(format!(
                "target `{target_name}` selects no members; list at least one topic, service, \
                 or action"
            ));
        }
        // Several resources may read one topic, each with its own name and
        // representation; a service or action member is one tool.
        check_unique_members(
            target_name,
            "service",
            self.services.iter().map(|s| s.member.as_str()),
        )?;
        check_unique_members(
            target_name,
            "action",
            self.actions.iter().map(|a| a.member.as_str()),
        )?;
        for topic in &self.topics {
            topic.check_coherence(target_name)?;
        }
        for service in &self.services {
            service.check_coherence(target_name)?;
        }
        for action in &self.actions {
            action.check_coherence(target_name)?;
        }
        Ok(())
    }

    /// Every public resource and tool name this target declares, in
    /// document order: each topic's resource and then its picture tool, the
    /// service tools, the action tools.
    fn public_names(&self) -> impl Iterator<Item = &str> {
        self.topics
            .iter()
            .flat_map(|t| {
                std::iter::once(t.resource.as_str())
                    .chain(t.picture.iter().map(|picture| picture.tool.as_str()))
            })
            .chain(self.services.iter().map(|s| s.tool.as_str()))
            .chain(self.actions.iter().map(|a| a.tool.as_str()))
    }
}

fn check_unique_members<'a>(
    target_name: &str,
    kind: &'static str,
    members: impl Iterator<Item = &'a str>,
) -> Result<(), String> {
    let mut seen = HashSet::new();
    for member in members {
        if !seen.insert(member) {
            return Err(format!(
                "target `{target_name}` selects {kind} member `{member}` more than once"
            ));
        }
    }
    Ok(())
}

/// A topic member exposed as an MCP resource. The server maintains the
/// latest policy-approved snapshot of the linked Peppy topic; clients read
/// the resource to obtain it and subscribe to be told when it changes. A
/// topic with a `jpeg` representation can also publish its picture through
/// a tool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TopicExposure {
    #[serde(deserialize_with = "deserialize_member")]
    pub member: String,
    pub resource: PublicName,
    #[serde(deserialize_with = "deserialize_prose")]
    pub description: String,
    pub freshness: FreshnessPolicy,
    pub update: UpdatePolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub representation: Option<ImageRepresentation>,
    /// Cap on the size of the published snapshot content, in bytes: the
    /// serialized document plus, under a representation, the base64 text of
    /// the blob. Applies after representation policies run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_result_bytes: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_oversize: Option<OversizePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<PictureTool>,
}

/// A tool that answers with the picture of a topic's latest snapshot: the
/// frame as an image a model looks at, beside the rest of the message. It
/// reads the snapshot its topic's resource serves and sends nothing to the
/// Peppy graph.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PictureTool {
    pub tool: PublicName,
    #[serde(deserialize_with = "deserialize_prose")]
    pub description: String,
}

impl TopicExposure {
    /// The policies that shape the snapshot a read serves.
    pub fn content_policies(&self) -> ContentPolicies<'_> {
        ContentPolicies {
            representation: self.representation.as_ref(),
            max_result_bytes: self.max_result_bytes,
            on_oversize: self.on_oversize,
        }
    }

    fn check_coherence(&self, target_name: &str) -> Result<(), String> {
        let context = format!("target `{target_name}` topic `{}`", self.member);
        self.content_policies().check_coherence(&context)?;
        if self.picture.is_none() {
            return Ok(());
        }
        let reason = match self.representation.as_ref().map(ImageRepresentation::codec) {
            Some(ImageCodec::Jpeg) => return Ok(()),
            Some(ImageCodec::Png) => {
                return Err(format!(
                    "{context}: a `picture` tool answers each call with a picture, and a `png` \
                     grid of no cells is the document alone; remove `picture` and read the grid \
                     picture from the resource `{}`",
                    self.resource
                ));
            }
            Some(ImageCodec::Png16) => {
                "a `png16` representation publishes 16-bit samples, which are data"
            }
            Some(ImageCodec::Raw) => {
                "a `raw` representation publishes the frame bytes untouched, which are data"
            }
            None => "the topic declares no `representation`, so it publishes no frame",
        };
        Err(format!(
            "{context}: `picture` requires `representation.image: \"jpeg\"`, the picture a model \
             looks at; {reason}"
        ))
    }
}

/// A service member exposed as an MCP tool that completes within one
/// request. A service whose response carries a frame can answer it as a
/// picture: under a `representation`, the frame is published in the
/// representation's codec as an image block beside the rest of the
/// response, which is the document.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ServiceExposure {
    #[serde(deserialize_with = "deserialize_member")]
    pub member: String,
    pub tool: PublicName,
    #[serde(deserialize_with = "deserialize_prose")]
    pub description: String,
    pub operation: ServiceOperation,
    pub deadline_ms: NonZeroU64,
    /// Inclusive numeric bounds narrowing request fields of the contract
    /// shape, keyed by field name. The derived schema keeps the contract's
    /// types; the bounds are reflected into the published input schema as
    /// `minimum`/`maximum`.
    #[serde(
        default,
        skip_serializing_if = "IndexMap::is_empty",
        deserialize_with = "deserialize_restrict"
    )]
    pub restrict: IndexMap<String, RestrictBounds>,
    /// The image representation of a response that carries a frame; its
    /// fields name members of the response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub representation: Option<ImageRepresentation>,
    /// Cap on the serialized size of the tool result content, in bytes:
    /// the serialized document plus, under a representation, the base64
    /// text of the blob. A response exceeding it is reported as a tool
    /// error, unless `on_oversize` downscales it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_result_bytes: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_oversize: Option<OversizePolicy>,
}

impl ServiceExposure {
    /// The policies that shape the answer a call receives.
    pub fn content_policies(&self) -> ContentPolicies<'_> {
        ContentPolicies {
            representation: self.representation.as_ref(),
            max_result_bytes: self.max_result_bytes,
            on_oversize: self.on_oversize,
        }
    }

    fn check_coherence(&self, target_name: &str) -> Result<(), String> {
        self.content_policies()
            .check_coherence(&format!("target `{target_name}` service `{}`", self.member))?;
        for (field, bounds) in &self.restrict {
            let context = format!(
                "target `{target_name}` service `{}`: `restrict.{field}`",
                self.member
            );
            if bounds.min.is_none() && bounds.max.is_none() {
                return Err(format!("{context} must set `min`, `max`, or both"));
            }
            // An empty range is a mistake in the document itself, so it is
            // caught here rather than when the bounds meet the contract's
            // member type. Comparing as `f64` covers the three
            // `serde_json::Number` variants with one rule.
            if let (Some(min), Some(max)) = (&bounds.min, &bounds.max)
                && let (Some(min), Some(max)) = (min.as_f64(), max.as_f64())
                && min > max
            {
                return Err(format!(
                    "{context}: `min` ({min}) is greater than `max` ({max})"
                ));
            }
        }
        Ok(())
    }
}

/// Deserialize a `restrict` map, rejecting duplicate, blank, and padded
/// field names: the key is matched against the request format's root
/// members, so it must be the member name exactly.
fn deserialize_restrict<'de, D>(
    deserializer: D,
) -> Result<IndexMap<String, RestrictBounds>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_unique_map(
        deserializer,
        "a map of request field names to bounds",
        "`restrict` field",
        |field| check_identifier(field, "`restrict` field name"),
    )
}

/// Inclusive numeric bounds on one request field. At least one bound must be
/// set.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RestrictBounds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<serde_json::Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<serde_json::Number>,
}

/// An action member exposed as an MCP tool backed by the MCP Tasks
/// extension: the call returns a task handle, action feedback drives the
/// observable task state, and cancellation forwards to the action's cancel
/// path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "RawActionExposure", into = "RawActionExposure")]
pub struct ActionExposure {
    pub member: String,
    pub tool: PublicName,
    pub description: String,
    pub operation: ActionOperation,
    pub safety_sensitive: bool,
    /// When set, the task pauses in `input_required` until the client
    /// confirms via `tasks/update` before the goal is sent.
    pub confirmation_required: bool,
    /// What bounds the goal: the document's `deadline_ms` or
    /// `progress_timeout_ms`.
    pub bound: GoalBound,
}

impl ActionExposure {
    fn check_coherence(&self, target_name: &str) -> Result<(), String> {
        self.bound.check_confirmation(
            &format!("target `{target_name}` action `{}`", self.member),
            self.confirmation_required,
        )
    }
}

/// Wire shape of [`ActionExposure`]: the goal's bound is one of two fields,
/// which parsing turns into a [`GoalBound`].
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawActionExposure {
    #[serde(deserialize_with = "deserialize_member")]
    member: String,
    tool: PublicName,
    #[serde(deserialize_with = "deserialize_prose")]
    description: String,
    operation: ActionOperation,
    #[serde(default, skip_serializing_if = "is_false")]
    safety_sensitive: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    confirmation_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deadline_ms: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    progress_timeout_ms: Option<NonZeroU64>,
}

impl TryFrom<RawActionExposure> for ActionExposure {
    type Error = String;

    fn try_from(raw: RawActionExposure) -> Result<Self, String> {
        let bound = GoalBound::from_fields(
            &format!("action `{}`", raw.member),
            raw.deadline_ms,
            raw.progress_timeout_ms,
        )?;
        Ok(Self {
            member: raw.member,
            tool: raw.tool,
            description: raw.description,
            operation: raw.operation,
            safety_sensitive: raw.safety_sensitive,
            confirmation_required: raw.confirmation_required,
            bound,
        })
    }
}

impl From<ActionExposure> for RawActionExposure {
    fn from(exposure: ActionExposure) -> Self {
        let (deadline_ms, progress_timeout_ms) = exposure.bound.to_fields();
        Self {
            member: exposure.member,
            tool: exposure.tool,
            description: exposure.description,
            operation: exposure.operation,
            safety_sensitive: exposure.safety_sensitive,
            confirmation_required: exposure.confirmation_required,
            deadline_ms,
            progress_timeout_ms,
        }
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde calls a `skip_serializing_if` function with a reference"
)]
fn is_false(value: &bool) -> bool {
    !value
}

/// What makes an exposure a per-robot surface: the tool that lists the
/// robots, and what the listing reports of each robot beyond the targets it
/// fills. Every call names its robot with [`ROBOT_ARGUMENT`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RobotSurface {
    pub list: ListTool,
    /// What the listing reports of each robot, keyed by the field the report
    /// carries it under, in document order.
    #[serde(
        default,
        skip_serializing_if = "IndexMap::is_empty",
        deserialize_with = "deserialize_describe"
    )]
    pub describe: IndexMap<String, Describe>,
}

impl RobotSurface {
    fn check_coherence(&self, targets: &IndexMap<String, RobotTarget>) -> Result<(), String> {
        for (key, describe) in &self.describe {
            if LISTING_FIELDS.contains(&key.as_str()) {
                return Err(format!(
                    "`robots.describe` key `{key}` is a field every listing entry carries \
                     (`{}`); choose another key",
                    LISTING_FIELDS.join("`, `")
                ));
            }
            let Some(target) = targets.get(&describe.target) else {
                return Err(format!(
                    "`robots.describe.{key}` names target `{}`, which the exposure does not \
                     declare",
                    describe.target
                ));
            };
            if target.argument.is_some() {
                return Err(format!(
                    "`robots.describe.{key}` names target `{}`, which a robot fills any number \
                     of times; the listing describes a robot through a target it fills once",
                    describe.target
                ));
            }
            if !target
                .selection
                .services
                .iter()
                .any(|service| service.member == describe.service)
            {
                return Err(format!(
                    "`robots.describe.{key}` names service `{}` of target `{}`, which the \
                     target does not select as a tool",
                    describe.service, describe.target
                ));
            }
        }
        Ok(())
    }
}

/// The tool that lists the robots of the stack, with what each one fills.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ListTool {
    pub tool: PublicName,
    #[serde(deserialize_with = "deserialize_prose")]
    pub description: String,
}

/// One thing the listing reports of each robot: the response of a service,
/// called when the robot is listed and read through a target the robot
/// fills once.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "RawDescribe")]
pub struct Describe {
    pub target: String,
    pub service: String,
}

/// Wire shape of [`Describe`], which parsing holds to the rules a target
/// name and a member name follow.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDescribe {
    target: String,
    service: String,
}

impl TryFrom<RawDescribe> for Describe {
    type Error = String;

    fn try_from(raw: RawDescribe) -> Result<Self, String> {
        check_identifier(&raw.target, "`describe` target")?;
        check_identifier(&raw.service, "`describe` service")?;
        Ok(Self {
            target: raw.target,
            service: raw.service,
        })
    }
}

/// Deserialize the `describe` map, rejecting duplicate and malformed keys:
/// a key is a field of the listing's JSON.
fn deserialize_describe<'de, D>(deserializer: D) -> Result<IndexMap<String, Describe>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_unique_map(
        deserializer,
        "a map of listing fields to what each reports",
        "`describe` key",
        |key| check_argument_name(key, "`describe` key"),
    )
}

/// The name of an argument the server adds to every tool's input: a
/// `snake_case` identifier, so it is a JSON property name alongside the
/// contract's own fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(try_from = "String")]
pub struct ArgumentName(String);

impl ArgumentName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ArgumentName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for ArgumentName {
    type Error = String;

    fn try_from(value: String) -> Result<Self, String> {
        check_argument_name(&value, "argument name")?;
        Ok(Self(value))
    }
}

/// `snake_case`: a lowercase ASCII letter, then lowercase letters, digits and
/// `_`.
fn check_argument_name(value: &str, label: &str) -> Result<(), String> {
    let mut chars = value.chars();
    let starts_well = chars.next().is_some_and(|c| c.is_ascii_lowercase());
    if !starts_well || !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
        return Err(format!(
            "{label} `{value}` is not snake_case: a lowercase ASCII letter, then lowercase \
             letters, digits and `_`"
        ));
    }
    Ok(())
}

/// A stable public resource or tool name: 1 to 128 characters drawn from
/// ASCII letters, digits, `_`, `-`, and `.`, with `.` allowed only between
/// other characters. Public names live in one namespace across the whole
/// exposure document.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(try_from = "String")]
pub struct PublicName(String);

impl PublicName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for PublicName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for PublicName {
    type Error = String;

    fn try_from(value: String) -> Result<Self, String> {
        if value.is_empty() {
            return Err("public name cannot be empty".to_string());
        }
        if value.chars().count() > 128 {
            return Err(format!(
                "public name `{value}` is longer than 128 characters"
            ));
        }
        if let Some(bad) = value
            .chars()
            .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
        {
            return Err(format!(
                "public name `{value}` contains disallowed character {bad:?} (allowed: ASCII \
                 letters, digits, `_`, `-`, `.`)"
            ));
        }
        if value.starts_with('.') || value.ends_with('.') || value.contains("..") {
            return Err(format!(
                "public name `{value}` cannot start or end with `.` or contain `..`"
            ));
        }
        Ok(Self(value))
    }
}

/// Reject blank member names so a selection always names something, and
/// padded ones so the stored name is the contract identifier exactly:
/// `" video_stream "` would otherwise be looked up verbatim at validation
/// and reported as a member the contract does not declare.
fn deserialize_member<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    check_identifier(&value, "`member`").map_err(de::Error::custom)?;
    Ok(value)
}

/// The rule both selection identifiers follow: not blank, and not padded
/// with whitespace. `label` names the field in the error.
fn check_identifier(value: &str, label: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    if value.trim() != value {
        return Err(format!(
            "{label} `{value}` is padded with whitespace; it must match the contract's \
             identifier exactly"
        ));
    }
    Ok(())
}

/// Reject blank prose (titles, instructions, descriptions): the exposure
/// document is where MCP-facing text lives, so an empty string is always a
/// mistake.
fn deserialize_prose<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value.trim().is_empty() {
        return Err(de::Error::custom("text cannot be empty"));
    }
    Ok(value)
}

fn deserialize_optional_prose<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_prose(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{FrameCodec, FrameFields, GridFields, GridMapping, JpegQuality};

    const RGB_SHA: &str = "9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c";
    const REC_SHA: &str = "4a814a814a814a814a814a814a814a814a814a814a814a814a814a814a814a81";

    fn parse(json5: &str) -> Result<McpExposure, String> {
        json5::from_str::<McpExposure>(json5).map_err(|e| e.to_string())
    }

    fn parse_err(json5: &str) -> String {
        parse(json5).expect_err("expected the document to be rejected")
    }

    /// The targets of a document that declares no `robots`.
    fn targets_of(exposure: &McpExposure) -> &IndexMap<String, ExposureTarget> {
        match &exposure.surface {
            ExposureSurface::Fixed { targets } => targets,
            ExposureSurface::PerRobot { .. } => panic!("expected a fixed surface"),
        }
    }

    /// The robots block and targets of a document that declares `robots`.
    fn robot_surface(exposure: &McpExposure) -> (&RobotSurface, &IndexMap<String, RobotTarget>) {
        match &exposure.surface {
            ExposureSurface::PerRobot { robots, targets } => (robots, targets),
            ExposureSurface::Fixed { .. } => panic!("expected a per-robot surface"),
        }
    }

    /// The complete surface from the design walkthrough: a camera target
    /// with a policy-rich topic and two services, and a recorder target
    /// with one confirmation-gated action.
    fn camera_and_recording() -> String {
        format!(
            r#"{{
            peppy_schema: "mcp_exposure/v1",
            manifest: {{ name: "camera_and_recording", tag: "v1" }},
            server: {{
                title: "OpenArm camera and recording",
                instructions: "Observe the front camera and record teleoperation episodes.",
            }},
            targets: {{
                front_camera: {{
                    contract: {{ name: "rgb_camera", tag: "v1", sha256: "{RGB_SHA}" }},
                    topics: [
                        {{
                            member: "video_stream",
                            resource: "front_camera.latest_frame",
                            description: "Latest frame from the front-facing camera, JPEG encoded.",
                            freshness: {{ max_age_ms: 2000 }},
                            update: {{ max_hz: 2 }},
                            representation: {{
                                image: "jpeg",
                                quality: 80,
                                fields: {{
                                    data: "frame",
                                    encoding: "encoding",
                                    width: "width",
                                    height: "height",
                                }},
                            }},
                            max_result_bytes: 524288,
                            on_oversize: "downscale",
                        }},
                    ],
                    services: [
                        {{
                            member: "video_stream_info",
                            tool: "front_camera.info",
                            description: "Report the camera's resolution, frame rate, and encoding.",
                            operation: "read_only",
                            deadline_ms: 2000,
                        }},
                        {{
                            member: "set_brightness",
                            tool: "front_camera.set_brightness",
                            description: "Set the camera brightness in device units.",
                            operation: "mutating",
                            deadline_ms: 2000,
                            restrict: {{ value: {{ min: -64, max: 64 }} }},
                        }},
                    ],
                }},
                recorder: {{
                    contract: {{ name: "episode_recording", tag: "v1", sha256: "{REC_SHA}" }},
                    actions: [
                        {{
                            member: "record_episode",
                            tool: "recorder.record_episode",
                            description: "Record one teleoperation episode to the local dataset.",
                            operation: "long_running",
                            safety_sensitive: true,
                            confirmation_required: true,
                            deadline_ms: 900000,
                        }},
                    ],
                }},
            }},
        }}"#
        )
    }

    /// A document of the `Surface` server whose `targets` block holds the
    /// `targets` entries.
    fn with_targets(targets: &str) -> String {
        format!(
            r#"{{
            peppy_schema: "mcp_exposure/v1",
            manifest: {{ name: "surface", tag: "v1" }},
            server: {{ title: "Surface" }},
            targets: {{
                {targets}
            }},
        }}"#
        )
    }

    /// A minimal valid document, as a base for the rejection tests below.
    fn minimal(services: &str) -> String {
        with_targets(&format!(
            r#"cam: {{
                contract: {{ name: "rgb_camera", tag: "v1", sha256: "{RGB_SHA}" }},
                services: [{services}],
            }},"#
        ))
    }

    const INFO_SERVICE: &str = r#"{
        member: "video_stream_info",
        tool: "cam.info",
        description: "Report stream parameters.",
        operation: "read_only",
        deadline_ms: 2000,
    }"#;

    /// The `jpeg` representation of the walkthrough camera's frames, at
    /// `quality`.
    fn walkthrough_jpeg(quality: u8) -> ImageRepresentation {
        ImageRepresentation::Frame {
            codec: FrameCodec::Jpeg,
            quality: Some(JpegQuality::new(quality).expect("valid quality")),
            depth_range: None,
            fields: FrameFields {
                data: "frame".to_string(),
                encoding: "encoding".to_string(),
                width: "width".to_string(),
                height: "height".to_string(),
            },
        }
    }

    #[test]
    fn parses_the_design_walkthrough_document() {
        let exposure = parse(&camera_and_recording()).expect("parses");
        assert_eq!(exposure.manifest.name.as_str(), "camera_and_recording");
        assert_eq!(
            exposure.server.instructions.as_deref(),
            Some("Observe the front camera and record teleoperation episodes.")
        );

        let camera = &targets_of(&exposure)["front_camera"];
        let contract = camera.source.contract().expect("a contract target");
        assert_eq!(contract.name.as_str(), "rgb_camera");
        assert_eq!(
            contract.sha256.as_ref().map(ToString::to_string).as_deref(),
            Some(RGB_SHA)
        );
        let frame = &camera.topics[0];
        assert_eq!(frame.resource.as_str(), "front_camera.latest_frame");
        assert_eq!(frame.freshness.max_age_ms.get(), 2000);
        assert_eq!(frame.update.max_hz.get(), 2.0);
        assert_eq!(frame.on_oversize, Some(OversizePolicy::Downscale));
        assert_eq!(frame.representation, Some(walkthrough_jpeg(80)));

        let brightness = &camera.services[1];
        assert_eq!(brightness.operation, ServiceOperation::Mutating);
        let bounds = &brightness.restrict["value"];
        assert_eq!(bounds.min, Some(serde_json::Number::from(-64)));
        assert_eq!(bounds.max, Some(serde_json::Number::from(64)));

        let recorder = &targets_of(&exposure)["recorder"];
        let record = &recorder.actions[0];
        assert_eq!(record.operation, ActionOperation::LongRunning);
        assert!(record.safety_sensitive);
        assert!(record.confirmation_required);
        assert_eq!(
            record.bound,
            GoalBound::WholeGoal {
                deadline_ms: NonZeroU64::new(900_000).expect("nonzero")
            }
        );
    }

    #[test]
    fn target_order_follows_the_document() {
        let exposure = parse(&camera_and_recording()).expect("parses");
        let names: Vec<&String> = targets_of(&exposure).keys().collect();
        assert_eq!(names, ["front_camera", "recorder"]);
    }

    #[test]
    fn rejects_wrong_schema_tag() {
        let doc = camera_and_recording().replace("mcp_exposure/v1", "contract/v1");
        assert!(parse_err(&doc).contains("mcp_exposure/v1"));
    }

    #[test]
    fn rejects_unknown_top_level_fields() {
        let doc = camera_and_recording().replace("server:", "surprise: 1, server:");
        assert!(parse_err(&doc).contains("surprise"));
    }

    #[test]
    fn rejects_empty_targets() {
        let doc = with_targets("");
        assert!(parse_err(&doc).contains("at least one target"));
    }

    #[test]
    fn rejects_a_target_selecting_no_members() {
        let doc = with_targets(&format!(
            r#"cam: {{ contract: {{ name: "rgb_camera", tag: "v1", sha256: "{RGB_SHA}" }} }},"#
        ));
        let err = parse_err(&doc);
        assert!(
            err.contains("cam") && err.contains("selects no members"),
            "{err}"
        );
    }

    #[test]
    fn rejects_an_invalid_target_name() {
        let doc = minimal(INFO_SERVICE).replace("cam:", r#""cam era":"#);
        assert!(parse_err(&doc).contains("target name"));
    }

    #[test]
    fn accepts_a_reference_without_a_sha256_pin() {
        let doc = minimal(INFO_SERVICE).replace(&format!(r#", sha256: "{RGB_SHA}""#), "");
        let exposure = parse(&doc).expect("the pin is optional");
        assert_eq!(
            targets_of(&exposure)["cam"]
                .source
                .contract()
                .expect("a contract target")
                .sha256,
            None
        );
        let serialized = serde_json::to_string(&exposure).expect("serializes");
        assert!(
            !serialized.contains("sha256"),
            "an absent pin is not written back as null: {serialized}"
        );
    }

    #[test]
    fn rejects_a_malformed_sha256_pin() {
        let doc = minimal(INFO_SERVICE).replace(RGB_SHA, "9f2c");
        let err = parse_err(&doc);
        assert!(
            err.to_lowercase().contains("sha-256") || err.contains("64"),
            "{err}"
        );
    }

    #[test]
    fn rejects_a_dotted_contract_tag() {
        let doc = minimal(INFO_SERVICE).replace(r#"tag: "v1", sha256"#, r#"tag: "v0.1", sha256"#);
        assert!(parse_err(&doc).contains("disallowed character"));
    }

    #[test]
    fn rejects_duplicate_service_members_in_a_target() {
        let doc = minimal(&format!(
            "{INFO_SERVICE}, {}",
            INFO_SERVICE.replace("cam.info", "cam.info2")
        ));
        let err = parse_err(&doc);
        assert!(
            err.contains("video_stream_info") && err.contains("more than once"),
            "{err}"
        );
    }

    #[test]
    fn rejects_duplicate_public_names_across_targets() {
        let doc = with_targets(&format!(
            r#"cam_a: {{
                contract: {{ name: "rgb_camera", tag: "v1", sha256: "{RGB_SHA}" }},
                services: [{INFO_SERVICE}],
            }},
            cam_b: {{
                contract: {{ name: "rgb_camera", tag: "v1", sha256: "{RGB_SHA}" }},
                services: [{INFO_SERVICE}],
            }},"#
        ));
        let err = parse_err(&doc);
        assert!(
            err.contains("cam.info") && err.contains("more than once"),
            "{err}"
        );
    }

    #[test]
    fn rejects_a_duplicate_target_key() {
        let doc = with_targets(&format!(
            r#"cam: {{
                contract: {{ name: "rgb_camera", tag: "v1", sha256: "{RGB_SHA}" }},
                services: [{INFO_SERVICE}],
            }},
            cam: {{
                contract: {{ name: "rgb_camera", tag: "v1", sha256: "{RGB_SHA}" }},
                services: [{}],
            }},"#,
            INFO_SERVICE
                .replace("video_stream_info", "set_brightness")
                .replace("cam.info", "cam.set_brightness")
        ));
        let err = parse_err(&doc);
        assert!(err.contains("duplicate target `cam`"), "{err}");
    }

    #[test]
    fn rejects_a_padded_member_name() {
        let doc = minimal(&INFO_SERVICE.replace(
            r#"member: "video_stream_info""#,
            r#"member: " video_stream_info ""#,
        ));
        let err = parse_err(&doc);
        assert!(
            err.contains("padded with whitespace") && err.contains("video_stream_info"),
            "{err}"
        );
    }

    #[test]
    fn rejects_a_padded_restrict_field_name() {
        let doc = camera_and_recording().replace(
            "restrict: { value: { min: -64, max: 64 } }",
            r#"restrict: { " value": { min: -64, max: 64 } }"#,
        );
        let err = parse_err(&doc);
        assert!(err.contains("padded with whitespace"), "{err}");
    }

    #[test]
    fn rejects_an_empty_server_title() {
        let doc = minimal(INFO_SERVICE).replace(r#"title: "Surface""#, r#"title: "  ""#);
        assert!(parse_err(&doc).contains("cannot be empty"));
    }

    #[test]
    fn rejects_empty_instructions() {
        let doc = minimal(INFO_SERVICE).replace(
            r#"title: "Surface""#,
            r#"title: "Surface", instructions: """#,
        );
        assert!(parse_err(&doc).contains("cannot be empty"));
    }

    #[test]
    fn rejects_an_empty_description() {
        let doc = minimal(INFO_SERVICE).replace(
            r#"description: "Report stream parameters.""#,
            r#"description: " ""#,
        );
        assert!(parse_err(&doc).contains("cannot be empty"));
    }

    #[test]
    fn a_service_deadline_requires_a_positive_integer() {
        let doc = minimal(INFO_SERVICE).replace("deadline_ms: 2000", "deadline_ms: 0");
        assert!(parse_err(&doc).contains("nonzero"));
        for literal in ["1.5", "Infinity"] {
            let service = INFO_SERVICE.replace("2000", literal);
            let error = parse_err(&minimal(&service));
            assert!(error.contains("invalid type"), "{literal}: {error}");
        }
    }

    /// The walkthrough's recorder action with `bound` in place of its
    /// whole-goal deadline, and no confirmation gate.
    fn recorder_bounded_by(bound: &str) -> String {
        camera_and_recording()
            .replace("confirmation_required: true,", "")
            .replace("deadline_ms: 900000,", bound)
    }

    #[test]
    fn an_action_is_bounded_by_its_progress_with_progress_timeout_ms() {
        let exposure = parse(&recorder_bounded_by("progress_timeout_ms: 60000,"))
            .expect("a progress timeout bounds the goal");
        assert_eq!(
            targets_of(&exposure)["recorder"].actions[0].bound,
            GoalBound::Progress {
                window_ms: NonZeroU64::new(60000).expect("nonzero")
            }
        );
        let serialized = serde_json::to_value(&exposure).expect("serializes");
        let action = &serialized["targets"]["recorder"]["actions"][0];
        assert_eq!(action["progress_timeout_ms"], 60000, "{action}");
        assert!(action.get("deadline_ms").is_none(), "{action}");
        let reparsed: McpExposure = serde_json::from_value(serialized).expect("reparses");
        assert_eq!(reparsed, exposure);
    }

    #[test]
    fn an_action_declaring_both_bounds_is_refused() {
        let err = parse_err(&recorder_bounded_by(
            "deadline_ms: 900000, progress_timeout_ms: 60000,",
        ));
        assert!(
            err.contains(
                "action `record_episode` declares both `deadline_ms` and \
                 `progress_timeout_ms`"
            ),
            "{err}"
        );
    }

    #[test]
    fn an_action_declaring_no_bound_is_refused() {
        let err = parse_err(&recorder_bounded_by(""));
        assert!(
            err.contains(
                "action `record_episode` declares neither `deadline_ms` nor `progress_timeout_ms`"
            ),
            "{err}"
        );
    }

    #[test]
    fn a_progress_bound_action_cannot_ask_for_confirmation() {
        let doc =
            camera_and_recording().replace("deadline_ms: 900000", "progress_timeout_ms: 60000");
        let err = parse_err(&doc);
        assert!(
            err.contains("target `recorder` action `record_episode`: `confirmation_required`")
                && err.contains("`progress_timeout_ms`"),
            "{err}"
        );
    }

    #[test]
    fn rejects_a_zero_progress_timeout() {
        let err = parse_err(&recorder_bounded_by("progress_timeout_ms: 0,"));
        assert!(err.contains("nonzero"), "{err}");
    }

    #[test]
    fn rejects_a_non_positive_update_rate() {
        for max_hz in ["0", "-2", "Infinity"] {
            let doc = camera_and_recording().replace("max_hz: 2", &format!("max_hz: {max_hz}"));
            let err = parse_err(&doc);
            assert!(err.contains("max_hz"), "{max_hz}: {err}");
        }
    }

    #[test]
    fn rejects_out_of_range_jpeg_quality() {
        for quality in ["0", "101"] {
            let doc = camera_and_recording().replace("quality: 80", &format!("quality: {quality}"));
            let err = parse_err(&doc);
            assert!(err.contains("between 1 and 100"), "{quality}: {err}");
        }
    }

    #[test]
    fn rejects_quality_on_a_raw_representation() {
        let doc = camera_and_recording().replace(r#"image: "jpeg""#, r#"image: "raw""#);
        let err = parse_err(&doc);
        assert!(
            err.contains("`quality` applies only to the `jpeg`"),
            "{err}"
        );
    }

    #[test]
    fn parses_a_depth_range_on_a_jpeg_representation() {
        let doc = camera_and_recording().replace(
            "quality: 80,",
            "quality: 80, depth_range: { near: 100, far: 10000 },",
        );
        let exposure = parse(&doc).expect("a jpeg representation carries a depth range");
        let representation = targets_of(&exposure)["front_camera"].topics[0]
            .representation
            .as_ref()
            .expect("representation");
        let ImageRepresentation::Frame { depth_range, .. } = representation else {
            panic!("expected a frame, got {representation:?}");
        };
        assert_eq!(
            *depth_range,
            Some(crate::policy::DepthRange::new(100, 10000).expect("valid range"))
        );
    }

    #[test]
    fn rejects_depth_range_on_a_raw_representation() {
        let doc = camera_and_recording()
            .replace(r#"image: "jpeg""#, r#"image: "raw""#)
            .replace("quality: 80,", "depth_range: { near: 100, far: 10000 },")
            .replace(r#"on_oversize: "downscale""#, r#"on_oversize: "reject""#);
        let err = parse_err(&doc);
        assert!(
            err.contains("`depth_range` applies only to the `jpeg`"),
            "{err}"
        );
    }

    #[test]
    fn rejects_on_oversize_without_a_size_limit() {
        let doc = camera_and_recording().replace("max_result_bytes: 524288,", "");
        let err = parse_err(&doc);
        assert!(
            err.contains("`on_oversize` requires `max_result_bytes`"),
            "{err}"
        );
    }

    #[test]
    fn rejects_downscale_without_a_jpeg_representation() {
        let doc = camera_and_recording()
            .replace(r#"image: "jpeg""#, r#"image: "raw""#)
            .replace("quality: 80,", "");
        let err = parse_err(&doc);
        assert!(
            err.contains(r#"`on_oversize: "downscale"` requires a `jpeg`"#),
            "{err}"
        );
    }

    #[test]
    fn accepts_reject_on_oversize_without_a_representation() {
        let doc = with_targets(&format!(
            r#"cam: {{
                contract: {{ name: "rgb_camera", tag: "v1", sha256: "{RGB_SHA}" }},
                topics: [
                    {{
                        member: "video_stream",
                        resource: "cam.latest_frame",
                        description: "Latest frame, canonical JSON rendering.",
                        freshness: {{ max_age_ms: 2000 }},
                        update: {{ max_hz: 0.5 }},
                        max_result_bytes: 524288,
                        on_oversize: "reject",
                    }},
                ],
            }},"#
        ));
        let exposure = parse(&doc).expect("a reject policy needs no image representation");
        let topic = &targets_of(&exposure)["cam"].topics[0];
        assert_eq!(topic.on_oversize, Some(OversizePolicy::Reject));
        assert_eq!(topic.update.max_hz.get(), 0.5);
        assert!(topic.representation.is_none());
    }

    #[test]
    fn rejects_a_restrict_entry_with_no_bounds() {
        let doc = camera_and_recording().replace("{ min: -64, max: 64 }", "{}");
        let err = parse_err(&doc);
        assert!(
            err.contains("`restrict.value` must set `min`, `max`, or both"),
            "{err}"
        );
    }

    #[test]
    fn rejects_a_restrict_entry_whose_min_exceeds_its_max() {
        for (bounds, min, max) in [
            ("{ min: 64, max: -64 }", "64", "-64"),
            ("{ min: 1.5, max: 0.5 }", "1.5", "0.5"),
            ("{ min: 9007199254740993, max: 1 }", "9007199254740992", "1"),
        ] {
            let doc = camera_and_recording().replace("{ min: -64, max: 64 }", bounds);
            let err = parse_err(&doc);
            assert!(
                err.contains("`restrict.value`")
                    && err.contains(&format!("`min` ({min}) is greater than `max` ({max})")),
                "{bounds}: {err}"
            );
        }
    }

    #[test]
    fn rejects_a_long_running_service() {
        let doc = minimal(&INFO_SERVICE.replace("read_only", "long_running"));
        assert!(parse_err(&doc).contains("unknown variant"));
    }

    #[test]
    fn rejects_a_read_only_action() {
        let doc = camera_and_recording()
            .replace(r#"operation: "long_running""#, r#"operation: "read_only""#);
        assert!(parse_err(&doc).contains("unknown variant"));
    }

    #[test]
    fn rejects_bad_public_names() {
        for (bad, expected) in [
            (r#""""#, "cannot be empty"),
            (r#""has space""#, "disallowed character"),
            (r#"".leading""#, "cannot start or end with"),
            (r#""trailing.""#, "cannot start or end with"),
            (r#""double..dot""#, "cannot start or end with"),
        ] {
            let doc = minimal(&INFO_SERVICE.replace(r#""cam.info""#, bad));
            let err = parse_err(&doc);
            assert!(err.contains(expected), "{bad}: {err}");
        }
    }

    #[test]
    fn rejects_a_public_name_longer_than_128_characters() {
        let long = "x".repeat(129);
        let doc = minimal(&INFO_SERVICE.replace("cam.info", &long));
        assert!(parse_err(&doc).contains("longer than 128"));
    }

    /// 65 characters of two bytes each: within the character limit, past
    /// 128 bytes, and refused for the characters alone.
    #[test]
    fn a_non_ascii_public_name_is_refused_for_its_characters_not_its_length() {
        let doc = minimal(&INFO_SERVICE.replace("cam.info", &"é".repeat(65)));
        let err = parse_err(&doc);
        assert!(
            err.contains("disallowed character") && !err.contains("longer than 128"),
            "{err}"
        );
    }

    #[test]
    fn accepts_labels_on_the_manifest() {
        let doc = minimal(INFO_SERVICE).replace(
            r#"manifest: { name: "surface", tag: "v1" }"#,
            r#"manifest: { name: "surface", tag: "v1", labels: ["camera", "demo"] }"#,
        );
        let exposure = parse(&doc).expect("labels are descriptive metadata");
        assert_eq!(
            exposure.manifest.labels.as_deref(),
            Some(&["camera".to_string(), "demo".to_string()][..])
        );
    }

    /// A per-robot surface: a target filled once per robot, a camera target
    /// filled any number of times, and a listing describing each robot.
    fn per_robot(robots: &str) -> String {
        format!(
            r#"{{
            peppy_schema: "mcp_exposure/v1",
            manifest: {{ name: "robot_control", tag: "v1" }},
            server: {{ title: "Robots" }},
            {robots}
            targets: {{
                status: {{
                    contract: {{ name: "robot_status", tag: "v1" }},
                    topics: [
                        {{
                            member: "status",
                            resource: "robot.status",
                            description: "The robot's latest status.",
                            freshness: {{ max_age_ms: 2000 }},
                            update: {{ max_hz: 2 }},
                        }},
                    ],
                    services: [
                        {{
                            member: "get_identity",
                            tool: "robot.get_identity",
                            description: "Who the robot is.",
                            operation: "read_only",
                            deadline_ms: 2000,
                        }},
                    ],
                }},
                camera: {{
                    contract: {{ name: "rgb_camera", tag: "v1", sha256: "{RGB_SHA}" }},
                    argument: "camera",
                    services: [{INFO_SERVICE}],
                }},
            }},
        }}"#
        )
    }

    const ROBOTS: &str = r#"robots: {
        list: { tool: "robot.list", description: "The robots of the stack." },
        describe: {
            identity: { target: "status", service: "get_identity" },
        },
    },"#;

    #[test]
    fn parses_a_per_robot_surface() {
        let exposure = parse(&per_robot(ROBOTS)).expect("parses");
        let (robots, targets) = robot_surface(&exposure);
        assert_eq!(robots.list.tool.as_str(), "robot.list");
        assert_eq!(robots.describe["identity"].target, "status");
        assert_eq!(robots.describe["identity"].service, "get_identity");
        assert_eq!(
            targets["camera"]
                .argument
                .as_ref()
                .map(ArgumentName::as_str),
            Some("camera")
        );
        assert_eq!(targets["status"].argument, None);
        let serialized = serde_json::to_string(&exposure).expect("serializes");
        let reparsed: McpExposure = serde_json::from_str(&serialized).expect("reparses");
        assert_eq!(reparsed, exposure);
    }

    #[test]
    fn a_target_argument_needs_a_per_robot_surface() {
        let err = parse_err(&per_robot(""));
        assert!(
            err.contains("target `camera` declares `argument`") && err.contains("declare `robots`"),
            "{err}"
        );
    }

    #[test]
    fn a_target_argument_cannot_take_the_robot_arguments_name() {
        let err =
            parse_err(&per_robot(ROBOTS).replace(r#"argument: "camera""#, r#"argument: "robot""#));
        assert!(
            err.contains("the name every call names its robot with"),
            "{err}"
        );
    }

    #[test]
    fn the_robots_block_declares_no_routing_argument() {
        let with_argument = ROBOTS.replace("list: {", r#"argument: "robot", list: {"#);
        let err = parse_err(&per_robot(&with_argument));
        assert!(
            err.contains("unknown field `argument`") && err.contains("`list`"),
            "{err}"
        );
    }

    #[test]
    fn the_listing_tool_shares_the_public_namespace() {
        let err =
            parse_err(&per_robot(ROBOTS).replace(r#"tool: "robot.list""#, r#"tool: "cam.info""#));
        assert!(
            err.contains("`cam.info` is declared more than once"),
            "{err}"
        );
    }

    #[test]
    fn argument_names_are_snake_case() {
        for bad in [r#""Camera""#, r#""camera-name""#, r#""1camera""#, r#""""#] {
            let err = parse_err(
                &per_robot(ROBOTS).replace(r#"argument: "camera""#, &format!("argument: {bad}")),
            );
            assert!(err.contains("is not snake_case"), "{bad}: {err}");
        }
    }

    #[test]
    fn describe_keys_cannot_be_listing_fields() {
        for field in LISTING_FIELDS {
            let err = parse_err(&per_robot(ROBOTS).replace("identity: {", &format!("{field}: {{")));
            assert!(err.contains(&format!("key `{field}`")), "{field}: {err}");
        }
    }

    #[test]
    fn describe_entries_name_a_selected_member_of_a_target_filled_once() {
        let unknown_target = per_robot(ROBOTS).replace(
            r#"target: "status", service"#,
            r#"target: "nothing", service"#,
        );
        assert!(parse_err(&unknown_target).contains("names target `nothing`"));
        let unselected_service =
            per_robot(ROBOTS).replace(r#"service: "get_identity""#, r#"service: "reboot""#);
        assert!(parse_err(&unselected_service).contains("does not select as a tool"));
        let per_member = per_robot(ROBOTS).replace(
            r#"identity: { target: "status", service: "get_identity" }"#,
            r#"identity: { target: "camera", service: "video_stream_info" }"#,
        );
        assert!(parse_err(&per_member).contains("fills any number of times"));
    }

    #[test]
    fn a_describe_entry_names_a_target_and_a_service() {
        let no_service = per_robot(ROBOTS).replace(r#", service: "get_identity""#, "");
        assert!(parse_err(&no_service).contains("missing field `service`"));
        let padded =
            per_robot(ROBOTS).replace(r#"service: "get_identity""#, r#"service: " get_identity ""#);
        assert!(parse_err(&padded).contains("padded with whitespace"));
        let topic = per_robot(ROBOTS).replace(
            r#"service: "get_identity""#,
            r#"topic: "status", fields: ["battery"]"#,
        );
        assert!(parse_err(&topic).contains("unknown field `topic`"));
    }

    #[test]
    fn a_png16_representation_downscales_and_takes_no_quality() {
        let doc = camera_and_recording()
            .replace(r#"image: "jpeg""#, r#"image: "png16""#)
            .replace("quality: 80,", "");
        let exposure = parse(&doc).expect("png16 downscales");
        assert_eq!(
            targets_of(&exposure)["front_camera"].topics[0]
                .representation
                .as_ref()
                .map(ImageRepresentation::codec),
            Some(ImageCodec::Png16)
        );
        let with_quality = camera_and_recording().replace(r#"image: "jpeg""#, r#"image: "png16""#);
        assert!(parse_err(&with_quality).contains("`quality` applies only to the `jpeg`"));
    }

    /// One frame topic serves a JPEG picture for a model and a lossless
    /// PNG for a program.
    #[test]
    fn two_resources_may_read_one_topic_with_different_representations() {
        let lossless = r#"{
            member: "video_stream",
            resource: "front_camera.frame_png",
            description: "Latest frame from the front-facing camera, losslessly encoded.",
            freshness: { max_age_ms: 2000 },
            update: { max_hz: 2 },
            representation: {
                image: "png16",
                fields: { data: "frame", encoding: "encoding", width: "width", height: "height" },
            },
            max_result_bytes: 524288,
            on_oversize: "downscale",
        },"#;
        let doc = camera_and_recording().replace("topics: [", &format!("topics: [{lossless}"));
        let exposure = parse(&doc).expect("one topic backs two resources");
        let frames = &targets_of(&exposure)["front_camera"].topics;
        assert!(frames.iter().all(|topic| topic.member == "video_stream"));
        let published: Vec<(&str, Option<ImageCodec>)> = frames
            .iter()
            .map(|topic| {
                (
                    topic.resource.as_str(),
                    topic
                        .representation
                        .as_ref()
                        .map(ImageRepresentation::codec),
                )
            })
            .collect();
        assert_eq!(
            published,
            [
                ("front_camera.frame_png", Some(ImageCodec::Png16)),
                ("front_camera.latest_frame", Some(ImageCodec::Jpeg)),
            ]
        );
    }

    /// A one-topic document whose frame topic declares a picture tool.
    /// `representation` is the topic's `representation` entry, or nothing.
    fn picture_over(representation: &str) -> String {
        with_targets(&format!(
            r#"cam: {{
                contract: {{ name: "rgb_camera", tag: "v1", sha256: "{RGB_SHA}" }},
                topics: [
                    {{
                        member: "video_stream",
                        resource: "cam.latest_frame",
                        description: "Latest frame.",
                        freshness: {{ max_age_ms: 2000 }},
                        update: {{ max_hz: 2 }},
                        {representation}
                        max_result_bytes: 524288,
                        on_oversize: "reject",
                        picture: {{
                            tool: "cam.look",
                            description: "The latest frame, as a picture.",
                        }},
                    }},
                ],
                services: [{INFO_SERVICE}],
            }},"#
        ))
    }

    const FRAME_FIELDS: &str =
        r#"fields: { data: "frame", encoding: "encoding", width: "width", height: "height" }"#;

    const GRID_FIELDS: &str =
        r#"fields: { data: "cells", width: "columns", height: "rows", cell_size: "cell_size_m" }"#;

    fn jpeg_picture() -> String {
        picture_over(&format!(
            r#"representation: {{ image: "jpeg", {FRAME_FIELDS} }},"#
        ))
    }

    #[test]
    fn a_jpeg_topic_publishes_a_picture_tool() {
        let exposure = parse(&jpeg_picture()).expect("a jpeg topic takes a picture tool");
        let picture = targets_of(&exposure)["cam"].topics[0]
            .picture
            .as_ref()
            .expect("the picture tool");
        assert_eq!(picture.tool.as_str(), "cam.look");
        assert_eq!(picture.description, "The latest frame, as a picture.");

        let serialized = serde_json::to_string(&exposure).expect("serializes");
        let reparsed: McpExposure = serde_json::from_str(&serialized).expect("reparses");
        assert_eq!(reparsed, exposure);
    }

    #[test]
    fn a_picture_needs_a_jpeg_representation() {
        for (representation, reason) in [
            (
                format!(r#"representation: {{ image: "png16", {FRAME_FIELDS} }},"#),
                "a `png16` representation publishes 16-bit samples, which are data",
            ),
            (
                format!(r#"representation: {{ image: "raw", {FRAME_FIELDS} }},"#),
                "a `raw` representation publishes the frame bytes untouched, which are data",
            ),
            (
                String::new(),
                "the topic declares no `representation`, so it publishes no frame",
            ),
        ] {
            let err = parse_err(&picture_over(&representation));
            assert!(
                err.contains(
                    "target `cam` topic `video_stream`: `picture` requires \
                     `representation.image: \"jpeg\"`"
                ) && err.contains(reason),
                "{representation}: {err}"
            );
        }
    }

    #[test]
    fn a_picture_of_a_grid_is_refused_with_the_resource_that_serves_it() {
        let err = parse_err(&picture_over(&format!(
            r#"representation: {{ image: "png", grid: "occupancy", {GRID_FIELDS} }},"#
        )));
        assert!(
            err.contains(
                "target `cam` topic `video_stream`: a `picture` tool answers each call with a \
                 picture, and a `png` grid of no cells is the document alone; remove `picture` \
                 and read the grid picture from the resource `cam.latest_frame`"
            ),
            "{err}"
        );
    }

    #[test]
    fn a_picture_tool_shares_the_public_namespace() {
        // Its own resource, and a service tool of its target.
        for taken in ["cam.latest_frame", "cam.info"] {
            let err = parse_err(
                &jpeg_picture().replace(r#"tool: "cam.look""#, &format!(r#"tool: "{taken}""#)),
            );
            assert!(
                err.contains(&format!("`{taken}` is declared more than once")),
                "{taken}: {err}"
            );
        }

        // An action tool of another target.
        let err = parse_err(&camera_and_recording().replace(
            r#"on_oversize: "downscale","#,
            r#"on_oversize: "downscale",
               picture: { tool: "recorder.record_episode", description: "The latest frame." },"#,
        ));
        assert!(
            err.contains("`recorder.record_episode` is declared more than once"),
            "{err}"
        );

        // The picture tool of another topic entry.
        let second = format!(
            r#"topics: [
                {{
                    member: "video_stream",
                    resource: "cam.small_frame",
                    description: "Latest frame, small.",
                    freshness: {{ max_age_ms: 2000 }},
                    update: {{ max_hz: 2 }},
                    representation: {{ image: "jpeg", {FRAME_FIELDS} }},
                    max_result_bytes: 65536,
                    on_oversize: "downscale",
                    picture: {{ tool: "cam.look", description: "The latest frame, small." }},
                }},"#
        );
        let err = parse_err(&jpeg_picture().replace("topics: [", &second));
        assert!(
            err.contains("`cam.look` is declared more than once"),
            "{err}"
        );

        // The listing tool of a per-robot surface.
        let frame_topic = format!(
            r#"argument: "camera",
               topics: [
                {{
                    member: "video_stream",
                    resource: "camera.latest_frame",
                    description: "Latest frame.",
                    freshness: {{ max_age_ms: 2000 }},
                    update: {{ max_hz: 2 }},
                    representation: {{ image: "jpeg", {FRAME_FIELDS} }},
                    max_result_bytes: 524288,
                    on_oversize: "downscale",
                    picture: {{ tool: "robot.list", description: "The latest frame." }},
                }},
               ],"#
        );
        let err = parse_err(&per_robot(ROBOTS).replace(r#"argument: "camera","#, &frame_topic));
        assert!(
            err.contains("`robot.list` is declared more than once"),
            "{err}"
        );
    }

    #[test]
    fn a_picture_follows_the_rules_of_a_tool_name_and_a_description() {
        let blank = jpeg_picture().replace(
            r#"description: "The latest frame, as a picture.""#,
            r#"description: " ""#,
        );
        assert!(parse_err(&blank).contains("text cannot be empty"));
        let bad_name = jpeg_picture().replace(r#"tool: "cam.look""#, r#"tool: "cam look""#);
        assert!(parse_err(&bad_name).contains("disallowed character"));
        let unknown =
            jpeg_picture().replace(r#"tool: "cam.look","#, r#"tool: "cam.look", quality: 50,"#);
        assert!(parse_err(&unknown).contains("unknown field `quality`"));
    }

    /// `camera_and_recording` with a record of `keep` calls.
    fn with_record(keep: &str) -> String {
        camera_and_recording().replace(
            "targets: {",
            &format!(
                r#"call_record: {{
                tool: "camera.recent_calls",
                description: "The last state-changing calls of this endpoint.",
                keep: {keep},
            }},
            targets: {{"#
            ),
        )
    }

    #[test]
    fn a_call_record_names_its_tool_in_the_public_namespace_and_keeps_1_to_1000_calls() {
        let exposure = parse(&with_record("200")).expect("a record parses");
        let record = exposure.call_record.expect("the record");
        assert_eq!(record.tool.as_str(), "camera.recent_calls");
        assert_eq!(
            record.description,
            "The last state-changing calls of this endpoint."
        );
        assert_eq!(record.keep, 200);
        assert!(
            parse(&camera_and_recording())
                .expect("parses")
                .call_record
                .is_none(),
            "a document without one keeps no record"
        );

        for (keep, problem) in [
            ("0", "`keep` must be between 1 and 1000, got 0"),
            ("1001", "`keep` must be between 1 and 1000, got 1001"),
        ] {
            let err = parse_err(&with_record(keep));
            assert!(err.contains(problem), "{keep}: {err}");
        }
        assert_eq!(
            parse(&with_record("1000"))
                .expect("the bound is inclusive")
                .call_record
                .expect("the record")
                .keep,
            CALL_RECORD_MAX_KEEP
        );

        let taken = with_record("10").replace(
            r#"tool: "camera.recent_calls""#,
            r#"tool: "front_camera.info""#,
        );
        assert!(
            parse_err(&taken).contains("`front_camera.info` is declared more than once"),
            "the record tool shares the public namespace"
        );
        let unknown = with_record("10").replace("keep: 10,", "keep: 10, clients: [],");
        assert!(parse_err(&unknown).contains("unknown field `clients`"));
    }

    /// The camera's info service answering with a picture: a service with
    /// the representation and size policies a topic takes.
    fn pictured_info(policies: &str) -> String {
        camera_and_recording().replace(
            r#"operation: "read_only",
                            deadline_ms: 2000,"#,
            &format!(
                r#"operation: "read_only",
                            deadline_ms: 2000,
                            {policies}"#
            ),
        )
    }

    #[test]
    fn a_service_draws_a_grid_under_a_png_representation_and_may_downscale_it() {
        let exposure = parse(&pictured_info(&format!(
            r#"representation: {{ image: "png", grid: "costs", {GRID_FIELDS} }},
               max_result_bytes: 524288,
               on_oversize: "downscale","#
        )))
        .expect("a grid service parses");
        let info = &targets_of(&exposure)["front_camera"].services[0];
        assert_eq!(
            info.representation,
            Some(ImageRepresentation::Grid {
                grid: GridMapping::Costs,
                fields: GridFields {
                    data: "cells".to_string(),
                    width: "columns".to_string(),
                    height: "rows".to_string(),
                    cell_size: "cell_size_m".to_string(),
                },
            })
        );
        let serialized = serde_json::to_string(&exposure).expect("serializes");
        let reparsed: McpExposure = serde_json::from_str(&serialized).expect("reparses");
        assert_eq!(reparsed, exposure);

        let without_grid = pictured_info(&format!(
            r#"representation: {{ image: "png", {GRID_FIELDS} }},"#
        ));
        assert!(
            parse_err(&without_grid).contains(
                "a `png` representation draws a grid of cells: add `grid: \"occupancy\"` or \
                 `grid: \"costs\"`"
            ),
            "{}",
            parse_err(&without_grid)
        );
    }

    #[test]
    fn a_service_takes_the_representation_and_size_policies_of_a_topic() {
        let exposure = parse(&pictured_info(&format!(
            r#"representation: {{ image: "jpeg", quality: 80, {FRAME_FIELDS} }},
               max_result_bytes: 524288,
               on_oversize: "downscale","#
        )))
        .expect("a pictured service parses");
        let info = &targets_of(&exposure)["front_camera"].services[0];
        let representation = info.representation.as_ref().expect("representation");
        assert_eq!(representation, &walkthrough_jpeg(80));
        assert_eq!(info.max_result_bytes.map(NonZeroU64::get), Some(524_288));
        assert_eq!(info.on_oversize, Some(OversizePolicy::Downscale));
        assert_eq!(
            info.content_policies(),
            ContentPolicies {
                representation: Some(representation),
                max_result_bytes: info.max_result_bytes,
                on_oversize: info.on_oversize,
            }
        );

        // The rules the three follow together hold for a service as for a
        // topic.
        let err = parse_err(&pictured_info(
            r#"max_result_bytes: 65536, on_oversize: "downscale","#,
        ));
        assert!(
            err.contains("target `front_camera` service `video_stream_info`")
                && err.contains(r#"`on_oversize: "downscale"` requires a `jpeg`"#),
            "{err}"
        );
        let err = parse_err(&pictured_info(r#"on_oversize: "reject","#));
        assert!(
            err.contains("`on_oversize` requires `max_result_bytes`"),
            "{err}"
        );
    }

    #[test]
    fn round_trips_through_serde() {
        let exposure = parse(&with_record("50")).expect("parses");
        let serialized = serde_json::to_string(&exposure).expect("serializes");
        let reparsed: McpExposure = serde_json::from_str(&serialized).expect("reparses");
        assert_eq!(reparsed, exposure);
    }

    /// A fixed surface whose one target `stack` takes its members from the
    /// source written in `source`.
    fn daemon_document(source: &str) -> String {
        format!(
            r#"{{
            peppy_schema: "mcp_exposure/v1",
            manifest: {{ name: "framework_controls", tag: "v1" }},
            server: {{ title: "Robot stack (peppy framework)" }},
            targets: {{
                stack: {{
                    {source}
                    services: [
                        {{
                            member: "list",
                            tool: "stack.list",
                            description: "Report what this stack can add and remove.",
                            operation: "read_only",
                            deadline_ms: 5000,
                        }},
                    ],
                }},
            }},
        }}"#
        )
    }

    const ROBOT_MEMBERSHIP: &str = r#"daemon: { name: "robot_membership", tag: "v1" },"#;

    #[test]
    fn a_daemon_target_names_an_interface_by_name_and_tag() {
        let exposure = parse(&daemon_document(ROBOT_MEMBERSHIP)).expect("parses");
        let stack = &targets_of(&exposure)["stack"];
        let interface = stack.source.daemon().expect("a daemon target");
        assert_eq!(interface.to_string(), "robot_membership:v1");
        assert_eq!(stack.source.contract(), None);
        assert_eq!(
            stack.source.to_string(),
            "daemon interface `robot_membership:v1`"
        );

        let serialized = serde_json::to_value(&exposure).expect("serializes");
        assert_eq!(
            serialized["targets"]["stack"]["daemon"],
            serde_json::json!({ "name": "robot_membership", "tag": "v1" }),
            "the reference is written back with no pin and no contract"
        );
        assert!(serialized["targets"]["stack"].get("contract").is_none());
        let reparsed: McpExposure = serde_json::from_value(serialized).expect("reparses");
        assert_eq!(reparsed, exposure);
    }

    #[test]
    fn a_target_names_exactly_one_source() {
        let both = parse_err(&daemon_document(&format!(
            r#"{ROBOT_MEMBERSHIP} contract: {{ name: "rgb_camera", tag: "v1" }},"#
        )));
        assert!(
            both.contains("target `stack` names both `contract` and `daemon`"),
            "{both}"
        );
        let neither = parse_err(&daemon_document(""));
        assert!(
            neither.contains("target `stack` names no source")
                && neither.contains("`contract: { name, tag }`")
                && neither.contains("`daemon: { name, tag }`"),
            "{neither}"
        );
    }

    #[test]
    fn a_daemon_target_is_never_pinned() {
        let err = parse_err(&daemon_document(&format!(
            r#"daemon: {{ name: "robot_membership", tag: "v1", sha256: "{RGB_SHA}" }},"#
        )));
        assert!(
            err.contains(
                "target `stack` pins daemon interface `robot_membership:v1` with `sha256`"
            ) && err.contains("compiled into peppy and is never pinned"),
            "{err}"
        );
        let err = parse_err(&daemon_document(
            r#"daemon: { name: "robot_membership", tag: "v1", version: 2 },"#,
        ));
        assert!(err.contains("version"), "{err}");
    }

    #[test]
    fn a_daemon_target_sits_on_a_fixed_surface_only() {
        let doc = per_robot(ROBOTS).replace(
            r#"contract: { name: "robot_status", tag: "v1" },"#,
            ROBOT_MEMBERSHIP,
        );
        let err = parse_err(&doc);
        assert!(
            err.contains(
                "target `status` names daemon interface `robot_membership:v1` on a per-robot surface"
            ) && err.contains("routed by `robot`")
                && err.contains("belongs in an exposure without `robots`"),
            "{err}"
        );
    }

    #[test]
    fn the_member_rules_hold_for_a_daemon_target() {
        let empty = with_targets(&format!("stack: {{ {ROBOT_MEMBERSHIP} }},"));
        assert!(parse_err(&empty).contains("target `stack` selects no members"));

        let twice = daemon_document(ROBOT_MEMBERSHIP).replace(
            "services: [",
            r#"services: [
                        {
                            member: "list",
                            tool: "stack.list_again",
                            description: "Report again.",
                            operation: "read_only",
                            deadline_ms: 5000,
                        },"#,
        );
        assert!(
            parse_err(&twice)
                .contains("target `stack` selects service member `list` more than once")
        );

        let record = daemon_document(ROBOT_MEMBERSHIP).replace(
            "targets: {",
            r#"call_record: { tool: "stack.list", description: "The calls.", keep: 10 },
            targets: {"#,
        );
        assert!(parse_err(&record).contains("public name `stack.list` is declared more than once"));
    }
}
