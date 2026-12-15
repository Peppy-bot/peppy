//! The Cap'n Proto schema of a message format, and its compile.
//!
//! [`MessageSchema::render`] writes the schema that peppy compiles for a
//! [`MessageFormat`]: the code generator of peppy builds the accessors of
//! generated nodes from it, and the codec lays out the wire from it. Both
//! sides render the same text for the same format, so a codec and a
//! generated node agree on every field. [`MessageSchema::compile`] runs the
//! Cap'n Proto compiler (see [`crate::compiler`]) on the text and keeps the
//! code generator request that the compiler gives.

use crate::compiler::{self, CompilerError};
use capnp::message::{Reader, ReaderOptions};
use capnp::schema_capnp::{code_generator_request, node};
use capnp::serialize::{self, OwnedSegments};
use config::node::{MessageFormat, PrimitiveSchema, SchemaType, TypeToken};
use indexmap::{IndexMap, IndexSet};
use std::collections::HashMap;
use std::fmt::{self, Write as _};

/// The result of the schema functions.
pub type Result<T> = std::result::Result<T, SchemaError>;

/// A schema did not compile, or its compile is not what the renderer wrote.
#[derive(Debug, thiserror::Error)]
pub enum SchemaError {
    /// The process has no usable Cap'n Proto compiler.
    #[error(transparent)]
    Compiler(#[from] CompilerError),
    /// The schema or the request of the compiler could not be written or
    /// read.
    #[error("cannot write or read the files of the schema compile: {0}")]
    Io(#[from] std::io::Error),
    /// The compiler refused the schema, or its request does not read.
    #[error("the Cap'n Proto compiler failed: {0}")]
    Capnp(#[from] capnp::Error),
    /// The compiled schema does not hold what the renderer wrote.
    #[error("{0}")]
    Layout(String),
    /// Two sibling fields take one name in the schema: `first` and `second`
    /// are their paths in the format, and `name` their name in the schema.
    #[error(
        "the fields `{first}` and `{second}` both take the Cap'n Proto name `{name}`: rename \
         one of them"
    )]
    FieldNameClash {
        first: String,
        second: String,
        name: String,
    },
}

/// The Cap'n Proto schema text of one message format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageSchema {
    text: String,
}

impl MessageSchema {
    /// Renders `format` as a schema whose root struct is `Message`, or
    /// refuses two sibling fields that take one name in the schema.
    /// `schema_name` seeds the file id of the schema; the id does not appear
    /// in messages.
    pub fn render(schema_name: &str, format: &MessageFormat) -> Result<Self> {
        let mut renderer = SchemaRenderer::default();
        let mut text = String::new();
        let mut schema_id = schema_id(schema_name, &format.0);
        schema_id |= 1; // ensure odd
        schema_id |= 1 << 63; // high bit set per capnp id recommendations

        let _ = writeln!(text, "@0x{schema_id:016x};");
        text.push('\n');
        text.push_str(&renderer.render_struct("Message", &format.0, 0, "")?);

        if renderer.timestamp_struct_needed {
            text.push('\n');
            text.push_str("struct Timestamp {\n  sec @0 :Int64;\n  nsec @1 :UInt32;\n}\n");
        }
        for scalar in &renderer.optional_scalars_used {
            let _ = write!(
                text,
                "\nstruct {} {{\n  {OPTIONAL_SCALAR_VALUE_FIELD} @0 :{scalar};\n}}\n",
                optional_scalar_struct_name(scalar)
            );
        }
        Ok(Self { text })
    }

    /// The schema text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// A schema of `text` as written, which the layout tests hold a format
    /// against.
    #[cfg(test)]
    pub(crate) fn from_text(text: &str) -> Self {
        Self {
            text: text.to_owned(),
        }
    }

    /// Writes the schema to a temporary directory, runs the Cap'n Proto
    /// compiler on it and reads back its code generator request.
    pub fn compile(&self) -> Result<CompiledSchema> {
        let temp_dir = tempfile::tempdir()?;
        let schema_path = temp_dir.path().join("message.capnp");
        std::fs::write(&schema_path, &self.text)?;
        let request_path = temp_dir.path().join("code_generator_request.bin");

        let capnp = compiler::binary_path()?;
        let mut command = capnpc::CompilerCommand::new();
        command
            .capnp_executable(capnp)
            .file(&schema_path)
            .output_path(temp_dir.path())
            .raw_code_generator_request_path(&request_path);
        command.run()?;

        let mut request_file = std::fs::File::open(&request_path)?;
        let message = serialize::read_message(&mut request_file, ReaderOptions::new())?;
        Ok(CompiledSchema { message })
    }
}

