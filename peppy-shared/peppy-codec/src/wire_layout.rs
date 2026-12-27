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
    MessageSchema, OPTIONAL_SCALAR_VALUE_FIELD, Result, SchemaError, SchemaNodes, capnp_field_name,
    capnp_type_name, join_path, optional_scalar_struct_name,
};
use capnp::schema_capnp::{field, node, type_};
use config::node::{ArraySchema, MessageFormat, PrimitiveSchema, SchemaType, TypeToken};
use indexmap::IndexMap;

/// The words of a pointer.
pub const POINTER_WORDS: usize = 1;

/// The words before the items of a list of structs, which hold their count
/// and their shape.
pub const STRUCT_LIST_TAG_WORDS: usize = 1;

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

    /// The width of the scalar on the wire.
    pub const fn bits(self) -> usize {
        match self {
            Self::U8 | Self::I8 => 8,
            Self::U16 | Self::I16 => 16,
            Self::U32 | Self::I32 | Self::F32 => 32,
            Self::U64 | Self::I64 | Self::F64 => 64,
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
/// ...): its shape and where its one field,
/// [`OPTIONAL_SCALAR_VALUE_FIELD`], sits in it.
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
/// scalar is in the data section, an optional scalar a pointer to its
/// wrapper struct, everything else a pointer. Only a pointer can be absent,
/// so only a pointer field carries `$optional`.
#[derive(Debug, Clone, PartialEq)]
pub enum FieldKind {
    /// A required scalar, in the data section.
    Data(DataSlot),
    /// An `$optional` scalar, behind the pointer at this index into the
    /// pointer section, in its wrapper struct: the pointer is null when the
    /// value is absent, so a present zero and an absent value are different
    /// bytes.
    OptionalScalar {
        index: u16,
        wrapper: OptionalScalarLayout,
    },
    /// A pointer at this index into the pointer section, to `target`. An
    /// `optional` pointer is null when the field is absent.
    Pointer {
        index: u16,
        target: PointerTarget,
        optional: bool,
    },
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
    Struct(StructLayout),
    /// A `List`. A fixed array pins the element count; the wire carries no
    /// length of its own.
    List {
        items: ListItems,
        length: Option<usize>,
    },
}

/// One field of a struct: its message-format name, and where it lives with
/// what it holds.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldLayout {
    pub name: String,
    pub kind: FieldKind,
}

impl FieldLayout {
    pub(crate) fn is_optional(&self) -> bool {
        matches!(
            self.kind,
            FieldKind::OptionalScalar { .. } | FieldKind::Pointer { optional: true, .. }
        )
    }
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
        let compiled_name = field_name(compiled_field)?;
        let expected_name = capnp_field_name(name);
        if compiled_name != expected_name {
            return Err(SchemaError::Layout(format!(
                "compiled field {index} of `{path}` is named `{compiled_name}`, expected `{expected_name}` for `{field_path}`"
            )));
        }
        let slot = slot_of(compiled_field, &field_path)?;
        let kind = layout_field(
            nodes,
            &field_path,
            schema,
            slot.get_offset(),
            slot.get_type()?,
        )?;
        laid_out.push(FieldLayout {
            name: name.clone(),
            kind,
        });
    }

    Ok(StructLayout {
        shape: struct_shape(compiled),
        fields: laid_out,
    })
}

