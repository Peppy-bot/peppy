//! The wire layout of a message format, as decided by the Cap'n Proto compiler.
//!
//! The schema renderer of [`crate::schema`] fixes field names and ordinals. The
//! compiler then places every field inside its struct, as a data-section
//! offset or a pointer index, and sizes every struct. A [`StructLayout`]
//! records those decisions for one message format, field by field, so a codec
//! that walks it reads and writes exactly the bytes that accessors compiled
//! from the same schema do.
//!
//! Extraction pairs each message-format field with the compiled field of the
//! same ordinal and checks that the compiled name and type are the ones the
//! renderer maps that field to. A mismatch is reported rather than laid out:
//! the layout is only ever a faithful view of the compiler's output.

use crate::schema::{
    MessageSchema, Result, SchemaError, SchemaNodes, capnp_field_name, capnp_type_name, join_path,
    optional_scalar_struct_name,
};
use capnp::schema_capnp::{field, node, type_};
use config::node::{ArraySchema, MessageFormat, PrimitiveSchema, SchemaType, TypeToken};
use indexmap::IndexMap;

/// A struct's section sizes: the number of 64-bit words in its data section
/// and the number of pointers that follow them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StructShape {
    pub data_words: u16,
    pub pointer_count: u16,
}

/// A fixed-width value stored in a struct's data section. A `bool` is not
/// one: it is a bit, placed by [`DataSlot::Bit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scalar {
    U8,
    U16,
    U32,
    U64,
    I8,
    I16,
    I32,
    I64,
    F32,
    F64,
}

impl Scalar {
    /// The scalar a token encodes as in a data slot, or `None` for `bool` (a
    /// bit) and the pointer-backed tokens (`string`, `bytes`, `time`).
    pub fn from_token(token: &TypeToken) -> Option<Self> {
        match token {
            TypeToken::U8 => Some(Self::U8),
            TypeToken::U16 => Some(Self::U16),
            TypeToken::U32 => Some(Self::U32),
            TypeToken::U64 => Some(Self::U64),
            TypeToken::I8 => Some(Self::I8),
            TypeToken::I16 => Some(Self::I16),
            TypeToken::I32 => Some(Self::I32),
            TypeToken::I64 => Some(Self::I64),
            TypeToken::F32 => Some(Self::F32),
            TypeToken::F64 => Some(Self::F64),
            TypeToken::Bool | TypeToken::String | TypeToken::Bytes | TypeToken::Time => None,
        }
    }
}

/// The `Timestamp` struct a `time` field points to: `sec` is an `Int64` and
/// `nsec` a `UInt32`, each at its compiled data offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimestampLayout {
    pub shape: StructShape,
    pub sec: u32,
    pub nsec: u32,
}

/// The wrapper struct an `$optional` scalar points to (`OptionalFloat64`,
/// ...): its shape and where its one field, `value`, sits in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptionalScalarLayout {
    pub shape: StructShape,
    pub value: DataSlot,
}

/// What the elements of a list are.
#[derive(Debug, Clone, PartialEq)]
pub enum ListItems {
    Bool,
    Scalar(Scalar),
    Text,
    Bytes,
    Struct(StructLayout),
}

/// Where a scalar lives in the data section of its struct: a `bool` is a
/// bit, another scalar a slot of its own width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataSlot {
    /// A `bool`, at this bit offset into the data section.
    Bit(u32),
    /// A fixed-width scalar at this offset into the data section, counted
    /// in units of the scalar's own width.
    Scalar { offset: u32, scalar: Scalar },
}

/// Where a field lives inside its struct and what it holds there. The
/// compiler places a field by its type, so the two are one fact: a required
/// scalar is in the data section, everything else a pointer.
#[derive(Debug, Clone, PartialEq)]
pub enum FieldKind {
    /// A required scalar, in the data section.
    Data(DataSlot),
    /// A pointer at this index into the pointer section, to `target`.
    Pointer { index: u16, target: PointerTarget },
}

/// What a pointer field points to.
#[derive(Debug, Clone, PartialEq)]
pub enum PointerTarget {
    Text,
    /// `bytes`, or an array of `u8`: both are one `Data` blob. A fixed array
    /// pins the byte count.
    Bytes {
        length: Option<usize>,
    },
    Time(TimestampLayout),
    /// An `$optional` scalar, held in its wrapper struct: the pointer is
    /// null when the value is absent, so a present zero is present.
    OptionalScalar(OptionalScalarLayout),
    Struct(StructLayout),
    /// A `List`. A fixed array pins the element count; the wire carries no
    /// length of its own.
    List {
        items: ListItems,
        length: Option<usize>,
    },
}