/// The compiler's view of one rendered schema: the code generator request
/// that the `capnp` binary gives for it, read fully into memory.
pub struct CompiledSchema {
    message: Reader<OwnedSegments>,
}

impl fmt::Debug for CompiledSchema {
    /// Leaves out the message: a capnp reader has no text.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledSchema").finish_non_exhaustive()
    }
}

impl CompiledSchema {
    /// The raw message of the request, as code generators read it.
    pub fn message(&self) -> &Reader<OwnedSegments> {
        &self.message
    }

    /// The code generator request.
    pub fn request(&self) -> Result<code_generator_request::Reader<'_>> {
        Ok(self
            .message
            .get_root::<code_generator_request::Reader<'_>>()?)
    }

    /// The id of the file-level `Message` struct of the schema.
    pub fn root_message_id(&self) -> Result<u64> {
        SchemaNodes::from_request(self.request()?)?.root_message_id()
    }
}

/// The nodes of one compiled schema, by id, plus the id of the schema file.
pub(crate) struct SchemaNodes<'a> {
    by_id: HashMap<u64, node::Reader<'a>>,
    file_id: u64,
}

impl<'a> SchemaNodes<'a> {
    pub(crate) fn from_request(request: code_generator_request::Reader<'a>) -> Result<Self> {
        let requested_files = request.get_requested_files()?;
        if requested_files.is_empty() {
            return Err(SchemaError::Layout(
                "capnp request did not include any files".to_string(),
            ));
        }
        let file_id = requested_files.get(0).get_id();
        let by_id = request
            .get_nodes()?
            .iter()
            .map(|node| (node.get_id(), node))
            .collect();
        Ok(Self { by_id, file_id })
    }

    /// The id of the file-level `Message` struct every rendered schema roots at.
    pub(crate) fn root_message_id(&self) -> Result<u64> {
        for (id, node) in &self.by_id {
            if node.get_scope_id() != self.file_id {
                continue;
            }
            if !matches!(node.which(), Ok(node::Struct(_))) {
                continue;
            }
            let display_name = node
                .get_display_name()?
                .to_str()
                .map_err(|err| SchemaError::Layout(err.to_string()))?;
            let simple_name = display_name
                .rsplit(|ch| [':', '.'].contains(&ch))
                .next()
                .unwrap_or(display_name);
            if simple_name == "Message" {
                return Ok(*id);
            }
        }
        Err(SchemaError::Layout(
            "capnp request missing root Message struct".to_string(),
        ))
    }

    pub(crate) fn struct_node(&self, id: u64) -> Result<node::struct_::Reader<'a>> {
        let node = self.by_id.get(&id).ok_or_else(|| {
            SchemaError::Layout(format!(
                "capnp request missing node definition for struct id {id:#x}"
            ))
        })?;
        match node.which() {
            Ok(node::Struct(struct_reader)) => Ok(struct_reader),
            _ => Err(SchemaError::Layout(format!("node {id:#x} is not a struct"))),
        }
    }
}

/// The path of the field `name` inside the field at `path`, with a `.`
/// between the two: the path that names a field in the errors of a layout
/// and in the type mapping of the code generator.
pub fn join_path(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_string()
    } else {
        format!("{path}.{name}")
    }
}

/// The one field of the wrapper struct of an `$optional` scalar, which holds
/// its value.
pub const OPTIONAL_SCALAR_VALUE_FIELD: &str = "value";

/// The file-level struct an `$optional` scalar of the Cap'n Proto type
/// `capnp_scalar` points to (`OptionalFloat64` for `Float64`): it holds the
/// value in its one field, [`OPTIONAL_SCALAR_VALUE_FIELD`]. The renderer
/// appends one such struct for each scalar type that an optional field of
/// the format uses.
pub(crate) fn optional_scalar_struct_name(capnp_scalar: &str) -> String {
    format!("Optional{capnp_scalar}")
}

