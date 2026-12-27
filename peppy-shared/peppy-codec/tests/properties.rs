//! Properties of the codec over drawn message formats and values:
//!
//! - A value of a drawn format is encoded in one segment, and decodes from its
//!   encoding to the same value, with its fields in the same order and each
//!   number written the same.
//! - Decoding drawn bytes returns a value or an error: raw bytes, bytes
//!   framed as the one segment of a message, and the encoding of a value of
//!   another drawn format.
//! - Decoding an encoding with flipped bytes, cut short or with bytes
//!   appended returns a value or an error.
//! - The encoding of a format that declares each `time` as the struct a time
//!   is on the wire, `{ sec: "i64", nsec: "u32" }`, decodes as the format of
//!   times exactly when each of its nanoseconds is below a second.
//! - A drawn format lays out exactly when no two sibling names render to one
//!   name of the schema, and the layout of one that holds such siblings
//!   names two of them and their schema name.
//!
//! A drawn format is the JSON of a format as a contract writes it. The test
//! parses it and lays it out through the Cap'n Proto compiler, as a caller of
//! the codec does.

use config::node::{MessageFormat, PrimitiveSchema, SchemaType, TypeToken};
use config_test_support::{FieldNames, parsed_format};
use hegel::TestCase;
use hegel::generators::{self as gs, Generator, PrintableGenerator};
use indexmap::IndexMap;
use peppy_codec::MessageCodec;
use peppy_codec::schema::{capnp_field_name, join_path};
use peppy_codec::value::{bytes_to_base64, float_to_json, time_to_rfc3339, value_time};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fmt::{self, Debug};
use std::time::{Duration, UNIX_EPOCH};

/// The most names drawn for one object of a format, before their twins.
const MAX_FIELDS: usize = 4;
/// The most items of a drawn value of an array with no `$length`.
const MAX_ITEMS: usize = 4;
/// The most characters of a drawn string and bytes of a drawn blob.
const MAX_TEXT: usize = 16;
/// The most characters of a drawn field name.
const MAX_NAME: usize = 6;
/// The longest drawn input of a decoding property.
const MAX_DRAWN_BYTES: usize = 256;
/// The most bytes a corruption flips.
const MAX_FLIPS: usize = 4;
/// The most bytes a corruption appends.
const MAX_APPENDED: usize = 16;
/// The bytes of the segment table of a message of one segment: its segment
/// count less one, then its word count, each a 32-bit integer.
const SEGMENT_TABLE_BYTES: usize = 2 * size_of::<u32>();
/// The share of corruptions that cut the encoding short. A cut fails the
/// frame check before any value is read, unless the appended bytes make up
/// the length that the segment table declares.
const CUT_SHARE: f64 = 0.2;
const NANOS_PER_SECOND: u32 = 1_000_000_000;

/// Where the input of a decoding property comes from.
#[derive(Debug, Clone, Copy)]
enum Origin {
    Raw,
    OneSegment,
    OtherFormat,
}

/// Field names: every name the format parser takes inside an object, which
/// is a text whose first ASCII letter or digit is an ASCII letter and that
/// does not start with the `$` of a modifier. Three sources mix: any
/// short text after an ASCII letter and a few separators; short texts over
/// `a`, `b`, `1` and `_`, so sibling names often differ in an `_` alone; and
/// the names of the file-level structs of a rendered schema, `message` and
/// `timestamp`. The parser judges each drawn name.
fn names() -> impl PrintableGenerator<String> {
    hegel::one_of!(
        letter_led_texts(),
        gs::text().alphabet("ab1_").min_size(1).max_size(MAX_NAME),
        gs::sampled_from(vec!["message".to_string(), "timestamp".to_string()]),
    )
    .filter(|name: &String| !name.starts_with('$') && parses_as_a_field_name(name))
}

/// Short texts whose first ASCII letter or digit is a drawn ASCII letter,
/// after up to two separators and before any text.
#[hegel::composite]
fn letter_led_texts(tc: &TestCase) -> String {
    let separators = tc.draw(gs::text().alphabet("_- .").max_size(2));
    let letter = tc.draw(gs::sampled_from(
        ('a'..='z').chain('A'..='Z').collect::<Vec<char>>(),
    ));
    let rest = tc.draw(gs::text().max_size(MAX_NAME));
    format!("{separators}{letter}{rest}")
}

