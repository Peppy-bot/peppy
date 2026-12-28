//! Honez-shaped wire format. All keyexpr strings emitted on the bus are built
//! here, and incoming keyexprs are parsed here. No other module in the crate
//! constructs keyexprs directly, which keeps the protocol pinned to one place.
//!
//! The in-process mock adapter mirrors this exact wire shape so the same
//! encoder/parser serves both transports. If a future transport needs a
//! different wire form (MQTT, DDS, etc.), add a sibling module rather than
//! diverging this one.

use crate::call_proof::{CallProof, CallProofDecodeError, SignedCall};
use crate::types::{ClientPresence, CoreNodePresence, Payload, PresenceScope};
use crate::wire::{
    ActionWireReceiver, ActionWireSender, DEFAULT_LINK_ID, PairingRecipient, Segment, SenderTarget,
    ServiceKind, ServiceWireReceiver, ServiceWireSender, SubscriptionRecipient, TopicPublishKey,
    TopicRecipient, TopicWireReceiver, TopicWireSender, WireInstance, WirePeer,
};
use config::runtime::ProducerRef;
use config::write_access::TurnId;
use std::fmt;

/// Single-chunk wildcard. Matches exactly one path segment.
pub(super) const SINGLE_CHUNK_WILDCARD: &str = "*";

/// The segment that marks a topic key expression, after the four addressing
/// slots.
const TOPIC_ROOT: &str = "topic";

/// How many segments a topic publish key expression has before the
/// `link_id` of the recipient that a pairing emission adds.
const TOPIC_PUBLISH_SEGMENTS: usize = 10;

/// The value of an addressing slot the caller pinned, or the single-chunk
/// wildcard when it left the slot open.
fn pinned_or_wildcard(slot: Option<&Segment>) -> &str {
    slot.map_or(SINGLE_CHUNK_WILDCARD, Segment::as_str)
}

/// Returns the three wire segments `(discriminator, name, tag)` for a target.
/// When the target is `None` (untargeted receiver), all three become the
/// single-chunk wildcard so the keyexpr matches any publisher's emission.
fn target_segments(target: Option<&SenderTarget>) -> (&str, &str, &str) {
    match target {
        Some(t) => (t.discriminator(), t.name(), t.tag()),
        None => (
            SINGLE_CHUNK_WILDCARD,
            SINGLE_CHUNK_WILDCARD,
            SINGLE_CHUNK_WILDCARD,
        ),
    }
}

/// Namespace for the honez wire format functions. Calls look like
/// `HonezWireFormat::topic_publish(&sender)`.
pub(crate) struct HonezWireFormat;

impl HonezWireFormat {
    // ─── Topics ───────────────────────────────────────────────────────────

    /// Parses the publisher half of a topic keyexpr into the caller's
    /// addressing. Inverse of [`Self::topic_publish`].
    ///
    /// The publish shape is
    /// `*/{caller_core}/*/{caller_inst}/topic/{discriminator}/{name}/{tag}/{link_id}/{topic}`:
    /// `caller_core` is segment index 1, `caller_inst` is segment index 3,
    /// `link_id` is segment index 8. The `link_id` segment is surfaced so a
    /// consumer can tell which slot of a producer published the message
    /// (peppylib's pairing slot streams match on it).
    pub(crate) fn parse_topic_keyexpr(
        keyexpr: &str,
    ) -> Result<ParsedTopicKey, HonezWireParseError> {
        // The segments are read in one pass over the key, with no list of
        // them: this runs for each sample and each reply that arrives.
        let mut segments = keyexpr.split('/');
        let caller_core = segments.nth(1);
        let caller_inst = segments.nth(1);
        let core_node = extract_caller_segment(caller_core, "caller_core_node")?;
        let instance_id = extract_caller_segment(caller_inst, "caller_instance_id")?;
        // link_id sits at index 8 of the topic publish shape. A service reply
        // keyexpr carries the link_id the responder claimed (see
        // `ParsedInboundQuery::claim`) at the same index. A key cut short
        // before index 8, or with an empty segment there, surfaces an empty
        // link_id.
        let link_id = segments.nth(4).unwrap_or_default().to_string();
        Ok(ParsedTopicKey {
            core_node,
            instance_id,
            link_id,
        })
    }

    /// `{to_core|*}/{as_core}/{to_inst|*}/{as_inst}/topic/{discriminator}/{name}/{tag}/{link_id}/{as_topic}`,
    /// with `/{to_link_id}` appended on a pairing emission, which names its
    /// peer. The recipient slots are the ones a subscriber pins as its own,
    /// so a pairing emission reaches its one peer and the observers of the
    /// slot, the emission of a consumer of a contract reaches its one device
    /// and the readers of that device, and every other emission reaches
    /// whoever subscribes.
    pub(crate) fn topic_publish(s: &TopicWireSender) -> String {
        let (discriminator, name, tag) = target_segments(Some(&s.as_target));
        let (to_core, to_inst) = match &s.recipient {
            TopicRecipient::Peer(peer) => (peer.core_node.as_str(), peer.instance_id.as_str()),
            TopicRecipient::Device(device) => {
                (device.core_node.as_str(), device.instance_id.as_str())
            }
            TopicRecipient::Subscribers => (SINGLE_CHUNK_WILDCARD, SINGLE_CHUNK_WILDCARD),
        };
        let key = format!(
            "{to_core}/{}/{to_inst}/{}/topic/{discriminator}/{name}/{tag}/{}/{}",
            s.as_core_node, s.as_instance_id, s.link_id, s.as_topic_name,
        );
        match &s.recipient {
            TopicRecipient::Peer(peer) => format!("{key}/{}", peer.link_id),
            TopicRecipient::Device(_) | TopicRecipient::Subscribers => key,
        }
    }

