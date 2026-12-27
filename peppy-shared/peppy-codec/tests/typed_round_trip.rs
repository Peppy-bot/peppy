//! The runtime codec against typed accessors compiled from the same
//! schemas, in process.
//!
//! For each fixture message the typed side builds the message the way a
//! generated node's serializer does: fields in declaration order, every
//! pointer target allocated at its field, in one segment, framed with
//! `write_message`. The codec must produce the identical bytes
//! from the fixture's JSON, decode the typed bytes back to that JSON, and
//! the typed readers must read the codec's bytes back to the same values.

use peppy_codec::MessageCodec;
use peppy_codec::value::{bytes_to_base64, value_bytes, value_time};
use peppylib::encoding::convert_time;
use serde_json::Value;
use std::path::PathBuf;

/// The typed readers and builders that capnpc generates for the fixtures.
mod generated {
    #![allow(
        warnings,
        clippy::all,
        clippy::pedantic,
        clippy::nursery,
        clippy::restriction,
        reason = "capnpc writes the code of these modules"
    )]

    pub(crate) mod everything_capnp {
        include!(concat!(env!("OUT_DIR"), "/everything_capnp.rs"));
    }

    pub(crate) mod frame_capnp {
        include!(concat!(env!("OUT_DIR"), "/frame_capnp.rs"));
    }

    pub(crate) mod optional_scalars_capnp {
        include!(concat!(env!("OUT_DIR"), "/optional_scalars_capnp.rs"));
    }
}
use generated::{everything_capnp, frame_capnp, optional_scalars_capnp};

fn fixture(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|_| panic!("{} is readable", path.display()))
}

fn codec(name: &str) -> MessageCodec {
    let format = json5::from_str(&fixture(&format!("{name}.json5"))).expect("format parses");
    MessageCodec::new(name, &format).expect("the fixture format lays out")
}

type TypedMessage = capnp::message::Builder<capnp::message::HeapAllocator>;

/// A message whose first segment holds each message of this file.
fn one_segment_message() -> TypedMessage {
    let one_megaword = 1 << 20;
    TypedMessage::new(capnp::message::HeapAllocator::new().first_segment_words(one_megaword))
}

fn frame_bytes(message: &TypedMessage) -> Vec<u8> {
    assert_eq!(message.get_segments_for_output().len(), 1);
    let mut bytes = Vec::new();
    capnp::serialize::write_message(&mut bytes, message).expect("frames");
    bytes
}

fn base64(value: &Value) -> Vec<u8> {
    value_bytes(value, "fixture").expect("fixture bytes are base64")
}

fn stamp(value: &Value) -> peppylib::encoding::CapnpTimestamp {
    convert_time(value_time(value, "fixture").expect("fixture times are canonical"))
}

fn set_timestamp(
    mut builder: everything_capnp::timestamp::Builder<'_>,
    stamp: peppylib::encoding::CapnpTimestamp,
) {
    builder.set_sec(stamp.sec);
    builder.set_nsec(stamp.nsec);
}

