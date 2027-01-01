//! Properties of the operational policies and of the exposure validation:
//!
//! - A rate is accepted exactly when it is positive and finite, constructed or read from JSON5.
//! - Read from JSON, an integer limit (a JPEG quality, either end of a depth range, a topic's
//!   `freshness.max_age_ms`, a service's `deadline_ms`, an action's `deadline_ms` or
//!   `progress_timeout_ms`) is accepted exactly when it is an integer within its range, and it
//!   reads as that integer; a float is refused, whole-valued or not.
//! - A depth range is accepted exactly when its `near` is above 0 and below its `far`, both
//!   16-bit counts.
//! - An action parses exactly when it declares one bound and puts no confirmation in front of a
//!   progress bound, and it writes back as it is written.
//! - The content policies of an entry cohere exactly when `on_oversize` has a
//!   `max_result_bytes` to act on and downscales a `jpeg`, `png` or `png16` picture alone.
//! - An image representation parses exactly when its codec takes each option and role it
//!   declares and no role is blank, and it writes back as it is written.
//! - A bundle holds exactly the members its exposure allowlists, in document order, each bound
//!   to the member of the contract or the daemon interface its target names.
//! - An exposure with one duplicate, unknown or mismatched entry yields an error that names it,
//!   never a bundle.

use std::collections::BTreeSet;
use std::num::{FpCategory, NonZeroU64};
use std::ops::{Range, RangeInclusive};