    /// Reads every part of a topic publish key expression. Inverse of
    /// [`Self::topic_publish`], and `None` for any other shape: a key with
    /// another count of segments, a wildcard where a publisher writes a
    /// value, a peer on a target that is not a pairing, none on one that is,
    /// or a device on a target that is not a contract.
    pub(crate) fn parse_topic_publish(keyexpr: &str) -> Option<TopicPublishKey> {
        let segments: Vec<&str> = keyexpr.split('/').collect();
        let (shape, to_link_id) = match segments.as_slice() {
            [shape @ .., to_link_id] if shape.len() == TOPIC_PUBLISH_SEGMENTS => {
                (shape, Some(*to_link_id))
            }
            shape if shape.len() == TOPIC_PUBLISH_SEGMENTS => (shape, None),
            _ => return None,
        };
        let [
            to_core,
            as_core,
            to_inst,
            as_inst,
            TOPIC_ROOT,
            discriminator,
            name,
            tag,
            link_id,
            topic,
        ] = shape
        else {
            return None;
        };
        let target = SenderTarget::from_discriminator(discriminator, name, tag)?;
        let recipient = match (&target, to_link_id) {
            (SenderTarget::Pairing(_), Some(to_link_id)) => {
                TopicRecipient::Peer(WirePeer::new(to_core, to_inst, to_link_id).ok()?)
            }
            (SenderTarget::Contract(_) | SenderTarget::Node(_), None)
                if *to_core == SINGLE_CHUNK_WILDCARD && *to_inst == SINGLE_CHUNK_WILDCARD =>
            {
                TopicRecipient::Subscribers
            }
            (SenderTarget::Contract(_), None) => TopicRecipient::Device(
                WireInstance::new(&ProducerRef::new(*to_core, *to_inst)).ok()?,
            ),
            _ => return None,
        };
        let is_written = |segment: &str| Segment::is_valid(segment);
        if !is_written(as_core) || !is_written(as_inst) || !is_written(topic) {
            return None;
        }
        Some(TopicPublishKey {
            producer: ProducerRef::new(*as_core, *as_inst),
            target,
            link_id: Segment::try_link_id(link_id).ok()?.as_str().to_string(),
            topic: (*topic).to_string(),
            recipient,
        })
    }

    /// `{as_core}/{from_core|*}/{as_inst}/{from_inst|*}/topic/{discriminator|*}/{name|*}/{tag|*}/{link_id|*}/{to_topic}`,
    /// with `/{own_link_id}` appended by a paired subscription, the recipient
    /// slots and that trailing segment filled with the peer's by an
    /// observation pinned to a pair, and wildcarded by an observing one. The
    /// recipient slots hold the device in a subscription to what the consumers
    /// of a contract emit to it.
    pub(crate) fn topic_subscribe(r: &TopicWireReceiver) -> String {
        let from_core = pinned_or_wildcard(r.from_core_node.as_ref());
        let from_inst = pinned_or_wildcard(r.from_instance_id.as_ref());
        let (discriminator, name, tag) = target_segments(r.from_target.as_ref());
        let link_id = pinned_or_wildcard(r.from_link_id.as_ref());
        let (as_core, as_inst) = match &r.recipient {
            SubscriptionRecipient::Pairing(PairingRecipient::Any) => {
                (SINGLE_CHUNK_WILDCARD, SINGLE_CHUNK_WILDCARD)
            }
            SubscriptionRecipient::Pairing(PairingRecipient::Peer(peer)) => {
                (peer.core_node.as_str(), peer.instance_id.as_str())
            }
            SubscriptionRecipient::Device(device) => {
                (device.core_node.as_str(), device.instance_id.as_str())
            }
            SubscriptionRecipient::Pairing(PairingRecipient::Slot(_))
            | SubscriptionRecipient::Subscribers => {
                (r.as_core_node.as_str(), r.as_instance_id.as_str())
            }
        };
        let key = format!(
            "{as_core}/{from_core}/{as_inst}/{from_inst}/topic/{discriminator}/{name}/{tag}/{link_id}/{}",
            r.to_topic,
        );
        match &r.recipient {
            SubscriptionRecipient::Pairing(PairingRecipient::Slot(own_link_id)) => {
                format!("{key}/{own_link_id}")
            }
            SubscriptionRecipient::Pairing(PairingRecipient::Peer(peer)) => {
                format!("{key}/{}", peer.link_id)
            }
            SubscriptionRecipient::Pairing(PairingRecipient::Any) => {
                format!("{key}/{SINGLE_CHUNK_WILDCARD}")
            }
            SubscriptionRecipient::Device(_) | SubscriptionRecipient::Subscribers => key,
        }
    }

    // ─── Services ─────────────────────────────────────────────────────────
    //
    // Services and action sub-services (goal / cancel / result) ride on
    // Honez queryables. The producer declares exactly one queryable per
    // `listen_service` call with `*` at the link_id slot. Producers always
    // advertise under the reserved default `_` link_id; callers always
    // wildcard the link_id slot, so the adapter [`ParsedInboundQuery::claim`]
    // accepts either `*` or the `_` literal there and drops anything else
    // defensively.