/// One field of a struct: its message-format name, whether the format marks
/// it `$optional`, and where it lives with what it holds.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldLayout {
    pub name: String,
    pub optional: bool,
    pub kind: FieldKind,
}

/// A struct and its fields, in message-format declaration order.
#[derive(Debug, Clone, PartialEq)]
pub struct StructLayout {
    pub shape: StructShape,
    pub fields: Vec<FieldLayout>,
}

impl StructLayout {
    /// Lays `format` out on the wire: renders its schema as code generation
    /// does, compiles it and reads back where the compiler placed each
    /// field. `schema_name` seeds the file id of the schema.
    pub fn of(schema_name: &str, format: &MessageFormat) -> Result<Self> {
        let compiled = MessageSchema::render(schema_name, format)?.compile()?;
        let nodes = SchemaNodes::from_request(compiled.request()?)?;
        let root = nodes.struct_node(nodes.root_message_id()?)?;
        layout_struct(&nodes, root, &format.0, "")
    }
}

fn layout_struct(
    nodes: &SchemaNodes<'_>,
    compiled: node::struct_::Reader<'_>,
    fields: &IndexMap<String, SchemaType>,
    path: &str,
) -> Result<StructLayout> {
    let shape = StructShape {
        data_words: compiled.get_data_word_count(),
        pointer_count: compiled.get_pointer_count(),
    };
    let compiled_fields = compiled.get_fields()?;
    if compiled_fields.len() as usize != fields.len() {
        return Err(SchemaError::Layout(format!(
            "compiled struct `{path}` has {} fields, the message format declares {}",
            compiled_fields.len(),
            fields.len()
        )));
    }

    let mut laid_out = Vec::with_capacity(fields.len());
    for (index, (name, schema)) in (0_u32..).zip(fields.iter()) {
        let field_path = join_path(path, name);
        let compiled_field = compiled_fields.get(index);
        let compiled_name = compiled_field
            .get_name()?
            .to_str()
            .map_err(|err| SchemaError::Layout(err.to_string()))?;
        let expected_name = capnp_field_name(name);
        if compiled_name != expected_name {
            return Err(SchemaError::Layout(format!(
                "compiled field {index} of `{path}` is named `{compiled_name}`, expected `{expected_name}` for `{field_path}`"
            )));
        }
        let slot = match compiled_field.which().map_err(not_in_schema)? {
            field::Slot(slot) => slot,
            field::Group(_) => {
                return Err(SchemaError::Layout(format!(
                    "group fields are not supported for field `{field_path}`"
                )));
            }
        };
        let kind = layout_field(
            nodes,
            &field_path,
            schema,
            slot.get_offset(),
            slot.get_type()?,
        )?;
        laid_out.push(FieldLayout {
            name: name.clone(),
            optional: schema.is_optional(),
            kind,
        });
    }

    Ok(StructLayout {
        shape,
        fields: laid_out,
    })
}

fn layout_field(
    nodes: &SchemaNodes<'_>,
    path: &str,
    schema: &SchemaType,
    offset: u32,
    compiled: type_::Reader<'_>,
) -> Result<FieldKind> {
    if let Some(scalar) = schema.optional_scalar() {
        let wrapper = layout_optional_scalar(nodes, path, scalar, compiled)?;
        return pointer_field(path, offset, PointerTarget::OptionalScalar(wrapper));
    }
    match schema {
        SchemaType::Type(token) | SchemaType::Primitive(PrimitiveSchema { kind: token, .. }) => {
            layout_token(nodes, path, token, offset, compiled)
        }
        SchemaType::Array(array) => layout_array(nodes, path, array, offset, compiled),
        SchemaType::Object(object) => {
            let nested = expect_struct(nodes, path, "a nested object", compiled)?;
            let layout = layout_struct(nodes, nested, &object.fields, path)?;
            pointer_field(path, offset, PointerTarget::Struct(layout))
        }
    }
}