/// Builds the `everything` message from `value` with the typed accessors,
/// in the order the generated serializer assigns fields.
#[expect(
    clippy::cast_possible_truncation,
    reason = "each fixture value fits the type of its field"
)]
fn typed_everything(value: &Value) -> Vec<u8> {
    use everything_capnp::message;

    let field = |name: &str| &value[name];
    let optional = |name: &str| value.get(name);
    let strings = |name: &str| -> Vec<&str> {
        field(name)
            .as_array()
            .expect("array")
            .iter()
            .map(|item| item.as_str().expect("string"))
            .collect()
    };

    let mut message = one_segment_message();
    {
        let mut root = message.init_root::<message::Builder<'_>>();
        root.set_flag(field("flag").as_bool().unwrap());
        root.set_label(field("label").as_str().unwrap());
        root.set_blob(&base64(field("blob")));
        set_timestamp(root.reborrow().init_stamp(), stamp(field("stamp")));
        root.set_tiny(field("tiny").as_u64().unwrap() as u8);
        root.set_small(field("small").as_u64().unwrap() as u16);
        root.set_medium(field("medium").as_u64().unwrap() as u32);
        root.set_big(field("big").as_str().unwrap().parse().unwrap());
        root.set_tiny_signed(field("tiny_signed").as_i64().unwrap() as i8);
        root.set_small_signed(field("small_signed").as_i64().unwrap() as i16);
        root.set_medium_signed(field("medium_signed").as_i64().unwrap() as i32);
        root.set_big_signed(field("big_signed").as_str().unwrap().parse().unwrap());
        root.set_ratio(field("ratio").as_f64().unwrap() as f32);
        root.set_precise(field("precise").as_f64().unwrap());
        if let Some(note) = optional("note") {
            root.set_note(note.as_str().unwrap());
        }
        if let Some(attachment) = optional("attachment") {
            root.set_attachment(&base64(attachment));
        }
        if let Some(seen_at) = optional("seen_at") {
            set_timestamp(root.reborrow().init_seen_at(), stamp(seen_at));
        }
        root.set_checksum(&base64(field("checksum")));
        root.set_pixels(&base64(field("pixels")));
        {
            let gains = field("gains").as_array().unwrap();
            let mut list = root.reborrow().init_gains(3);
            for (index, gain) in (0_u32..).zip(gains.iter()) {
                list.set(index, gain.as_f64().unwrap() as f32);
            }
        }
        {
            let offsets = field("offsets").as_array().unwrap();
            let mut list = root.reborrow().init_offsets(2);
            for (index, offset) in (0_u32..).zip(offsets.iter()) {
                list.set(index, offset.as_i64().unwrap() as i16);
            }
        }
        {
            let flags = field("flags").as_array().unwrap();
            let mut list = root.reborrow().init_flags(flags.len() as u32);
            for (index, flag) in (0_u32..).zip(flags.iter()) {
                list.set(index, flag.as_bool().unwrap());
            }
        }
        {
            let counters = strings("counters");
            let mut list = root.reborrow().init_counters(counters.len() as u32);
            for (index, counter) in (0_u32..).zip(counters.iter()) {
                list.set(index, counter.parse::<u64>().unwrap());
            }
        }
        {
            let deltas = strings("deltas");
            let mut list = root.reborrow().init_deltas(deltas.len() as u32);
            for (index, delta) in (0_u32..).zip(deltas.iter()) {
                list.set(index, delta.parse::<i64>().unwrap());
            }
        }
        {
            let weights = field("weights").as_array().unwrap();
            let mut list = root.reborrow().init_weights(weights.len() as u32);
            for (index, weight) in (0_u32..).zip(weights.iter()) {
                list.set(index, weight.as_f64().unwrap());
            }
        }
        {
            let tags = strings("tags");
            let mut list = root.reborrow().init_tags(tags.len() as u32);
            for (index, tag) in (0_u32..).zip(tags.iter()) {
                list.set(index, *tag);
            }
        }
        {
            let chunks = field("chunks").as_array().unwrap();
            let mut list = root.reborrow().init_chunks(chunks.len() as u32);
            for (index, chunk) in (0_u32..).zip(chunks.iter()) {
                list.set(index, &base64(chunk));
            }
        }
        {
            let pose = field("pose");
            let mut builder = root.reborrow().init_pose();
            builder.set_x_m(pose["x_m"].as_f64().unwrap());
            builder.set_y_m(pose["y_m"].as_f64().unwrap());
            builder.set_frame(pose["frame"].as_str().unwrap());
            if let Some(orientation) = pose.get("orientation") {
                let mut list = builder.reborrow().init_orientation(4);
                for (index, component) in (0_u32..).zip(orientation.as_array().unwrap().iter()) {
                    list.set(index, component.as_f64().unwrap());
                }
            }
        }
        {
            let profile = field("profile");
            let mut builder = root.reborrow().init_profile();
            builder.set_gamma(profile["gamma"].as_f64().unwrap());
            let mut white_balance = builder.reborrow().init_white_balance();
            white_balance.set_red(profile["white_balance"]["red"].as_f64().unwrap() as f32);
            white_balance.set_blue(profile["white_balance"]["blue"].as_f64().unwrap() as f32);
        }
        {
            let samples = field("samples").as_array().unwrap();
            let mut list = root.reborrow().init_samples(samples.len() as u32);
            for (index, sample) in (0_u32..).zip(samples.iter()) {
                let mut element = list.reborrow().get(index);
                element.set_offset(sample["offset"].as_i64().unwrap() as i16);
                element.set_value(sample["value"].as_f64().unwrap());
                element.set_label(sample["label"].as_str().unwrap());
                set_timestamp(
                    element.reborrow().init_taken_at(),
                    stamp(&sample["taken_at"]),
                );
                let history = sample["history"].as_array().unwrap();
                let mut history_list = element.reborrow().init_history(history.len() as u32);
                for (index, entry) in (0_u32..).zip(history.iter()) {
                    history_list.set(index, entry.as_u64().unwrap() as u32);
                }
                if let Some(checked_at) = sample.get("checked_at") {
                    set_timestamp(element.reborrow().init_checked_at(), stamp(checked_at));
                }
            }
        }
        if let Some(maybe_pose) = optional("maybe_pose") {
            let mut builder = root.reborrow().init_maybe_pose();
            builder.set_x_m(maybe_pose["x_m"].as_f64().unwrap());
        }
        if let Some(maybe_tags) = optional("maybe_tags") {
            let tags: Vec<&str> = maybe_tags
                .as_array()
                .unwrap()
                .iter()
                .map(|tag| tag.as_str().unwrap())
                .collect();
            let mut list = root.reborrow().init_maybe_tags(tags.len() as u32);
            for (index, tag) in (0_u32..).zip(tags.iter()) {
                list.set(index, *tag);
            }
        }
    }
    frame_bytes(&message)
}