    /// Producer-side queryable keyexpr, declared once per `listen_service`.
    /// Layout `{bound_core}/*/{as_inst}/*/{service_root}`. The `*` slots
    /// match any caller's `core_node` / `instance_id`, and the `link_id` slot
    /// inside `service_root` is also `*` so a single queryable absorbs the
    /// `*` and `_` literals consumers may send.
    pub(crate) fn service_queryable_declare(r: &ServiceWireReceiver) -> String {
        let root = service_root(
            &r.as_identity,
            SINGLE_CHUNK_WILDCARD,
            &r.as_service_name,
            r.kind,
        );
        format!(
            "{}/{SINGLE_CHUNK_WILDCARD}/{}/{SINGLE_CHUNK_WILDCARD}/{root}",
            r.bound_core_node, r.as_instance_id,
        )
    }

    /// Caller-side get selector. Layout
    /// `{to_core|*}/{bound_core_caller}/{to_inst|*}/{caller_inst}/{service_root}`.
    ///
    /// The `link_id` slot inside `service_root` is always `*`: producers
    /// advertise under the reserved `_` segment and Honez's matcher unifies
    /// the two. The `to_core` / `to_inst` slots use `*` when the caller
    /// broadcasts.
    pub(crate) fn service_get_selector(s: &ServiceWireSender) -> String {
        let root = service_root(
            &s.to_target,
            SINGLE_CHUNK_WILDCARD,
            &s.to_service_name,
            s.kind,
        );
        let target_core = pinned_or_wildcard(s.target_core_node.as_ref());
        let target_inst = pinned_or_wildcard(s.target_instance_id.as_ref());
        format!(
            "{target_core}/{}/{target_inst}/{}/{root}",
            s.bound_core_node, s.as_instance_id,
        )
    }

    /// Concrete topic-shape reply keyexpr passed to `query.reply()`. Builds
    /// `{caller_core}/{bound_core_producer}/{caller_inst}/{as_inst_producer}/{service_root_with_link_id_literal}`,
    /// so the caller's [`HonezWireFormat::parse_topic_keyexpr`] surfaces the
    /// responder's `(core_node, instance_id)` to the user.
    pub(crate) fn service_reply_keyexpr(
        r: &ServiceWireReceiver,
        link_id_literal: &str,
        caller_core: &str,
        caller_inst: &str,
    ) -> String {
        let root = service_root(&r.as_identity, link_id_literal, &r.as_service_name, r.kind);
        format!(
            "{caller_core}/{}/{caller_inst}/{}/{root}",
            r.bound_core_node, r.as_instance_id,
        )
    }

    /// Parses a query selector keyexpr (the caller's get-side keyexpr, as
    /// delivered to the producer via `query.key_expr()`) to extract the
    /// caller's identity slots and the `link_id` slot. The producer's single
    /// queryable declares `*` at the `link_id` position, so the selector
    /// carries either `*` (the shape every caller emits) or `_` (the default
    /// literal). [`ParsedInboundQuery::claim`] confirms it's one of the two
    /// and resolves to the default `_` segment.
    pub(crate) fn parse_inbound_query(
        receiver: &ServiceWireReceiver,
        query_keyexpr: &str,
        attachment_bytes: &[u8],
    ) -> Result<ParsedInboundQuery, HonezWireParseError> {
        let mut parts = query_keyexpr.split('/').filter(|s| !s.is_empty());

        // Segment 0 is the consumer's `to_core` slot. Re-check it here even
        // though Honez should have already matched it against the queryable:
        // during fresh peer startup we have observed pinned selectors briefly
        // delivered to sibling queryables. Dropping mismatched concrete target
        // slots here prevents a wrong producer instance from accepting a goal.
        let to_core = parts
            .next()
            .ok_or(HonezWireParseError::MissingSegment("target_core_node"))?;
        reject_target_mismatch(
            "target_core_node",
            to_core,
            receiver.bound_core_node.as_str(),
        )?;
        let caller_core = parts
            .next()
            .ok_or(HonezWireParseError::MissingSegment("caller_core_node"))?
            .to_string();
        let to_inst = parts
            .next()
            .ok_or(HonezWireParseError::MissingSegment("to_instance"))?;
        reject_target_mismatch(
            "target_instance_id",
            to_inst,
            receiver.as_instance_id.as_str(),
        )?;
        let caller_inst = parts
            .next()
            .ok_or(HonezWireParseError::MissingSegment("caller_instance"))?
            .to_string();

        // Re-validate the service_root prefix segments so a stray
        // matched-but-mismatched selector (e.g. mid-rollout schema skew)
        // surfaces as a structured error rather than a routing surprise.
        for expected in receiver.service_root_prefix_segments() {
            let got = parts
                .next()
                .ok_or(HonezWireParseError::MissingSegment("service_root"))?;
            if got != expected {
                return Err(HonezWireParseError::ServiceRootMismatch {
                    expected: expected.clone(),
                    got: got.to_string(),
                });
            }
        }

        let link_id = parts
            .next()
            .ok_or(HonezWireParseError::MissingSegment("link_id"))?
            .to_string();

        let attachment = ServiceQueryAttachment::decode(attachment_bytes)?;

        Ok(ParsedInboundQuery {
            caller_core,
            caller_inst,
            link_id,
            kind: attachment.kind,
            proof: attachment.proof,
        })
    }

    /// Caller-side attachment bytes for a service query. Carries the request
    /// kind (`UserRequest` vs Probe) so probes can be discriminated from real
    /// requests without smuggling sentinels through the payload, and the
    /// proof of a call that `sender` signs: its signature covers `namespace`,
    /// `selector`, `kind` and `payload`.
    pub(crate) fn service_get_selector_attachment(
        sender: &ServiceWireSender,
        namespace: &str,
        selector: &str,
        kind: ServiceQueryKind,
        payload: &Payload,
    ) -> bytes::Bytes {
        let proof = sender.signing().map(|signing| {
            signing.prove(&SignedCall {
                namespace,
                key_expr: selector,
                kind,
                payload: payload.as_bytes().as_ref(),
            })
        });
        ServiceQueryAttachment { kind, proof }.encode()
    }

