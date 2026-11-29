use config::validate_named_items;
use config::{
    description::Description,
    node::{MessageFormat, NativeEmittedTopic, QoSProfile, TopicRate, TopicRetention},
    rate::RateHz,
    runtime::Name,
    schema::PeppySchema,
};
use peppy_codec::contract::Manifest;
use serde::{
    Deserialize, Serialize,
    de::{self, Deserializer},
};

/// Reject any `peppy_schema` value other than `pairing/v1` so a node,
/// launcher, or contract document can't slip through `PeppyPairingParser`.
fn deserialize_pairing_v1_schema<'de, D>(deserializer: D) -> Result<PeppySchema, D::Error>
where
    D: Deserializer<'de>,
{
    PeppySchema::deserialize_expecting(deserializer, PeppySchema::PairingV1)
}

/// A named, two-role, topics-only contract: one document describes the whole
/// conversation between two node instances that pair 1:1 over it. Pairing
/// documents are stand-alone JSON5 files identified by
/// `peppy_schema: "pairing/v1"`; nodes reference them via
/// `depends_on.pairings`, declaring which of the two roles they play.
///
/// Direction is explicit data on each topic: a role emits the topics tagged
/// `emitted_by: <its name>` and consumes every topic tagged with the other
/// role's name. There is no nesting and no convention: the flat `topics`
/// list with per-topic `emitted_by` is the entire shape.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PeppyPairing {
    pub peppy_schema: PeppySchema,
    pub manifest: Manifest,
    /// Exactly two distinct role names.
    pub roles: Vec<Name>,
    /// The whole conversation, flat. Topic names are unique across the list
    /// (one namespace regardless of direction), which is what keeps the
    /// generated `pairings.<link_id>.<topic>` module namespace unambiguous.
    pub topics: Vec<PairingTopic>,
}

impl PeppyPairing {
    pub fn has_role(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r.as_str() == role)
    }
}

/// One topic of the conversation: its name, its description, QoS and shape,
/// plus `emitted_by`, which names the emitting role; the other role consumes
/// the topic. A pairing topic is live only.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(try_from = "RawPairingTopic")]
pub struct PairingTopic {
    pub emitted_by: String,
    pub name: String,
    pub description: Description,
    pub qos_profile: QoSProfile,
    /// The rate at which the emitting role publishes the topic to a peer, in
    /// hertz. A pairing has no parameters, so the rate is a number; a node
    /// states another one in its `topics.emits` entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_hz: Option<RateHz>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_format: Option<MessageFormat>,
}

impl PairingTopic {
    /// The topic with the shape of a native topic: its QoS and its message
    /// format, live only, as every pairing topic is.
    pub fn as_native(&self) -> NativeEmittedTopic {
        NativeEmittedTopic {
            name: self.name.clone(),
            description: self.description.clone(),
            qos_profile: self.qos_profile.clone(),
            retention: TopicRetention::LiveOnly,
            rate_hz: self.rate_hz.map(TopicRate::Hz),
            message_format: self.message_format.clone(),
        }
    }
}

/// A pairing topic as written. `retention` is read only to refuse it by name.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPairingTopic {
    emitted_by: String,
    #[serde(default)]
    name: String,
    description: Description,
    #[serde(default)]
    qos_profile: QoSProfile,
    #[serde(default)]
    rate_hz: Option<RateHz>,
    #[serde(default)]
    message_format: Option<MessageFormat>,
    #[serde(default, deserialize_with = "config::node::deserialize_present")]
    retention: Option<()>,
}

impl TryFrom<RawPairingTopic> for PairingTopic {
    type Error = String;

    fn try_from(raw: RawPairingTopic) -> Result<Self, String> {
        if raw.retention.is_some() {
            return Err(format!(
                "pairing topic `{}` must not carry `retention`: a pairing topic is live only",
                raw.name
            ));
        }
        Ok(Self {
            emitted_by: raw.emitted_by,
            name: raw.name,
            description: raw.description,
            qos_profile: raw.qos_profile,
            rate_hz: raw.rate_hz,
            message_format: raw.message_format,
        })
    }
}