use hegel::TestCase;
use hegel::generators::{self as gs, Generator, PrintableGenerator};
use peppy_config_model::contract_member::{ContractMembers, ContractTopics};
use peppy_config_model::failure_kind::ContractFailureKinds;
use peppy_config_model::fingerprint::ManifestFingerprint;
use peppy_mcp_catalog::{
    ActionExposure, BundleContractPin, BundleDaemonTarget, BundleSurface, ContentPolicies,
    DeclaredMembers, DepthRange, FrameCodec, FrameFields, GoalBound, GridFields, GridMapping,
    ImageCodec, ImageRepresentation, JpegQuality, MaxHz, McpExposure, MemberSource, OversizePolicy,
    ResolvedContract, ResolvedInterface, ServiceExposure, TopicExposure, UpdatePolicy,
    ValidatedExposure, build_exposure_bundle,
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

// Policies.

/// A number as a document writes it.
#[derive(Debug, Clone, Copy)]
enum Literal {
    Integer(i128),
    Float(f64),
}

impl Literal {
    /// The text of the number. JSON5 writes the non-finite floats as `NaN`,
    /// `Infinity` and `-Infinity`, which JSON refuses.
    fn text(self) -> String {
        match self {
            Self::Integer(value) => value.to_string(),
            Self::Float(value) if value.is_nan() => "NaN".to_owned(),
            Self::Float(value) if value.is_infinite() => {
                let sign = if value.is_sign_negative() { "-" } else { "" };
                format!("{sign}Infinity")
            }
            Self::Float(value) => format!("{value:?}"),
        }
    }
}

/// Any `f64`, and the edges of the rule a rate follows: zero of each sign,
/// the nearest value past it on each side, the finite extremes, the
/// infinities and NaN.
fn rates() -> impl PrintableGenerator<f64> {
    let edges = vec![
        0.0,
        -0.0,
        f64::from_bits(1),
        -f64::from_bits(1),
        f64::MAX,
        f64::MIN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];
    hegel::one_of!(gs::floats::<f64>(), gs::sampled_from(edges))
}

#[hegel::test]
fn a_rate_is_accepted_exactly_when_positive_and_finite(tc: TestCase) {
    let rate = tc.draw(rates());
    let positive_finite = matches!(rate.classify(), FpCategory::Normal | FpCategory::Subnormal)
        && rate.is_sign_positive();

    let constructed = MaxHz::new(rate).ok().map(|rate| rate.get().to_bits());
    assert_eq!(
        constructed,
        positive_finite.then_some(rate.to_bits()),
        "{rate:?}"
    );
    let text = format!("{{ max_hz: {} }}", Literal::Float(rate).text());
    let read = json5::from_str::<UpdatePolicy>(&text)
        .ok()
        .map(|policy| policy.max_hz.get().to_bits());
    assert_eq!(read, positive_finite.then_some(rate.to_bits()), "{text}");
}

/// Any `i64`, any integer from the least to the greatest of `edges`, and
/// each edge with one step on each side.
fn numbers_around(edges: &[i128]) -> impl PrintableGenerator<i128> + use<> {
    let low = edges.iter().copied().min().expect("at least one edge");
    let high = edges.iter().copied().max().expect("at least one edge");
    let steps: Vec<i128> = edges
        .iter()
        .flat_map(|edge| [edge - 1, *edge, edge + 1])
        .collect();
    hegel::one_of!(
        gs::integers::<i64>().map(i128::from),
        gs::integers::<i128>().min_value(low).max_value(high),
        gs::sampled_from(steps)
    )
}

/// The fields that hold an integer limit.
#[derive(Debug, Clone, Copy)]
enum IntegerLimit {
    Quality,
    DepthNear,
    DepthFar,
    Freshness,
    ServiceDeadline,
    ActionDeadline,
    ActionProgress,
}

/// The string a document holds in the place of a number, which
/// `read_with_literal` writes as the number.
const LITERAL: &str = "<number>";

/// The value JSON reads from `document` with its string `LITERAL` written
/// as `literal`, or `None` when JSON refuses it.
fn read_with_literal<T: DeserializeOwned>(document: &Value, literal: &str) -> Option<T> {
    let text = document
        .to_string()
        .replace(&Value::from(LITERAL).to_string(), literal);
    serde_json::from_str(&text).ok()
}

/// The entry of `kind` with `field` holding `value` and no `deadline_ms`
/// beside it, read as `read_with_literal` reads it.
fn read_entry<T: DeserializeOwned>(
    kind: Kind,
    field: &str,
    value: Value,
    literal: &str,
) -> Option<T> {
    let mut written = entry(kind, "drawn", "drawn");
    written.remove("deadline_ms");
    written.insert(field.to_owned(), value);
    read_with_literal(&Value::Object(written), literal)
}

impl IntegerLimit {
    const ALL: [Self; 7] = [
        Self::Quality,
        Self::DepthNear,
        Self::DepthFar,
        Self::Freshness,
        Self::ServiceDeadline,
        Self::ActionDeadline,
        Self::ActionProgress,
    ];

    /// The integers the field accepts: a JPEG quality from 1 to 100, a
    /// 16-bit count on its side of the other end of a depth range (`near`
    /// is written below the largest count, `far` above 1), and a time limit
    /// from 1 to `u64::MAX` ms.
    fn range(self) -> RangeInclusive<i128> {
        match self {
            Self::Quality => 1..=100,
            Self::DepthNear => 1..=i128::from(u16::MAX) - 1,
            Self::DepthFar => 2..=i128::from(u16::MAX),
            Self::Freshness
            | Self::ServiceDeadline
            | Self::ActionDeadline
            | Self::ActionProgress => 1..=i128::from(u64::MAX),
        }
    }

    /// The ends of the field's range and the largest value of the integer
    /// type it is read into.
    fn edges(self) -> Vec<i128> {
        let largest = match self {
            Self::Quality => i128::from(u8::MAX),
            Self::DepthNear | Self::DepthFar => i128::from(u16::MAX),
            Self::Freshness
            | Self::ServiceDeadline
            | Self::ActionDeadline
            | Self::ActionProgress => i128::from(u64::MAX),
        };
        vec![*self.range().start(), *self.range().end(), largest]
    }

    /// The integer a JSON document that writes `literal` in this field reads
    /// as, or `None` when the document is refused.
    fn read(self, literal: &str) -> Option<i128> {
        let number = Value::from(LITERAL);
        match self {
            Self::Quality => serde_json::from_str::<JpegQuality>(literal)
                .ok()
                .map(|quality| quality.get().into()),
            Self::DepthNear => {
                let document = json!({ "near": number, "far": u16::MAX });
                let range: DepthRange = read_with_literal(&document, literal)?;
                Some(range.near().into())
            }
            Self::DepthFar => {
                let document = json!({ "near": 1, "far": number });
                let range: DepthRange = read_with_literal(&document, literal)?;
                Some(range.far().into())
            }
            Self::Freshness => {
                let freshness = json!({ "max_age_ms": number });
                let topic: TopicExposure =
                    read_entry(Kind::Topic, "freshness", freshness, literal)?;
                Some(topic.freshness.max_age_ms.get().into())
            }
            Self::ServiceDeadline => {
                let service: ServiceExposure =
                    read_entry(Kind::Service, "deadline_ms", number, literal)?;
                Some(service.deadline_ms.get().into())
            }
            Self::ActionDeadline => {
                let action: ActionExposure =
                    read_entry(Kind::Action, "deadline_ms", number, literal)?;
                match action.bound {
                    GoalBound::WholeGoal { deadline_ms } => Some(deadline_ms.get().into()),
                    GoalBound::Progress { .. } => None,
                }
            }
            Self::ActionProgress => {
                let action: ActionExposure =
                    read_entry(Kind::Action, "progress_timeout_ms", number, literal)?;
                match action.bound {
                    GoalBound::Progress { window_ms } => Some(window_ms.get().into()),
                    GoalBound::WholeGoal { .. } => None,
                }
            }
        }
    }
}

/// What a document writes in the field of `limit`: an integer around the
/// field's edges, a whole-valued float, or any float.
fn integer_limit_literals(limit: IntegerLimit) -> impl PrintableGenerator<Literal> {
    hegel::one_of!(
        numbers_around(&limit.edges()).map(Literal::Integer),
        gs::integers::<i32>().map(|value| Literal::Float(f64::from(value))),
        gs::floats::<f64>().map(Literal::Float)
    )
}

#[hegel::test]
fn read_from_json_an_integer_limit_is_accepted_exactly_when_an_integer_in_its_range(tc: TestCase) {
    let limit = tc.draw(gs::sampled_from(IntegerLimit::ALL.as_slice()));
    let literal = tc.draw(integer_limit_literals(limit));
    let expected = match literal {
        Literal::Integer(value) => limit.range().contains(&value).then_some(value),
        Literal::Float(_) => None,
    };
    let text = literal.text();
    assert_eq!(limit.read(&text), expected, "{limit:?}: {text}");
    if let (IntegerLimit::Quality, Literal::Integer(value)) = (limit, literal)
        && let Ok(byte) = u8::try_from(value)
    {
        let constructed = JpegQuality::new(byte)
            .ok()
            .map(|quality| quality.get().into());
        assert_eq!(constructed, expected, "{byte}");
    }
}

#[hegel::test]
fn a_depth_range_is_accepted_exactly_when_near_is_above_zero_and_below_far(tc: TestCase) {
    let counts = || numbers_around(&[0, i128::from(u16::MAX)]);
    let near = tc.draw(counts());
    let far = if tc.draw(gs::booleans()) {
        near + tc.draw(gs::integers::<i128>().min_value(-1).max_value(1))
    } else {
        tc.draw(counts())
    };
    let fitting = u16::try_from(near).ok().zip(u16::try_from(far).ok());
    let accepted = fitting.is_some_and(|(near, far)| 0 < near && near < far);

    let read =
        serde_json::from_str::<DepthRange>(&format!(r#"{{"near": {near}, "far": {far}}}"#)).ok();
    assert_eq!(read.is_some(), accepted, "{near}, {far}: {read:?}");
    if let Some((near, far)) = fitting {
        let constructed = DepthRange::new(near, far).ok();
        assert_eq!(constructed, read, "{near}, {far}");
        if let Some(range) = constructed {
            assert_eq!((range.near(), range.far()), (near, far));
        }
    }
}

/// Any integer from 1 to `u64::MAX`: a time limit or a size an entry accepts.
fn nonzero() -> impl PrintableGenerator<NonZeroU64> {
    gs::integers::<u64>()
        .min_value(1)
        .map(|value| NonZeroU64::new(value).expect("the value is at least 1"))
}

#[hegel::test]
fn an_action_parses_exactly_when_one_bound_holds_its_goal_and_a_confirmation_waits_on_a_deadline(
    tc: TestCase,
) {
    let deadline = tc.draw(gs::optional(nonzero()));
    let window = tc.draw(gs::optional(nonzero()));
    let confirmation_required = tc.draw(gs::booleans());

    let mut written = entry(Kind::Action, "record", "recorder.record");
    written.remove("deadline_ms");
    let declared = [("deadline_ms", deadline), ("progress_timeout_ms", window)];
    written.extend(
        declared
            .into_iter()
            .filter_map(|(field, limit)| Some((field.to_owned(), json!(limit?)))),
    );
    written
        .extend(confirmation_required.then(|| ("confirmation_required".to_owned(), json!(true))));
    let written = Value::Object(written);
    let text = document(&[(
        "recorder",
        json!({ "contract": { "name": "drawn", "tag": TAG }, "actions": [written] }),
    )]);

    let bound = match (deadline, window) {
        (Some(deadline_ms), None) => Some(GoalBound::WholeGoal { deadline_ms }),
        (None, Some(window_ms)) => Some(GoalBound::Progress { window_ms }),
        (Some(_), Some(_)) | (None, None) => None,
    };
    let accepted = bound.is_some_and(|bound| {
        !(confirmation_required && matches!(bound, GoalBound::Progress { .. }))
    });
    let parsed = serde_json::from_str::<McpExposure>(&text);
    assert_eq!(parsed.is_ok(), accepted, "{written}: {parsed:?}");
    let Ok(exposure) = parsed else {
        return;
    };
    let targets = exposure.surface.targets();
    let action = &targets[0].1.actions[0];
    assert_eq!(Some(action.bound), bound);
    assert_eq!(action.confirmation_required, confirmation_required);
    let rewritten = serde_json::to_value(&exposure).expect("an exposure serializes");
    assert_eq!(rewritten["targets"]["recorder"]["actions"][0], written);
}

/// A representation in `codec`: a frame in `jpeg`, `png16` or `raw`, or a
/// grid drawn in `png`.
fn representation(tc: &TestCase, codec: ImageCodec) -> ImageRepresentation {
    let frame = |codec| ImageRepresentation::Frame {
        codec,
        quality: None,
        depth_range: None,
        fields: FrameFields {
            data: "frame".to_owned(),
            encoding: "encoding".to_owned(),
            width: "width".to_owned(),
            height: "height".to_owned(),
        },
    };
    match codec {
        ImageCodec::Jpeg => frame(FrameCodec::Jpeg),
        ImageCodec::Png16 => frame(FrameCodec::Png16),
        ImageCodec::Raw => frame(FrameCodec::Raw),
        ImageCodec::Png => ImageRepresentation::Grid {
            grid: tc.draw(gs::sampled_from(
                [GridMapping::Occupancy, GridMapping::Costs].as_slice(),
            )),
            fields: GridFields {
                data: "cells".to_owned(),
                width: "columns".to_owned(),
                height: "rows".to_owned(),
                cell_size: "cell_size_m".to_owned(),
            },
        },
    }
}

#[hegel::test]
fn content_policies_cohere_exactly_when_on_oversize_has_a_size_and_a_picture_to_act_on(
    tc: TestCase,
) {
    let codecs = [
        None,
        Some(ImageCodec::Jpeg),
        Some(ImageCodec::Png),
        Some(ImageCodec::Png16),
        Some(ImageCodec::Raw),
    ];
    let codec = tc.draw(gs::sampled_from(codecs.as_slice()));
    let representation = codec.map(|codec| representation(&tc, codec));
    let max_result_bytes = tc.draw(gs::optional(nonzero()));
    let oversize_policies = [
        None,
        Some(OversizePolicy::Downscale),
        Some(OversizePolicy::Reject),
    ];
    let on_oversize = tc.draw(gs::sampled_from(oversize_policies.as_slice()));
    let context = tc.draw(gs::text().alphabet("ab `").min_size(1).max_size(6));

    let has_a_size = on_oversize.is_none() || max_result_bytes.is_some();
    let has_a_picture = on_oversize != Some(OversizePolicy::Downscale)
        || matches!(
            codec,
            Some(ImageCodec::Jpeg | ImageCodec::Png | ImageCodec::Png16)
        );
    let policies = ContentPolicies {
        representation: representation.as_ref(),
        max_result_bytes,
        on_oversize,
    };
    let verdict = policies.check_coherence(&context);
    assert_eq!(
        verdict.is_ok(),
        has_a_size && has_a_picture,
        "{policies:?}: {verdict:?}"
    );
    if let Err(error) = verdict {
        assert!(error.starts_with(&format!("{context}: ")), "{error}");
    }
}

/// The parts of a written representation that its codec rules: an option,
/// a role a codec takes or leaves out, and the text of a role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Quality,
    DepthRange,
    Grid,
    Encoding,
    CellSize,
    BlankRole,
}

impl Part {
    const ALL: [Self; 6] = [
        Self::Quality,
        Self::DepthRange,
        Self::Grid,
        Self::Encoding,
        Self::CellSize,
        Self::BlankRole,
    ];
}

#[hegel::test]
fn a_representation_parses_exactly_when_its_codec_takes_what_it_declares(tc: TestCase) {
    let image = tc.draw(gs::sampled_from(["jpeg", "png", "png16", "raw"].as_slice()));
    let (jpeg, png) = (image == "jpeg", image == "png");
    // Each case writes its parts as the codec's rules ask, apart from up to
    // two flipped parts, so each case breaks at most two rules.
    let flipped = tc.draw(gs::btree_sets(gs::sampled_from(Part::ALL.as_slice())).max_size(2));
    let ruled_unless_flipped = |part: Part, ruled: bool| ruled != flipped.contains(&part);
    // `jpeg` takes a quality and a depth range or leaves them out.
    let option = |part: Part| {
        if jpeg {
            tc.draw(gs::booleans())
        } else {
            flipped.contains(&part)
        }
    };
    let quality =
        option(Part::Quality).then(|| tc.draw(gs::integers::<u8>().min_value(1).max_value(100)));
    let depth_range = option(Part::DepthRange).then(|| {
        let near = tc.draw(gs::integers::<u16>().min_value(1).max_value(u16::MAX - 1));
        let far = tc.draw(gs::integers::<u16>().min_value(near + 1));
        json!({ "near": near, "far": far })
    });
    let grid = ruled_unless_flipped(Part::Grid, png)
        .then(|| tc.draw(gs::sampled_from(["occupancy", "costs"].as_slice())));
    let encoding = ruled_unless_flipped(Part::Encoding, !png);
    let cell_size = ruled_unless_flipped(Part::CellSize, png);
    let roles: Vec<&str> = ["data", "encoding", "width", "height", "cell_size"]
        .into_iter()
        .filter(|role| match *role {
            "encoding" => encoding,
            "cell_size" => cell_size,
            _ => true,
        })
        .collect();
    let blank = flipped
        .contains(&Part::BlankRole)
        .then(|| tc.draw(gs::sampled_from(roles.clone())));
    let fields: Vec<(&str, String)> = roles
        .iter()
        .map(|role| {
            let text = if blank == Some(*role) {
                tc.draw(gs::text().alphabet(" ").max_size(2))
            } else {
                tc.draw(gs::text().alphabet("ab").min_size(1).max_size(2))
            };
            (*role, text)
        })
        .collect();

    let declares = |role: &str| fields.iter().any(|(name, _)| *name == role);
    let blank_role = fields.iter().any(|(_, text)| text.trim().is_empty());
    let roles_fit = if png {
        grid.is_some() && !declares("encoding") && declares("cell_size")
    } else {
        grid.is_none() && declares("encoding") && !declares("cell_size")
    };
    let accepted =
        !blank_role && (quality.is_none() || jpeg) && (depth_range.is_none() || jpeg) && roles_fit;

    let fields: Map<String, Value> = fields
        .into_iter()
        .map(|(role, text)| (role.to_owned(), Value::from(text)))
        .collect();
    let written = Value::Object(
        [
            ("image", Some(json!(image))),
            ("quality", quality.map(Value::from)),
            ("grid", grid.map(Value::from)),
            ("fields", Some(Value::Object(fields))),
            ("depth_range", depth_range),
        ]
        .into_iter()
        .filter_map(|(key, value)| Some((key.to_owned(), value?)))
        .collect(),
    );
    let parsed = serde_json::from_value::<ImageRepresentation>(written.clone());
    assert_eq!(parsed.is_ok(), accepted, "{written}: {parsed:?}");
    if let Ok(representation) = parsed {
        let rewritten = serde_json::to_value(&representation).expect("a representation serializes");
        assert_eq!(rewritten, written);
    }
}

// Exposure validation.

/// The tag of every drawn source and exposure.
const TAG: &str = "v1";

/// The kinds of member an allowlist selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Topic,
    Service,
    Action,
}

impl Kind {
    const ALL: [Self; 3] = [Self::Topic, Self::Service, Self::Action];

    /// The word a violation names the kind by.
    fn singular(self) -> &'static str {
        match self {
            Self::Topic => "topic",
            Self::Service => "service",
            Self::Action => "action",
        }
    }

    /// The section of a target that lists members of the kind.
    fn section(self) -> &'static str {
        match self {
            Self::Topic => "topics",
            Self::Service => "services",
            Self::Action => "actions",
        }
    }
}