/// The Cap'n Proto type a token is rendered as. `time` names the file-level
/// `Timestamp` struct the renderer appends when any field uses it.
pub(crate) fn capnp_type_name(token: &TypeToken) -> &'static str {
    match token {
        TypeToken::Bool => "Bool",
        TypeToken::String => "Text",
        TypeToken::Bytes => "Data",
        TypeToken::Time => "Timestamp",
        TypeToken::U8 => "UInt8",
        TypeToken::U16 => "UInt16",
        TypeToken::U32 => "UInt32",
        TypeToken::U64 => "UInt64",
        TypeToken::I8 => "Int8",
        TypeToken::I16 => "Int16",
        TypeToken::I32 => "Int32",
        TypeToken::I64 => "Int64",
        TypeToken::F32 => "Float32",
        TypeToken::F64 => "Float64",
    }
}

/// The name a field of a message format has in the rendered schema: the
/// words of `input`, in camel case, with a leading `_` before a digit.
pub fn capnp_field_name(input: &str) -> String {
    let mut output = to_pascal_case(input);
    if output.is_empty() {
        output.push_str("Field");
    }

    let mut chars = output.chars();
    let mut camel = String::with_capacity(output.len());
    if let Some(first) = chars.next() {
        camel.push(first.to_ascii_lowercase());
        camel.extend(chars);
    }

    if camel.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
        camel.insert(0, '_');
    }

    if camel.is_empty() {
        "_field".to_string()
    } else {
        camel
    }
}

fn to_pascal_case(input: &str) -> String {
    let mut result = String::new();

    for segment in input
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        let mut chars = segment.chars();
        if let Some(first) = chars.next() {
            result.push(first.to_ascii_uppercase());
            for ch in chars {
                result.push(ch.to_ascii_lowercase());
            }
        }
    }

    result
}

/// The FNV-1a hash of the schema name and the shape of the format, which
/// seeds the file id of the schema.
fn schema_id(schema_name: &str, fields: &IndexMap<String, SchemaType>) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;

    fn update(mut hash: u64, bytes: &[u8]) -> u64 {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        hash
    }

    fn hash_usize(hash: u64, value: usize) -> u64 {
        update(hash, &(value as u64).to_le_bytes())
    }

    fn hash_schema(mut hash: u64, schema: &SchemaType) -> u64 {
        match schema {
            SchemaType::Type(token)
            | SchemaType::Primitive(PrimitiveSchema { kind: token, .. }) => {
                hash = update(hash, b"type");
                hash = update(hash, schema_id_token(token).as_bytes());
                // An optional scalar travels in a wrapper struct, so its
                // format differs from the format of the required scalar.
                if schema.optional_scalar().is_some() {
                    hash = update(hash, b"optional");
                }
            }
            SchemaType::Array(array) => {
                hash = update(hash, b"array");
                hash = hash_schema(hash, array.items.as_ref());
                if let Some(len) = array.length {
                    hash = hash_usize(hash, len);
                }
            }
            SchemaType::Object(object) => {
                hash = update(hash, b"object");
                hash = hash_fields(hash, &object.fields);
            }
        }
        hash
    }

    fn hash_fields(mut hash: u64, fields: &IndexMap<String, SchemaType>) -> u64 {
        for (key, value) in fields {
            hash = update(hash, key.as_bytes());
            hash = hash_schema(hash, value);
        }
        hash
    }

    let hash = update(FNV_OFFSET, schema_name.as_bytes());
    hash_fields(hash, fields)
}

/// The text of a token in the hash of [`schema_id`].
fn schema_id_token(token: &TypeToken) -> &'static str {
    match token {
        TypeToken::Bool => "bool",
        TypeToken::String => "string",
        TypeToken::Bytes => "bytes",
        TypeToken::Time => "timestamp",
        TypeToken::U8 => "u8",
        TypeToken::U16 => "u16",
        TypeToken::U32 => "u32",
        TypeToken::U64 => "u64",
        TypeToken::I8 => "i8",
        TypeToken::I16 => "i16",
        TypeToken::I32 => "i32",
        TypeToken::I64 => "i64",
        TypeToken::F32 => "f32",
        TypeToken::F64 => "f64",
    }
}

#[derive(Default)]
struct SchemaRenderer {
    timestamp_struct_needed: bool,
    /// The Cap'n Proto type of each scalar that an `$optional` field uses,
    /// in the order of first use.
    optional_scalars_used: IndexSet<&'static str>,
}