fn assert_everything_round_trips(value: &Value) {
    let codec = codec("everything");
    let typed = typed_everything(value);
    let runtime = codec.encode(value).expect("the fixture encodes");
    assert_eq!(
        runtime, typed,
        "the codec writes the bytes the typed builder writes"
    );
    assert_eq!(
        codec.decode(&typed).expect("the typed bytes decode"),
        *value,
        "the codec reads the typed bytes back to the fixture"
    );

    // The typed readers see the codec's bytes as the fixture's values.
    let message = capnp::serialize::read_message(runtime.as_slice(), Default::default())
        .expect("the codec's bytes are a framed message");
    let root = message
        .get_root::<everything_capnp::message::Reader<'_>>()
        .expect("root reads");
    assert_eq!(root.get_flag(), value["flag"].as_bool().unwrap());
    assert_eq!(
        root.get_label().unwrap().to_str().unwrap(),
        value["label"].as_str().unwrap()
    );
    assert_eq!(bytes_to_base64(root.get_blob().unwrap()), value["blob"]);
    assert_eq!(
        root.get_big(),
        value["big"].as_str().unwrap().parse::<u64>().unwrap()
    );
    assert_eq!(root.has_note(), value.get("note").is_some());
    assert_eq!(root.has_seen_at(), value.get("seen_at").is_some());
    assert_eq!(root.has_maybe_pose(), value.get("maybe_pose").is_some());
    assert_eq!(root.has_maybe_tags(), value.get("maybe_tags").is_some());
    assert_eq!(
        root.get_pose().unwrap().has_orientation(),
        value["pose"].get("orientation").is_some()
    );
    let samples = root.get_samples().unwrap();
    assert_eq!(
        samples.len() as usize,
        value["samples"].as_array().unwrap().len()
    );
    for (index, sample) in (0_u32..).zip(value["samples"].as_array().unwrap().iter()) {
        let element = samples.get(index);
        assert_eq!(
            element.get_offset(),
            i16::try_from(sample["offset"].as_i64().unwrap()).unwrap()
        );
        assert_eq!(
            element.get_label().unwrap().to_str().unwrap(),
            sample["label"].as_str().unwrap()
        );
        let taken_at = element.get_taken_at().unwrap();
        let expected = stamp(&sample["taken_at"]);
        assert_eq!(
            (taken_at.get_sec(), taken_at.get_nsec()),
            (expected.sec, expected.nsec)
        );
        assert_eq!(element.has_checked_at(), sample.get("checked_at").is_some());
    }
}