/// Whether the format parser takes `name` as the name of a field.
fn parses_as_a_field_name(name: &str) -> bool {
    let format = Map::from_iter([(name.to_owned(), Value::from("u8"))]);
    serde_json::from_value::<MessageFormat>(Value::Object(format)).is_ok()
}

/// The key that sibling names keep distinct: their name in the rendered
/// schema. Two fields of one schema name are one name twice in a struct,
/// which the layout refuses.
fn sibling_key(name: &str) -> String {
    capnp_field_name(name)
}

/// `name` with an `_` inserted at a drawn position: the name of a sibling
/// that differs from it in an `_` alone.
#[hegel::composite]
fn twins(tc: &TestCase, name: &str) -> String {
    let positions: Vec<usize> = name
        .char_indices()
        .map(|(position, _)| position)
        .chain([name.len()])
        .collect();
    let position = tc.draw(gs::sampled_from(positions));
    format!("{}_{}", &name[..position], &name[position..])
}

/// The names of the fields of one object of a drawn format: drawn names,
/// some followed by a twin. With `clashing` the siblings are any distinct
/// names; without, they have distinct sibling keys, the first of each key
/// staying.
#[derive(Debug, Clone, Copy)]
struct SchemaNames {
    clashing: bool,
}

impl SchemaNames {
    /// The key that sibling names keep distinct.
    fn key(self, name: &str) -> String {
        if self.clashing {
            name.to_owned()
        } else {
            sibling_key(name)
        }
    }
}

impl FieldNames for SchemaNames {
    fn draw(self, tc: &TestCase, min_fields: usize) -> Vec<String> {
        let drawn = tc.draw(
            gs::vecs(names())
                .min_size(min_fields)
                .max_size(MAX_FIELDS)
                .unique_by(move |name: &String| self.key(name)),
        );
        let with_twins: Vec<String> = drawn
            .iter()
            .flat_map(|name| {
                let twin = tc.draw(gs::booleans()).then(|| tc.draw(twins(name)));
                std::iter::once(name.clone()).chain(twin)
            })
            .collect();
        let mut kept = HashSet::new();
        with_twins
            .into_iter()
            .filter(|name| kept.insert(self.key(name)))
            .collect()
    }
}

/// The JSON of a format of at least one field, whose sibling names render
/// alike only with `clashing_names`.
#[hegel::composite]
fn formats(tc: &TestCase, clashing_names: bool) -> Value {
    let names = SchemaNames {
        clashing: clashing_names,
    };
    tc.draw(config_test_support::formats(names, 1))
}

/// The format that `written` declares, and its codec.
fn codec_of(written: &Value) -> (MessageFormat, MessageCodec) {
    let format = parsed_format(written);
    let codec = MessageCodec::new("drawn", &format)
        .unwrap_or_else(|error| panic!("{written} does not lay out: {error}"));
    (format, codec)
}

/// The latest instant the canonical time form writes: its year has four
/// digits.
fn latest_instant() -> Duration {
    value_time(&json!("9999-12-31T23:59:59.999999999Z"), "latest")
        .expect("the last instant of the year 9999 parses")
        .duration_since(UNIX_EPOCH)
        .expect("the year 9999 is after the epoch")
}

/// Integers from `least` to `most`, half of them one of the two bounds.
fn bounded<T>(least: T, most: T) -> impl PrintableGenerator<T>
where
    T: gs::Integer + Debug + Send + Sync + 'static,
{
    hegel::one_of!(
        gs::sampled_from(vec![least, most]),
        gs::integers::<T>().min_value(least).max_value(most),
    )
}

/// Finite floats of the type `$float`, half of them one of its bounds:
/// zero of each sign, the extremes, and the smallest normal of each sign.
macro_rules! finite_floats {
    ($float:ty) => {
        hegel::one_of!(
            gs::sampled_from(vec![
                0.0,
                -0.0,
                <$float>::MIN,
                <$float>::MAX,
                <$float>::MIN_POSITIVE,
                -<$float>::MIN_POSITIVE,
            ]),
            gs::floats::<$float>()
                .allow_nan(false)
                .allow_infinity(false),
        )
    };
}