/// The kind of the field at `path`: a required scalar in the data section
/// at the compiled `offset`, or a pointer at that index, `$optional` as
/// `schema` is.
fn layout_field(
    nodes: &SchemaNodes<'_>,
    path: &str,
    schema: &SchemaType,
    offset: u32,
    compiled: type_::Reader<'_>,
) -> Result<FieldKind> {
    if let Some(token) = schema
        .as_type_token()
        .filter(|token| token.is_scalar() && !schema.is_optional())
    {
        expect_type(path, capnp_type_name(token), compiled)?;
        return Ok(FieldKind::Data(data_slot(path, token, offset)?));
    }
    let index = u16::try_from(offset).map_err(|_| {
        SchemaError::Layout(format!("pointer index {offset} of `{path}` exceeds u16"))
    })?;
    let target = match schema {
        SchemaType::Type(token) | SchemaType::Primitive(PrimitiveSchema { kind: token, .. }) => {
            match token {
                TypeToken::Time => PointerTarget::Time(layout_timestamp(nodes, path, compiled)?),
                TypeToken::String => {
                    expect_type(path, capnp_type_name(token), compiled)?;
                    PointerTarget::Text
                }
                TypeToken::Bytes => {
                    expect_type(path, capnp_type_name(token), compiled)?;
                    PointerTarget::Bytes { length: None }
                }
                // The required scalars are laid out above, so this scalar is
                // optional.
                scalar => {
                    return Ok(FieldKind::OptionalScalar {
                        index,
                        wrapper: layout_optional_scalar(nodes, path, scalar, compiled)?,
                    });
                }
            }
        }
        SchemaType::Array(array) => layout_array(nodes, path, array, compiled)?,
        SchemaType::Object(object) => {
            let nested = expect_struct(nodes, path, "a nested object", compiled)?;
            PointerTarget::Struct(layout_struct(nodes, nested, &object.fields, path)?)
        }
    };
    Ok(FieldKind::Pointer {
        index,
        target,
        optional: schema.is_optional(),
    })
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
/// to, checked to hold one field, [`OPTIONAL_SCALAR_VALUE_FIELD`], of the
/// type of `token`.
fn layout_optional_scalar(
    nodes: &SchemaNodes<'_>,
    path: &str,
    token: &TypeToken,
    compiled: type_::Reader<'_>,
) -> Result<OptionalScalarLayout> {
    let wrapper_name = optional_scalar_struct_name(capnp_type_name(token));
    let wrapper = expect_struct(nodes, path, "an optional scalar", compiled)?;
    let fields = wrapper.get_fields()?;
    if fields.len() != 1 {
        return Err(SchemaError::Layout(format!(
            "{wrapper_name} behind `{path}` carries {} fields, expected one, \
             `{OPTIONAL_SCALAR_VALUE_FIELD}`",
            fields.len()
        )));
    }
    let value = fields.get(0);
    let name = field_name(value)?;
    if name != OPTIONAL_SCALAR_VALUE_FIELD {
        return Err(SchemaError::Layout(format!(
            "{wrapper_name} behind `{path}` carries a field `{name}`, expected \
             `{OPTIONAL_SCALAR_VALUE_FIELD}`"
        )));
    }
    let value_path = join_path(path, OPTIONAL_SCALAR_VALUE_FIELD);
    let slot = slot_of(value, &value_path)?;
    expect_type(&value_path, capnp_type_name(token), slot.get_type()?)?;
    Ok(OptionalScalarLayout {
        shape: struct_shape(wrapper),
        value: data_slot(&value_path, token, slot.get_offset())?,
    })
}

fn layout_array(
    nodes: &SchemaNodes<'_>,
    path: &str,
    array: &ArraySchema,
    compiled: type_::Reader<'_>,
) -> Result<PointerTarget> {
    if matches!(array.items.as_ref().as_type_token(), Some(TypeToken::U8)) {
        expect_type(path, "Data", compiled)?;
        return Ok(PointerTarget::Bytes {
            length: array.length,
        });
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
    Ok(PointerTarget::List {
        items,
        length: array.length,
    })
}

fn layout_timestamp(
    nodes: &SchemaNodes<'_>,
    path: &str,
    compiled: type_::Reader<'_>,
) -> Result<TimestampLayout> {
    let timestamp = expect_struct(nodes, path, "a time", compiled)?;
    let mut sec = None;
    let mut nsec = None;
    for field in timestamp.get_fields()? {
        let name = field_name(field)?;
        let field_path = join_path(path, name);
        let slot = slot_of(field, &field_path)?;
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
        (Some(sec), Some(nsec)) => Ok(TimestampLayout {
            shape: struct_shape(timestamp),
            sec,
            nsec,
        }),
        _ => Err(SchemaError::Layout(format!(
            "Timestamp behind `{path}` is missing its sec or nsec field"
        ))),
    }
}

/// The section sizes of the compiled struct `compiled`.
fn struct_shape(compiled: node::struct_::Reader<'_>) -> StructShape {
    StructShape {
        data_words: compiled.get_data_word_count(),
        pointer_count: compiled.get_pointer_count(),
    }
}

/// The name of the compiled field `field`.
fn field_name(field: field::Reader<'_>) -> Result<&str> {
    field
        .get_name()?
        .to_str()
        .map_err(|err| SchemaError::Layout(err.to_string()))
}

/// The slot of the compiled field `field` at `path`: the place of a field
/// that a message format declares, which is never a group.
fn slot_of<'a>(field: field::Reader<'a>, path: &str) -> Result<field::slot::Reader<'a>> {
    match field.which().map_err(not_in_schema)? {
        field::Slot(slot) => Ok(slot),
        field::Group(_) => Err(SchemaError::Layout(format!(
            "field `{path}` compiled as a group, which no message format declares"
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

/// The schema spelling of a compiled type, matching [`capnp_type_name`] for
/// every type a message format produces other than its file-level structs,
/// each checked structurally: the `Timestamp` struct of a `time`, by
/// [`layout_timestamp`], and the wrapper struct of each scalar type that an
/// `$optional` field uses, by [`layout_optional_scalar`].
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
        let format: MessageFormat = json5::from_str(format).expect("valid format");
        StructLayout::of("layout_test", &format).expect("the compiler lays the format out")
    }

    fn data(offset: u32, scalar: Scalar) -> FieldKind {
        FieldKind::Data(DataSlot::Scalar { offset, scalar })
    }

    fn pointer(index: u16, target: PointerTarget) -> FieldKind {
        FieldKind::Pointer {
            index,
            target,
            optional: false,
        }
    }

    fn optional_pointer(index: u16, target: PointerTarget) -> FieldKind {
        FieldKind::Pointer {
            index,
            target,
            optional: true,
        }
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

        assert_eq!(
            field(&layout, "note").kind,
            optional_pointer(0, PointerTarget::Text)
        );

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
            optional: false,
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
            optional: false,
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
        let optional_scalar = |index: u16, value: DataSlot| FieldKind::OptionalScalar {
            index,
            wrapper: OptionalScalarLayout {
                shape: StructShape {
                    data_words: 1,
                    pointer_count: 0,
                },
                value,
            },
        };

        assert_eq!(
            field(&layout, "max_effort").kind,
            optional_scalar(
                0,
                DataSlot::Scalar {
                    offset: 0,
                    scalar: Scalar::F64
                }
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
            optional_scalar(0, DataSlot::Bit(0))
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
            optional_scalar(
                0,
                DataSlot::Scalar {
                    offset: 0,
                    scalar: Scalar::U32
                }
            )
        );
    }

    /// Lays `format` out against `schema`, a hand-written schema whose root
    /// struct `Message` declares the fields of `format`, and returns the
    /// refusal of the layout.
    fn refusal_against(schema: &str, format: &str) -> String {
        let format: MessageFormat = json5::from_str(format).expect("valid format");
        let compiled = MessageSchema::from_text(schema)
            .compile()
            .expect("the hand-written schema compiles");
        let nodes = SchemaNodes::from_request(compiled.request().expect("the request reads"))
            .expect("the nodes read");
        let root = nodes
            .struct_node(nodes.root_message_id().expect("a root"))
            .expect("the root is a struct");
        layout_struct(&nodes, root, &format.0, "")
            .expect_err("the hand-written schema does not lay the format out")
            .to_string()
    }

    /// The wrapper struct an optional scalar points to holds one field,
    /// `value`, a slot of the type of the scalar: a wrapper that the schema
    /// shapes any other way, or a field that the schema declares in place
    /// with no wrapper, is refused, naming the field.
    #[test]
    fn a_wrapper_struct_of_another_shape_is_refused() {
        let format = r#"{ effort: { $type: "f64", $optional: true } }"#;
        for (wrapper, refusal) in [
            (
                "value @0 :Float64; extra @1 :Bool;",
                "OptionalFloat64 behind `effort` carries 2 fields, expected one, `value`",
            ),
            (
                "amount @0 :Float64;",
                "OptionalFloat64 behind `effort` carries a field `amount`, expected `value`",
            ),
            (
                "value :group { amount @0 :Float64; }",
                "field `effort.value` compiled as a group, which no message format declares",
            ),
            (
                "value @0 :Float32;",
                "field `effort.value` compiled as Float32 but the message format maps it to \
                 Float64",
            ),
        ] {
            let schema = format!(
                "@0xd1238ce7a0ffb0a5;\nstruct Message {{\n  effort @0 :OptionalFloat64;\n}}\n\
                 struct OptionalFloat64 {{\n  {wrapper}\n}}\n"
            );
            assert_eq!(refusal_against(&schema, format), refusal, "for `{wrapper}`");
        }
        assert_eq!(
            refusal_against(
                "@0xd1238ce7a0ffb0a5;\nstruct Message {\n  effort @0 :Float64;\n}\n",
                format
            ),
            "field `effort` compiled as Float64 but the message format declares an optional \
             scalar",
            "an optional scalar compiled in place, with no wrapper struct"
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