struct TypeResolution {
    type_name: String,
    nested: Vec<String>,
}

impl SchemaRenderer {
    /// The struct `struct_name` of `fields`, the fields of the object at
    /// `path` in the format.
    fn render_struct(
        &mut self,
        struct_name: &str,
        fields: &IndexMap<String, SchemaType>,
        depth: usize,
        path: &str,
    ) -> Result<String> {
        let indent = "  ".repeat(depth);
        let mut buffer = String::new();
        let _ = writeln!(buffer, "{indent}struct {struct_name} {{");

        let mut nested_defs = Vec::new();
        let mut field_by_schema_name: HashMap<String, &str> = HashMap::new();

        for (index, (field_name, schema_type)) in fields.iter().enumerate() {
            let sanitized_field = capnp_field_name(field_name);
            if let Some(first) = field_by_schema_name.insert(sanitized_field.clone(), field_name) {
                return Err(SchemaError::FieldNameClash {
                    first: join_path(path, first),
                    second: join_path(path, field_name),
                    name: sanitized_field,
                });
            }
            let field_indent = "  ".repeat(depth + 1);
            let TypeResolution { type_name, nested } = self.resolve_type(
                &sanitized_field,
                schema_type,
                depth + 1,
                &join_path(path, field_name),
            )?;

            let _ = writeln!(
                buffer,
                "{field_indent}{sanitized_field} @{index} :{type_name};"
            );

            nested_defs.extend(nested);
        }

        if !nested_defs.is_empty() {
            buffer.push('\n');
            for nested in nested_defs {
                buffer.push_str(&nested);
            }
        }

        let _ = writeln!(buffer, "{indent}}}");
        Ok(buffer)
    }

    /// The type of the field whose schema name is `field_name` and whose
    /// path in the format is `path`, and the structs nested for it.
    fn resolve_type(
        &mut self,
        field_name: &str,
        schema: &SchemaType,
        depth: usize,
        path: &str,
    ) -> Result<TypeResolution> {
        if let Some(scalar) = schema.optional_scalar() {
            return Ok(TypeResolution {
                type_name: self.optional_scalar_type(scalar),
                nested: Vec::new(),
            });
        }
        match schema {
            SchemaType::Type(token)
            | SchemaType::Primitive(PrimitiveSchema { kind: token, .. }) => Ok(TypeResolution {
                type_name: self.capnp_type_for_token(token).to_string(),
                nested: Vec::new(),
            }),
            SchemaType::Array(array) => {
                if matches!(array.items.as_ref().as_type_token(), Some(TypeToken::U8)) {
                    return Ok(TypeResolution {
                        type_name: "Data".to_string(),
                        nested: Vec::new(),
                    });
                }

                let item_resolution = self.resolve_type(
                    field_name,
                    array.items.as_ref(),
                    depth,
                    &format!("{path}[]"),
                )?;
                Ok(TypeResolution {
                    type_name: format!("List({})", item_resolution.type_name),
                    nested: item_resolution.nested,
                })
            }
            SchemaType::Object(object) => {
                let struct_name = nested_struct_name(field_name);
                let nested = self.render_struct(&struct_name, &object.fields, depth, path)?;
                Ok(TypeResolution {
                    type_name: struct_name,
                    nested: vec![nested],
                })
            }
        }
    }

    fn capnp_type_for_token(&mut self, token: &TypeToken) -> &'static str {
        if *token == TypeToken::Time {
            self.timestamp_struct_needed = true;
        }
        capnp_type_name(token)
    }

    /// The struct an `$optional` scalar of `token` points to, which the
    /// renderer appends to the schema.
    fn optional_scalar_type(&mut self, token: &TypeToken) -> String {
        let scalar = capnp_type_name(token);
        self.optional_scalars_used.insert(scalar);
        optional_scalar_struct_name(scalar)
    }
}

/// The suffix of the name of each struct the renderer nests for an object
/// field or for the object items of an array. No file-level struct of a
/// rendered schema ends with it, so no nested struct shadows one.
const NESTED_STRUCT_SUFFIX: &str = "Struct";