    // ─── Actions ──────────────────────────────────────────────────────────

    /// Server-side per-goal feedback publish:
    /// `*/{bound_core}/*/{as_inst}/action/{discriminator}/{name}/{tag}/{link_id}/{as_action}/feedback/{as_inst}/{goal_id}`.
    ///
    /// `link_id` is the `link_id` parsed from the goal's request keyexpr: the
    /// adapter's `claim()` resolves it to the producer's default `_` segment
    /// before publishing, so feedback rides on the same wire slot the goal
    /// targeted.
    pub(crate) fn action_feedback_publish(
        r: &ActionWireReceiver,
        link_id: &str,
        goal_id: &str,
    ) -> String {
        let action_root = action_root(&r.as_identity, link_id, &r.as_action_name);
        format!(
            "{SINGLE_CHUNK_WILDCARD}/{}/{SINGLE_CHUNK_WILDCARD}/{}/{action_root}/feedback/{}/{goal_id}",
            r.bound_core_node, r.as_instance_id, r.as_instance_id,
        )
    }

    /// Client-side per-goal feedback subscribe. Wildcards on server-side fields
    /// when the target is not pinned. The `link_id` slot is always `*` to match
    /// the producer's `_` advertisement via Honez's matcher.
    pub(crate) fn action_feedback_subscribe(s: &ActionWireSender, goal_id: &str) -> String {
        let action_root = action_root(&s.to_target, SINGLE_CHUNK_WILDCARD, &s.to_action_name);
        let target_core = pinned_or_wildcard(s.target_core_node.as_ref());
        let target_inst = pinned_or_wildcard(s.target_instance_id.as_ref());
        format!(
            "{}/{target_core}/{}/{target_inst}/{action_root}/feedback/{target_inst}/{goal_id}",
            s.as_core_node, s.as_instance_id,
        )
    }

    /// Producer-side liveliness-token keyexpr, declared once per exposed
    /// action:
    /// `action_liveliness/{bound_core}/{as_inst}/{discriminator}/{name}/{tag}/{action}`.
    ///
    /// Liveliness tokens live in Honez's liveliness space (a distinct
    /// interest type: regular subscribers never observe them), but the
    /// keyexpr still gets its own `action_liveliness` root segment so it
    /// can never be confused with topic/service shapes, and so the mock
    /// adapter can route on it with the same string matcher.
    pub(crate) fn action_liveliness_token(r: &ActionWireReceiver) -> String {
        let (discriminator, name, tag) = target_segments(Some(&r.as_identity));
        format!(
            "action_liveliness/{}/{}/{discriminator}/{name}/{tag}/{}",
            r.bound_core_node, r.as_instance_id, r.as_action_name,
        )
    }

    /// Consumer-side liveliness watch/probe keyexpr. Mirrors
    /// [`Self::action_liveliness_token`] with the producer-identity slots
    /// taken from the (typically pinned) sender; unpinned slots wildcard.
    pub(crate) fn action_liveliness_watch(s: &ActionWireSender) -> String {
        let (discriminator, name, tag) = target_segments(Some(&s.to_target));
        let target_core = pinned_or_wildcard(s.target_core_node.as_ref());
        let target_inst = pinned_or_wildcard(s.target_instance_id.as_ref());
        format!(
            "action_liveliness/{target_core}/{target_inst}/{discriminator}/{name}/{tag}/{}",
            s.to_action_name,
        )
    }

    // ─── Client presence ─────────────────────────────────────────

    /// Liveliness token of one sending process:
    /// `client_presence/{core_node}/{instance_id}/{generation}`. A provider
    /// watches and probes this concrete key too. The generation is unique to
    /// the process, so a process that starts again with the same identity
    /// declares another key, and the end of the first process stays visible.
    pub(crate) fn client_presence_token(client: &ClientPresence) -> String {
        format!(
            "client_presence/{}/{}/{}",
            client.core_node, client.instance_id, client.generation
        )
    }

    // ─── Core-node presence ──────────────────────────────────────

    /// Concrete daemon-generation token:
    /// `core_node_presence/{core_node}/{instance_id}`.
    pub(crate) fn core_node_presence_token(core_node: &Segment, instance_id: &Segment) -> String {
        format!("core_node_presence/{core_node}/{instance_id}")
    }

    /// Presence watch/list selector. `None` enumerates every core-node name;
    /// `Some(name)` restricts the selector to that one name. The instance-id
    /// slot always remains wildcarded so simultaneous claims stay visible.
    ///
    /// [`PresenceScope::Session`] emits the bare grammar, which the querying
    /// session's own namespace prefixes on egress.
    /// [`PresenceScope::Namespace`] writes the prefix explicitly, for a
    /// namespace-free observer enumerating a workspace it is not a member of.
    /// The prefix is followed by `/`, so the selector matches on chunk
    /// boundaries: namespace `ws-a` never selects namespace `ws-ab`'s tokens.
    pub(crate) fn core_node_presence_filter(
        scope: PresenceScope<'_>,
        core_node: Option<&Segment>,
    ) -> String {
        let core_node = pinned_or_wildcard(core_node);
        let prefix = namespace_prefix(scope);
        format!("{prefix}core_node_presence/{core_node}/{SINGLE_CHUNK_WILDCARD}")
    }