#[test]
fn everything_with_every_optional_present_matches_the_typed_builder() {
    let value: Value = serde_json::from_str(&fixture("everything.full.json")).expect("json");
    assert_everything_round_trips(&value);
}

/// Every optional field is absent: at the root, in the nested objects and in
/// the one item of `samples`. Every other list is empty.
#[test]
fn everything_with_every_optional_absent_matches_the_typed_builder() {
    let value: Value = serde_json::from_str(&fixture("everything.minimal.json")).expect("json");
    assert_everything_round_trips(&value);
}

/// Builds the `optional_scalars` message from `value` with the typed
/// accessors, in the order the generated serializer assigns fields: each
/// present optional scalar into the `value` of its wrapper struct.
#[expect(
    clippy::cast_possible_truncation,
    reason = "each fixture value fits the type of its field"
)]
fn typed_optional_scalars(value: &Value) -> Vec<u8> {
    use optional_scalars_capnp::message;

    let int = |value: &Value| value.as_i64().unwrap();
    let uint = |value: &Value| value.as_u64().unwrap();
    let decimal = |value: &Value| value.as_str().unwrap().to_owned();

    let mut message = one_segment_message();
    {
        let mut root = message.init_root::<message::Builder<'_>>();
        root.set_label(value["label"].as_str().unwrap());
        if let Some(flag) = value.get("flag") {
            root.reborrow()
                .init_flag()
                .set_value(flag.as_bool().unwrap());
        }
        if let Some(tiny) = value.get("tiny") {
            root.reborrow().init_tiny().set_value(uint(tiny) as u8);
        }
        if let Some(small) = value.get("small") {
            root.reborrow().init_small().set_value(uint(small) as u16);
        }
        if let Some(medium) = value.get("medium") {
            root.reborrow().init_medium().set_value(uint(medium) as u32);
        }
        if let Some(big) = value.get("big") {
            root.reborrow()
                .init_big()
                .set_value(decimal(big).parse().unwrap());
        }
        if let Some(tiny_signed) = value.get("tiny_signed") {
            root.reborrow()
                .init_tiny_signed()
                .set_value(int(tiny_signed) as i8);
        }
        if let Some(small_signed) = value.get("small_signed") {
            root.reborrow()
                .init_small_signed()
                .set_value(int(small_signed) as i16);
        }
        if let Some(medium_signed) = value.get("medium_signed") {
            root.reborrow()
                .init_medium_signed()
                .set_value(int(medium_signed) as i32);
        }
        if let Some(big_signed) = value.get("big_signed") {
            root.reborrow()
                .init_big_signed()
                .set_value(decimal(big_signed).parse().unwrap());
        }
        if let Some(ratio) = value.get("ratio") {
            root.reborrow()
                .init_ratio()
                .set_value(ratio.as_f64().unwrap() as f32);
        }
        if let Some(precise) = value.get("precise") {
            root.reborrow()
                .init_precise()
                .set_value(precise.as_f64().unwrap());
        }
        {
            let pose = &value["pose"];
            let mut builder = root.reborrow().init_pose();
            builder.set_x_m(pose["x_m"].as_f64().unwrap());
            if let Some(yaw) = pose.get("yaw") {
                builder
                    .reborrow()
                    .init_yaw()
                    .set_value(yaw.as_f64().unwrap());
            }
            if let Some(armed) = pose.get("armed") {
                builder
                    .reborrow()
                    .init_armed()
                    .set_value(armed.as_bool().unwrap());
            }
            builder
                .reborrow()
                .init_optional_bool()
                .set_value(pose["optional_bool"]["value"].as_bool().unwrap());
        }
        {
            let samples = value["samples"].as_array().unwrap();
            let mut list = root.reborrow().init_samples(samples.len() as u32);
            for (index, sample) in (0_u32..).zip(samples.iter()) {
                let mut element = list.reborrow().get(index);
                element.set_value(sample["value"].as_f64().unwrap());
                if let Some(attempts) = sample.get("attempts") {
                    element
                        .reborrow()
                        .init_attempts()
                        .set_value(uint(attempts) as u32);
                }
            }
        }
        if let Some(maybe_pose) = value.get("maybe_pose") {
            let mut builder = root.reborrow().init_maybe_pose();
            if let Some(yaw) = maybe_pose.get("yaw") {
                builder
                    .reborrow()
                    .init_yaw()
                    .set_value(yaw.as_f64().unwrap());
            }
            if let Some(armed) = maybe_pose.get("armed") {
                builder
                    .reborrow()
                    .init_armed()
                    .set_value(armed.as_bool().unwrap());
            }
        }
        if let Some(maybe_track) = value.get("maybe_track") {
            let points = maybe_track["points"].as_array().unwrap();
            let mut list = root
                .reborrow()
                .init_maybe_track()
                .init_points(points.len() as u32);
            for (index, point) in (0_u32..).zip(points.iter()) {
                let mut element = list.reborrow().get(index);
                element.set_x_m(point["x_m"].as_f64().unwrap());
                if let Some(attempts) = point.get("attempts") {
                    element
                        .reborrow()
                        .init_attempts()
                        .set_value(uint(attempts) as u32);
                }
            }
        }
        root.reborrow()
            .init_optional_float64()
            .set_value(value["optional_float64"]["value"].as_f64().unwrap());
    }
    frame_bytes(&message)
}

