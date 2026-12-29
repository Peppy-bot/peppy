//! Shared naming utilities used by both Rust and Python generators.

use std::collections::HashMap;

use crate::error::{Error, Result};

/// Converts a raw string to a sanitized `snake_case` identifier component.
///
/// - Non-alphanumeric characters are replaced with underscores
/// - Consecutive separators produce a single underscore
/// - Leading/trailing underscores are stripped
/// - If the result starts with a digit, a leading underscore is prepended
pub(crate) fn sanitize_component(raw: &str) -> String {
    let mut out = String::new();
    let mut last_was_underscore = false;

    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            last_was_underscore = false;
        } else if !out.is_empty() && !last_was_underscore {
            out.push('_');
            last_was_underscore = true;
        }
    }

    while out.ends_with('_') {
        out.pop();
    }

    if out.starts_with(|ch: char| ch.is_ascii_digit()) {
        out.insert(0, '_');
    }

    out
}

/// Converts a CamelCase or mixed-case string to `snake_case`.
pub(crate) fn normalize_snake_case(input: &str) -> String {
    let mut result = String::new();
    let mut chars = input.chars().peekable();
    let mut prev_was_lower_or_digit = false;

    while let Some(ch) = chars.next() {
        if ch.is_ascii_uppercase() {
            let next_is_lower = chars.peek().is_some_and(char::is_ascii_lowercase);
            if !result.is_empty()
                && (prev_was_lower_or_digit || next_is_lower)
                && !result.ends_with('_')
            {
                result.push('_');
            }
            result.push(ch.to_ascii_lowercase());
            prev_was_lower_or_digit = false;
        } else if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            result.push(ch);
            prev_was_lower_or_digit = true;
        } else {
            if !result.ends_with('_') && !result.is_empty() {
                result.push('_');
            }
            prev_was_lower_or_digit = false;
        }
    }

    while result.ends_with('_') {
        result.pop();
    }

    if result.is_empty() {
        return String::from("message");
    }

    if result.starts_with(|ch: char| ch.is_ascii_digit()) {
        result.insert(0, '_');
    }

    result
}

/// Sanitizes a display name for use in generated comments and doc attributes.
///
/// Trims whitespace, replaces control characters with spaces, and collapses
/// consecutive whitespace into single spaces.
pub(crate) fn sanitize_node_display_name(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Returns the intermediate field name used when generating a struct for
/// array-of-objects items.  E.g. `"frames"` → `"frames_item"`.
pub(crate) fn array_item_field_name(field_name: &str) -> String {
    format!("{field_name}_item")
}

/// Returns the full CamelCase type/class name for an array-of-objects item struct.
/// E.g. `("Message", "frames")` → `"MessageFramesItem"`.
pub(crate) fn array_item_type_name(struct_prefix: &str, field_name: &str) -> String {
    format!(
        "{struct_prefix}{}",
        to_camel_case(&array_item_field_name(field_name))
    )
}

/// Returns the CamelCase type/class name of a nested object field, which
/// continues its parent's prefix. E.g. `("Message", "frame_header")` →
/// `"MessageFrameHeader"`.
///
/// The Rust and Python generators name the nested types they emit through
/// this function, and `types::validate_generated_type_name_collisions`
/// checks the names it returns, so a name the check accepts is the name the
/// generated code declares.
pub(crate) fn nested_type_name(struct_prefix: &str, field_name: &str) -> String {
    format!("{struct_prefix}{}", to_camel_case(field_name))
}

/// Converts a `snake_case` or raw string to CamelCase.
pub(crate) fn to_camel_case(raw: &str) -> String {
    let sanitized = sanitize_component(raw);
    let mut out = String::new();

    for segment in sanitized.split('_').filter(|segment| !segment.is_empty()) {
        let mut chars = segment.chars();
        if let Some(first) = chars.next() {
            out.push(first.to_ascii_uppercase());
            out.push_str(chars.as_str());
        }
    }

    if out.is_empty() {
        out.push_str("Item");
    }

    if out.starts_with(|ch: char| !ch.is_ascii_alphabetic()) {
        out.insert(0, 'T');
    }

    out
}

/// Converts a field name to camelCase for Cap'n Proto field access.
///
/// Splits on non-alphanumeric characters, builds PascalCase, then lowercases
/// the first character. E.g., `frame_id` -> `frameId`, `sample_rate` -> `sampleRate`.
pub(crate) fn sanitize_capnp_field_name(input: &str) -> String {
    let mut pascal = String::new();
    for segment in input
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        let mut chars = segment.chars();
        if let Some(first) = chars.next() {
            pascal.push(first.to_ascii_uppercase());
            for ch in chars {
                pascal.push(ch.to_ascii_lowercase());
            }
        }
    }

    if pascal.is_empty() {
        return "_field".to_string();
    }

    let mut camel = String::with_capacity(pascal.len());
    let mut chars = pascal.chars();
    if let Some(first) = chars.next() {
        camel.push(first.to_ascii_lowercase());
        camel.extend(chars);
    }

    if camel.starts_with(|ch: char| ch.is_ascii_digit()) {
        camel.insert(0, '_');
    }

    camel
}