fn layout_token(
    nodes: &SchemaNodes<'_>,
    path: &str,
    token: &TypeToken,
    offset: u32,
    compiled: type_::Reader<'_>,
) -> Result<FieldKind> {
    if *token == TypeToken::Time {
        let timestamp = layout_timestamp(nodes, path, compiled)?;
        return pointer_field(path, offset, PointerTarget::Time(timestamp));
    }
    expect_type(path, capnp_type_name(token), compiled)?;
    match token {
        TypeToken::String => pointer_field(path, offset, PointerTarget::Text),
        TypeToken::Bytes => pointer_field(path, offset, PointerTarget::Bytes { length: None }),
        scalar => Ok(FieldKind::Data(data_slot(path, scalar, offset)?)),
    }
}

/// The data slot of the scalar `token` at the compiled `offset`.
fn data_slot(path: &str, token: &TypeToken, offset: u32) -> Result<DataSlot> {
    if *token == TypeToken::Bool {
        return Ok(DataSlot::Bit(offset));
    }
    let scalar = Scalar::from_token(token).ok_or_else(|| {
        SchemaError::Layout(format!("field `{path}` is not a fixed-width scalar"))
    })?;
    Ok(DataSlot::Scalar { offset, scalar })
}

/// The wrapper struct that the `$optional` scalar `token` at `path` points
/// to, checked to hold one field, `value`, of the type of `token`.
fn layout_optional_scalar(
    nodes: &SchemaNodes<'_>,
    path: &str,
    token: &TypeToken,
    compiled: type_::Reader<'_>,
) -> Result<OptionalScalarLayout> {
    let wrapper_name = optional_scalar_struct_name(capnp_type_name(token));
    let wrapper = expect_struct(nodes, path, "an optional scalar", compiled)?;
    let shape = StructShape {
        data_words: wrapper.get_data_word_count(),
        pointer_count: wrapper.get_pointer_count(),
    };
    let fields = wrapper.get_fields()?;
    if fields.len() != 1 {
        return Err(SchemaError::Layout(format!(
            "{wrapper_name} behind `{path}` carries {} fields, expected one, `value`",
            fields.len()
        )));
    }
    let value = fields.get(0);
    let name = value
        .get_name()?
        .to_str()
        .map_err(|err| SchemaError::Layout(err.to_string()))?;
    if name != "value" {
        return Err(SchemaError::Layout(format!(
            "{wrapper_name} behind `{path}` carries a field `{name}`, expected `value`"
        )));
    }
    let field::Slot(slot) = value.which().map_err(not_in_schema)? else {
        return Err(SchemaError::Layout(format!(
            "{wrapper_name} field `value` behind `{path}` is a group"
        )));
    };
    let value_path = format!("{path}.value");
    expect_type(&value_path, capnp_type_name(token), slot.get_type()?)?;
    Ok(OptionalScalarLayout {
        shape,
        value: data_slot(&value_path, token, slot.get_offset())?,
    })
}

fn layout_array(
    nodes: &SchemaNodes<'_>,
    path: &str,
    array: &ArraySchema,
    offset: u32,
    compiled: type_::Reader<'_>,
) -> Result<FieldKind> {
    if matches!(array.items.as_ref().as_type_token(), Some(TypeToken::U8)) {
        expect_type(path, "Data", compiled)?;
        return pointer_field(
            path,
            offset,
            PointerTarget::Bytes {
                length: array.length,
            },
        );
    }

    let element = match compiled.which().map_err(not_in_schema)? {
        type_::List(list) => list.get_element_type()?,
        other => {
            return Err(SchemaError::Layout(format!(
                "field `{path}` compiled as {} but the message format declares an array",
                type_name(&other)
            )));
        }
    };
    let item_path = format!("{path}[]");
    let items = match array.items.as_ref() {
        SchemaType::Object(object) => {
            let nested = expect_struct(nodes, &item_path, "array items", element)?;
            ListItems::Struct(layout_struct(nodes, nested, &object.fields, &item_path)?)
        }
        SchemaType::Array(_) => {
            return Err(SchemaError::Layout(format!(
                "nested arrays are not supported for field `{path}`"
            )));
        }
        items => {
            let token = items
                .as_type_token()
                .expect("a non-array, non-object schema carries a type token");
            expect_type(&item_path, capnp_type_name(token), element)?;
            match token {
                TypeToken::Bool => ListItems::Bool,
                TypeToken::String => ListItems::Text,
                TypeToken::Bytes => ListItems::Bytes,
                TypeToken::Time => {
                    return Err(SchemaError::Layout(format!(
                        "time arrays are not supported for field `{path}`"
                    )));
                }
                scalar => ListItems::Scalar(Scalar::from_token(scalar).expect(
                    "every token other than bool, string, bytes and time is a data scalar",
                )),
            }
        }
    };
    pointer_field(
        path,
        offset,
        PointerTarget::List {
            items,
            length: array.length,
        },
    )
}