/// The allowlist entry that selects `member` of `kind` under the public name
/// `public`, with the policies its kind requires: each time limit 1 ms and
/// the rate 1 Hz, and an action's goal bounded by its `deadline_ms`.
fn entry(kind: Kind, member: &str, public: &str) -> Map<String, Value> {
    let entry = match kind {
        Kind::Topic => json!({
            "member": member,
            "resource": public,
            "description": "Drawn.",
            "freshness": { "max_age_ms": 1 },
            "update": { "max_hz": 1.0 },
        }),
        Kind::Service => json!({
            "member": member,
            "tool": public,
            "description": "Drawn.",
            "operation": "read_only",
            "deadline_ms": 1,
        }),
        Kind::Action => json!({
            "member": member,
            "tool": public,
            "description": "Drawn.",
            "operation": "long_running",
            "deadline_ms": 1,
        }),
    };
    match entry {
        Value::Object(entry) => entry,
        _ => unreachable!("`json!` writes an object for an object"),
    }
}

/// Where a source's members come from: a contract, whose bytes fingerprint
/// to `sha256`, or an interface of the daemon, which is never pinned.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Origin {
    Contract { sha256: ManifestFingerprint },
    Interface,
}

/// A drawn source of members: a contract or a daemon interface.
#[derive(Debug)]
struct Source {
    name: String,
    origin: Origin,
    members: ContractMembers,
}

