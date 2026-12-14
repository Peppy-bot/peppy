//! Properties of the codec over drawn message formats and values:
//!
//! - A value of a drawn format decodes from its encoding to the same value,
//!   with its fields in the same order and each number written the same.
//! - Decoding drawn bytes returns a value or an error: raw bytes, bytes
//!   framed as the one segment of a message, and the encoding of a value of
//!   another drawn format.
//! - Decoding an encoding with flipped bytes, cut short or with bytes
//!   appended returns a value or an error.
//! - The encoding of a format that declares each `time` as the struct a time
//!   is on the wire, `{ sec: "i64", nsec: "u32" }`, decodes as the format of
//!   times exactly when each of its nanoseconds is below a second.
//!
//! A drawn format is the JSON of a format as a contract writes it. The test
//! parses it and lays it out through the Cap'n Proto compiler, as a caller of
//! the codec does.

use config::node::{MessageFormat, PrimitiveSchema, SchemaType, TypeToken};
use hegel::TestCase;
use hegel::generators::{self as gs, PrintableGenerator};
use indexmap::IndexMap;
use peppy_codec::MessageCodec;
use peppy_codec::value::{bytes_to_base64, float_to_json, time_to_rfc3339, value_time};
use serde_json::{Map, Value, json};
use std::fmt::{self, Debug};
use std::time::{Duration, UNIX_EPOCH};

/// Objects nest at most this deep below the root of a drawn format.
const MAX_NESTING: usize = 2;
/// The most fields an object of a drawn format holds.
const MAX_FIELDS: usize = 4;
/// The most items a drawn array holds, and the longest fixed length.
const MAX_ITEMS: usize = 4;
/// The most characters of a drawn string and bytes of a drawn blob.
const MAX_TEXT: usize = 16;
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

/// Every token of the format language.
const TOKENS: [TypeToken; 14] = [
    TypeToken::Bool,
    TypeToken::String,
    TypeToken::Bytes,
    TypeToken::Time,
    TypeToken::U8,
    TypeToken::U16,
    TypeToken::U32,
    TypeToken::U64,
    TypeToken::I8,
    TypeToken::I16,
    TypeToken::I32,
    TypeToken::I64,
    TypeToken::F32,
    TypeToken::F64,
];

/// The fewest fields an object item of an array holds: none in the formats
/// that encode drawn values, one in the formats that decode drawn bytes. A
/// list pointer of a few bytes claims up to millions of objects with no
/// field, and decoding renders each of them.
const ANY_ITEM_FIELDS: usize = 0;
const DECODED_ITEM_FIELDS: usize = 1;

/// The form of a drawn field.
#[derive(Debug, Clone, Copy)]
enum Shape {
    Token,
    Array,
    Object,
}

/// Where the input of a decoding property comes from.
#[derive(Debug, Clone, Copy)]
enum Origin {
    Raw,
    OneSegment,
    OtherFormat,
}

/// Field names: lowercase words joined by `_`, over a short alphabet, so
/// sibling names share words often. A name starts with a letter: the
/// rendered schema gives a name that starts with a digit a leading `_`,
/// which the Cap'n Proto compiler refuses.
fn names() -> impl PrintableGenerator<String> {
    gs::from_regex("[ab][ab1]?(_[ab1]{1,2}){0,2}").fullmatch(true)
}

/// The key that sibling names keep distinct: the name without its
/// underscores. The rendered schema names the struct of an object field by
/// its name without underscores, and two structs of one name do not compile.
fn sibling_key(name: &str) -> String {
    name.replace('_', "")
}

/// The fields of one object of a drawn format, with distinct sibling keys.
#[hegel::composite]
fn field_maps(
    tc: &TestCase,
    nesting: usize,
    min_fields: usize,
    item_fields: usize,
) -> Map<String, Value> {
    let names = tc.draw(
        gs::vecs(names())
            .min_size(min_fields)
            .max_size(MAX_FIELDS)
            .unique_by(|name: &String| sibling_key(name)),
    );
    names
        .into_iter()
        .map(|name| (name, tc.draw(fields(nesting, item_fields))))
        .collect()
}