/// The value that a typed reader reads from an optional scalar: `None` when
/// its struct has no wrapper for it.
fn optional<T>(present: bool, read: impl FnOnce() -> T) -> Option<T> {
    present.then(read)
}

fn assert_optional_scalars_round_trip(name: &str) {
    let value: Value =
        serde_json::from_str(&fixture(&format!("optional_scalars.{name}.json"))).expect("json");
    let codec = codec("optional_scalars");
    let typed = typed_optional_scalars(&value);
    let runtime = codec.encode(&value).expect("the fixture encodes");
    assert_eq!(
        runtime, typed,
        "the codec writes the bytes the typed builder writes for `{name}`"
    );
    assert_eq!(
        codec.decode(&typed).expect("the typed bytes decode"),
        value,
        "the codec reads the typed bytes of `{name}` back to the fixture"
    );

    // The typed readers see the codec's bytes as the fixture's values.
    let message = capnp::serialize::read_message(runtime.as_slice(), Default::default())
        .expect("the codec's bytes are a framed message");
    let root = message
        .get_root::<optional_scalars_capnp::message::Reader<'_>>()
        .expect("root reads");
    let wire = serde_json::json!({
        "flag": optional(root.has_flag(), || root.get_flag().unwrap().get_value()),
        "tiny": optional(root.has_tiny(), || root.get_tiny().unwrap().get_value()),
        "small": optional(root.has_small(), || root.get_small().unwrap().get_value()),
        "medium": optional(root.has_medium(), || root.get_medium().unwrap().get_value()),
        "big": optional(root.has_big(), || root.get_big().unwrap().get_value().to_string()),
        "tiny_signed": optional(root.has_tiny_signed(), || {
            root.get_tiny_signed().unwrap().get_value()
        }),
        "small_signed": optional(root.has_small_signed(), || {
            root.get_small_signed().unwrap().get_value()
        }),
        "medium_signed": optional(root.has_medium_signed(), || {
            root.get_medium_signed().unwrap().get_value()
        }),
        "big_signed": optional(root.has_big_signed(), || {
            root.get_big_signed().unwrap().get_value().to_string()
        }),
        "ratio": optional(root.has_ratio(), || {
            f64::from(root.get_ratio().unwrap().get_value())
        }),
        "precise": optional(root.has_precise(), || root.get_precise().unwrap().get_value()),
    });
    for (field, read) in wire.as_object().unwrap() {
        let expected = value.get(field).cloned().unwrap_or(Value::Null);
        assert_eq!(*read, expected, "`{field}` of `{name}`");
    }
    let pose = root.get_pose().unwrap();
    assert_eq!(
        optional(pose.has_yaw(), || pose.get_yaw().unwrap().get_value()),
        value["pose"].get("yaw").map(|yaw| yaw.as_f64().unwrap()),
        "`pose.yaw` of `{name}`"
    );
    let samples = root.get_samples().unwrap();
    for (index, sample) in (0_u32..).zip(value["samples"].as_array().unwrap().iter()) {
        let element = samples.get(index);
        assert_eq!(
            optional(element.has_attempts(), || {
                u64::from(element.get_attempts().unwrap().get_value())
            }),
            sample
                .get("attempts")
                .map(|attempts| attempts.as_u64().unwrap()),
            "`samples[{index}].attempts` of `{name}`"
        );
    }
    let maybe_pose = root.get_maybe_pose().unwrap();
    assert_eq!(
        optional(maybe_pose.has_armed(), || {
            maybe_pose.get_armed().unwrap().get_value()
        }),
        value["maybe_pose"]
            .get("armed")
            .map(|armed| armed.as_bool().unwrap()),
        "`maybe_pose.armed` of `{name}`"
    );
}