impl Source {
    /// The names of the members of `kind`, in declaration order.
    fn names(&self, kind: Kind) -> Vec<String> {
        match kind {
            Kind::Topic => self.members.topics.iter().map(|t| t.name.clone()).collect(),
            Kind::Service => self
                .members
                .services
                .iter()
                .map(|s| s.name.clone())
                .collect(),
            Kind::Action => self
                .members
                .actions
                .iter()
                .map(|a| a.name.clone())
                .collect(),
        }
    }

    fn declared(&self) -> DeclaredMembers<'_> {
        DeclaredMembers {
            topics: &self.members.topics,
            services: &self.members.services,
            actions: &self.members.actions,
            failure_kinds: &self.members.failure_kinds,
            marks: &self.members.marks,
        }
    }

    /// The source as a violation names it.
    fn label(&self) -> String {
        match self.origin {
            Origin::Contract { .. } => format!("contract `{}:{TAG}`", self.name),
            Origin::Interface => format!("daemon interface `{}:{TAG}`", self.name),
        }
    }

    /// The source behind the entries of the target `target`, as the bundle
    /// records it.
    fn behind(&self, target: &str) -> MemberSource {
        match &self.origin {
            Origin::Contract { sha256 } => MemberSource::Slot(BundleContractPin {
                name: self.name.clone(),
                tag: TAG.to_owned(),
                sha256: sha256.to_string(),
                link_id: target.to_owned(),
            }),
            Origin::Interface => MemberSource::Daemon(BundleDaemonTarget {
                target: target.to_owned(),
                name: self.name.clone(),
                tag: TAG.to_owned(),
            }),
        }
    }
}