    /// Parses a concrete presence-token key back into its public identity.
    /// This is deliberately colocated with the builders so the declared and
    /// observed grammar cannot drift.
    ///
    /// The `scope` must be the one the selector was built with: a namespaced
    /// session's replies arrive with the prefix already stripped by honez,
    /// while a namespace-free observer's arrive with it intact, so the parser
    /// strips exactly what the matching builder wrote. A reply that does not
    /// carry the expected prefix is rejected rather than reinterpreted, since
    /// mistaking another workspace's key for this one's is the failure that
    /// matters here.
    pub(crate) fn parse_core_node_presence(
        scope: PresenceScope<'_>,
        keyexpr: &str,
    ) -> Result<CoreNodePresence, HonezWireParseError> {
        let invalid = || HonezWireParseError::InvalidCoreNodePresenceKey(keyexpr.to_string());
        // A namespace may itself be several chunks, so strip it as one literal
        // prefix rather than by counting segments.
        let rest = match scope {
            PresenceScope::Session => keyexpr,
            PresenceScope::Namespace(namespace) => keyexpr
                .strip_prefix(namespace.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
                .ok_or_else(invalid)?,
        };
        // Runs inside transport callbacks, so the happy path allocates only
        // the two result strings (no segment Vec, no throwaway `Segment`s).
        let mut segments = rest.split('/');
        let (Some("core_node_presence"), Some(core_node), Some(instance_id), None) = (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        ) else {
            return Err(invalid());
        };
        if !Segment::is_valid(core_node) || !Segment::is_valid(instance_id) {
            return Err(invalid());
        }
        Ok(CoreNodePresence::new(core_node, instance_id))
    }
}

/// The keyexpr prefix a scope contributes: nothing for the querying session's
/// own namespace (honez writes it), `"<namespace>/"` for a named workspace.
fn namespace_prefix(scope: PresenceScope<'_>) -> String {
    match scope {
        PresenceScope::Session => String::new(),
        PresenceScope::Namespace(namespace) => format!("{}/", namespace.as_str()),
    }
}

// ─── Helpers ─────────────────────────────────────────────────────────────

/// Pulls a caller-identity segment out of a topic keyexpr, rejecting both
/// missing/empty values and the single-chunk wildcard. The publish wire format
/// never places `*` in caller slots, so observing one means the keyexpr is
/// malformed and must not surface to consumers as a real address.
fn extract_caller_segment(
    segment: Option<&str>,
    field: &'static str,
) -> Result<String, HonezWireParseError> {
    let value = segment
        .filter(|s| !s.is_empty())
        .ok_or(HonezWireParseError::MissingSegment(field))?;
    if value == SINGLE_CHUNK_WILDCARD {
        return Err(HonezWireParseError::WildcardInCallerSegment(field));
    }
    Ok(value.to_string())
}

/// Builds the `service_root` segment. For action sub-services, appends the
/// `goal` / `cancel` / `result` suffix. The `link_id` segment slots between
/// the producer `(name, tag)` pair and the service / action `name`.
///
/// `pub(crate)` so [`crate::wire::templates`] can render the same grammar
/// (the shared root is the single source of truth for the service-root shape).
pub(crate) fn service_root(
    target: &SenderTarget,
    link_id: &str,
    name: &str,
    kind: ServiceKind,
) -> String {
    let suffix = kind.suffix().map_or_default(|s| format!("/{s}"));
    format!(
        "{}/{}/{}/{}/{link_id}/{name}{suffix}",
        kind.root_segment(),
        target.discriminator(),
        target.name(),
        target.tag(),
    )
}

/// Builds the `action_root` segment
/// (`action/{discriminator}/{name}/{tag}/{link_id}/{action}`).
///
/// `pub(crate)` so [`crate::wire::templates`] can render the same grammar.
pub(crate) fn action_root(target: &SenderTarget, link_id: &str, action: &str) -> String {
    format!(
        "action/{}/{}/{}/{link_id}/{action}",
        target.discriminator(),
        target.name(),
        target.tag(),
    )
}

fn reject_target_mismatch(
    field: &'static str,
    got: &str,
    expected: &str,
) -> Result<(), HonezWireParseError> {
    if got == SINGLE_CHUNK_WILDCARD || got == expected {
        return Ok(());
    }
    Err(HonezWireParseError::TargetSlotMismatch {
        field,
        expected: expected.to_string(),
        got: got.to_string(),
    })
}

// ─── Parsed envelopes returned to the adapter ────────────────────────────

/// Result of parsing the publisher half of a topic keyexpr. Holds the
/// caller's `core_node` and `instance_id` so the adapter can build a
/// [`crate::types::TopicMessage`] without re-parsing the wire string.
/// `link_id` is the producer's bound `link_id` (segment 8 of the publish
/// shape), surfaced so a consumer can tell which slot of a producer
/// published the message. Service reply keyexprs also populate this slot
/// (with the responder's claimed `link_id` inside `service_root`); only
/// truncated or malformed wire shapes leave it empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedTopicKey {
    pub(crate) core_node: String,
    pub(crate) instance_id: String,
    pub(crate) link_id: String,
}

