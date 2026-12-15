//! The codec: canonical JSON to wire bytes and back, walking a wire layout.
//!
//! Encoding visits the layout's fields in declaration order and allocates
//! every pointer target (text, data, nested struct, list) at the point of
//! its field, into a default heap allocator, then frames the message with
//! [`capnp::serialize::write_message_to_words`], which writes the same
//! stream framing as [`capnp::serialize::write_message`]. That is the
//! sequence generated nodes follow, so the two produce the same bytes for
//! the same values.
//! Decoding reads each field back through the same accessors, in place in
//! the framed bytes as the transport handed them over (no alignment is
//! assumed of them), and renders it with the canonical value rules.
//!
//! Encoding takes the fields of the format alone. It refuses a key that
//! names no field of its object, at any depth, and a value other than an
//! object for an object field or for an item of an array of objects. Each
//! of its errors names the value by its path from the root, such as
//! `poses[2].heading`.
//!
//! An optional field is present exactly when its pointer is non-null; it is
//! omitted from the JSON object when absent and never written as `null`, and
//! encoding refuses a `null` in its place. An optional scalar points to the
//! wrapper struct that holds its value, so a present zero and an absent value
//! are different bytes.

use crate::dynamic::{RootBuilder, RootReader, init_struct_list, read_struct_list, struct_size};
use crate::schema::{SchemaError, join_path};
use crate::value;
use crate::wire_layout::{
    DataSlot, FieldKind, ListItems, PointerTarget, Scalar, StructLayout, TimestampLayout,
};
use capnp::message::{Builder, HeapAllocator, ReaderOptions};
use capnp::private::layout::{
    ElementSize, PointerBuilder, PointerReader, PrimitiveElement, StructBuilder, StructReader,
};
use capnp::traits::{FromPointerBuilder, FromPointerReader};
use capnp::{data_list, primitive_list, serialize, text, text_list};
use config::node::{MessageFormat, NativeEmittedTopic};
use peppylib::encoding::{CapnpTimestamp, convert_time, convert_time_from_capnp};
use serde_json::{Map, Value};
use std::fmt;

const NANOS_PER_SECOND: u32 = 1_000_000_000;

/// The words a decode may read whatever the size of its message. An item of
/// a list of objects with no field takes no space on the wire and counts as
/// one word read, so a message of any size decodes this many such items.
const MIN_READ_LIMIT_WORDS: usize = 65_536;

/// The words a decode may read per word of its message, when that bound is
/// above `MIN_READ_LIMIT_WORDS`. A decode reads each word of its message
/// once, and the rest bounds the items of lists of objects with no field.
const READ_WORDS_PER_MESSAGE_WORD: usize = 8;

/// Building a codec failed: the message format could not be laid out.
#[derive(Debug, thiserror::Error)]
#[error("cannot lay out `{schema_name}` on the wire: {source}")]
pub struct CodecError {
    schema_name: String,
    #[source]
    source: SchemaError,
}

/// A value did not convert. The message names the offending field the way
/// generated bridges do, so it can be surfaced to a client verbatim.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ConversionError(String);

impl From<String> for ConversionError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

impl From<capnp::Error> for ConversionError {
    fn from(error: capnp::Error) -> Self {
        Self(error.to_string())
    }
}

/// Converts between canonical JSON and the wire encoding of one message
/// format.
#[derive(Debug, Clone)]
pub struct MessageCodec {
    layout: StructLayout,
}

impl MessageCodec {
    /// Lays `format` out through the Cap'n Proto compiler of the process
    /// (see [`crate::compiler`]). `schema_name` seeds the schema's file id,
    /// as it does for code generation; the id does not appear in messages.
    pub fn new(schema_name: &str, format: &MessageFormat) -> Result<Self, CodecError> {
        let layout = StructLayout::of(schema_name, format).map_err(|source| CodecError {
            schema_name: schema_name.to_string(),
            source,
        })?;
        Ok(Self { layout })
    }

    /// The codec of `topic`, laid out under `label` and `_topic`: the
    /// format of the topic, or no field for a topic that declares none,
    /// whose messages decode as an empty object.
    pub fn of_topic(label: &str, topic: &NativeEmittedTopic) -> Result<Self, CodecError> {
        let no_fields = MessageFormat::default();
        let format = topic.message_format.as_ref().unwrap_or(&no_fields);
        Self::new(&format!("{label}_topic"), format)
    }

    /// The codec of a message side with `format`, laid out under `label`:
    /// `None` for a side with no payload (see [`crate::payload_format`]).
    pub fn of_payload(
        label: &str,
        format: Option<&MessageFormat>,
    ) -> Result<Option<Self>, CodecError> {
        crate::payload_format(format)
            .map(|format| Self::new(label, format))
            .transpose()
    }

    /// Encodes a JSON object into a framed message.
    pub fn encode(&self, value: &Value) -> Result<Vec<u8>, ConversionError> {
        let mut message = Builder::new_default();
        {
            let root = message
                .init_root::<RootBuilder<'_>>()
                .0
                .init_struct(struct_size(self.layout.shape));
            encode_struct(root, &self.layout, value, ValuePath::Root)?;
        }
        Ok(frame(&message))
    }

    /// Decodes a framed message into a JSON object, reading it in place:
    /// nothing is copied out of `bytes` before its values are converted.
    pub fn decode(&self, mut bytes: &[u8]) -> Result<Value, ConversionError> {
        let mut budget = ObjectBudget::of_message(bytes);
        let options = reader_options(bytes);
        let message = serialize::read_message_from_flat_slice(&mut bytes, options)?;
        let root = message.get_root::<RootReader<'_>>()?.0.get_struct(None)?;
        decode_struct(root, &self.layout, &mut budget)
    }
}

/// The most words that decoding a message of `message_words` words reads,
/// each item of a list whose items take no space counted as one word.
fn read_limit_words(message_words: usize) -> usize {
    message_words
        .saturating_mul(READ_WORDS_PER_MESSAGE_WORD)
        .max(MIN_READ_LIMIT_WORDS)
}

/// The options of the reader of the framed message `bytes`: the read limit
/// of [`read_limit_words`] for its words, and the default nesting limit.
fn reader_options(bytes: &[u8]) -> ReaderOptions {
    ReaderOptions {
        traversal_limit_in_words: Some(read_limit_words(message_words(bytes))),
        ..ReaderOptions::new()
    }
}

/// Frames the message into one buffer sized from the message up front, so
/// a large frame is written once rather than grown into.
fn frame(message: &Builder<HeapAllocator>) -> Vec<u8> {
    serialize::write_message_to_words(message)
}

fn encode_struct(
    mut builder: StructBuilder<'_>,
    layout: &StructLayout,
    value: &Value,
    path: ValuePath<'_>,
) -> Result<(), ConversionError> {
    let object = object_of_layout(layout, value, path)?;
    for field in &layout.fields {
        let name = field.name.as_str();
        let field_path = path.field(name);
        match &field.kind {
            FieldKind::Data(slot) => {
                encode_data(
                    &builder,
                    *slot,
                    field_path,
                    value::require(object, name, field_path)?,
                )?;
            }
            FieldKind::OptionalScalar { index, wrapper } => {
                let Some(field_value) = present_value(object, name, field_path, true)? else {
                    continue;
                };
                let wrapper_builder = builder
                    .reborrow()
                    .get_pointer_field(*index as usize)
                    .init_struct(struct_size(wrapper.shape));
                encode_data(&wrapper_builder, wrapper.value, field_path, field_value)?;
            }
            FieldKind::Pointer {
                index,
                target,
                optional,
            } => {
                let Some(field_value) = present_value(object, name, field_path, *optional)? else {
                    continue;
                };
                let pointer = builder.reborrow().get_pointer_field(*index as usize);
                encode_pointer(pointer, target, field_path, field_value)?;
            }
        }
    }
    Ok(())
}