/// Canonical times, from the epoch to the end of the year 9999.
#[hegel::composite]
fn times(tc: &TestCase) -> Value {
    let seconds = tc.draw(bounded(0, latest_instant().as_secs()));
    let nanos = tc.draw(bounded(0, NANOS_PER_SECOND - 1));
    json!(time_to_rfc3339(UNIX_EPOCH + Duration::new(seconds, nanos)))
}

/// The canonical value of a token, over its whole range.
#[hegel::composite]
fn token_values(tc: &TestCase, token: &TypeToken) -> Value {
    match token {
        TypeToken::Bool => json!(tc.draw(gs::booleans())),
        TypeToken::String => json!(tc.draw(gs::text().max_size(MAX_TEXT))),
        TypeToken::Bytes => json!(bytes_to_base64(&tc.draw(gs::binary().max_size(MAX_TEXT)))),
        TypeToken::Time => tc.draw(times()),
        TypeToken::U8 => json!(tc.draw(gs::integers::<u8>())),
        TypeToken::U16 => json!(tc.draw(gs::integers::<u16>())),
        TypeToken::U32 => json!(tc.draw(gs::integers::<u32>())),
        TypeToken::U64 => json!(tc.draw(gs::integers::<u64>()).to_string()),
        TypeToken::I8 => json!(tc.draw(gs::integers::<i8>())),
        TypeToken::I16 => json!(tc.draw(gs::integers::<i16>())),
        TypeToken::I32 => json!(tc.draw(gs::integers::<i32>())),
        TypeToken::I64 => json!(tc.draw(gs::integers::<i64>()).to_string()),
        TypeToken::F32 => float_to_json(f64::from(tc.draw(finite_floats!(f32))))
            .expect("a finite float has a JSON number"),
        TypeToken::F64 => {
            float_to_json(tc.draw(finite_floats!(f64))).expect("a finite float has a JSON number")
        }
    }
}

/// The fewest and the most items of an array: its fixed length, or up to
/// `most` when it has none.
fn sizes(length: Option<usize>, most: usize) -> (usize, usize) {
    length.map_or((0, most), |length| (length, length))
}

/// The canonical value of a field of `schema`. An array of `u8` is one blob
/// of base64, as `bytes` is.
#[hegel::composite]
fn values(tc: &TestCase, schema: &SchemaType) -> Value {
    match schema {
        SchemaType::Type(token) | SchemaType::Primitive(PrimitiveSchema { kind: token, .. }) => {
            tc.draw(token_values(token))
        }
        SchemaType::Array(array) if array.items.as_type_token() == Some(&TypeToken::U8) => {
            let (fewest, most) = sizes(array.length, MAX_TEXT);
            let bytes = tc.draw(gs::binary().min_size(fewest).max_size(most));
            json!(bytes_to_base64(&bytes))
        }
        SchemaType::Array(array) => {
            let (fewest, most) = sizes(array.length, MAX_ITEMS);
            let items = gs::vecs(values(&array.items))
                .min_size(fewest)
                .max_size(most);
            Value::Array(tc.draw(items))
        }
        SchemaType::Object(object) => tc.draw(objects(&object.fields)),
    }
}

/// An object of `fields`, each optional field present or absent.
#[hegel::composite]
fn objects(tc: &TestCase, fields: &IndexMap<String, SchemaType>) -> Value {
    Value::Object(
        fields
            .iter()
            .filter(|(_, schema)| !schema.is_optional() || tc.draw(gs::booleans()))
            .map(|(name, schema)| (name.clone(), tc.draw(values(schema))))
            .collect(),
    )
}

/// A drawn value of a format, the codec of the format and its encoding.
struct Encoded {
    codec: MessageCodec,
    value: Value,
    bytes: Vec<u8>,
}

impl Debug for Encoded {
    /// Writes the value alone: the format of the value is a draw of its
    /// own, made before this one, and a failing case shows each draw.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.value)
    }
}