/// Resolved schema file stem with both the base name and the full file stem.
pub(crate) struct ResolvedSchemaFileStem {
    /// The sanitized base name (without the `_message` suffix).
    pub base_name: String,
    /// The full file stem (always ends with `_message`).
    pub file_stem: String,
}

/// Resolves a Cap'n Proto schema file stem from a raw schema key.
///
/// Sanitizes the key to `snake_case`, falls back to `"message"` if empty,
/// and appends `"_message"` suffix when not already present.
pub(crate) fn resolve_schema_file_stem(schema_key: &str) -> ResolvedSchemaFileStem {
    let base_name = sanitize_or(schema_key, "message");

    if let Some(stem_base) = base_name.strip_suffix("_message") {
        return ResolvedSchemaFileStem {
            base_name: stem_base.to_string(),
            file_stem: base_name,
        };
    }

    let file_stem = format!("{base_name}_message");
    ResolvedSchemaFileStem {
        base_name,
        file_stem,
    }
}

/// Sanitizes `raw` via [`sanitize_component`]; if the result is empty,
/// substitutes `fallback`. Used by the shared schema-key and schema-file-stem
/// helpers of this module so degenerate inputs (empty producer or entity
/// name) produce a stable, non-empty name in both the Rust and Python
/// generators.
pub(crate) fn sanitize_or(raw: &str, fallback: &str) -> String {
    let component = sanitize_component(raw);
    if component.is_empty() {
        fallback.to_string()
    } else {
        component
    }
}

/// The name of the parameter that carries the reason of
/// `complete_cancelled`, beside one parameter per result field: `reason`, or
/// `reason` with as many `_` appended as it takes to name no result field
/// (`is_result_field`), so a result field named `reason` keeps its own name.
pub(crate) fn cancel_reason_parameter(is_result_field: impl Fn(&str) -> bool) -> String {
    let mut name = String::from("reason");
    while is_result_field(&name) {
        name.push('_');
    }
    name
}

/// Claims `sanitized` for `owner` within one generated surface. A second
/// owner landing on an already-claimed identifier is a hard error naming
/// both, so the operator sees which two inputs clashed rather than the
/// sanitized identifier twice.
pub(crate) fn claim_sanitized_name(
    owners: &mut HashMap<String, String>,
    sanitized: &str,
    category: &str,
    owner: &str,
) -> Result<()> {
    if let Some(first) = owners.get(sanitized) {
        return Err(Error::ModuleNameCollision {
            category: category.to_string(),
            first: first.clone(),
            second: owner.to_string(),
            sanitized: sanitized.to_string(),
        });
    }
    owners.insert(sanitized.to_string(), owner.to_string());
    Ok(())
}

/// Schema key for the cap'n proto message backing a consumed topic:
/// `on_next_<link_id>_<topic>`, one file per slot.
///
/// The slot's `link_id` is part of the key because a topic name says nothing
/// about its format: `rgb_camera:v1` and `rgbd_camera:v1` both emit
/// `video_stream`, and only the rgbd header carries `align_mode`. Sharing one
/// file across slots by topic name would hand one of those consumers a schema
/// its decode code does not match. Two slots consuming the same producer topic
/// therefore write two identical schema files, the price pairing topics
/// already pay (see [`peer_schema_key`]).
///
/// Shared by the Rust and Python generators and by both mock generators, so
/// the consumer of a slot and the mock of that same slot resolve one file,
/// and a Rust node and a Python node consuming identical slots produce
/// matching capnp `file_stems`.
pub(crate) fn consumed_topic_schema_key(link_id: &str, topic_name: &str) -> String {
    let link = sanitize_or(link_id, "slot");
    let topic = sanitize_or(topic_name, "topic");
    format!("on_next_{link}_{topic}")
}