/// The value of the field `name` of `object`, at `path`, to encode, or
/// `None` for an `optional` field that is absent. A required field that is
/// absent and an optional field that is `null` are refused.
fn present_value<'a>(
    object: &'a Map<String, Value>,
    name: &str,
    path: ValuePath<'_>,
    optional: bool,
) -> Result<Option<&'a Value>, ConversionError> {
    if !optional {
        return Ok(Some(value::require(object, name, path)?));
    }
    match value::optional(object, name) {
        Some(Value::Null) => Err(ConversionError(format!(
            "`{path}` is null: leave `{name}` out of the object when it is absent"
        ))),
        field_value => Ok(field_value),
    }
}

fn encode_data(
    builder: &StructBuilder<'_>,
    slot: DataSlot,
    path: ValuePath<'_>,
    value: &Value,
) -> Result<(), ConversionError> {
    match slot {
        DataSlot::Bit(bit) => {
            builder.set_bool_field(bit as usize, value::value_bool(value, path)?);
            Ok(())
        }
        DataSlot::Scalar { offset, scalar } => {
            encode_scalar(builder, offset as usize, scalar, path, value)
        }
    }
}

fn encode_scalar(
    builder: &StructBuilder<'_>,
    offset: usize,
    scalar: Scalar,
    path: ValuePath<'_>,
    value: &Value,
) -> Result<(), ConversionError> {
    match scalar {
        Scalar::U8 => builder.set_data_field::<u8>(offset, value::value_u8(value, path)?),
        Scalar::U16 => builder.set_data_field::<u16>(offset, value::value_u16(value, path)?),
        Scalar::U32 => builder.set_data_field::<u32>(offset, value::value_u32(value, path)?),
        Scalar::U64 => {
            builder.set_data_field::<u64>(offset, value::value_u64_decimal(value, path)?);
        }
        Scalar::I8 => builder.set_data_field::<i8>(offset, value::value_i8(value, path)?),
        Scalar::I16 => builder.set_data_field::<i16>(offset, value::value_i16(value, path)?),
        Scalar::I32 => builder.set_data_field::<i32>(offset, value::value_i32(value, path)?),
        Scalar::I64 => {
            builder.set_data_field::<i64>(offset, value::value_i64_decimal(value, path)?);
        }
        Scalar::F32 => builder.set_data_field::<f32>(offset, value_f32(value, path)?),
        Scalar::F64 => builder.set_data_field::<f64>(offset, value::value_f64(value, path)?),
    }
    Ok(())
}

/// JSON carries one float width, so an `f32` arrives as an `f64` and is
/// narrowed here. `as` saturates to an infinity, which the schema's
/// `{"type": "number"}` cannot exclude, so the range is checked instead of
/// letting an out-of-range value become `inf` on the wire.
fn value_f32(value: &Value, path: ValuePath<'_>) -> Result<f32, ConversionError> {
    let wide = value::value_f64(value, path)?;
    if !wide.is_finite() || wide < f64::from(f32::MIN) || wide > f64::from(f32::MAX) {
        return Err(ConversionError(format!(
            "`{path}` is outside the range of a 32-bit float"
        )));
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the value is in the range of `f32`, and a 32-bit field takes the nearest `f32`"
    )]
    Ok(wide as f32)
}

/// Encodes `value`, the value at `path`, into `pointer`.
fn encode_pointer(
    mut pointer: PointerBuilder<'_>,
    target: &PointerTarget,
    path: ValuePath<'_>,
    value: &Value,
) -> Result<(), ConversionError> {
    match target {
        PointerTarget::Text => {
            pointer.set_text(text::Reader::from(value::value_str(value, path)?));
        }
        PointerTarget::Bytes { length } => {
            let bytes = value::value_bytes(value, path)?;
            if let Some(length) = length
                && bytes.len() != *length
            {
                return Err(ConversionError(format!(
                    "`{path}` must decode to exactly {length} bytes"
                )));
            }
            pointer.set_data(&bytes);
        }
        PointerTarget::Time(timestamp) => {
            let time = convert_time(value::value_time(value, path)?);
            let builder = pointer.init_struct(struct_size(timestamp.shape));
            builder.set_data_field::<i64>(timestamp.sec as usize, time.sec);
            builder.set_data_field::<u32>(timestamp.nsec as usize, time.nsec);
        }
        PointerTarget::Struct(layout) => {
            let builder = pointer.init_struct(struct_size(layout.shape));
            encode_struct(builder, layout, value, path)?;
        }
        PointerTarget::List { items, length } => {
            let elements = value::value_array(value, path)?;
            if let Some(length) = length
                && elements.len() != *length
            {
                return Err(ConversionError(format!(
                    "`{path}` must have exactly {length} items"
                )));
            }
            let count = u32::try_from(elements.len()).map_err(|_| {
                ConversionError(format!("`{path}` has more items than a list holds"))
            })?;
            encode_list(pointer, items, path, elements, count)?;
        }
    }
    Ok(())
}

/// Encodes `elements`, the items of the array at `path`, into `pointer`.
fn encode_list(
    pointer: PointerBuilder<'_>,
    items: &ListItems,
    path: ValuePath<'_>,
    elements: &[Value],
    count: u32,
) -> Result<(), ConversionError> {
    match items {
        ListItems::Bool => encode_scalar_list(pointer, &path, elements, count, value::value_bool),
        ListItems::Scalar(Scalar::U8) => {
            encode_scalar_list(pointer, &path, elements, count, value::value_u8)
        }
        ListItems::Scalar(Scalar::U16) => {
            encode_scalar_list(pointer, &path, elements, count, value::value_u16)
        }
        ListItems::Scalar(Scalar::U32) => {
            encode_scalar_list(pointer, &path, elements, count, value::value_u32)
        }
        ListItems::Scalar(Scalar::U64) => {
            encode_scalar_list(pointer, &path, elements, count, value::value_u64_decimal)
        }
        ListItems::Scalar(Scalar::I8) => {
            encode_scalar_list(pointer, &path, elements, count, value::value_i8)
        }
        ListItems::Scalar(Scalar::I16) => {
            encode_scalar_list(pointer, &path, elements, count, value::value_i16)
        }
        ListItems::Scalar(Scalar::I32) => {
            encode_scalar_list(pointer, &path, elements, count, value::value_i32)
        }
        ListItems::Scalar(Scalar::I64) => {
            encode_scalar_list(pointer, &path, elements, count, value::value_i64_decimal)
        }
        ListItems::Scalar(Scalar::F32) => {
            encode_scalar_list(pointer, &path, elements, count, value_f32)
        }
        ListItems::Scalar(Scalar::F64) => {
            encode_scalar_list(pointer, &path, elements, count, value::value_f64)
        }
        ListItems::Text => {
            let mut list = text_list::Builder::init_pointer(pointer, count);
            for (index, item) in (0_u32..).zip(elements.iter()) {
                list.set(index, value::value_str(item, path.item(index))?);
            }
            Ok(())
        }
        ListItems::Bytes => {
            let mut list = data_list::Builder::init_pointer(pointer, count);
            for (index, item) in (0_u32..).zip(elements.iter()) {
                list.set(index, &value::value_bytes(item, path.item(index))?);
            }
            Ok(())
        }
        ListItems::Struct(layout) => {
            let mut list = init_struct_list(pointer, count, layout.shape)?;
            for (index, item) in (0_u32..).zip(elements.iter()) {
                let element = list.reborrow().get(index).0;
                encode_struct(element, layout, item, path.item(index))?;
            }
            Ok(())
        }
    }
}