#[hegel::composite]
fn fields(tc: &TestCase, nesting: usize, item_fields: usize) -> Value {
    let shapes: &[Shape] = if nesting < MAX_NESTING {
        &[Shape::Token, Shape::Array, Shape::Object]
    } else {
        &[Shape::Token, Shape::Array]
    };
    match tc.draw(gs::sampled_from(shapes)) {
        Shape::Token => tc.draw(token_fields()),
        Shape::Array => tc.draw(array_fields(nesting, item_fields)),
        Shape::Object => tc.draw(object_fields(nesting, 0, item_fields, true)),
    }
}

/// A field of one token: the token alone, or a `$type` with an `$optional`
/// that a token behind a pointer can set.
#[hegel::composite]
fn token_fields(tc: &TestCase) -> Value {
    let token = tc.draw(gs::sampled_from(&TOKENS[..]));
    if tc.draw(gs::booleans()) {
        return json!(token);
    }
    let optional = !token.is_scalar() && tc.draw(gs::booleans());
    json!({ "$type": token, "$optional": optional })
}

/// An array of objects or of any token but `time`, which the layout
/// refuses. Only an array of scalars takes a `$length`.
#[hegel::composite]
fn array_fields(tc: &TestCase, nesting: usize, item_fields: usize) -> Value {
    let item_tokens: Vec<TypeToken> = TOKENS
        .into_iter()
        .filter(|token| *token != TypeToken::Time)
        .collect();
    let (items, scalar) = if nesting < MAX_NESTING && tc.draw(gs::booleans()) {
        let items = tc.draw(object_fields(nesting, item_fields, item_fields, false));
        (items, false)
    } else {
        let token = tc.draw(gs::sampled_from(item_tokens));
        let items = if tc.draw(gs::booleans()) {
            json!(token)
        } else {
            json!({ "$type": token })
        };
        (items, token.is_scalar())
    };
    let mut array = json!({
        "$type": "array",
        "$items": items,
        "$optional": tc.draw(gs::booleans()),
    });
    if scalar && tc.draw(gs::booleans()) {
        array["$length"] = json!(tc.draw(gs::integers::<usize>().max_value(MAX_ITEMS)));
    }
    array
}

/// An object of at least `min_fields` fields, with or without its `$type`,
/// and `$optional` when `may_be_optional`.
#[hegel::composite]
fn object_fields(
    tc: &TestCase,
    nesting: usize,
    min_fields: usize,
    item_fields: usize,
    may_be_optional: bool,
) -> Value {
    let mut object = tc.draw(field_maps(nesting + 1, min_fields, item_fields));
    if tc.draw(gs::booleans()) {
        object.insert("$type".into(), json!("object"));
    }
    if may_be_optional && tc.draw(gs::booleans()) {
        object.insert("$optional".into(), json!(true));
    }
    Value::Object(object)
}

/// The JSON of a format of at least one field.
#[hegel::composite]
fn formats(tc: &TestCase, item_fields: usize) -> Value {
    Value::Object(tc.draw(field_maps(0, 1, item_fields)))
}

/// The format that `written` declares, and its codec.
fn codec_of(written: &Value) -> (MessageFormat, MessageCodec) {
    let format: MessageFormat = serde_json::from_value(written.clone())
        .unwrap_or_else(|error| panic!("the parser refuses {written}: {error}"));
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
            let written = tc.draw(formats(DECODED_ITEM_FIELDS));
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
    let written = tc.draw(formats(ANY_ITEM_FIELDS));
    let encoded = tc.draw(encoded_values(&written));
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
    let (_, codec) = codec_of(&tc.draw(formats(DECODED_ITEM_FIELDS)));
    let input = tc.draw(inputs());
    let _ = codec.decode(&input);
}

#[hegel::test]
fn decoding_a_corrupted_encoding_returns_a_value_or_an_error(tc: TestCase) {
    let written = tc.draw(formats(DECODED_ITEM_FIELDS));
    let encoded = tc.draw(encoded_values(&written));
    let corrupted = tc.draw(corruptions(&encoded.bytes, &encoded.value));
    let _ = encoded.codec.decode(&corrupted);
}

#[hegel::test]
fn a_raw_time_decodes_exactly_when_its_nanoseconds_are_below_a_second(tc: TestCase) {
    let mut written = tc.draw(formats(DECODED_ITEM_FIELDS));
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