/// The part of a schema key that names one member of one slot:
/// `<words>_<link_id>_<member>`, where `<words>` is the number of words in
/// the `link_id`. The number marks where the `link_id` ends, so the slot
/// `left` with the member `arm_state` (`1_left_arm_state`) and the slot
/// `left_arm` with the member `state` (`2_left_arm_state`) stay apart.
fn slot_member_key(link_id: &str, member: &str) -> String {
    let words = link_id.split('_').filter(|word| !word.is_empty()).count();
    format!("{words}_{link_id}_{member}")
}

/// Schema key for the request of a consumed service, one file per slot: two
/// slots of one contract can refine the same service differently, and two
/// tags of one contract can declare it differently.
///
/// Shared by the Rust and Python generators and by both mock generators, so
/// the consumer of a slot and the mock of that same slot resolve one file.
pub(crate) fn consumed_service_request_schema_key(link_id: &str, service_name: &str) -> String {
    format!(
        "{}_request",
        consumed_service_key_prefix(link_id, service_name)
    )
}

/// Schema key for the response of a consumed service, by the rule of
/// [`consumed_service_request_schema_key`].
pub(crate) fn consumed_service_response_schema_key(link_id: &str, service_name: &str) -> String {
    format!(
        "{}_response",
        consumed_service_key_prefix(link_id, service_name)
    )
}

fn consumed_service_key_prefix(link_id: &str, service_name: &str) -> String {
    let link = sanitize_or(link_id, "slot");
    let service = sanitize_or(service_name, "service");
    format!("poll_{}", slot_member_key(&link, &service))
}

/// The cap'n proto schema keys a consumed action needs (one per wire message
/// type that carries a user-defined payload). Bundled so callers don't have to
/// re-derive the `(link_id, action)` tuple for each kind. The cancel reply has
/// no per-action schema; it is the framework cancel-ack decoded by peppylib.
pub(crate) struct ConsumedActionSchemaKeys {
    pub goal_request: String,
    pub goal_response: String,
    pub feedback: String,
    pub result_response: String,
}

/// Schema keys for every cap'n proto message of a consumed action, one file
/// per slot by the rule of [`consumed_service_request_schema_key`]. The
/// prefix keeps them apart from the keys of the actions that the node itself
/// exposes.
pub(crate) fn consumed_action_schema_keys(
    link_id: &str,
    action_name: &str,
) -> ConsumedActionSchemaKeys {
    let link = sanitize_or(link_id, "slot");
    let action = sanitize_or(action_name, "action");
    let prefix = format!("action_{}", slot_member_key(&link, &action));
    ConsumedActionSchemaKeys {
        goal_request: format!("{prefix}_fire_goal"),
        goal_response: format!("{prefix}_fire_goal_response"),
        feedback: format!("{prefix}_feedback"),
        result_response: format!("{prefix}_get_result_response"),
    }
}