/// The attachment of each message of a topic. [`TopicAttachment::LEN`] bytes on
/// the wire, the integers little-endian:
/// - byte 0: the marker, `0x01` for a primary publish and `0x00` for a
///   secondary one.
/// - byte 1: the version, [`TopicAttachment::VERSION`].
/// - bytes 2 to 9: `stream_id`.
/// - bytes 10 to 17: `seq`.
/// - bytes 18 to 25: `send_wall_ns`.
/// - bytes 26 to 33: `turn`.
///
/// A caller that publishes one message under several `link_ids` marks one of
/// the publishes primary and the others secondary. A subscriber that
/// wildcards the `link_id` slot matches all of them and keeps only the
/// primary ([`TopicWireReceiver::drops_secondary_publishes`]); a subscriber
/// pinned to one `link_id` matches one publish and ignores the marker.
///
/// The marker is the first byte of the attachment in each of its layouts,
/// and a subscriber reads it whatever the version and the length of the
/// rest ([`ReadAttachment`]). So a subscriber keeps one publish of a message
/// from a publisher whose layout it does not know, and loses only the
/// measurement of that message.
///
/// `stream_id` names the stream of the publisher and `seq` counts its
/// messages from zero, so a subscriber sees each message the transport lost
/// as a gap. `send_wall_ns` is the wall time of the publisher at the publish,
/// in nanoseconds since the Unix epoch, or `0` when its clock gave none.
/// `turn` is the turn under which a consumer of a contract emits to a device,
/// or `0` on every other message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TopicAttachment {
    pub(crate) is_primary: bool,
    pub(crate) stream_id: u64,
    pub(crate) seq: u64,
    pub(crate) send_wall_ns: u64,
    pub(crate) turn: Option<TurnId>,
}

impl TopicAttachment {
    pub(crate) const VERSION: u8 = 2;
    pub(crate) const LEN: usize = 34;
    const PRIMARY: u8 = 0x01;
    const SECONDARY: u8 = 0x00;

    pub(crate) fn encode(self) -> [u8; Self::LEN] {
        let mut bytes = [0u8; Self::LEN];
        bytes[0] = if self.is_primary {
            Self::PRIMARY
        } else {
            Self::SECONDARY
        };
        bytes[1] = Self::VERSION;
        bytes[2..10].copy_from_slice(&self.stream_id.to_le_bytes());
        bytes[10..18].copy_from_slice(&self.seq.to_le_bytes());
        bytes[18..26].copy_from_slice(&self.send_wall_ns.to_le_bytes());
        bytes[26..34].copy_from_slice(&TurnId::raw(self.turn).to_le_bytes());
        bytes
    }

    /// Whether the attachment `bytes` marks a primary publish. Only a first
    /// byte of `0x00` marks a secondary one: an attachment with no byte, or
    /// with any other first byte, is a primary publish, so a marker that
    /// cannot be read gives a duplicate and never a lost message.
    fn marks_primary(bytes: &[u8]) -> bool {
        bytes
            .first()
            .is_none_or(|marker| *marker != Self::SECONDARY)
    }

    /// The attachment `bytes` hold, or `None` when they do not have the
    /// layout of this version.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; Self::LEN] = bytes.try_into().ok()?;
        let [_, version, fields @ ..] = bytes;
        if *version != Self::VERSION {
            return None;
        }
        let (stream_id, rest) = fields.split_first_chunk::<8>()?;
        let (seq, rest) = rest.split_first_chunk::<8>()?;
        let (send_wall_ns, rest) = rest.split_first_chunk::<8>()?;
        let (turn, _) = rest.split_first_chunk::<8>()?;
        Some(Self {
            is_primary: Self::marks_primary(bytes),
            stream_id: u64::from_le_bytes(*stream_id),
            seq: u64::from_le_bytes(*seq),
            send_wall_ns: u64::from_le_bytes(*send_wall_ns),
            turn: TurnId::new(u64::from_le_bytes(*turn)),
        })
    }
}

/// What a subscriber reads off the attachment of a message of a topic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadAttachment {
    /// The attachment in the layout of this version, whole.
    Whole(TopicAttachment),
    /// No attachment, or one in another layout: the subscriber reads its
    /// marker alone. A message with no attachment comes from another
    /// publisher than a peppy session, and is a primary publish.
    MarkerAlone { is_primary: bool },
}

impl ReadAttachment {
    /// Reads the attachment `bytes` of a message, or `None` for a message
    /// that carries none.
    pub(crate) fn read(bytes: Option<&[u8]>) -> Self {
        let Some(bytes) = bytes else {
            return Self::MarkerAlone { is_primary: true };
        };
        match TopicAttachment::decode(bytes) {
            Some(whole) => Self::Whole(whole),
            None => Self::MarkerAlone {
                is_primary: TopicAttachment::marks_primary(bytes),
            },
        }
    }

    pub(crate) fn is_primary(self) -> bool {
        match self {
            Self::Whole(attachment) => attachment.is_primary,
            Self::MarkerAlone { is_primary } => is_primary,
        }
    }

    /// The turn the message was emitted under, when its attachment names one.
    pub(crate) fn turn(self) -> Option<TurnId> {
        match self {
            Self::Whole(attachment) => attachment.turn,
            Self::MarkerAlone { .. } => None,
        }
    }
}

impl From<TopicAttachment> for ReadAttachment {
    fn from(whole: TopicAttachment) -> Self {
        Self::Whole(whole)
    }
}

/// Whether a service query carries a user request (handler should run) or
/// a discovery probe (auto-replied by the producer's request loop before
/// the handler is invoked). The producer reads this from the query
/// attachment to discriminate the two without inspecting payload bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceQueryKind {
    UserRequest,
    Probe,
}

impl ServiceQueryKind {
    pub(crate) const fn as_byte(self) -> u8 {
        match self {
            Self::UserRequest => 0x00,
            Self::Probe => 0x01,
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0x00 => Some(Self::UserRequest),
            0x01 => Some(Self::Probe),
            _ => None,
        }
    }
}