/// Member names over a few characters every member name allows, short
/// enough that names repeat across kinds and one name begins another.
fn member_names() -> impl PrintableGenerator<String> {
    gs::text().alphabet("ab_").min_size(1).max_size(2)
}

/// The declarations of the members `names`, each with a description alone.
fn declarations<T: DeserializeOwned>(names: &BTreeSet<String>) -> Vec<T> {
    names
        .iter()
        .map(|name| {
            serde_json::from_value(json!({ "name": name, "description": "Drawn." }))
                .expect("a member declares a name and a description")
        })
        .collect()
}

/// A contract or a daemon interface of up to three members of each kind, at
/// least one in all.
fn draw_source(tc: &TestCase, index: usize) -> Source {
    let topics = tc.draw(gs::btree_sets(member_names()).max_size(3));
    let services = tc.draw(gs::btree_sets(member_names()).max_size(3));
    let actions = tc.draw(gs::btree_sets(member_names()).max_size(3));
    tc.assume(!(topics.is_empty() && services.is_empty() && actions.is_empty()));
    let name = format!("source_{index}");
    let origin = if tc.draw(gs::booleans()) {
        Origin::Contract {
            sha256: ManifestFingerprint::of_bytes(name.as_bytes()),
        }
    } else {
        Origin::Interface
    };
    Source {
        members: ContractMembers::new(
            ContractFailureKinds::default(),
            ContractTopics {
                emits: declarations(&topics),
                ..ContractTopics::default()
            },
            declarations(&services),
            declarations(&actions),
        )
        .expect("a member that lists no failure kind lists declared kinds"),
        name,
        origin,
    }
}

/// One allowlist entry: the member it selects and its public name.
#[derive(Debug, Clone)]
struct Entry {
    kind: Kind,
    member: String,
    public: String,
}

/// One target: the source it names, by its index among the drawn ones, the
/// fingerprint a contract target pins, and its allowlist in document order.
#[derive(Debug, Clone)]
struct Target {
    name: String,
    source: usize,
    pin: Option<ManifestFingerprint>,
    entries: Vec<Entry>,
}

impl Target {
    /// The target as a document writes it: its source, then the entries of
    /// each kind under the kind's section.
    fn body(&self, source: &Source) -> Value {
        let reference: Map<String, Value> = [("name", json!(source.name)), ("tag", json!(TAG))]
            .into_iter()
            .chain(
                self.pin
                    .iter()
                    .map(|pin| ("sha256", json!(pin.to_string()))),
            )
            .map(|(key, value)| (key.to_owned(), value))
            .collect();
        let key = match source.origin {
            Origin::Contract { .. } => "contract",
            Origin::Interface => "daemon",
        };
        let sections = Kind::ALL.into_iter().filter_map(|kind| {
            let entries: Vec<Value> = self
                .entries
                .iter()
                .filter(|selected| selected.kind == kind)
                .map(|selected| Value::Object(entry(kind, &selected.member, &selected.public)))
                .collect();
            (!entries.is_empty()).then(|| (kind.section().to_owned(), Value::Array(entries)))
        });
        let reference = (key.to_owned(), Value::Object(reference));
        Value::Object(std::iter::once(reference).chain(sections).collect())
    }