/// The name of the struct nested for the field whose schema name is
/// `field_name`: that name with its first letter raised, then
/// [`NESTED_STRUCT_SUFFIX`]. The fields of one struct have distinct schema
/// names, so the structs nested in one struct have distinct names too.
fn nested_struct_name(field_name: &str) -> String {
    let mut chars = field_name.chars();
    chars
        .next()
        .map(|first| first.to_ascii_uppercase())
        .into_iter()
        .chain(chars)
        .chain(NESTED_STRUCT_SUFFIX.chars())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(text: &str) -> MessageFormat {
        serde_json5::from_str(text).expect("valid format")
    }

    #[test]
    fn renders_nested_structs_and_the_timestamp_struct() {
        let schema = MessageSchema::render(
            "test_image",
            &format(
                r#"{
                  header: { $type: "object", stamp: "time", frame_id: "u32" },
                  encoding: "string",
                  width: "u32",
                  height: "u32",
                  image: { $type: "array", $items: "u8", $length: 3 },
                }"#,
            ),
        )
        .expect("the format renders");
        let text = schema.text();
        assert!(
            text.starts_with("@0x"),
            "schema should start with a capnp file id, got {text:?}"
        );
        for expected in [
            "struct Message {",
            "  header @0 :HeaderStruct;",
            "  encoding @1 :Text;",
            "  width @2 :UInt32;",
            "  height @3 :UInt32;",
            "  image @4 :Data;",
            "  struct HeaderStruct {",
            "    stamp @0 :Timestamp;",
            "    frameId @1 :UInt32;",
            "struct Timestamp {",
            "  sec @0 :Int64;",
            "  nsec @1 :UInt32;",
        ] {
            assert!(
                text.contains(expected),
                "schema missing expected segment {expected:?}.\nSchema:\n{text}"
            );
        }
    }

    /// The schema text after its file id line.
    fn body(schema: &MessageSchema) -> &str {
        schema
            .text()
            .split_once('\n')
            .expect("the schema has a file id line")
            .1
    }

    /// An `$optional` scalar points to the wrapper struct of its type, at
    /// any depth. The renderer appends one wrapper per scalar type that an
    /// optional field uses, in the order of first use, after `Timestamp`;
    /// a required scalar stays inline.
    #[test]
    fn an_optional_scalar_points_to_one_wrapper_struct_per_scalar_type() {
        let schema = MessageSchema::render(
            "optional_scalars",
            &format(
                r#"{
                  max_effort: { $type: "f64", $optional: true },
                  speed: "f64",
                  stamp: "time",
                  pose: { $type: "object", heading: { $type: "f64", $optional: true } },
                  samples: {
                    $type: "array",
                    $items: {
                      $type: "object",
                      valid: { $type: "bool", $optional: true },
                      retries: { $type: "u32", $optional: true },
                    },
                  },
                }"#,
            ),
        )
        .expect("the format renders");
        assert_eq!(
            body(&schema),
            "
struct Message {
  maxEffort @0 :OptionalFloat64;
  speed @1 :Float64;
  stamp @2 :Timestamp;
  pose @3 :PoseStruct;
  samples @4 :List(SamplesStruct);

  struct PoseStruct {
    heading @0 :OptionalFloat64;
  }
  struct SamplesStruct {
    valid @0 :OptionalBool;
    retries @1 :OptionalUInt32;
  }
}

struct Timestamp {
  sec @0 :Int64;
  nsec @1 :UInt32;
}

struct OptionalFloat64 {
  value @0 :Float64;
}

struct OptionalBool {
  value @0 :Bool;
}

struct OptionalUInt32 {
  value @0 :UInt32;
}
"
        );
        schema.compile().expect("the schema compiles");
    }

    /// A format with no optional scalar renders no wrapper struct: its
    /// scalars and its optional pointer fields render inline and as the
    /// pointers they are.
    #[test]
    fn a_format_without_an_optional_scalar_renders_no_wrapper_struct() {
        let schema = MessageSchema::render(
            "no_optional_scalars",
            &format(
                r#"{
                  speed: "f64",
                  armed: { $type: "bool" },
                  note: { $type: "string", $optional: true },
                  limits: { $type: "array", $items: "u32", $optional: true },
                }"#,
            ),
        )
        .expect("the format renders");
        assert_eq!(
            body(&schema),
            "
struct Message {
  speed @0 :Float64;
  armed @1 :Bool;
  note @2 :Text;
  limits @3 :List(UInt32);
}
"
        );
    }

    #[test]
    fn different_schema_names_produce_different_ids() {
        let fields =
            format(r#"{ arm_id: "u16", desired_position: { $type: "array", $items: "i32" } }"#);
        let id = |name: &str| {
            MessageSchema::render(name, &fields)
                .expect("the format renders")
                .text()
                .lines()
                .next()
                .expect("first line")
                .to_owned()
        };
        assert_ne!(
            id("move_right_arm_goal_request"),
            id("move_left_arm_goal_request"),
            "identical field structures with different names must produce different schema IDs"
        );
        assert_eq!(
            id("move_arm_goal_request"),
            id("move_arm_goal_request"),
            "same name and fields must produce identical schema IDs"
        );
    }

    /// An optional scalar, at any depth, gives its schema another file id
    /// than the required scalar; `$optional` on a pointer-backed field
    /// leaves the id as it is.
    #[test]
    fn an_optional_scalar_changes_the_schema_id() {
        let id = |fields: &str| {
            MessageSchema::render("optional_ids", &format(fields))
                .expect("the format renders")
                .text()
                .lines()
                .next()
                .expect("first line")
                .to_owned()
        };
        for (required, optional) in [
            (
                r#"{ effort: "f64" }"#,
                r#"{ effort: { $type: "f64", $optional: true } }"#,
            ),
            (
                r#"{ pose: { $type: "object", armed: "bool" } }"#,
                r#"{ pose: { $type: "object", armed: { $type: "bool", $optional: true } } }"#,
            ),
        ] {
            assert_ne!(id(required), id(optional), "{optional}");
        }
        assert_eq!(
            id(r#"{ note: "string" }"#),
            id(r#"{ note: { $type: "string", $optional: true } }"#)
        );
    }

    #[test]
    fn an_enum_field_is_text_and_marks_change_nothing() {
        let plain = MessageSchema::render("marked", &format(r#"{ mode: "string", item: "u32" }"#))
            .expect("the format renders");
        let marked = MessageSchema::render(
            "marked",
            &format(
                r#"{
                    mode: { $type: "string", $enum: ["idle", "busy"] },
                    item: { $type: "u32", $marks: ["item_id"] },
                }"#,
            ),
        )
        .expect("the format renders");
        assert_eq!(plain, marked);
    }

    /// Siblings whose names differ only in an `_`, and an object named
    /// `timestamp` beside a `time` field, each lay out: their nested structs
    /// have distinct names, and none shadows the file-level `Timestamp`.
    #[test]
    fn nested_structs_have_distinct_names_and_shadow_no_file_level_struct() {
        for text in [
            r#"{ a_b: { a: "u8" }, ab: { a: "u8" } }"#,
            r#"{ items: { $type: "array", $items: { a: "u8" } }, items_struct: { a: "u8" } }"#,
            r#"{ timestamp: { $type: "object", sec: "i64" }, stamp: "time" }"#,
        ] {
            crate::wire_layout::StructLayout::of("nested", &format(text))
                .unwrap_or_else(|error| panic!("{text} does not lay out: {error}"));
        }
    }

    /// Two sibling fields of one name in the schema are refused, named by
    /// their paths in the format.
    #[test]
    fn sibling_names_that_render_alike_are_refused() {
        let error = MessageSchema::render(
            "clash",
            &format(r#"{ poses: { $type: "array", $items: { A: "u8", a: "u8" } } }"#),
        )
        .expect_err("`A` and `a` both render as `a`");
        assert_eq!(
            error.to_string(),
            "the fields `poses[].A` and `poses[].a` both take the Cap'n Proto name `a`: rename \
             one of them"
        );
    }

    #[test]
    fn the_compiled_schema_roots_at_message() {
        let compiled = MessageSchema::render("root", &format(r#"{ count: "u32" }"#))
            .expect("the format renders")
            .compile()
            .expect("the schema compiles");
        compiled.root_message_id().expect("the root is found");
    }

    #[test]
    fn field_names_are_camel_case_with_a_guard_before_a_digit() {
        assert_eq!(capnp_field_name("frame_id"), "frameId");
        assert_eq!(capnp_field_name("2d_pose"), "_2dPose");
        assert_eq!(capnp_field_name("__"), "field");
        assert_eq!(join_path("", "pose"), "pose");
        assert_eq!(join_path("pose", "x"), "pose.x");
    }
}