/// Custom deserialization enforcing the pairing-document invariants after
/// the default shape parse:
///
/// - exactly two distinct role names, neither the reserved `_` sentinel;
/// - a `services` or `actions` key gets a targeted "pairings are
///   topics-only" error instead of a generic unknown-field message;
/// - a non-empty `topics` list (a pairing with no topics carries nothing);
///   a role with zero topics is fine: that is a strictly one-directional
///   pair;
/// - every `emitted_by` names one of the two declared roles;
/// - topic names are unique across the whole flat list.
impl<'de> Deserialize<'de> for PeppyPairing {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawPeppyPairing {
            #[serde(deserialize_with = "deserialize_pairing_v1_schema")]
            peppy_schema: PeppySchema,
            manifest: Manifest,
            #[serde(default)]
            roles: Vec<Name>,
            #[serde(default)]
            topics: Vec<PairingTopic>,
            // Captured only to produce a targeted error: pairing documents
            // are topics-only by design (see the pairing guide's "why topics
            // only" section). A null is a present key.
            #[serde(default, deserialize_with = "config::node::deserialize_present")]
            services: Option<()>,
            #[serde(default, deserialize_with = "config::node::deserialize_present")]
            actions: Option<()>,
        }

        let raw = RawPeppyPairing::deserialize(deserializer)?;

        if raw.services.is_some() || raw.actions.is_some() {
            return Err(de::Error::custom(
                "pairing documents are topics-only: `services` and `actions` are not allowed \
                 (expose them via a regular interface instead)",
            ));
        }

        let [role_a, role_b] = raw.roles.as_slice() else {
            return Err(de::Error::custom(format!(
                "a pairing declares exactly two roles, got {} ({:?})",
                raw.roles.len(),
                raw.roles.iter().map(Name::as_str).collect::<Vec<_>>(),
            )));
        };
        if role_a == role_b {
            return Err(de::Error::custom(format!(
                "pairing roles must be distinct, got `{role_a}` twice"
            )));
        }
        for role in [role_a, role_b] {
            if role.as_str() == config::consts::DEFAULT_LINK_ID_SENTINEL {
                return Err(de::Error::custom(
                    "pairing role `_` collides with the reserved default-link_id sentinel",
                ));
            }
        }

        if raw.topics.is_empty() {
            return Err(de::Error::custom(
                "a pairing must declare at least one topic (an empty pairing carries nothing)",
            ));
        }

        for topic in &raw.topics {
            if !raw.roles.iter().any(|r| r.as_str() == topic.emitted_by) {
                return Err(de::Error::custom(format!(
                    "topic `{}` is emitted_by `{}`, which is not one of the declared roles \
                     [`{role_a}`, `{role_b}`]",
                    topic.name, topic.emitted_by,
                )));
            }
        }

        validate_named_items(raw.topics.iter().map(|t| t.name.as_str()), "pairing topic")
            .map_err(de::Error::custom)?;