/// Schema key for a pairing topic: `peer_<link_id>_<topic>`, one file per
/// slot, the same policy [`consumed_topic_schema_key`] applies to consumed
/// topics. Two slots of the same pairing each get their own schema entry so
/// the nested `paired_topics.<link_id>.<topic>` namespace stays unambiguous;
/// the duplicated few hundred bytes of schema are accepted.
pub(crate) fn peer_schema_key(link_id: &str, topic_name: &str) -> String {
    format!("peer_{link_id}_{topic_name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn array_item_field_name_appends_item_suffix() {
        assert_eq!(array_item_field_name("frames"), "frames_item");
        assert_eq!(array_item_field_name("data"), "data_item");
    }

    #[test]
    fn array_item_type_name_produces_camel_case() {
        assert_eq!(
            array_item_type_name("Message", "frames"),
            "MessageFramesItem"
        );
        assert_eq!(
            array_item_type_name("MessageHeader", "points"),
            "MessageHeaderPointsItem"
        );
    }

    #[test]
    fn a_nested_type_name_continues_its_parent_prefix() {
        assert_eq!(
            nested_type_name("UvcCameraEnableActionGoal", "frame_header"),
            "UvcCameraEnableActionGoalFrameHeader"
        );
    }

    #[test]
    fn the_cancel_reason_parameter_steps_aside_for_a_result_field_of_the_same_name() {
        let parameter = |fields: &[&str]| cancel_reason_parameter(|name| fields.contains(&name));
        assert_eq!(parameter(&["success", "pose"]), "reason");
        assert_eq!(parameter(&["reason"]), "reason_");
        assert_eq!(parameter(&["reason", "reason_"]), "reason__");
    }

    #[test]
    fn sanitize_component_trims_separators_and_guards_a_leading_digit() {
        assert_eq!(sanitize_component("--Foo--Bar--"), "foo_bar");
        assert_eq!(sanitize_component("9lives"), "_9lives");
        assert_eq!(sanitize_component("__"), "");
        assert_eq!(sanitize_component(""), "");
    }

    #[test]
    fn normalize_snake_case_guards_a_leading_digit_and_empty_input() {
        assert_eq!(normalize_snake_case("9Lives"), "_9_lives");
        assert_eq!(normalize_snake_case("--"), "message");
        assert_eq!(normalize_snake_case(""), "message");
    }

    #[test]
    fn to_camel_case_guards_a_leading_digit_and_empty_input() {
        assert_eq!(to_camel_case("3d_pose"), "T3dPose");
        assert_eq!(to_camel_case("--"), "Item");
        assert_eq!(to_camel_case(""), "Item");
    }

    #[test]
    fn capnp_field_name_guards_a_leading_digit_and_empty_input() {
        assert_eq!(sanitize_capnp_field_name("2nd_value"), "_2ndValue");
        assert_eq!(sanitize_capnp_field_name("--"), "_field");
        assert_eq!(sanitize_capnp_field_name("FRAME_ID"), "frameId");
    }

    #[test]
    fn capnp_field_name_camel_cases() {
        assert_eq!(sanitize_capnp_field_name("frame_id"), "frameId");
        assert_eq!(sanitize_capnp_field_name("sample_rate"), "sampleRate");
        assert_eq!(sanitize_capnp_field_name("encoding"), "encoding");
        assert_eq!(sanitize_capnp_field_name("x"), "x");
        assert_eq!(sanitize_capnp_field_name("return_type"), "returnType");
    }

    #[test]
    fn normalize_snake_case_standard_camel() {
        assert_eq!(normalize_snake_case("camelCase"), "camel_case");
        assert_eq!(normalize_snake_case("SensorData"), "sensor_data");
        assert_eq!(
            normalize_snake_case("GoalResponseMessage"),
            "goal_response_message"
        );
    }

    #[test]
    fn normalize_snake_case_consecutive_uppercase() {
        assert_eq!(normalize_snake_case("HTMLParser"), "html_parser");
        assert_eq!(normalize_snake_case("ABCDef"), "abc_def");
        assert_eq!(normalize_snake_case("HTTPSConnection"), "https_connection");
    }

    #[test]
    fn normalize_snake_case_edge_cases() {
        assert_eq!(normalize_snake_case("ABC"), "abc");
        assert_eq!(normalize_snake_case("A"), "a");
        assert_eq!(normalize_snake_case("alllowercase"), "alllowercase");
        assert_eq!(normalize_snake_case("already_snake"), "already_snake");
    }

    #[test]
    fn resolve_schema_file_stem_appends_message_suffix() {
        let resolved = resolve_schema_file_stem("my_topic");
        assert_eq!(resolved.base_name, "my_topic");
        assert_eq!(resolved.file_stem, "my_topic_message");
    }

    #[test]
    fn resolve_schema_file_stem_keeps_existing_message_suffix() {
        let resolved = resolve_schema_file_stem("goal_response_message");
        assert_eq!(resolved.base_name, "goal_response");
        assert_eq!(resolved.file_stem, "goal_response_message");
    }

    #[test]
    fn resolve_schema_file_stem_empty_key_falls_back_to_message() {
        let resolved = resolve_schema_file_stem("");
        assert_eq!(resolved.base_name, "message");
        assert_eq!(resolved.file_stem, "message_message");
    }

    #[test]
    fn resolve_schema_file_stem_sanitizes_special_characters() {
        let resolved = resolve_schema_file_stem("My-Topic");
        assert_eq!(resolved.base_name, "my_topic");
        assert_eq!(resolved.file_stem, "my_topic_message");
    }

    #[test]
    fn sanitize_node_display_name_replaces_control_chars() {
        assert_eq!(sanitize_node_display_name("hello\nworld"), "hello world");
        assert_eq!(sanitize_node_display_name("foo\r\nbar"), "foo bar");
        assert_eq!(sanitize_node_display_name("a\tb\0c"), "a b c");
    }

    #[test]
    fn sanitize_node_display_name_trims_and_collapses_whitespace() {
        assert_eq!(sanitize_node_display_name("  spaces  "), "spaces");
        assert_eq!(sanitize_node_display_name("  a   b  "), "a b");
    }

    #[test]
    fn sanitize_node_display_name_passthrough() {
        assert_eq!(sanitize_node_display_name("normal_name"), "normal_name");
        assert_eq!(sanitize_node_display_name(""), "");
    }

    #[test]
    fn peer_schema_key_is_stable_and_link_id_keyed() {
        // Pairing capnp schema keys are keyed on link_id + topic and computed
        // independently of the module path, so relocating the category
        // (pairings -> paired_topics) must not change them.
        assert_eq!(
            peer_schema_key("arm", "joint_states"),
            "peer_arm_joint_states"
        );
    }

    #[test]
    fn consumed_topic_schema_key_is_link_id_keyed() {
        // One schema file per slot: two slots consuming a same-named topic
        // never resolve to the same file, whatever producer backs them.
        assert_eq!(
            consumed_topic_schema_key("wrist_left", "video_stream"),
            "on_next_wrist_left_video_stream"
        );
        assert_ne!(
            consumed_topic_schema_key("chest", "video_stream"),
            consumed_topic_schema_key("wrist_left", "video_stream")
        );
    }

    #[test]
    fn consumed_topic_schema_key_sanitizes_and_falls_back() {
        assert_eq!(
            consumed_topic_schema_key("Wrist-Left", "Video Stream"),
            "on_next_wrist_left_video_stream"
        );
        assert_eq!(consumed_topic_schema_key("", ""), "on_next_slot_topic");
        assert_eq!(
            consumed_topic_schema_key("--", "video_stream"),
            "on_next_slot_video_stream"
        );
        assert_eq!(
            consumed_topic_schema_key("wrist", "   "),
            "on_next_wrist_topic"
        );
    }

    /// Every schema key of the service `member` and of the action `member` on
    /// the slot `link_id`.
    fn consumed_member_schema_keys(link_id: &str, member: &str) -> [String; 6] {
        let action = consumed_action_schema_keys(link_id, member);
        [
            consumed_service_request_schema_key(link_id, member),
            consumed_service_response_schema_key(link_id, member),
            action.goal_request,
            action.goal_response,
            action.feedback,
            action.result_response,
        ]
    }

    #[test]
    fn consumed_service_and_action_schema_keys_name_the_slot() {
        assert_eq!(
            consumed_member_schema_keys("left_arm", "move_joints"),
            [
                "poll_2_left_arm_move_joints_request",
                "poll_2_left_arm_move_joints_response",
                "action_2_left_arm_move_joints_fire_goal",
                "action_2_left_arm_move_joints_fire_goal_response",
                "action_2_left_arm_move_joints_feedback",
                "action_2_left_arm_move_joints_get_result_response",
            ]
        );
    }

    #[test]
    fn consumed_service_and_action_schema_keys_sanitize_and_fall_back() {
        assert_eq!(
            consumed_member_schema_keys("Left-Arm", "Move Joints"),
            consumed_member_schema_keys("left_arm", "move_joints")
        );
        assert_eq!(
            consumed_service_request_schema_key("--", " "),
            "poll_1_slot_service_request"
        );
        assert_eq!(
            consumed_action_schema_keys("", "").feedback,
            "action_1_slot_action_feedback"
        );
    }

    /// The names of the first pair read the same once joined to their slot.
    /// The others end in a word that a key or a file stem adds by itself.
    #[test]
    fn distinct_consumed_members_never_share_a_schema_file() {
        let members = [
            ("left", "arm_state"),
            ("left_arm", "state"),
            ("left", "arm_state_request"),
            ("left", "arm_state_response"),
            ("left", "arm_state_fire_goal"),
            ("left", "arm_state_message"),
            ("1_left", "arm_state"),
        ];
        let mut owners = HashMap::new();
        for (link_id, member) in members {
            for key in consumed_member_schema_keys(link_id, member) {
                let file_stem = resolve_schema_file_stem(&key).file_stem;
                let previous = owners.insert(file_stem, key.clone());
                assert_eq!(previous, None, "`{key}` of `{link_id}/{member}`");
            }
        }
    }
}