/// Each optional scalar, at every depth, present at a value other than zero.
#[test]
fn optional_scalars_present_match_the_typed_builder() {
    assert_optional_scalars_round_trip("present");
}

/// Each optional scalar, at every depth, present at zero or `false`.
#[test]
fn optional_scalars_present_at_zero_match_the_typed_builder() {
    assert_optional_scalars_round_trip("zero");
}

/// Each optional scalar absent, in present structs.
#[test]
fn optional_scalars_absent_match_the_typed_builder() {
    assert_optional_scalars_round_trip("absent");
}

#[test]
fn a_camera_frame_matches_the_typed_builder() {
    use frame_capnp::message;

    let (width, height) = (640u16, 480u16);
    let pixels: Vec<u8> = (0..251)
        .cycle()
        .take(usize::from(width) * usize::from(height) * 3)
        .collect();
    let value = serde_json::json!({
        "frame": bytes_to_base64(&pixels),
        "encoding": "rgb8",
        "width": width,
        "height": height,
        "stamp": "2026-08-24T12:00:00.000000000Z",
    });

    let mut message = one_segment_message();
    {
        let mut root = message.init_root::<message::Builder<'_>>();
        root.set_frame(&pixels);
        root.set_encoding("rgb8");
        root.set_width(width);
        root.set_height(height);
        let stamp = stamp(&value["stamp"]);
        let mut builder = root.reborrow().init_stamp();
        builder.set_sec(stamp.sec);
        builder.set_nsec(stamp.nsec);
    }
    let typed = frame_bytes(&message);

    let codec = codec("frame");
    let runtime = codec.encode(&value).expect("the frame encodes");
    assert_eq!(runtime, typed, "a frame of many pages lays out identically");
    assert_eq!(codec.decode(&typed).expect("decodes"), value);
}