fn layout_timestamp(
    nodes: &SchemaNodes<'_>,
    path: &str,
    compiled: type_::Reader<'_>,
) -> Result<TimestampLayout> {
    let timestamp = expect_struct(nodes, path, "a time", compiled)?;
    let shape = StructShape {
        data_words: timestamp.get_data_word_count(),
        pointer_count: timestamp.get_pointer_count(),
    };
    let mut sec = None;
    let mut nsec = None;
    for field in timestamp.get_fields()? {
        let name = field
            .get_name()?
            .to_str()
            .map_err(|err| SchemaError::Layout(err.to_string()))?;
        let field::Slot(slot) = field.which().map_err(not_in_schema)? else {
            return Err(SchemaError::Layout(format!(
                "Timestamp field `{name}` behind `{path}` is a group"
            )));
        };
        let field_path = format!("{path}.{name}");
        match name {
            "sec" => {
                expect_type(&field_path, "Int64", slot.get_type()?)?;
                sec = Some(slot.get_offset());
            }
            "nsec" => {
                expect_type(&field_path, "UInt32", slot.get_type()?)?;
                nsec = Some(slot.get_offset());
            }
            other => {
                return Err(SchemaError::Layout(format!(
                    "Timestamp behind `{path}` carries an unexpected field `{other}`"
                )));
            }
        }
    }
    match (sec, nsec) {
        (Some(sec), Some(nsec)) => Ok(TimestampLayout { shape, sec, nsec }),
        _ => Err(SchemaError::Layout(format!(
            "Timestamp behind `{path}` is missing its sec or nsec field"
        ))),
    }
}

fn expect_struct<'a>(
    nodes: &SchemaNodes<'a>,
    path: &str,
    what: &str,
    compiled: type_::Reader<'_>,
) -> Result<node::struct_::Reader<'a>> {
    match compiled.which().map_err(not_in_schema)? {
        type_::Struct(struct_type) => nodes.struct_node(struct_type.get_type_id()),
        other => Err(SchemaError::Layout(format!(
            "field `{path}` compiled as {} but the message format declares {what}",
            type_name(&other)
        ))),
    }
}

fn expect_type(path: &str, expected: &str, compiled: type_::Reader<'_>) -> Result<()> {
    let actual = type_name(&compiled.which().map_err(not_in_schema)?);
    if actual == expected {
        return Ok(());
    }
    Err(SchemaError::Layout(format!(
        "field `{path}` compiled as {actual} but the message format maps it to {expected}"
    )))
}

/// A pointer field at the compiled `offset`, which for a pointer is its
/// index into the pointer section.
fn pointer_field(path: &str, offset: u32, target: PointerTarget) -> Result<FieldKind> {
    let index = u16::try_from(offset).map_err(|_| {
        SchemaError::Layout(format!("pointer index {offset} of `{path}` exceeds u16"))
    })?;
    Ok(FieldKind::Pointer { index, target })
}