/// Encodes `elements`, the items of the array at `path`, into `pointer`,
/// each as `convert` reads it.
fn encode_scalar_list<'p, T, E>(
    pointer: PointerBuilder<'_>,
    path: &'p ValuePath<'p>,
    elements: &[Value],
    count: u32,
    convert: impl Fn(&Value, ValuePath<'p>) -> Result<T, E>,
) -> Result<(), ConversionError>
where
    T: PrimitiveElement,
    ConversionError: From<E>,
{
    let mut list = primitive_list::Builder::<T>::init_pointer(pointer, count);
    for (index, item) in (0_u32..).zip(elements.iter()) {
        list.set(index, convert(item, path.item(index))?);
    }
    Ok(())
}

/// Where a value sits in a message: the root, the field `name` of the
/// object at `parent`, or the item `index` of the array at `array`. An
/// encode holds the path of each value on its stack, and an error renders
/// it from the root, as `poses[2].heading`.
#[derive(Clone, Copy)]
enum ValuePath<'a> {
    Root,
    Field { parent: &'a Self, name: &'a str },
    Item { array: &'a Self, index: u32 },
}

impl<'a> ValuePath<'a> {
    /// The path of the field `name` of the object at `self`.
    fn field(&'a self, name: &'a str) -> Self {
        Self::Field { parent: self, name }
    }

    /// The path of the item `index` of the array field at `self`.
    fn item(&'a self, index: u32) -> Self {
        Self::Item { array: self, index }
    }

    /// What an error calls the value at `self`: the message, or the field
    /// by its path.
    fn subject(&self) -> String {
        match self {
            Self::Root => "the message".to_owned(),
            Self::Field { .. } | Self::Item { .. } => format!("`{self}`"),
        }
    }
}

impl fmt::Display for ValuePath<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Root => Ok(()),
            Self::Field { parent, name } => f.write_str(&join_path(&parent.to_string(), name)),
            Self::Item { array, index } => write!(f, "{array}[{index}]"),
        }
    }
}

/// The fields that `value`, the object of `layout` at `path`, gives. A
/// value other than an object is refused, and so is an object with a key
/// that names no field of `layout`; the error lists the fields of `layout`.
fn object_of_layout<'v>(
    layout: &StructLayout,
    value: &'v Value,
    path: ValuePath<'_>,
) -> Result<&'v Map<String, Value>, ConversionError> {
    let object = value.as_object().ok_or_else(|| {
        ConversionError(value::not_an_object(&path.subject(), &field_names(layout)))
    })?;
    if let Some(key) = object
        .keys()
        .find(|key| !layout.fields.iter().any(|field| field.name == **key))
    {
        let field = path.field(key).to_string();
        return Err(ConversionError(value::unknown_field(
            &field,
            &field_names(layout),
        )));
    }
    Ok(object)
}

/// The names of the fields of `layout`, in their declaration order.
fn field_names(layout: &StructLayout) -> Vec<&str> {
    layout
        .fields
        .iter()
        .map(|field| field.name.as_str())
        .collect()
}

/// The words of the framed message `bytes`.
fn message_words(bytes: &[u8]) -> usize {
    bytes.len() / size_of::<capnp::Word>()
}

/// The objects with fields that the lists of a message may still hand to a
/// decode: as many as the message has words. An encoder writes each object
/// with a field in at least one word of its own, so a message of one encoder
/// holds no more. A list whose items take no space claims millions of items
/// in a few bytes, and pointers that share one list multiply its count, and
/// decoding renders each item as an object.
struct ObjectBudget {
    message_words: usize,
    remaining: usize,
}

impl ObjectBudget {
    /// The budget of the framed message `bytes`: one object per word.
    fn of_message(bytes: &[u8]) -> Self {
        let words = message_words(bytes);
        Self {
            message_words: words,
            remaining: words,
        }
    }

    /// Takes the `count` items of the list of `name` from the budget, when
    /// the objects of `layout` have fields. A list of objects with no field
    /// holds only its count, and takes nothing.
    fn take(
        &mut self,
        count: u32,
        layout: &StructLayout,
        name: &str,
    ) -> Result<(), ConversionError> {
        if layout.fields.is_empty() {
            return Ok(());
        }
        let Some(remaining) = self.remaining.checked_sub(count as usize) else {
            return Err(ConversionError(format!(
                "invalid list for field '{name}': with its {count} objects, the lists of the \
                 message hold more objects than its {} words",
                self.message_words
            )));
        };
        self.remaining = remaining;
        Ok(())
    }
}

fn decode_struct(
    reader: StructReader<'_>,
    layout: &StructLayout,
    budget: &mut ObjectBudget,
) -> Result<Value, ConversionError> {
    let mut object = Map::new();
    for field in &layout.fields {
        let value = match &field.kind {
            FieldKind::Data(slot) => decode_data(&reader, *slot)?,
            FieldKind::OptionalScalar { index, wrapper } => {
                let index = *index as usize;
                if reader.is_pointer_field_null(index) {
                    continue;
                }
                decode_data(
                    &reader.get_pointer_field(index).get_struct(None)?,
                    wrapper.value,
                )?
            }
            FieldKind::Pointer {
                index,
                target,
                optional,
            } => {
                let index = *index as usize;
                if *optional && reader.is_pointer_field_null(index) {
                    continue;
                }
                decode_pointer(reader.get_pointer_field(index), target, &field.name, budget)?
            }
        };
        object.insert(field.name.clone(), value);
    }
    Ok(Value::Object(object))
}

fn decode_data(reader: &StructReader<'_>, slot: DataSlot) -> Result<Value, ConversionError> {
    match slot {
        DataSlot::Bit(bit) => Ok(Value::from(reader.get_bool_field(bit as usize))),
        DataSlot::Scalar { offset, scalar } => decode_scalar(reader, offset as usize, scalar),
    }
}

fn decode_scalar(
    reader: &StructReader<'_>,
    offset: usize,
    scalar: Scalar,
) -> Result<Value, ConversionError> {
    let value = match scalar {
        Scalar::U8 => Value::from(reader.get_data_field::<u8>(offset)),
        Scalar::U16 => Value::from(reader.get_data_field::<u16>(offset)),
        Scalar::U32 => Value::from(reader.get_data_field::<u32>(offset)),
        Scalar::U64 => Value::String(reader.get_data_field::<u64>(offset).to_string()),
        Scalar::I8 => Value::from(reader.get_data_field::<i8>(offset)),
        Scalar::I16 => Value::from(reader.get_data_field::<i16>(offset)),
        Scalar::I32 => Value::from(reader.get_data_field::<i32>(offset)),
        Scalar::I64 => Value::String(reader.get_data_field::<i64>(offset).to_string()),
        Scalar::F32 => value::float_to_json(f64::from(reader.get_data_field::<f32>(offset)))?,
        Scalar::F64 => value::float_to_json(reader.get_data_field::<f64>(offset))?,
    };
    Ok(value)
}

fn decode_pointer(
    pointer: PointerReader<'_>,
    target: &PointerTarget,
    name: &str,
    budget: &mut ObjectBudget,
) -> Result<Value, ConversionError> {
    match target {
        PointerTarget::Text => Ok(Value::String(decode_text(pointer.get_text(None)?, name)?)),
        PointerTarget::Bytes { length } => {
            let bytes = pointer.get_data(None)?;
            if let Some(length) = length
                && bytes.len() != *length
            {
                return Err(ConversionError(format!(
                    "invalid fixed bytes length for field '{name}': expected {length}, got {}",
                    bytes.len()
                )));
            }
            Ok(Value::String(value::bytes_to_base64(bytes)))
        }
        PointerTarget::Time(timestamp) => {
            let time = decode_time(pointer, timestamp, name)?;
            Ok(Value::String(value::time_to_rfc3339(time)))
        }
        PointerTarget::Struct(layout) => decode_struct(pointer.get_struct(None)?, layout, budget),
        PointerTarget::List { items, length } => {
            let elements = decode_list(pointer, items, name, budget)?;
            if let Some(length) = length
                && elements.len() != *length
            {
                return Err(ConversionError(format!(
                    "invalid fixed list length for field '{name}': expected {length}, got {}",
                    elements.len()
                )));
            }
            Ok(Value::Array(elements))
        }
    }
}