    /// The target with `extra` appended to its allowlist.
    fn with(&self, extra: Entry) -> Self {
        Self {
            entries: self.entries.iter().cloned().chain([extra]).collect(),
            ..self.clone()
        }
    }
}

/// An index into a list of `len` items.
fn index(tc: &TestCase, len: usize) -> usize {
    tc.draw(gs::integers::<usize>().max_value(len - 1))
}

/// A target that allowlists a drawn selection of its source's members in a
/// drawn order: at least one member, each member of a service or an action
/// once, and a topic any number of times. A contract target pins its
/// contract's fingerprint or leaves it out.
fn draw_target(tc: &TestCase, position: usize, sources: &[Source]) -> Target {
    let source = index(tc, sources.len());
    let declared: Vec<(Kind, String)> = Kind::ALL
        .into_iter()
        .flat_map(|kind| {
            sources[source]
                .names(kind)
                .into_iter()
                .map(move |name| (kind, name))
        })
        .collect();
    let selected = tc.draw(gs::samples(declared).without_replacement().min_size(1));
    let rereads = tc.draw(gs::samples(sources[source].names(Kind::Topic)).max_size(2));
    let name = format!("target_{position}");
    let entries = selected
        .into_iter()
        .chain(rereads.into_iter().map(|member| (Kind::Topic, member)))
        .enumerate()
        .map(|(order, (kind, member))| Entry {
            public: format!("{name}.{}{order}", kind.singular()),
            kind,
            member,
        })
        .collect();
    let pin = match &sources[source].origin {
        Origin::Contract { sha256 } => tc.draw(gs::booleans()).then(|| sha256.clone()),
        Origin::Interface => None,
    };
    Target {
        name,
        source,
        pin,
        entries,
    }
}

/// One to three sources, and one to three targets that each allowlist
/// members of one of them.
fn draw_exposure(tc: &TestCase) -> (Vec<Source>, Vec<Target>) {
    let source_count = tc.draw(gs::integers::<usize>().min_value(1).max_value(3));
    let sources: Vec<Source> = (0..source_count)
        .map(|position| draw_source(tc, position))
        .collect();
    let target_count = tc.draw(gs::integers::<usize>().min_value(1).max_value(3));
    let targets = (0..target_count)
        .map(|position| draw_target(tc, position, &sources))
        .collect();
    (sources, targets)
}

/// The text of an exposure document with `targets` in order, each written as
/// its key and its body; a key may repeat.
fn document(targets: &[(&str, Value)]) -> String {
    let targets = targets
        .iter()
        .map(|(name, body)| format!("{}: {body}", Value::from(*name)))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"{{"peppy_schema": "mcp_exposure/v1", "manifest": {{"name": "drawn", "tag": "{TAG}"}}, "server": {{"title": "Drawn"}}, "targets": {{{targets}}}}}"#
    )
}

/// The document that writes `targets`, each naming its source among
/// `sources`.
fn written(sources: &[Source], targets: &[Target]) -> String {
    let bodies: Vec<(&str, Value)> = targets
        .iter()
        .map(|target| (target.name.as_str(), target.body(&sources[target.source])))
        .collect();
    document(&bodies)
}

/// What an exposure document comes to against the sources provided.
#[derive(Debug)]
enum Verdict {
    /// The document is refused on its own, with this error.
    Unparsed(String),
    /// The document parses and its validation reports these violations.
    Invalid(Vec<String>),
    /// The document validates.
    Built(Box<ValidatedExposure>),
}

fn verdict(text: &str, provided: &[&Source]) -> Verdict {
    let exposure = match serde_json::from_str::<McpExposure>(text) {
        Ok(exposure) => exposure,
        Err(error) => return Verdict::Unparsed(error.to_string()),
    };
    let contracts: Vec<ResolvedContract<'_>> = provided
        .iter()
        .filter_map(|source| match &source.origin {
            Origin::Contract { sha256 } => Some(ResolvedContract {
                name: &source.name,
                tag: TAG,
                sha256,
                members: source.declared(),
            }),
            Origin::Interface => None,
        })
        .collect();
    let interfaces: Vec<ResolvedInterface<'_>> = provided
        .iter()
        .filter(|source| source.origin == Origin::Interface)
        .map(|source| ResolvedInterface {
            name: &source.name,
            tag: TAG,
            members: source.declared(),
        })
        .collect();
    match build_exposure_bundle(&exposure, &contracts, &interfaces) {
        Ok(validated) => Verdict::Built(Box::new(validated)),
        Err(error) => Verdict::Invalid(error.violations),
    }
}

/// One entry of a bundle: its target, member and public name, and the
/// source and the name of the member it is bound to.
#[derive(Debug, PartialEq)]
struct Row {
    target: String,
    member: String,
    name: String,
    source: MemberSource,
    bound: String,
}

/// The rows of a bundle's entries of one kind, from the pairs of an entry
/// and the member it is bound to that `$entries` yields.
macro_rules! rows {
    ($entries:expr) => {
        $entries
            .map(|(entry, bound)| Row {
                target: entry.target.clone(),
                member: entry.member.clone(),
                name: entry.name.clone(),
                source: bound.source.clone(),
                bound: bound.member.name.clone(),
            })
            .collect::<Vec<Row>>()
    };
}