/// The schema spelling of a compiled type, matching [`capnp_type_name`] for
/// every type a message format produces other than the `Timestamp` struct,
/// which is checked structurally by [`layout_timestamp`].
fn type_name(compiled: &type_::WhichReader<'_>) -> &'static str {
    match compiled {
        type_::Void(()) => "Void",
        type_::Bool(()) => "Bool",
        type_::Int8(()) => "Int8",
        type_::Int16(()) => "Int16",
        type_::Int32(()) => "Int32",
        type_::Int64(()) => "Int64",
        type_::Uint8(()) => "UInt8",
        type_::Uint16(()) => "UInt16",
        type_::Uint32(()) => "UInt32",
        type_::Uint64(()) => "UInt64",
        type_::Float32(()) => "Float32",
        type_::Float64(()) => "Float64",
        type_::Text(()) => "Text",
        type_::Data(()) => "Data",
        type_::List(_) => "List",
        type_::Enum(_) => "Enum",
        type_::Struct(_) => "Struct",
        type_::Interface(_) => "Interface",
        type_::AnyPointer(_) => "AnyPointer",
    }
}

fn not_in_schema(err: capnp::NotInSchema) -> SchemaError {
    SchemaError::Layout(format!(
        "capnp request carries a value outside its schema: {err}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout_of(format: &str) -> StructLayout {
        let format: MessageFormat = serde_json5::from_str(format).expect("valid format");
        StructLayout::of("layout_test", &format).expect("the compiler lays the format out")
    }

    fn data(offset: u32, scalar: Scalar) -> FieldKind {
        FieldKind::Data(DataSlot::Scalar { offset, scalar })
    }

    fn pointer(index: u16, target: PointerTarget) -> FieldKind {
        FieldKind::Pointer { index, target }
    }

    fn field<'a>(layout: &'a StructLayout, name: &str) -> &'a FieldLayout {
        layout
            .fields
            .iter()
            .find(|field| field.name == name)
            .unwrap_or_else(|| panic!("field `{name}` is laid out"))
    }

    #[test]
    fn scalars_are_packed_by_the_compiler_and_pointers_are_indexed_in_order() {
        let layout = layout_of(
            r#"{
                battery: "u8",
                temperature_c: "f32",
                frames_captured: "u64",
                recording: "bool",
                note: { $type: "string", $optional: true },
                calibrated_at: "time",
                checksum: { $type: "array", $items: "u8", $length: 4 },
                gains: { $type: "array", $items: "f32", $length: 3 },
                tags: { $type: "array", $items: "string" },
                pose: { $type: "object", x_m: "f64", y_m: "f64" },
                samples: { $type: "array", $items: { $type: "object", offset: "i16", value: "f64" } },
            }"#,
        );

        assert_eq!(
            layout.shape,
            StructShape {
                data_words: 2,
                pointer_count: 7
            }
        );
        assert_eq!(layout.fields.len(), 11, "one entry per declared field");
        assert_eq!(
            layout
                .fields
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            [
                "battery",
                "temperature_c",
                "frames_captured",
                "recording",
                "note",
                "calibrated_at",
                "checksum",
                "gains",
                "tags",
                "pose",
                "samples"
            ],
            "fields keep declaration order"
        );

        // The compiler packs scalars by width: the u8 takes byte 0, the f32
        // the second 32-bit slot of word 0, the u64 word 1, the bool bit 8.
        assert_eq!(field(&layout, "battery").kind, data(0, Scalar::U8));
        assert_eq!(field(&layout, "temperature_c").kind, data(1, Scalar::F32));
        assert_eq!(field(&layout, "frames_captured").kind, data(1, Scalar::U64));
        assert_eq!(
            field(&layout, "recording").kind,
            FieldKind::Data(DataSlot::Bit(8))
        );

        let note = field(&layout, "note");
        assert!(note.optional);
        assert_eq!(note.kind, pointer(0, PointerTarget::Text));

        assert_eq!(
            field(&layout, "calibrated_at").kind,
            pointer(
                1,
                PointerTarget::Time(TimestampLayout {
                    shape: StructShape {
                        data_words: 2,
                        pointer_count: 0
                    },
                    sec: 0,
                    nsec: 2,
                })
            )
        );

        assert_eq!(
            field(&layout, "checksum").kind,
            pointer(2, PointerTarget::Bytes { length: Some(4) })
        );
        assert_eq!(
            field(&layout, "gains").kind,
            pointer(
                3,
                PointerTarget::List {
                    items: ListItems::Scalar(Scalar::F32),
                    length: Some(3)
                }
            )
        );
        assert_eq!(
            field(&layout, "tags").kind,
            pointer(
                4,
                PointerTarget::List {
                    items: ListItems::Text,
                    length: None
                }
            )
        );

        let FieldKind::Pointer {
            index: 5,
            target: PointerTarget::Struct(pose),
        } = &field(&layout, "pose").kind
        else {
            panic!("pose is a nested struct behind pointer 5");
        };
        assert_eq!(
            pose.shape,
            StructShape {
                data_words: 2,
                pointer_count: 0
            }
        );
        assert_eq!(pose.fields[0].kind, data(0, Scalar::F64));
        assert_eq!(pose.fields[1].kind, data(1, Scalar::F64));

        let FieldKind::Pointer {
            index: 6,
            target:
                PointerTarget::List {
                    items: ListItems::Struct(sample),
                    length: None,
                },
        } = &field(&layout, "samples").kind
        else {
            panic!("samples is a list of structs behind pointer 6");
        };
        assert_eq!(
            sample.shape,
            StructShape {
                data_words: 2,
                pointer_count: 0
            }
        );
        assert_eq!(sample.fields[0].kind, data(0, Scalar::I16));
        assert_eq!(sample.fields[1].kind, data(1, Scalar::F64));
    }

    #[test]
    fn a_u8_array_and_bytes_share_one_data_kind() {
        let layout = layout_of(
            r#"{ blob: "bytes", frame: { $type: "array", $items: "u8" }, pixels: { $type: "array", $items: "u8", $length: 3 } }"#,
        );
        assert_eq!(
            field(&layout, "blob").kind,
            pointer(0, PointerTarget::Bytes { length: None })
        );
        assert_eq!(
            field(&layout, "frame").kind,
            pointer(1, PointerTarget::Bytes { length: None })
        );
        assert_eq!(
            field(&layout, "pixels").kind,
            pointer(2, PointerTarget::Bytes { length: Some(3) })
        );
        assert_eq!(
            layout.shape,
            StructShape {
                data_words: 0,
                pointer_count: 3
            }
        );
    }

    /// An `$optional` scalar is a pointer to its wrapper struct, at any
    /// depth, with the value in the wrapper's data section: a bit for a
    /// `bool`, a slot of its own width for another scalar. A required scalar
    /// beside it stays in the data section of its own struct.
    #[test]
    fn an_optional_scalar_is_a_pointer_to_its_wrapper_struct() {
        let layout = layout_of(
            r#"{
                max_effort: { $type: "f64", $optional: true },
                speed: "f32",
                pose: { $type: "object", armed: { $type: "bool", $optional: true } },
                samples: {
                    $type: "array",
                    $items: { $type: "object", retries: { $type: "u32", $optional: true } },
                },
            }"#,
        );
        let wrapper = |value: DataSlot| {
            PointerTarget::OptionalScalar(OptionalScalarLayout {
                shape: StructShape {
                    data_words: 1,
                    pointer_count: 0,
                },
                value,
            })
        };

        let max_effort = field(&layout, "max_effort");
        assert!(max_effort.optional);
        assert_eq!(
            max_effort.kind,
            pointer(
                0,
                wrapper(DataSlot::Scalar {
                    offset: 0,
                    scalar: Scalar::F64
                })
            )
        );
        assert_eq!(field(&layout, "speed").kind, data(0, Scalar::F32));
        assert_eq!(
            layout.shape,
            StructShape {
                data_words: 1,
                pointer_count: 3
            }
        );

        let FieldKind::Pointer {
            target: PointerTarget::Struct(pose),
            ..
        } = &field(&layout, "pose").kind
        else {
            panic!("pose is a struct");
        };
        assert_eq!(
            field(pose, "armed").kind,
            pointer(0, wrapper(DataSlot::Bit(0)))
        );

        let FieldKind::Pointer {
            target:
                PointerTarget::List {
                    items: ListItems::Struct(sample),
                    ..
                },
            ..
        } = &field(&layout, "samples").kind
        else {
            panic!("samples is a list of structs");
        };
        assert_eq!(
            field(sample, "retries").kind,
            pointer(
                0,
                wrapper(DataSlot::Scalar {
                    offset: 0,
                    scalar: Scalar::U32
                })
            )
        );
    }

    #[test]
    fn nested_struct_names_do_not_leak_into_the_layout() {
        let layout = layout_of(
            r#"{ profile: { $type: "object", gamma: "f64", white_balance: { $type: "object", red: "f32", blue: "f32" } } }"#,
        );
        let FieldKind::Pointer {
            target: PointerTarget::Struct(profile),
            ..
        } = &field(&layout, "profile").kind
        else {
            panic!("profile is a struct");
        };
        let FieldKind::Pointer {
            target: PointerTarget::Struct(white_balance),
            ..
        } = &field(profile, "white_balance").kind
        else {
            panic!("white_balance is a struct");
        };
        assert_eq!(white_balance.fields[0].name, "red");
        assert_eq!(white_balance.fields[0].kind, data(0, Scalar::F32));
        assert_eq!(white_balance.fields[1].kind, data(1, Scalar::F32));
        assert_eq!(
            white_balance.shape,
            StructShape {
                data_words: 1,
                pointer_count: 0
            }
        );
    }
}