/// Reads a wire timestamp. Any producer can send one, so a `nsec` of a
/// second or more is refused as malformed: converting it would carry into
/// the seconds, and overflow near the end of the time range.
fn decode_time(
    pointer: PointerReader<'_>,
    timestamp: &TimestampLayout,
    name: &str,
) -> Result<std::time::SystemTime, ConversionError> {
    let reader = pointer.get_struct(None)?;
    let sec = reader.get_data_field::<i64>(timestamp.sec as usize);
    let nsec = reader.get_data_field::<u32>(timestamp.nsec as usize);
    if nsec >= NANOS_PER_SECOND {
        return Err(ConversionError(format!(
            "invalid timestamp for field '{name}': nanoseconds {nsec} are not below one second"
        )));
    }
    Ok(convert_time_from_capnp(CapnpTimestamp { sec, nsec }))
}

fn decode_text(text: text::Reader<'_>, name: &str) -> Result<String, ConversionError> {
    text.to_string()
        .map_err(|error| ConversionError(format!("field '{name}' is not UTF-8: {error}")))
}

fn decode_list(
    pointer: PointerReader<'_>,
    items: &ListItems,
    name: &str,
    budget: &mut ObjectBudget,
) -> Result<Vec<Value>, ConversionError> {
    match items {
        ListItems::Bool => decode_scalar_list::<bool>(pointer, Value::from),
        ListItems::Scalar(Scalar::U8) => decode_scalar_list::<u8>(pointer, Value::from),
        ListItems::Scalar(Scalar::U16) => decode_scalar_list::<u16>(pointer, Value::from),
        ListItems::Scalar(Scalar::U32) => decode_scalar_list::<u32>(pointer, Value::from),
        ListItems::Scalar(Scalar::U64) => {
            decode_scalar_list::<u64>(pointer, |item| Value::String(item.to_string()))
        }
        ListItems::Scalar(Scalar::I8) => decode_scalar_list::<i8>(pointer, Value::from),
        ListItems::Scalar(Scalar::I16) => decode_scalar_list::<i16>(pointer, Value::from),
        ListItems::Scalar(Scalar::I32) => decode_scalar_list::<i32>(pointer, Value::from),
        ListItems::Scalar(Scalar::I64) => {
            decode_scalar_list::<i64>(pointer, |item| Value::String(item.to_string()))
        }
        ListItems::Scalar(Scalar::F32) => {
            let list = primitive_list::Reader::<f32>::get_from_pointer(&pointer, None)?;
            list.iter()
                .map(|item| value::float_to_json(f64::from(item)).map_err(ConversionError))
                .collect()
        }
        ListItems::Scalar(Scalar::F64) => {
            let list = primitive_list::Reader::<f64>::get_from_pointer(&pointer, None)?;
            list.iter()
                .map(|item| value::float_to_json(item).map_err(ConversionError))
                .collect()
        }
        ListItems::Text => {
            let list = text_list::Reader::new(pointer.get_list(ElementSize::Pointer, None)?);
            list.iter()
                .map(|item| Ok(Value::String(decode_text(item?, name)?)))
                .collect()
        }
        ListItems::Bytes => {
            let list = data_list::Reader::new(pointer.get_list(ElementSize::Pointer, None)?);
            list.iter()
                .map(|item| Ok(Value::String(value::bytes_to_base64(item?))))
                .collect()
        }
        ListItems::Struct(layout) => {
            let list = read_struct_list(pointer)?;
            budget.take(list.len(), layout, name)?;
            (0..list.len())
                .map(|index| decode_struct(list.get(index).0, layout, budget))
                .collect()
        }
    }
}

fn decode_scalar_list<T>(
    pointer: PointerReader<'_>,
    render: impl Fn(T) -> Value,
) -> Result<Vec<Value>, ConversionError>
where
    T: PrimitiveElement,
{
    let list = primitive_list::Reader::<T>::get_from_pointer(&pointer, None)?;
    Ok(list.iter().map(render).collect())
}