#[hegel::test]
fn a_bundle_holds_exactly_the_members_its_exposure_allowlists(tc: TestCase) {
    let (sources, targets) = draw_exposure(&tc);
    let provided: Vec<&Source> = sources.iter().collect();
    let validated = match verdict(&written(&sources, &targets), &provided) {
        Verdict::Built(validated) => validated,
        refused => panic!("an allowlist of declared members is refused: {refused:?}"),
    };

    let behind = |target: &Target| sources[target.source].behind(&target.name);
    let allowlisted = |kind: Kind| -> Vec<Row> {
        targets
            .iter()
            .flat_map(|target| {
                let source = behind(target);
                target
                    .entries
                    .iter()
                    .filter(move |selected| selected.kind == kind)
                    .map(move |selected| Row {
                        target: target.name.clone(),
                        member: selected.member.clone(),
                        name: selected.public.clone(),
                        source: source.clone(),
                        bound: selected.member.clone(),
                    })
            })
            .collect()
    };
    let resources = rows!(validated.resources());
    let tools = rows!(validated.tools());
    let tasks = rows!(validated.tasks());
    let bundle = &validated.bundle;
    assert_eq!(
        (
            bundle.resources.len(),
            bundle.tools.len(),
            bundle.tasks.len()
        ),
        (resources.len(), tools.len(), tasks.len()),
        "one bound member per entry"
    );
    assert_eq!(resources, allowlisted(Kind::Topic));
    assert_eq!(tools, allowlisted(Kind::Service));
    assert_eq!(tasks, allowlisted(Kind::Action));
    let behind_targets: Vec<MemberSource> = targets.iter().map(behind).collect();
    let contracts = behind_targets
        .iter()
        .filter_map(|source| match source {
            MemberSource::Slot(pin) => Some(pin.clone()),
            MemberSource::Daemon(_) => None,
        })
        .collect();
    let daemon_targets = behind_targets
        .iter()
        .filter_map(|source| match source {
            MemberSource::Daemon(daemon) => Some(daemon.clone()),
            MemberSource::Slot(_) => None,
        })
        .collect();
    assert_eq!(
        bundle.surface,
        BundleSurface::Fixed {
            contracts,
            daemon_targets
        }
    );
    assert!(bundle.pictures.is_empty(), "{:?}", bundle.pictures);
    assert_eq!(bundle.call_record, None);
}

/// One duplicate, unknown or mismatched entry an exposure or its validation
/// can hold.
#[derive(Debug, Clone, Copy)]
enum Defect {
    /// A target selects a member its source does not declare.
    UnknownMember,
    /// A target selects a service or an action twice.
    DuplicateMember,
    /// Two targets share a name.
    DuplicateTarget,
    /// Two entries share a public name.
    DuplicatePublicName,
    /// A target names a contract or a daemon interface that is not provided.
    MissingSource,
    /// A contract or a daemon interface is provided twice.
    DuplicateSource,
    /// A contract target pins a fingerprint its contract's bytes do not have.
    PinMismatch,
}

impl Defect {
    const ALL: [Self; 7] = [
        Self::UnknownMember,
        Self::DuplicateMember,
        Self::DuplicateTarget,
        Self::DuplicatePublicName,
        Self::MissingSource,
        Self::DuplicateSource,
        Self::PinMismatch,
    ];

    /// Whether an exposure of `targets` over `sources` has what the defect
    /// changes: a service or an action, two entries, a contract target.
    fn applies(self, sources: &[Source], targets: &[Target]) -> bool {
        let entries = || targets.iter().flat_map(|target| &target.entries);
        match self {
            Self::DuplicateMember => entries().any(|selected| selected.kind != Kind::Topic),
            Self::DuplicatePublicName => entries().count() >= 2,
            Self::PinMismatch => targets
                .iter()
                .any(|target| sources[target.source].origin != Origin::Interface),
            Self::UnknownMember
            | Self::DuplicateTarget
            | Self::MissingSource
            | Self::DuplicateSource => true,
        }
    }
}

/// The error an exposure with a defect yields.
#[derive(Debug)]
enum Refusal {
    /// The document is refused with an error that holds this text.
    Unparsed(String),
    /// Validation reports one violation per item, each starting with it.
    Invalid(Vec<String>),
}