/// Service / action query attachment carrying the request kind so the
/// producer can discriminate user requests from discovery probes without
/// smuggling sentinels through the payload, and the proof of the sender of a
/// signed call.
///
/// Wire layout (mandatory on every service query):
/// - byte 0: magic + version, `0x03`. A query with another first byte is
///   refused.
/// - byte 1: kind discriminator (see [`ServiceQueryKind::as_byte`]).
/// - the bytes after it, when the call is signed: its [`CallProof`].
///
/// Decode is strict: a missing attachment, wrong magic, unknown kind byte or
/// a proof that does not decode is reported as a [`HonezWireParseError`] so
/// mid-rollout schema skew surfaces loudly instead of as silent
/// misclassification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServiceQueryAttachment {
    pub(crate) kind: ServiceQueryKind,
    pub(crate) proof: Option<CallProof>,
}

impl ServiceQueryAttachment {
    pub(crate) const MAGIC_V3: u8 = 0x03;
    const UNSIGNED_USER_REQUEST: [u8; 2] =
        [Self::MAGIC_V3, ServiceQueryKind::UserRequest.as_byte()];
    const UNSIGNED_PROBE: [u8; 2] = [Self::MAGIC_V3, ServiceQueryKind::Probe.as_byte()];

    pub(crate) fn encode(&self) -> bytes::Bytes {
        let Some(proof) = &self.proof else {
            // An unsigned query has one of two fixed attachments, which need
            // no allocation.
            return bytes::Bytes::from_static(match self.kind {
                ServiceQueryKind::UserRequest => &Self::UNSIGNED_USER_REQUEST,
                ServiceQueryKind::Probe => &Self::UNSIGNED_PROBE,
            });
        };
        let mut bytes = vec![Self::MAGIC_V3, self.kind.as_byte()];
        proof.encode_into(&mut bytes);
        bytes::Bytes::from(bytes)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, HonezWireParseError> {
        if bytes.is_empty() {
            return Err(HonezWireParseError::MissingServiceQueryAttachment);
        }
        if bytes[0] != Self::MAGIC_V3 {
            return Err(HonezWireParseError::ServiceQueryAttachmentMagicMismatch {
                expected: Self::MAGIC_V3,
                got: bytes[0],
            });
        }
        let kind_byte = *bytes
            .get(1)
            .ok_or(HonezWireParseError::TruncatedServiceQueryAttachment)?;
        let kind = ServiceQueryKind::from_byte(kind_byte)
            .ok_or(HonezWireParseError::UnknownServiceQueryKind(kind_byte))?;
        let proof = match &bytes[2..] {
            [] => None,
            proof => Some(CallProof::decode(proof).map_err(HonezWireParseError::CallProof)?),
        };
        Ok(Self { kind, proof })
    }
}

/// Service reply kind, encoded in the `ServiceReplyAttachment` that
/// rides on every `query.reply()`. The consumer's poll loop matches on
/// this to skip ACKs, return regular responses, and surface failure
/// replies without inspecting payload bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceReplyKind {
    /// Sent immediately by the producer when a real user request arrives,
    /// before the user handler is invoked. Lets the consumer distinguish
    /// `ServiceUnreachable` (no ACK at all) from `ServiceTimeout`
    /// (ACK arrived, handler didn't reply in time). Payload is empty.
    Ack,
    /// The user handler returned `Ok(payload)`: payload bytes are the
    /// handler's response, opaque to the framework. Also used for the
    /// producer's transparent reply to a `Probe` request (empty payload).
    Response,
    /// The provider gave an error reply: the payload is the wire form of a
    /// [`Failure`](crate::Failure), a failure kind and a message. The
    /// consumer surfaces it as peppylib's `Error::ServiceFailed`.
    Failure,
}

impl ServiceReplyKind {
    const fn as_byte(self) -> u8 {
        match self {
            Self::Ack => 0x00,
            Self::Response => 0x01,
            Self::Failure => 0x02,
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0x00 => Some(Self::Ack),
            0x01 => Some(Self::Response),
            0x02 => Some(Self::Failure),
            _ => None,
        }
    }
}

/// Reply attachment carrying the [`ServiceReplyKind`]. Mandatory on every
/// service reply.
///
/// Wire layout: `[0x01 magic][kind u8]`, 2 bytes total. The failure of a
/// [`ServiceReplyKind::Failure`] rides in the reply payload (variable length
/// stays out of the attachment lane), keeping this attachment compact and
/// fixed-size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ServiceReplyAttachment {
    pub(crate) kind: ServiceReplyKind,
}

impl ServiceReplyAttachment {
    pub(crate) const MAGIC_V1: u8 = 0x01;
    const ACK: [u8; 2] = [Self::MAGIC_V1, ServiceReplyKind::Ack.as_byte()];
    const RESPONSE: [u8; 2] = [Self::MAGIC_V1, ServiceReplyKind::Response.as_byte()];
    const FAILURE: [u8; 2] = [Self::MAGIC_V1, ServiceReplyKind::Failure.as_byte()];