        Ok(Self {
            peppy_schema: raw.peppy_schema,
            manifest: raw.manifest,
            roles: raw.roles,
            topics: raw.topics,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::node::{SchemaType, TypeToken};
    use std::assert_matches;

    const ARM_LINK: &str = r#"{
        peppy_schema: "pairing/v1",
        manifest: { name: "arm_link", tag: "v1", description: ["A test pairing."] },
        roles: ["controller", "arm"],
        topics: [
            {
                emitted_by: "controller",
                name: "joint_commands",
                description: "A test topic.",
                qos_profile: "reliable",
                message_format: { target_positions: { $type: "array", $items: "f64", $length: 3 }, max_velocity: "f64" },
            },
            {
                emitted_by: "arm",
                name: "joint_states",
                description: "A test topic.",
                qos_profile: "sensor_data",
                message_format: { positions: { $type: "array", $items: "f64", $length: 3 }, timestamp: "time" },
            },
        ],
    }"#;

    #[test]
    fn parses_arm_link_example() {
        let parsed: PeppyPairing = serde_json5::from_str(ARM_LINK).expect("arm_link should parse");
        assert_eq!(parsed.peppy_schema, PeppySchema::PairingV1);
        assert_eq!(parsed.manifest.name.as_str(), "arm_link");
        assert_eq!(parsed.manifest.tag, "v1");
        assert_eq!(
            parsed.roles.iter().map(Name::as_str).collect::<Vec<_>>(),
            ["controller", "arm"]
        );
        assert_eq!(parsed.topics.len(), 2);

        let commands = &parsed.topics[0];
        assert_eq!(commands.emitted_by, "controller");
        assert_eq!(commands.name, "joint_commands");
        assert_eq!(commands.qos_profile, QoSProfile::Reliable);
        let mf = commands.message_format.as_ref().expect("message_format");
        assert_matches!(
            mf.0.get("max_velocity"),
            Some(SchemaType::Type(TypeToken::F64))
        );

        assert!(parsed.has_role("arm"));
        assert!(!parsed.has_role("observer"));
    }

    #[test]
    fn one_directional_pairing_parses() {
        // A role with zero emitted topics is legal: strictly one-directional.
        let json5 = r#"{
            peppy_schema: "pairing/v1",
            manifest: { name: "telemetry_link", tag: "v1", description: ["A test pairing."] },
            roles: ["sender", "receiver"],
            topics: [
                { emitted_by: "sender", name: "samples", description: "A test topic." }
            ]
        }"#;
        let parsed: PeppyPairing = serde_json5::from_str(json5).expect("should parse");
        assert!(parsed.topics.iter().all(|t| t.emitted_by == "sender"));
    }