#[hegel::test]
fn an_exposure_with_a_duplicate_unknown_or_mismatched_entry_yields_an_error_and_no_bundle(
    tc: TestCase,
) {
    let (sources, targets) = draw_exposure(&tc);
    let defects: Vec<Defect> = Defect::ALL
        .into_iter()
        .filter(|defect| defect.applies(&sources, &targets))
        .collect();
    let defect = tc.draw(gs::sampled_from(defects));
    let all: Vec<&Source> = sources.iter().collect();

    let (targets, provided, refusal) = match defect {
        Defect::UnknownMember => {
            let at = index(&tc, targets.len());
            let target = &targets[at];
            let source = &sources[target.source];
            let kind = tc.draw(gs::sampled_from(Kind::ALL.as_slice()));
            let declared = source.names(kind);
            let member = tc.draw(member_names().filter(move |name| !declared.contains(name)));
            let extra = Entry {
                kind,
                member: member.clone(),
                public: format!("{}.unknown", target.name),
            };
            let kind = kind.singular();
            let violation = format!(
                "target `{}` selects {kind} member `{member}`, but {} declares no such {kind}",
                target.name,
                source.label()
            );
            (
                spliced(&targets, at..at + 1, target.with(extra)),
                all,
                Refusal::Invalid(vec![violation]),
            )
        }
        Defect::DuplicateMember => {
            let selected_kinds: Vec<Kind> = [Kind::Service, Kind::Action]
                .into_iter()
                .filter(|kind| {
                    targets
                        .iter()
                        .flat_map(|target| &target.entries)
                        .any(|selected| selected.kind == *kind)
                })
                .collect();
            let kind = tc.draw(gs::sampled_from(selected_kinds));
            let selected: Vec<(usize, String)> = targets
                .iter()
                .enumerate()
                .flat_map(|(at, target)| {
                    target
                        .entries
                        .iter()
                        .filter(|selected| selected.kind == kind)
                        .map(move |selected| (at, selected.member.clone()))
                })
                .collect();
            let (at, member) = tc.draw(gs::sampled_from(selected));
            let target = &targets[at];
            let extra = Entry {
                kind,
                member: member.clone(),
                public: format!("{}.again", target.name),
            };
            let error = format!(
                "target `{}` selects {} member `{member}` more than once",
                target.name,
                kind.singular()
            );
            (
                spliced(&targets, at..at + 1, target.with(extra)),
                all,
                Refusal::Unparsed(error),
            )
        }
        Defect::DuplicateTarget => {
            let twice = &targets[index(&tc, targets.len())];
            let at = index(&tc, targets.len() + 1);
            let error = format!("duplicate target `{}`", twice.name);
            (
                spliced(&targets, at..at, twice.clone()),
                all,
                Refusal::Unparsed(error),
            )
        }
        Defect::DuplicatePublicName => {
            let entries: Vec<(usize, usize)> = targets
                .iter()
                .enumerate()
                .flat_map(|(at, target)| (0..target.entries.len()).map(move |order| (at, order)))
                .collect();
            let pair = tc.draw(
                gs::samples(entries)
                    .without_replacement()
                    .min_size(2)
                    .max_size(2),
            );
            let (from, onto) = (pair[0], pair[1]);
            let public = targets[from.0].entries[from.1].public.clone();
            let target = &targets[onto.0];
            let clashing = Entry {
                public: public.clone(),
                ..target.entries[onto.1].clone()
            };
            let renamed = Target {
                entries: spliced(&target.entries, onto.1..onto.1 + 1, clashing),
                ..target.clone()
            };
            let error = format!("public name `{public}` is declared more than once");
            (
                spliced(&targets, onto.0..onto.0 + 1, renamed),
                all,
                Refusal::Unparsed(error),
            )
        }
        Defect::MissingSource => {
            let named: Vec<usize> = targets
                .iter()
                .map(|target| target.source)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let missing = tc.draw(gs::sampled_from(named));
            let provided = all
                .iter()
                .enumerate()
                .filter(|(at, _)| *at != missing)
                .map(|(_, source)| *source)
                .collect();
            let violations = targets
                .iter()
                .filter(|target| target.source == missing)
                .map(|target| {
                    format!(
                        "target `{}` references {}, which was not provided",
                        target.name,
                        sources[missing].label()
                    )
                })
                .collect();
            (targets, provided, Refusal::Invalid(violations))
        }
        Defect::DuplicateSource => {
            let twice = all[index(&tc, all.len())];
            let at = index(&tc, all.len() + 1);
            let violation = format!("{} was provided more than once", twice.label());
            (
                targets,
                spliced(&all, at..at, twice),
                Refusal::Invalid(vec![violation]),
            )
        }
        Defect::PinMismatch => {
            let pinned_targets: Vec<(usize, ManifestFingerprint)> = targets
                .iter()
                .enumerate()
                .filter_map(|(at, target)| match &sources[target.source].origin {
                    Origin::Contract { sha256 } => Some((at, sha256.clone())),
                    Origin::Interface => None,
                })
                .collect();
            let (at, sha256) = tc.draw(gs::sampled_from(pinned_targets));
            let target = &targets[at];
            let source = &sources[target.source];
            let other_bytes = source.name.clone();
            let other = tc.draw(gs::text().filter(move |text| *text != other_bytes));
            let pinned = ManifestFingerprint::of_bytes(other.as_bytes());
            let violation = format!(
                "target `{}` pins {} at sha256 `{pinned}`, but the resolved document's bytes \
                 fingerprint to `{sha256}`",
                target.name,
                source.label()
            );
            let mispinned = Target {
                pin: Some(pinned),
                ..target.clone()
            };
            (
                spliced(&targets, at..at + 1, mispinned),
                all,
                Refusal::Invalid(vec![violation]),
            )
        }
    };

    match (verdict(&written(&sources, &targets), &provided), refusal) {
        (Verdict::Unparsed(error), Refusal::Unparsed(expected)) => {
            assert!(error.contains(&expected), "{defect:?}: {error}");
        }
        (Verdict::Invalid(violations), Refusal::Invalid(expected)) => {
            assert_eq!(
                violations.len(),
                expected.len(),
                "{defect:?}: {violations:?}"
            );
            for (violation, expected) in violations.iter().zip(&expected) {
                assert!(violation.starts_with(expected), "{defect:?}: {violation}");
            }
        }
        (verdict, refusal) => panic!("{defect:?}: expected {refusal:?}, got {verdict:?}"),
    }
}

/// `items` with the items in `range` replaced by `item`.
fn spliced<T: Clone>(items: &[T], range: Range<usize>, item: T) -> Vec<T> {
    items[..range.start]
        .iter()
        .cloned()
        .chain([item])
        .chain(items[range.end..].iter().cloned())
        .collect()
}