/// A drawn value of the format `written`, and its encoding.
#[hegel::composite]
fn encoded_values(tc: &TestCase, written: &Value) -> Encoded {
    let (format, codec) = codec_of(written);
    let value = tc.draw(objects(&format.0));
    let bytes = codec
        .encode(&value)
        .unwrap_or_else(|error| panic!("{value} does not encode: {error}"));
    Encoded {
        codec,
        value,
        bytes,
    }
}

/// `words` framed as the one segment of a message, padded to whole words.
fn one_segment(words: &[u8]) -> Vec<u8> {
    let word_count = u32::try_from(words.len().div_ceil(size_of::<capnp::Word>()))
        .expect("a drawn segment is short");
    let padded = word_count as usize * size_of::<capnp::Word>();
    [0_u32.to_le_bytes(), word_count.to_le_bytes()]
        .concat()
        .into_iter()
        .chain(words.iter().copied())
        .chain(std::iter::repeat_n(0, padded - words.len()))
        .collect()
}

/// Bytes to decode: raw, framed as one segment, or the encoding of a value
/// of another format.
#[hegel::composite]
fn inputs(tc: &TestCase) -> Vec<u8> {
    let origins = [Origin::Raw, Origin::OneSegment, Origin::OtherFormat];
    match tc.draw(gs::sampled_from(&origins[..])) {
        Origin::Raw => tc.draw(gs::binary().max_size(MAX_DRAWN_BYTES)),
        Origin::OneSegment => one_segment(&tc.draw(gs::binary().max_size(MAX_DRAWN_BYTES))),
        Origin::OtherFormat => {
            let written = tc.draw(formats(false));
            tc.draw(encoded_values(&written)).bytes
        }
    }
}

/// Every string of `value`, at any depth.
fn strings(value: &Value) -> Vec<&str> {
    match value {
        Value::String(text) => vec![text.as_str()],
        Value::Array(items) => items.iter().flat_map(strings).collect(),
        Value::Object(fields) => fields.values().flat_map(strings).collect(),
        Value::Null | Value::Bool(_) | Value::Number(_) => Vec::new(),
    }
}

/// The positions in the segment of `bytes` of the text of each non-empty
/// string of `value`, where it first appears: the bytes of its text fields.
fn text_positions(value: &Value, bytes: &[u8]) -> Vec<usize> {
    strings(value)
        .into_iter()
        .filter(|text| !text.is_empty())
        .filter_map(|text| {
            bytes
                .windows(text.len())
                .position(|window| window == text.as_bytes())
                .map(|start| start..start + text.len())
        })
        .flatten()
        .filter(|position| *position >= SEGMENT_TABLE_BYTES)
        .collect()
}

/// A position and a mask that flips at least one bit, each drawn
/// uniformly. Half of the positions are one of `aimed` when it holds any;
/// the others lie from `first` to `end`, excluded.
#[hegel::composite]
fn flips(tc: &TestCase, first: usize, end: usize, aimed: &[usize]) -> (usize, u8) {
    let positions = if !aimed.is_empty() && tc.draw(gs::booleans()) {
        aimed.to_vec()
    } else {
        (first..end).collect()
    };
    let position = tc.draw(gs::sampled_from(positions));
    let mask = tc.draw(gs::sampled_from((1..=u8::MAX).collect::<Vec<_>>()));
    (position, mask)
}

/// The encoding `bytes` of `value` with at least one byte flipped past its
/// segment table, half of the flips in the text of its strings, then cut
/// short in the share `CUT_SHARE` of cases, then extended. The drawn-bytes
/// property decodes corrupted segment tables.
#[hegel::composite]
fn corruptions(tc: &TestCase, bytes: &[u8], value: &Value) -> Vec<u8> {
    let segments_less_one = bytes[..size_of::<u32>()]
        .try_into()
        .map(u32::from_le_bytes)
        .expect("an encoding starts with its segment table");
    assert_eq!(segments_less_one, 0, "a drawn value encodes in one segment");
    let aimed = text_positions(value, bytes);
    let flips: Vec<(usize, u8)> = tc.draw(
        gs::vecs(flips(SEGMENT_TABLE_BYTES, bytes.len(), &aimed))
            .min_size(1)
            .max_size(MAX_FLIPS),
    );
    let kept = tc
        .draw(gs::weighted_booleans(CUT_SHARE))
        .then(|| tc.draw(gs::integers::<usize>().max_value(bytes.len() - 1)));
    let appended = tc.draw(gs::binary().max_size(MAX_APPENDED));
    bytes
        .iter()
        .enumerate()
        .map(|(index, byte)| {
            flips
                .iter()
                .filter(|(position, _)| *position == index)
                .fold(*byte, |byte, (_, mask)| byte ^ mask)
        })
        .take(kept.unwrap_or(bytes.len()))
        .chain(appended)
        .collect()
}