#[cfg(test)]
mod properties;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn codec(format: &str) -> MessageCodec {
        let format: MessageFormat = serde_json5::from_str(format).expect("valid format");
        MessageCodec::new("codec_test", &format).expect("the format lays out")
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "each test builds the value in the call"
    )]
    fn round_trip(codec: &MessageCodec, value: Value) -> Vec<u8> {
        let bytes = codec.encode(&value).expect("encodes");
        let decoded = codec.decode(&bytes).expect("decodes");
        assert_eq!(decoded, value, "decode(encode(v)) == v");
        let again = codec.encode(&decoded).expect("re-encodes");
        assert_eq!(again, bytes, "encode(decode(bytes)) == bytes");
        bytes
    }

    /// A value of each of the eleven scalar fields `flag`, `tiny`, `small`,
    /// `medium`, `big`, `tiny_signed`, `small_signed`, `medium_signed`,
    /// `big_signed`, `ratio` and `precise`, each integer at an end of its
    /// range, in canonical JSON.
    fn every_scalar_at_its_extreme() -> Value {
        json!({
            "flag": true, "tiny": 255, "small": 65535, "medium": 4_294_967_295_u32,
            "big": "18446744073709551615",
            "tiny_signed": -128, "small_signed": -32768, "medium_signed": -2_147_483_648_i32,
            "big_signed": "-9223372036854775808",
            "ratio": 1.5, "precise": -2.25,
        })
    }

    #[test]
    fn every_scalar_round_trips_with_its_canonical_rendering() {
        let codec = codec(
            r#"{
                flag: "bool", tiny: "u8", small: "u16", medium: "u32", big: "u64",
                tiny_signed: "i8", small_signed: "i16", medium_signed: "i32", big_signed: "i64",
                ratio: "f32", precise: "f64",
            }"#,
        );
        round_trip(&codec, every_scalar_at_its_extreme());
    }

    #[test]
    fn a_scalar_message_has_the_layout_the_compiler_assigned() {
        // Two words of data, no pointers: `a` at byte 0, `b` in the second
        // 32-bit slot of word 0, `c` in word 1, and the bool at bit 8.
        let codec = codec(r#"{ a: "u8", b: "f32", c: "u64", d: "bool" }"#);
        let bytes = codec
            .encode(&json!({ "a": 7, "b": 1.0, "c": "258", "d": true }))
            .expect("encodes");
        let expected: Vec<u8> = [
            // Segment table: the segment count less one, then 3 words.
            &[0, 0, 0, 0, 3, 0, 0, 0][..],
            // Root pointer: struct at offset 0, 2 data words, 0 pointers.
            &[0, 0, 0, 0, 2, 0, 0, 0],
            // Word 0: a=7, bit 8 set (d), f32 1.0 in bytes 4..8.
            &[7, 1, 0, 0, 0, 0, 0x80, 0x3f],
            // Word 1: c = 258 little-endian.
            &[2, 1, 0, 0, 0, 0, 0, 0],
        ]
        .concat();
        assert_eq!(bytes, expected);
    }

    #[test]
    fn pointer_backed_fields_round_trip_and_optional_ones_are_omitted_when_absent() {
        let codec = codec(
            r#"{
                label: "string",
                blob: "bytes",
                stamp: "time",
                note: { $type: "string", $optional: true },
                extra: { $type: "bytes", $optional: true },
                seen: { $type: "time", $optional: true },
            }"#,
        );
        let with_all = json!({
            "label": "camera",
            "blob": "AAH+/w==",
            "stamp": "2023-11-14T22:13:20.123456789Z",
            "note": "",
            "extra": "",
            "seen": "1970-01-01T00:00:00.000000000Z",
        });
        let full = round_trip(&codec, with_all);
        let without = round_trip(
            &codec,
            json!({
                "label": "camera",
                "blob": "AAH+/w==",
                "stamp": "2023-11-14T22:13:20.123456789Z",
            }),
        );
        assert!(
            without.len() < full.len(),
            "absent optionals leave their pointers null and allocate nothing"
        );
        let decoded = codec.decode(&without).expect("decodes");
        assert!(
            decoded.get("note").is_none(),
            "absent stays absent, never null"
        );
    }

    /// An optional field of a nested object or of the object items of an
    /// array is present or absent in each struct on its own, through the
    /// pointer it has in that struct; an absent fixed-length array is never
    /// read for its length.
    #[test]
    fn nested_optional_fields_are_present_or_absent_in_each_struct() {
        let codec = codec(
            r#"{
                pose: {
                    $type: "object",
                    timestamp: { $type: "time", $optional: true },
                    orientation: { $type: "array", $items: "f64", $length: 4, $optional: true },
                },
                samples: {
                    $type: "array",
                    $items: { $type: "object", value: "f64", note: { $type: "string", $optional: true } },
                },
            }"#,
        );
        let present = round_trip(
            &codec,
            json!({
                "pose": {
                    "timestamp": "2026-10-25T10:00:00.000000000Z",
                    "orientation": [0.0, 0.0, 0.0, 1.0],
                },
                "samples": [{ "value": 1.0, "note": "first" }, { "value": 2.0 }],
            }),
        );
        let absent = round_trip(
            &codec,
            json!({
                "pose": {},
                "samples": [{ "value": 1.0 }, { "value": 2.0 }],
            }),
        );
        assert!(
            absent.len() < present.len(),
            "absent nested optionals leave their pointers null and allocate nothing"
        );
    }

    /// An optional scalar of every type, at the root, and optional scalars in
    /// a nested object, in the object items of an array, in an optional
    /// object and in the object items of an array that an optional object
    /// holds, round-trip present, present at zero and absent. A present zero
    /// allocates the wrapper struct that an absent value leaves out, so the
    /// two are different bytes.
    #[test]
    fn optional_scalars_round_trip_present_zero_and_absent_at_every_depth() {
        let scalars = codec(
            r#"{
                flag: { $type: "bool", $optional: true },
                tiny: { $type: "u8", $optional: true },
                small: { $type: "u16", $optional: true },
                medium: { $type: "u32", $optional: true },
                big: { $type: "u64", $optional: true },
                tiny_signed: { $type: "i8", $optional: true },
                small_signed: { $type: "i16", $optional: true },
                medium_signed: { $type: "i32", $optional: true },
                big_signed: { $type: "i64", $optional: true },
                ratio: { $type: "f32", $optional: true },
                precise: { $type: "f64", $optional: true },
                pose: { $type: "object", heading: { $type: "f64", $optional: true } },
                samples: {
                    $type: "array",
                    $items: {
                        $type: "object",
                        retries: { $type: "u32", $optional: true },
                        armed: { $type: "bool", $optional: true },
                    },
                },
                maybe_pose: {
                    $type: "object",
                    $optional: true,
                    heading: { $type: "f64", $optional: true },
                },
                maybe_track: {
                    $type: "object",
                    $optional: true,
                    points: {
                        $type: "array",
                        $items: { $type: "object", attempts: { $type: "u32", $optional: true } },
                    },
                },
            }"#,
        );
        let mut present = every_scalar_at_its_extreme();
        present.as_object_mut().expect("an object").extend(
            json!({
                "pose": { "heading": 0.5 },
                "samples": [{ "retries": 3, "armed": true }, { "retries": 1 }],
                "maybe_pose": { "heading": -0.5 },
                "maybe_track": { "points": [{ "attempts": 2 }] },
            })
            .as_object()
            .expect("an object")
            .clone(),
        );
        let present = round_trip(&scalars, present);
        let zero = round_trip(
            &scalars,
            json!({
                "flag": false, "tiny": 0, "small": 0, "medium": 0, "big": "0",
                "tiny_signed": 0, "small_signed": 0, "medium_signed": 0, "big_signed": "0",
                "ratio": 0.0, "precise": 0.0,
                "pose": { "heading": 0.0 },
                "samples": [{ "retries": 0, "armed": false }, { "retries": 0 }],
                "maybe_pose": { "heading": 0.0 },
                "maybe_track": { "points": [{ "attempts": 0 }] },
            }),
        );
        let absent = round_trip(
            &scalars,
            json!({
                "pose": {},
                "samples": [{}, {}],
                "maybe_pose": {},
                "maybe_track": { "points": [{}] },
            }),
        );
        assert_eq!(present.len(), zero.len(), "a present value has one size");
        assert_ne!(zero, absent, "a present zero is not an absent value");
        assert!(
            absent.len() < zero.len(),
            "an absent optional scalar leaves its pointer null and allocates nothing"
        );

        // A message of one required `f64` is the segment table, the root
        // pointer and the word of the `f64`. An optional `f64` takes the word
        // of its pointer in its place, and the word of its wrapper struct
        // when present.
        let required = codec(r#"{ effort: "f64" }"#);
        let optional = codec(r#"{ effort: { $type: "f64", $optional: true } }"#);
        let effort = json!({ "effort": 0.0 });
        assert_eq!(required.encode(&effort).expect("encodes").len(), 24);
        assert_eq!(optional.encode(&json!({})).expect("encodes").len(), 24);
        assert_eq!(optional.encode(&effort).expect("encodes").len(), 32);
    }

    /// An object field named like the wrapper struct of an optional scalar,
    /// and of another shape, beside an optional scalar of that type, at the
    /// root and in a nested object, round-trips with the optional scalar
    /// present and absent: the struct nested for the object and the wrapper
    /// struct have different names.
    #[test]
    fn an_object_named_like_an_optional_scalar_wrapper_round_trips_beside_it() {
        let codec = codec(
            r#"{
                max_effort: { $type: "f64", $optional: true },
                optional_float64: { $type: "object", gain: "f32" },
                pose: {
                    $type: "object",
                    armed: { $type: "bool", $optional: true },
                    optional_bool: { $type: "object", gain: "f32" },
                },
            }"#,
        );
        round_trip(
            &codec,
            json!({
                "max_effort": 0.0,
                "optional_float64": { "gain": 1.5 },
                "pose": { "armed": false, "optional_bool": { "gain": 2.5 } },
            }),
        );
        round_trip(
            &codec,
            json!({
                "optional_float64": { "gain": 1.5 },
                "pose": { "optional_bool": { "gain": 2.5 } },
            }),
        );
    }

    /// An object field named `timestamp` beside a `time` field, at the root,
    /// in a nested object and in the object items of an array, round-trips:
    /// the struct nested for the object and `Timestamp` have different
    /// names.
    #[test]
    fn an_object_named_timestamp_round_trips_beside_a_time() {
        let codec = codec(
            r#"{
                stamp: "time",
                timestamp: { $type: "object", frame: "string" },
                pose: {
                    $type: "object",
                    taken_at: { $type: "time", $optional: true },
                    timestamp: { $type: "object", frame: "string" },
                },
                samples: {
                    $type: "array",
                    $items: {
                        $type: "object",
                        taken_at: "time",
                        timestamp: { $type: "object", frame: "string" },
                    },
                },
            }"#,
        );
        round_trip(
            &codec,
            json!({
                "stamp": "2026-10-25T10:00:00.000000000Z",
                "timestamp": { "frame": "map" },
                "pose": {
                    "taken_at": "2026-10-25T10:00:01.000000000Z",
                    "timestamp": { "frame": "odom" },
                },
                "samples": [{
                    "taken_at": "2026-10-25T10:00:02.000000000Z",
                    "timestamp": { "frame": "base_link" },
                }],
            }),
        );
    }

    #[test]
    fn nested_objects_lists_and_fixed_arrays_round_trip() {
        let codec = codec(
            r#"{
                checksum: { $type: "array", $items: "u8", $length: 4 },
                gains: { $type: "array", $items: "f32", $length: 3 },
                flags: { $type: "array", $items: "bool" },
                tags: { $type: "array", $items: "string" },
                chunks: { $type: "array", $items: "bytes" },
                counts: { $type: "array", $items: "u64" },
                pose: { $type: "object", x_m: "f64", y_m: "f64" },
                samples: { $type: "array", $items: { $type: "object", offset: "i16", label: "string" } },
                profile: { $type: "object", gamma: "f64", white_balance: { $type: "object", red: "f32", blue: "f32" } },
                empty: { $type: "array", $items: "i32" },
                maybe_pose: { $type: "object", $optional: true, x_m: "f64" },
                maybe_list: { $type: "array", $optional: true, $items: "u16" },
            }"#,
        );
        round_trip(
            &codec,
            json!({
                "checksum": "AQIDBA==",
                "gains": [0.5, 1.0, 1.5],
                "flags": [true, false, true, true, false, false, false, true, true],
                "tags": ["a", "", "ccc"],
                "chunks": ["AQ==", ""],
                "counts": ["0", "18446744073709551615"],
                "pose": { "x_m": 1.25, "y_m": -3.5 },
                "samples": [
                    { "offset": -1, "label": "first" },
                    { "offset": 32767, "label": "" },
                ],
                "profile": { "gamma": 2.2, "white_balance": { "red": 0.75, "blue": 1.25 } },
                "empty": [],
                "maybe_pose": { "x_m": 0.0 },
                "maybe_list": [1, 2, 3],
            }),
        );
        round_trip(
            &codec,
            json!({
                "checksum": "AQIDBA==",
                "gains": [0.5, 1.0, 1.5],
                "flags": [],
                "tags": [],
                "chunks": [],
                "counts": [],
                "pose": { "x_m": 0.0, "y_m": 0.0 },
                "samples": [],
                "profile": { "gamma": 0.0, "white_balance": { "red": 0.0, "blue": 0.0 } },
                "empty": [],
            }),
        );
    }

    #[test]
    fn encoding_refuses_values_outside_the_canonical_mapping() {
        let codec = codec(
            r#"{
                tiny: "u8",
                big: "u64",
                ratio: "f32",
                stamp: "time",
                blob: "bytes",
                checksum: { $type: "array", $items: "u8", $length: 4 },
                gains: { $type: "array", $items: "f32", $length: 3 },
                note: { $type: "string", $optional: true },
                max_effort: { $type: "f64", $optional: true },
            }"#,
        );
        let valid = json!({
            "tiny": 1, "big": "5", "ratio": 1.0, "stamp": "2023-11-14T22:13:20Z",
            "blob": "AQ==", "checksum": "AQIDBA==", "gains": [1.0, 2.0, 3.0],
        });
        codec.encode(&valid).expect("the valid message encodes");

        let refused = |patch: fn(&mut Map<String, Value>), message: &str| {
            let mut value = valid.clone();
            patch(value.as_object_mut().expect("object"));
            let error = codec.encode(&value).expect_err("refused");
            assert_eq!(error.0, message, "for {value}");
        };
        refused(
            |v| {
                v.remove("tiny");
            },
            "`tiny` is missing",
        );
        refused(
            |v| {
                v.insert("tiny".into(), json!(256));
            },
            "`tiny` is not an integer between 0 and 255",
        );
        refused(
            |v| {
                v.insert("big".into(), json!(5));
            },
            "`big` is not a decimal string",
        );
        refused(
            |v| {
                v.insert("big".into(), json!("05"));
            },
            "`big` is not a canonical decimal string",
        );
        refused(
            |v| {
                v.insert("ratio".into(), json!(1e40));
            },
            "`ratio` is outside the range of a 32-bit float",
        );
        let not_a_time = "`stamp` is not an RFC 3339 UTC time: write it as a string such as \
                          \"2026-10-25T10:00:00Z\", with up to nine digits of a second after a `.`";
        refused(
            |v| {
                v.insert("stamp".into(), json!("2023-11-14T22:13:20+00:00"));
            },
            not_a_time,
        );
        refused(
            |v| {
                v.insert("stamp".into(), json!(1_700_000_000));
            },
            not_a_time,
        );
        refused(
            |v| {
                v.insert("blob".into(), json!("not base64!"));
            },
            "`blob` is not valid base64",
        );
        refused(
            |v| {
                v.insert("checksum".into(), json!("AQID"));
            },
            "`checksum` must decode to exactly 4 bytes",
        );
        refused(
            |v| {
                v.insert("gains".into(), json!([1.0, 2.0]));
            },
            "`gains` must have exactly 3 items",
        );
        refused(
            |v| {
                v.insert("note".into(), Value::Null);
            },
            "`note` is null: leave `note` out of the object when it is absent",
        );
        refused(
            |v| {
                v.insert("max_effort".into(), Value::Null);
            },
            "`max_effort` is null: leave `max_effort` out of the object when it is absent",
        );
    }

    #[test]
    fn decoding_refuses_a_fixed_length_mismatch_and_non_utf8_text() {
        let variable = codec(r#"{ pixels: { $type: "array", $items: "u8" }, name: "string" }"#);
        let fixed =
            codec(r#"{ pixels: { $type: "array", $items: "u8", $length: 2 }, name: "string" }"#);
        let bytes = variable
            .encode(&json!({ "pixels": "AQID", "name": "x" }))
            .expect("encodes");
        let error = fixed
            .decode(&bytes)
            .expect_err("three bytes do not fit two");
        assert_eq!(
            error.0,
            "invalid fixed bytes length for field 'pixels': expected 2, got 3"
        );

        // The same layout with `name` declared as bytes writes a raw 0xff
        // followed by the NUL a text carries, which the text reader must
        // refuse as UTF-8.
        let raw = codec(r#"{ pixels: { $type: "array", $items: "u8" }, name: "bytes" }"#);
        let bytes = raw
            .encode(&json!({ "pixels": "AQID", "name": "/wA=" }))
            .expect("encodes");
        let error = variable.decode(&bytes).expect_err("0xff is not UTF-8");
        assert!(error.0.starts_with("field 'name' is not UTF-8"), "{error}");
    }

    #[test]
    fn decoding_refuses_a_timestamp_with_a_second_or_more_of_nanoseconds() {
        // An object of an `i64` and a `u32` lays out like the struct a `time`
        // field points to, so it writes the raw seconds and nanoseconds that
        // a producer puts on the wire, valid or not.
        let raw = codec(r#"{ stamp: { $type: "object", sec: "i64", nsec: "u32" } }"#);
        let time = codec(r#"{ stamp: "time" }"#);
        let valid = raw
            .encode(&json!({ "stamp": { "sec": "5", "nsec": 7 } }))
            .expect("encodes");
        assert_eq!(
            time.decode(&valid).expect("decodes"),
            json!({ "stamp": "1970-01-01T00:00:05.000000007Z" })
        );

        let carried = raw
            .encode(&json!({ "stamp": { "sec": "0", "nsec": 1_000_000_000u32 } }))
            .expect("encodes");
        let error = time
            .decode(&carried)
            .expect_err("a second of nanoseconds is not a timestamp");
        assert_eq!(
            error.0,
            "invalid timestamp for field 'stamp': nanoseconds 1000000000 are not below one second"
        );
    }

    #[test]
    fn a_message_encoded_without_optional_fields_reads_defaults_for_required_ones() {
        // A producer built against a schema that ends earlier (or left a
        // pointer unset) yields the Cap'n Proto defaults, exactly as
        // generated readers do: empty text, empty data, empty list.
        let short = codec(r#"{ count: "u32" }"#);
        let long = codec(
            r#"{ count: "u32", label: "string", tags: { $type: "array", $items: "string" } }"#,
        );
        let bytes = short.encode(&json!({ "count": 3 })).expect("encodes");
        assert_eq!(
            long.decode(&bytes).expect("decodes"),
            json!({ "count": 3, "label": "", "tags": [] })
        );
    }

    /// A message of 3 words (24 bytes) whose root holds one list pointer, to
    /// `count` items that take no space.
    fn list_of_empty_items(count: u32) -> Vec<u8> {
        [
            // Segment table: one segment of 2 words.
            &[0, 0, 0, 0, 2, 0, 0, 0][..],
            // Root pointer: struct at offset 0, 0 data words, 1 pointer.
            &[0, 0, 0, 0, 0, 0, 1, 0],
            // List pointer: offset 0, then items of no size and their count.
            &[1, 0, 0, 0],
            &(count << 3).to_le_bytes(),
        ]
        .concat()
    }

    #[test]
    fn decoding_refuses_a_list_of_objects_longer_than_the_message() {
        let with_fields =
            codec(r#"{ items: { $type: "array", $items: { $type: "object", value: "u8" } } }"#);
        assert_eq!(
            with_fields
                .decode(&list_of_empty_items(3))
                .expect("3 objects fit in 3 words"),
            json!({ "items": [{ "value": 0 }, { "value": 0 }, { "value": 0 }] })
        );
        let error = with_fields
            .decode(&list_of_empty_items(4))
            .expect_err("4 objects do not fit in 3 words");
        assert_eq!(
            error.0,
            "invalid list for field 'items': with its 4 objects, the lists of the message hold \
             more objects than its 3 words"
        );

        let without_fields = codec(r#"{ items: { $type: "array", $items: { $type: "object" } } }"#);
        let decoded = without_fields
            .decode(&list_of_empty_items(1000))
            .expect("a list of objects with no field holds its count");
        assert_eq!(decoded["items"].as_array().map(Vec::len), Some(1000));
    }

    /// One word of a message, from its low and its high 32 bits.
    fn word(low: u32, high: u32) -> [u8; 8] {
        (u64::from(high) << 32 | u64::from(low)).to_le_bytes()
    }

    /// A message whose root holds a list of `outer` objects of one pointer
    /// each, all of which point at one list of `inner` objects of
    /// `inner_words` data words: `4 + outer + inner × inner_words` words in
    /// its one segment.
    fn lists_sharing_one_list(outer: u32, inner: u32, inner_words: u16) -> Vec<u8> {
        let inner_list_words = inner * u32::from(inner_words);
        let segment_words = 4 + outer + inner_list_words;
        [
            // Segment table: one segment.
            word(0, segment_words),
            // Root pointer: a struct at offset 0, of 0 data words and 1 pointer.
            word(0, 1 << 16),
            // The pointer of the root: an inline composite list at offset 0.
            word(1, (outer << 3) | 7),
            // Tag of the outer list: `outer` objects of 1 pointer each.
            word(outer << 2, 1 << 16),
        ]
        .into_iter()
        // The pointer of each outer object, to the inner list after them.
        .chain(
            (0..outer)
                .map(|index| word(((outer - 1 - index) << 2) | 1, (inner_list_words << 3) | 7)),
        )
        // Tag of the inner list, then its objects.
        .chain([word(inner << 2, u32::from(inner_words))])
        .chain((0..inner_list_words).map(|_| word(0, 0)))
        .flatten()
        .collect()
    }

    /// Two objects whose lists both point at one list of `inner` objects
    /// hand the decode `2 + 2 × inner` objects in `7 + inner` words.
    #[test]
    fn decoding_counts_a_shared_list_once_for_each_pointer_to_it() {
        let codec = codec(
            r#"{ outer: { $type: "array", $items: { inner: { $type: "array", $items: { value: "u8" } } } } }"#,
        );
        let decoded = codec
            .decode(&lists_sharing_one_list(2, 5, 1))
            .expect("12 objects fit in 12 words");
        assert_eq!(
            decoded["outer"][1]["inner"].as_array().map(Vec::len),
            Some(5)
        );
        let error = codec
            .decode(&lists_sharing_one_list(2, 6, 1))
            .expect_err("14 objects do not fit in 13 words");
        assert_eq!(
            error.0,
            "invalid list for field 'inner': with its 6 objects, the lists of the message hold \
             more objects than its 13 words"
        );
    }

    /// The most items of no size that the default reader of capnp allows
    /// in a message of 3 words: its traversal limit, less the root pointer
    /// and the root struct.
    #[test]
    fn decoding_refuses_the_most_items_of_no_size_the_default_reader_allows() {
        let default_limit = ReaderOptions::new()
            .traversal_limit_in_words
            .expect("the default reader has a limit");
        let count = u32::try_from(default_limit - 2).expect("the limit fits a list count");
        let without_fields = codec(r#"{ items: { $type: "array", $items: { $type: "object" } } }"#);
        let error = without_fields
            .decode(&list_of_empty_items(count))
            .expect_err("the read limit of a decode refuses the list before any item");
        assert_eq!(error.0, "Read limit exceeded");
    }

    /// The 1,000 objects of a message of 1,005 words (8,040 bytes), each
    /// pointing at one list of 1,005 objects with no field, hand the decode
    /// 1,005,000 items: the object budget takes none of them, and the read
    /// limit refuses them.
    #[test]
    fn decoding_refuses_lists_of_objects_with_no_field_that_share_their_items() {
        let codec = codec(
            r#"{ outer: { $type: "array", $items: { inner: { $type: "array", $items: { $type: "object" } } } } }"#,
        );
        let message = lists_sharing_one_list(1000, 1005, 0);
        assert_eq!(message.len(), 8040);
        let error = codec
            .decode(&message)
            .expect_err("1,005,000 items pass the read limit");
        assert_eq!(error.0, "Read limit exceeded");
    }

    #[test]
    fn decoding_refuses_bytes_that_are_not_a_framed_message() {
        let codec = codec(r#"{ count: "u32" }"#);
        codec.decode(&[1, 2, 3]).unwrap_err();
    }

    /// A format whose optional object `pose` and the object items of its
    /// optional array `poses` hold optional fields alone, and whose items
    /// hold an object of their own.
    const POSES: &str = r#"{
        x: "f64",
        note: { $type: "string", $optional: true },
        pose: { $type: "object", $optional: true, heading: { $type: "f64", $optional: true } },
        poses: {
            $type: "array",
            $optional: true,
            $items: {
                heading: { $type: "f64", $optional: true },
                target: { $type: "object", $optional: true, label: "string" },
            },
        },
    }"#;

    /// The error that encoding `value` with `codec` gives.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "each test builds the value in the call"
    )]
    fn refusal(codec: &MessageCodec, value: Value) -> String {
        codec.encode(&value).expect_err("the value is refused").0
    }

    #[test]
    fn encoding_refuses_a_key_that_names_no_field_at_any_depth() {
        let codec = codec(POSES);
        codec
            .encode(&json!({
                "x": 1.0,
                "note": "valid",
                "pose": { "heading": 0.5 },
                "poses": [{}, { "heading": 1.0, "target": { "label": "cup" } }],
            }))
            .expect("a message of the fields of the format encodes");

        assert_eq!(
            refusal(&codec, json!({ "x": 1.0, "nte": "typo" })),
            "the message has no field `nte`; the fields there: x, note, pose, poses"
        );
        assert_eq!(
            refusal(&codec, json!({ "nte": "typo" })),
            "the message has no field `nte`; the fields there: x, note, pose, poses",
            "an unknown key is named before a missing field"
        );
        assert_eq!(
            refusal(&codec, json!({ "x": 1.0, "pose": { "heding": 0.5 } })),
            "the message has no field `pose.heding`; the fields there: heading"
        );
        assert_eq!(
            refusal(
                &codec,
                json!({ "x": 1.0, "poses": [{}, { "heding": 1.0 }] })
            ),
            "the message has no field `poses[1].heding`; the fields there: heading, target"
        );
        assert_eq!(
            refusal(
                &codec,
                json!({ "x": 1.0, "poses": [{ "target": { "label": "cup", "lable": "cup" } }] })
            ),
            "the message has no field `poses[0].target.lable`; the fields there: label"
        );
    }

    #[test]
    fn encoding_refuses_a_non_object_for_an_object_and_for_its_array_items() {
        let codec = codec(POSES);
        for not_an_object in [json!(5), json!("north"), json!(true), json!([])] {
            assert_eq!(
                refusal(&codec, json!({ "x": 1.0, "pose": not_an_object })),
                "`pose` is not an object; the fields there: heading"
            );
            assert_eq!(
                refusal(&codec, json!({ "x": 1.0, "poses": [{}, not_an_object] })),
                "`poses[1]` is not an object; the fields there: heading, target"
            );
            assert_eq!(
                refusal(&codec, not_an_object),
                "the message is not an object; the fields there: x, note, pose, poses"
            );
        }
        assert_eq!(
            refusal(&codec, json!({ "x": 1.0, "poses": [{}, null] })),
            "`poses[1]` is not an object; the fields there: heading, target"
        );
        assert_eq!(
            refusal(&codec, Value::Null),
            "the message is not an object; the fields there: x, note, pose, poses"
        );
        assert_eq!(
            refusal(&codec, json!({ "x": 1.0, "poses": [{ "target": 5 }] })),
            "`poses[0].target` is not an object; the fields there: label",
            "an object with a required field is named by its own path"
        );
    }

    #[test]
    fn encoding_refuses_a_null_optional_field_by_its_path_at_any_depth() {
        let codec = codec(POSES);
        assert_eq!(
            refusal(&codec, json!({ "x": 1.0, "pose": null })),
            "`pose` is null: leave `pose` out of the object when it is absent"
        );
        assert_eq!(
            refusal(&codec, json!({ "x": 1.0, "pose": { "heading": null } })),
            "`pose.heading` is null: leave `heading` out of the object when it is absent"
        );
        assert_eq!(
            refusal(
                &codec,
                json!({ "x": 1.0, "poses": [{}, { "heading": null }] })
            ),
            "`poses[1].heading` is null: leave `heading` out of the object when it is absent"
        );
        assert_eq!(
            refusal(&codec, json!({ "x": 1.0, "poses": [{ "target": null }] })),
            "`poses[0].target` is null: leave `target` out of the object when it is absent"
        );
    }

    #[test]
    fn an_encode_error_at_depth_names_its_field_by_its_path() {
        let codec = codec(
            r#"{
                arms: {
                    $type: "array",
                    $items: {
                        name: "string",
                        armed: { $type: "bool", $optional: true },
                        gain: { $type: "u16", $optional: true },
                        count: { $type: "u64", $optional: true },
                        offset: { $type: "i64", $optional: true },
                        ratio: { $type: "f32", $optional: true },
                        effort: { $type: "f64", $optional: true },
                        label: { $type: "string", $optional: true },
                        stamp: { $type: "time", $optional: true },
                        blob: { $type: "bytes", $optional: true },
                        checksum: { $type: "array", $items: "u8", $length: 4, $optional: true },
                        gains: { $type: "array", $items: "f32", $length: 3, $optional: true },
                    },
                },
            }"#,
        );
        assert_eq!(
            refusal(&codec, json!({ "arms": [{ "name": "left" }, {}] })),
            "`arms[1].name` is missing"
        );
        for (field, value, problem) in [
            ("armed", json!(1), "is not a boolean"),
            ("gain", json!(-1), "is not an integer between 0 and 65535"),
            ("count", json!(5), "is not a decimal string"),
            ("count", json!("05"), "is not a canonical decimal string"),
            (
                "count",
                json!("18446744073709551616"),
                "is not a decimal string in u64 range",
            ),
            ("offset", json!(5), "is not a decimal string"),
            ("offset", json!("-0"), "is not a canonical decimal string"),
            (
                "offset",
                json!("9223372036854775808"),
                "is not a decimal string in i64 range",
            ),
            (
                "ratio",
                json!(1e40),
                "is outside the range of a 32-bit float",
            ),
            ("effort", json!("high"), "is not a number"),
            ("label", json!(5), "is not a string"),
            (
                "stamp",
                json!(5),
                "is not an RFC 3339 UTC time: write it as a string such as \
                 \"2026-10-25T10:00:00Z\", with up to nine digits of a second after a `.`",
            ),
            ("blob", json!(5), "is not a base64 string"),
            ("blob", json!("not base64!"), "is not valid base64"),
            ("checksum", json!("AQID"), "must decode to exactly 4 bytes"),
            ("gains", json!(5), "is not an array"),
            ("gains", json!([1.0, 2.0]), "must have exactly 3 items"),
        ] {
            let message =
                json!({ "arms": [{ "name": "left" }, { "name": "right", (field): value }] });
            assert_eq!(
                refusal(&codec, message),
                format!("`arms[1].{field}` {problem}")
            );
        }
    }

    #[test]
    fn an_encode_error_names_the_item_of_an_array_by_its_index() {
        let codec = codec(
            r#"{
                arm: {
                    $type: "object",
                    flags: { $type: "array", $items: "bool", $optional: true },
                    gains: { $type: "array", $items: "f32", $optional: true },
                    names: { $type: "array", $items: "string", $optional: true },
                    blobs: { $type: "array", $items: "bytes", $optional: true },
                },
            }"#,
        );
        for (field, items, problem) in [
            ("flags", json!([true, 1]), "is not a boolean"),
            (
                "gains",
                json!([1.0, 1e40]),
                "is outside the range of a 32-bit float",
            ),
            ("names", json!(["left", 5]), "is not a string"),
            ("blobs", json!(["AQ==", 5]), "is not a base64 string"),
        ] {
            assert_eq!(
                refusal(&codec, json!({ "arm": { (field): items } })),
                format!("`arm.{field}[1]` {problem}")
            );
        }
    }

    #[test]
    fn an_object_with_no_field_takes_the_empty_object_alone() {
        let codec = codec(r#"{ marker: { $type: "object" } }"#);
        round_trip(&codec, json!({ "marker": {} }));
        assert_eq!(
            refusal(&codec, json!({ "marker": { "size": 1 } })),
            "the message has no field `marker.size`; the fields there: none, so write `{}`"
        );
        assert_eq!(
            refusal(&codec, json!({ "marker": 5 })),
            "`marker` is not an object; the fields there: none, so write `{}`"
        );

        let no_fields =
            MessageCodec::new("codec_test", &MessageFormat::default()).expect("lays out");
        round_trip(&no_fields, json!({}));
        assert_eq!(
            refusal(&no_fields, json!({ "size": 1 })),
            "the message has no field `size`; the fields there: none, so write `{}`"
        );
    }
}