    /// The attachment of a reply: one of three fixed pairs of bytes, which
    /// need no allocation.
    pub(crate) fn encode(self) -> bytes::Bytes {
        bytes::Bytes::from_static(match self.kind {
            ServiceReplyKind::Ack => &Self::ACK,
            ServiceReplyKind::Response => &Self::RESPONSE,
            ServiceReplyKind::Failure => &Self::FAILURE,
        })
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, HonezWireParseError> {
        if bytes.is_empty() {
            return Err(HonezWireParseError::MissingServiceReplyAttachment);
        }
        if bytes[0] != Self::MAGIC_V1 {
            return Err(HonezWireParseError::ServiceReplyAttachmentMagicMismatch {
                expected: Self::MAGIC_V1,
                got: bytes[0],
            });
        }
        let kind_byte = *bytes
            .get(1)
            .ok_or(HonezWireParseError::TruncatedServiceReplyAttachment)?;
        let kind = ServiceReplyKind::from_byte(kind_byte)
            .ok_or(HonezWireParseError::UnknownServiceReplyKind(kind_byte))?;
        Ok(Self { kind })
    }
}

/// Result of parsing an inbound queryable selector. Carries the
/// caller-identity slots plus the `link_id` slot from the selector. The
/// producer's single queryable declares `*` at the `link_id` slot, so the
/// adapter inspects this field via [`Self::claim`] to confirm the selector
/// targeted the producer's default `_` segment (or a `*` wildcard).
///
/// `kind` is decoded from the query attachment and distinguishes user
/// requests (handler runs) from probes (auto-replied without invoking the
/// handler).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedInboundQuery {
    pub(crate) caller_core: String,
    pub(crate) caller_inst: String,
    /// Raw value of the `link_id` slot in the selector. Either the
    /// single-chunk wildcard `*` (the shape every caller emits) or the
    /// default `_` literal.
    pub(crate) link_id: String,
    /// Whether this query is a real user request or a discovery probe.
    /// Decoded from the mandatory query attachment.
    pub(crate) kind: ServiceQueryKind,
    /// The proof of the sender, when the call is signed.
    pub(crate) proof: Option<CallProof>,
}

impl ParsedInboundQuery {
    /// Confirms the inbound `link_id` slot is one the producer answers to and
    /// returns the literal the producer should claim (always
    /// [`DEFAULT_LINK_ID`]). Wildcard `*` and the literal `_` both succeed;
    /// anything else returns `None` so the adapter drops the query without
    /// replying. Honez's keyexpr matcher should already filter the selector
    /// against the producer's queryable, but this stays as a second guard
    /// against stale routing views and mid-rollout schema skew.
    pub(crate) fn claim(&self) -> Option<&'static str> {
        match self.link_id.as_str() {
            SINGLE_CHUNK_WILDCARD | DEFAULT_LINK_ID => Some(DEFAULT_LINK_ID),
            _ => None,
        }
    }
}

/// Reasons a request keyexpr or attachment can fail to match the expected
/// wire shape. Mid-rollout schema skew surfaces as a structured error
/// (one of these) rather than silently falling back to a default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HonezWireParseError {
    MissingSegment(&'static str),
    WildcardInCallerSegment(&'static str),
    InvalidCoreNodePresenceKey(String),
    TargetSlotMismatch {
        field: &'static str,
        expected: String,
        got: String,
    },
    ServiceRootMismatch {
        expected: String,
        got: String,
    },
    /// Inbound service query arrived with no attachment. Either an
    /// old-protocol peer or a non-peppy client. The producer must drop
    /// the query (no reply) so the consumer sees `ServiceUnreachable`.
    MissingServiceQueryAttachment,
    ServiceQueryAttachmentMagicMismatch {
        expected: u8,
        got: u8,
    },
    TruncatedServiceQueryAttachment,
    UnknownServiceQueryKind(u8),
    /// The proof of the call after the query kind does not decode.
    CallProof(CallProofDecodeError),
    /// Service reply arrived with no attachment. Treated as a malformed
    /// reply and dropped: the consumer's poll loop ignores it and the
    /// usual timeout / unreachable path applies.
    MissingServiceReplyAttachment,
    ServiceReplyAttachmentMagicMismatch {
        expected: u8,
        got: u8,
    },
    TruncatedServiceReplyAttachment,
    UnknownServiceReplyKind(u8),
}

impl fmt::Display for HonezWireParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSegment(segment) => write!(f, "missing `{segment}` segment in request"),
            Self::WildcardInCallerSegment(segment) => write!(
                f,
                "caller segment `{segment}` must not be the single-chunk wildcard `*`"
            ),
            Self::InvalidCoreNodePresenceKey(keyexpr) => {
                write!(f, "invalid core-node presence token keyexpr `{keyexpr}`")
            }
            Self::TargetSlotMismatch {
                field,
                expected,
                got,
            } => write!(
                f,
                "target slot `{field}` mismatch: expected `{expected}` or `*`, got `{got}`"
            ),
            Self::ServiceRootMismatch { expected, got } => write!(
                f,
                "service root segment mismatch: expected `{expected}`, got `{got}`"
            ),
            Self::MissingServiceQueryAttachment => write!(
                f,
                "service query arrived with no attachment (peer is on an older protocol)"
            ),
            Self::ServiceQueryAttachmentMagicMismatch { expected, got } => write!(
                f,
                "service query attachment magic mismatch: expected {expected:#04x}, got {got:#04x}"
            ),
            Self::TruncatedServiceQueryAttachment => {
                write!(f, "service query attachment truncated")
            }
            Self::UnknownServiceQueryKind(byte) => {
                write!(f, "unknown service query kind discriminator: {byte:#04x}")
            }
            Self::CallProof(error) => write!(f, "service query attachment: {error}"),
            Self::MissingServiceReplyAttachment => {
                write!(f, "service reply arrived with no attachment")
            }
            Self::ServiceReplyAttachmentMagicMismatch { expected, got } => write!(
                f,
                "service reply attachment magic mismatch: expected {expected:#04x}, got {got:#04x}"
            ),
            Self::TruncatedServiceReplyAttachment => {
                write!(f, "service reply attachment truncated")
            }
            Self::UnknownServiceReplyKind(byte) => {
                write!(f, "unknown service reply kind discriminator: {byte:#04x}")
            }
        }
    }
}

impl std::error::Error for HonezWireParseError {}

impl From<HonezWireParseError> for crate::error::Error {
    fn from(err: HonezWireParseError) -> Self {
        Self::BackendError(err.to_string())
    }
}

#[cfg(test)]
mod tests;