    #[test]
    fn a_pairing_topic_refuses_retention() {
        let json5 = r#"{
            peppy_schema: "pairing/v1",
            manifest: { name: "telemetry_link", tag: "v1", description: ["A test pairing."] },
            roles: ["sender", "receiver"],
            topics: [
                { emitted_by: "sender", name: "samples", description: "A test topic.", retention: { latest: 1 } }
            ]
        }"#;
        let err =
            serde_json5::from_str::<PeppyPairing>(json5).expect_err("pairing topics are live only");
        serde_json5::from_str::<PeppyPairing>(&json5.replace("{ latest: 1 }", "null"))
            .expect_err("a null is a present key");
        assert!(
            err.to_string().contains(
                "pairing topic `samples` must not carry `retention`: a pairing topic is live only"
            ),
            "error: {err}"
        );
    }

    #[test]
    fn a_pairing_topic_states_its_rate_as_a_number() {
        let json5 = r#"{
            peppy_schema: "pairing/v1",
            manifest: { name: "arm_link", tag: "v1", description: ["A test pairing."] },
            roles: ["leader", "follower"],
            topics: [
                { emitted_by: "follower", name: "state", description: "A test topic.", rate_hz: 100 },
                { emitted_by: "leader", name: "command", description: "A test topic." }
            ]
        }"#;
        let pairing: PeppyPairing = serde_json5::from_str(json5).expect("should parse");
        let rates: Vec<(&str, Option<f64>)> = pairing
            .topics
            .iter()
            .map(|topic| (topic.name.as_str(), topic.rate_hz.map(RateHz::get)))
            .collect();
        assert_eq!(rates, [("state", Some(100.0)), ("command", None)]);

        // The topic keeps its rate in the shape of a native topic, and the
        // document writes it again only where it states one.
        assert_eq!(
            pairing.topics[0].as_native().rate_hz,
            Some(TopicRate::Hz(RateHz::new(100.0).unwrap()))
        );
        assert_eq!(pairing.topics[1].as_native().rate_hz, None);
        let written = serde_json5::to_string(&pairing).expect("should serialize");
        assert_eq!(written.matches("rate_hz").count(), 1, "{written}");
        let again: PeppyPairing = serde_json5::from_str(&written).expect("should parse again");
        assert_eq!(again, pairing);
    }

    /// A pairing has no parameters, so its rate is a number.
    #[test]
    fn a_pairing_topic_refuses_a_rate_that_is_no_number_above_zero() {
        for rate in ["0", "-1", "\"${parameters:state_rate_hz}\""] {
            let json5 = format!(
                r#"{{
                peppy_schema: "pairing/v1",
                manifest: {{ name: "arm_link", tag: "v1", description: ["A test pairing."] }},
                roles: ["leader", "follower"],
                topics: [
                    {{ emitted_by: "follower", name: "state", description: "A test topic.", rate_hz: {rate} }}
                ]
            }}"#
            );
            let error = serde_json5::from_str::<PeppyPairing>(&json5)
                .expect_err(rate)
                .to_string();
            assert!(error.contains("a rate"), "{rate}: {error}");
        }
    }

    #[test]
    fn rejects_wrong_schema_tag() {
        let json5 = r#"{
            peppy_schema: "contract/v1",
            manifest: { name: "x", tag: "v1", description: ["A test contract."] },
            roles: ["a", "b"],
            topics: [{ emitted_by: "a", name: "t" }]
        }"#;
        let err =
            serde_json5::from_str::<PeppyPairing>(json5).expect_err("contract/v1 must be rejected");
        assert!(err.to_string().contains("pairing/v1"), "error: {err}");
    }

    /// The fields of a pairing document below its `peppy_schema` header, so
    /// each rejection case writes only the field it breaks.
    struct PairingFields {
        manifest: &'static str,
        roles: &'static str,
        topics: &'static str,
        extra: &'static str,
    }

    const VALID_PAIRING: PairingFields = PairingFields {
        manifest: r#"{ name: "x", tag: "v1", description: ["A test pairing."] }"#,
        roles: r#"["a", "b"]"#,
        topics: r#"[{ emitted_by: "a", name: "t", description: "A test topic." }]"#,
        extra: "",
    };

    fn pairing_document(fields: &PairingFields) -> String {
        let PairingFields {
            manifest,
            roles,
            topics,
            extra,
        } = fields;
        format!(
            r#"{{
                peppy_schema: "pairing/v1",
                manifest: {manifest},
                roles: {roles},
                topics: {topics},
                {extra}
            }}"#
        )
    }

    #[test]
    fn rejects_invalid_pairing_documents() {
        serde_json5::from_str::<PeppyPairing>(&pairing_document(&VALID_PAIRING))
            .expect("the base document of the rejection cases parses");

        // (what, document fields, substrings the error must contain)
        let cases: &[(&str, PairingFields, &[&str])] = &[
            (
                "no description of the pairing",
                PairingFields {
                    manifest: r#"{ name: "x", tag: "v1" }"#,
                    ..VALID_PAIRING
                },
                &["missing field `description`"],
            ),
            (
                "a blank paragraph",
                PairingFields {
                    manifest: r#"{ name: "x", tag: "v1", description: ["A pairing.", " "] }"#,
                    ..VALID_PAIRING
                },
                &["blank"],
            ),
            (
                "a topic with no description",
                PairingFields {
                    topics: r#"[{ emitted_by: "a", name: "t" }]"#,
                    ..VALID_PAIRING
                },
                &["missing field `description`"],
            ),
            (
                "a topic with a blank description",
                PairingFields {
                    topics: r#"[{ emitted_by: "a", name: "t", description: "" }]"#,
                    ..VALID_PAIRING
                },
                &["blank"],
            ),
            (
                "one role",
                PairingFields {
                    roles: r#"["solo"]"#,
                    topics: r#"[{ emitted_by: "solo", name: "t", description: "A test topic." }]"#,
                    ..VALID_PAIRING
                },
                &["exactly two roles"],
            ),
            (
                "three roles",
                PairingFields {
                    roles: r#"["a", "b", "c"]"#,
                    ..VALID_PAIRING
                },
                &["exactly two roles"],
            ),
            (
                "duplicate roles",
                PairingFields {
                    roles: r#"["same", "same"]"#,
                    topics: r#"[{ emitted_by: "same", name: "t", description: "A test topic." }]"#,
                    ..VALID_PAIRING
                },
                &["distinct"],
            ),
            (
                "`_` role",
                PairingFields {
                    roles: r#"["_", "b"]"#,
                    topics: r#"[{ emitted_by: "b", name: "t", description: "A test topic." }]"#,
                    ..VALID_PAIRING
                },
                &["sentinel"],
            ),
            (
                // The error names the bad role and the declared roles.
                "undeclared emitted_by",
                PairingFields {
                    topics: r#"[{ emitted_by: "ghost", name: "t", description: "A test topic." }]"#,
                    ..VALID_PAIRING
                },
                &["ghost", "`a`", "`b`"],
            ),
            (
                "empty topics",
                PairingFields {
                    topics: "[]",
                    ..VALID_PAIRING
                },
                &["at least one topic"],
            ),
            (
                // The flat-list uniqueness rule: one namespace regardless of
                // which role emits, which keeps the generated
                // pairings.<link_id>.* module namespace unambiguous.
                "cross-direction duplicate topic",
                PairingFields {
                    topics: r#"[
                        { emitted_by: "a", name: "shared", description: "A test topic." },
                        { emitted_by: "b", name: "shared", description: "A test topic." }
                    ]"#,
                    ..VALID_PAIRING
                },
                &["duplicate"],
            ),
            (
                "services key",
                PairingFields {
                    extra: "services: []",
                    ..VALID_PAIRING
                },
                &["topics-only"],
            ),
            (
                "actions key",
                PairingFields {
                    extra: "actions: []",
                    ..VALID_PAIRING
                },
                &["topics-only"],
            ),
            (
                "null services key",
                PairingFields {
                    extra: "services: null",
                    ..VALID_PAIRING
                },
                &["topics-only"],
            ),
            (
                "null actions key",
                PairingFields {
                    extra: "actions: null",
                    ..VALID_PAIRING
                },
                &["topics-only"],
            ),
            (
                "unknown top-level field",
                PairingFields {
                    extra: r#"execution: { language: "rust" }"#,
                    ..VALID_PAIRING
                },
                &[],
            ),
            (
                // The shared contract/pairing doc Manifest is
                // deny_unknown_fields and has no depends_on: a pairing is a
                // passive contract.
                "manifest depends_on",
                PairingFields {
                    manifest: r#"{ name: "x", tag: "v1", depends_on: { nodes: [] } }"#,
                    ..VALID_PAIRING
                },
                &[],
            ),
            (
                "empty topic name",
                PairingFields {
                    topics: r#"[{ emitted_by: "a", description: "A test topic." }]"#,
                    ..VALID_PAIRING
                },
                &["empty"],
            ),
        ];

        for (what, fields, expected) in cases {
            let err = serde_json5::from_str::<PeppyPairing>(&pairing_document(fields))
                .expect_err(&format!("{what}: the document must be rejected"));
            let message = err.to_string();
            for substring in *expected {
                assert!(
                    message.contains(substring),
                    "{what}: the error should contain {substring:?}: {message}"
                );
            }
        }
    }

    #[test]
    fn round_trips_through_serde() {
        let original: PeppyPairing = serde_json5::from_str(ARM_LINK).expect("parse");
        let serialized = serde_json5::to_string(&original).expect("serialize");
        let reparsed: PeppyPairing = serde_json5::from_str(&serialized).expect("re-parse");
        assert_eq!(original, reparsed);
    }
}