/// The struct a time is on the wire, the `Timestamp` of the rendered
/// schema, as a field of a format.
fn raw_time(optional: bool) -> Value {
    json!({ "$type": "object", "$optional": optional, "sec": "i64", "nsec": "u32" })
}

/// `written` with each `time` field declared as the struct a time is on the
/// wire.
fn with_raw_times(written: &Value) -> Value {
    match written {
        Value::String(token) if token == "time" => raw_time(false),
        Value::Object(field) if field.get("$type") == Some(&json!("time")) => {
            raw_time(field.get("$optional") == Some(&json!(true)))
        }
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(name, field)| (name.clone(), with_raw_times(field)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Nanoseconds on both sides of a second: half of them the last below it
/// or the first at it.
fn nanoseconds() -> impl PrintableGenerator<u32> {
    hegel::one_of!(
        gs::sampled_from(vec![NANOS_PER_SECOND - 1, NANOS_PER_SECOND]),
        gs::integers::<u32>(),
    )
}

/// `raw`, a value of the format of raw times of `fields`, with the `nsec`
/// of each of its times drawn again from [`nanoseconds`]; and whether each
/// of them is below a second.
#[hegel::composite]
fn with_drawn_nanoseconds(
    tc: &TestCase,
    fields: &IndexMap<String, SchemaType>,
    raw: &Value,
) -> (Value, bool) {
    let drawn: Vec<(String, (Value, bool))> = raw
        .as_object()
        .expect("a value of a format is an object")
        .iter()
        .map(|(name, field)| {
            (
                name.clone(),
                tc.draw(field_nanoseconds(&fields[name], field)),
            )
        })
        .collect();
    let below = drawn.iter().all(|(_, (_, below))| *below);
    let object = drawn
        .into_iter()
        .map(|(name, (field, _))| (name, field))
        .collect();
    (Value::Object(object), below)
}

/// `field`, a value of `schema` in the format of raw times, with the `nsec`
/// of each of its times drawn again; and whether each is below a second.
#[hegel::composite]
fn field_nanoseconds(tc: &TestCase, schema: &SchemaType, field: &Value) -> (Value, bool) {
    match schema {
        _ if schema.as_type_token() == Some(&TypeToken::Time) => {
            let nanos = tc.draw(nanoseconds());
            let mut time = field.clone();
            time["nsec"] = json!(nanos);
            (time, nanos < NANOS_PER_SECOND)
        }
        SchemaType::Object(object) => tc.draw(with_drawn_nanoseconds(&object.fields, field)),
        SchemaType::Array(array) => match array.items.as_ref() {
            SchemaType::Object(items) => {
                let drawn: Vec<(Value, bool)> = field
                    .as_array()
                    .expect("a value of an array is an array")
                    .iter()
                    .map(|item| tc.draw(with_drawn_nanoseconds(&items.fields, item)))
                    .collect();
                let below = drawn.iter().all(|(_, below)| *below);
                (
                    Value::Array(drawn.into_iter().map(|(item, _)| item).collect()),
                    below,
                )
            }
            _ => (field.clone(), true),
        },
        SchemaType::Type(_) | SchemaType::Primitive(_) => (field.clone(), true),
    }
}

#[hegel::test]
fn a_value_decodes_from_its_encoding_to_itself(tc: TestCase) {
    let written = tc.draw(formats(false));
    let encoded = tc.draw(encoded_values(&written));
    assert!(
        encoded.bytes.starts_with(&[0; size_of::<u32>()]),
        "the encoding of {} has more than one segment",
        encoded.value
    );
    let decoded = encoded
        .codec
        .decode(&encoded.bytes)
        .unwrap_or_else(|error| {
            panic!("the encoding of {} does not decode: {error}", encoded.value)
        });
    // Comparing the texts also checks field order and the sign of a zero,
    // which `Value` equality ignores.
    assert_eq!(decoded.to_string(), encoded.value.to_string());
}

#[hegel::test]
fn decoding_drawn_bytes_returns_a_value_or_an_error(tc: TestCase) {
    let (_, codec) = codec_of(&tc.draw(formats(false)));
    let input = tc.draw(inputs());
    let _ = codec.decode(&input);
}

#[hegel::test]
fn decoding_a_corrupted_encoding_returns_a_value_or_an_error(tc: TestCase) {
    let written = tc.draw(formats(false));
    let encoded = tc.draw(encoded_values(&written));
    let corrupted = tc.draw(corruptions(&encoded.bytes, &encoded.value));
    let _ = encoded.codec.decode(&corrupted);
}

#[hegel::test]
fn a_raw_time_decodes_exactly_when_its_nanoseconds_are_below_a_second(tc: TestCase) {
    let mut written = tc.draw(formats(false));
    // A time field beside the drawn ones, so each format holds one.
    let stamp = tc.draw(names());
    tc.assume(
        written
            .as_object()
            .expect("a format is an object")
            .keys()
            .all(|name| sibling_key(name) != sibling_key(&stamp)),
    );
    written[stamp.as_str()] = json!({ "$type": "time", "$optional": tc.draw(gs::booleans()) });
    let (format, codec) = codec_of(&written);
    let (raw_format, raw_codec) = codec_of(&with_raw_times(&written));
    let drawn = tc.draw(objects(&raw_format.0));
    let (raw, below) = tc.draw(with_drawn_nanoseconds(&format.0, &drawn));
    let bytes = raw_codec
        .encode(&raw)
        .unwrap_or_else(|error| panic!("{raw} does not encode: {error}"));
    let decoded = codec.decode(&bytes);
    assert_eq!(decoded.is_ok(), below, "{raw}: {decoded:?}");
}

/// Each pair of sibling fields of `fields`, the fields of the object at
/// `path`, whose names render to one schema name, at any depth: the path of
/// each field, then their schema name.
fn clashes(fields: &IndexMap<String, SchemaType>, path: &str) -> Vec<(String, String, String)> {
    let names: Vec<&String> = fields.keys().collect();
    let siblings = names.iter().enumerate().flat_map(|(index, first)| {
        names[index + 1..]
            .iter()
            .filter(|second| sibling_key(first) == sibling_key(second))
            .map(|second| {
                (
                    join_path(path, first),
                    join_path(path, second),
                    sibling_key(first),
                )
            })
    });
    let nested = fields.iter().flat_map(|(name, schema)| match schema {
        SchemaType::Object(object) => clashes(&object.fields, &join_path(path, name)),
        SchemaType::Array(array) => match array.items.as_ref() {
            SchemaType::Object(items) => {
                clashes(&items.fields, &format!("{}[]", join_path(path, name)))
            }
            _ => Vec::new(),
        },
        SchemaType::Type(_) | SchemaType::Primitive(_) => Vec::new(),
    });
    siblings.chain(nested).collect()
}

#[hegel::test]
fn a_format_lays_out_unless_two_sibling_names_render_alike(tc: TestCase) {
    let written = tc.draw(formats(true));
    let format = parsed_format(&written);
    let clashes = clashes(&format.0, "");
    match MessageCodec::new("drawn", &format) {
        Ok(_) => assert!(
            clashes.is_empty(),
            "{written} lays out with siblings that render alike: {clashes:?}"
        ),
        Err(error) => {
            let refusals: Vec<String> = clashes
                .iter()
                .map(|(first, second, name)| {
                    format!(
                        "cannot lay out `drawn` on the wire: the fields `{first}` and `{second}` \
                         both take the Cap'n Proto name `{name}`: rename one of them"
                    )
                })
                .collect();
            assert!(
                refusals.contains(&error.to_string()),
                "{written}: {error}, expected one of {refusals:?}"
            );
        }
    }
}
