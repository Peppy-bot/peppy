use super::refine::{
    ActionRefinement, FieldRefinement, FormatRefinement, ResultServiceRefinement,
    ServiceRefinement, TopicRefinement,
};
use super::restart::RestartDeclaration;
use super::retention::TopicRetention;
use super::setup_timeout::SetupTimeout;
use super::topic_rate::TopicRate;
use crate::{
    common::{ParameterSchema, ParameterSpec, resolve_parameter_path, type_token_name},
    error::ParsingError,
    internal::description::{Description, DocumentDescription},
    internal::mark::{EnumValues, Marks},
    internal::runtime::Name,
    schema::PeppySchema,
};
use indexmap::IndexMap;
use serde::{
    Deserialize, Serialize,
    de::{self, Deserializer, MapAccess, Visitor},
};
use std::{
    collections::BTreeMap,
    fmt::{self, Formatter},
    str::FromStr,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PeppygenLanguage {
    #[default]
    Rust,
    Python,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Toolchain {
    Cargo,
    #[default]
    Uv,
}

impl fmt::Display for Toolchain {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uv => write!(f, "uv"),
            Self::Cargo => write!(f, "cargo"),
        }
    }
}

impl FromStr for Toolchain {
    type Err = ParsingError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("cargo") {
            Ok(Self::Cargo)
        } else if s.eq_ignore_ascii_case("uv") {
            Ok(Self::Uv)
        } else {
            Err(ParsingError::InvalidToolchain(s.to_owned()))
        }
    }
}

impl Toolchain {
    pub fn map_to_language(&self) -> PeppygenLanguage {
        match self {
            Self::Cargo => PeppygenLanguage::Rust,
            Self::Uv => PeppygenLanguage::Python,
        }
    }
}

/// Reject any `peppy_schema` value other than `node/v1` so a launcher
/// document that happens to share a node-compatible field set can't
/// slip through `NodeConfigParser`.
fn deserialize_node_v1_schema<'de, D>(deserializer: D) -> Result<PeppySchema, D::Error>
where
    D: Deserializer<'de>,
{
    PeppySchema::deserialize_expecting(deserializer, PeppySchema::NodeV1)
}

/// Fully resolved node configuration. A peppy node always has a `manifest`
/// and an `execution` block; `interfaces` is optional and defaults to empty
/// for nodes with no topics/services/actions, and `framework` to a block
/// that sets nothing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    #[serde(deserialize_with = "deserialize_node_v1_schema")]
    pub peppy_schema: PeppySchema,
    pub manifest: Manifest,
    #[serde(default)]
    pub interfaces: Interfaces,
    pub execution: Execution,
    /// Framework knobs peppy reads the same way for every node.
    #[serde(default, skip_serializing_if = "NodeFramework::is_empty")]
    pub framework: NodeFramework,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TypeToken {
    Bool,
    String,
    Bytes,
    Time,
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

impl TypeToken {
    /// Whether this token encodes as a Cap'n Proto scalar, meaning a field
    /// that lives in the struct's fixed data section rather than behind a
    /// pointer. `string`, `bytes`, and `time` are pointer-backed (`Text`,
    /// `Data`, and a `Timestamp` struct); every other token is a scalar.
    ///
    /// The distinction decides what a field can express. A pointer field is
    /// null when unset, which is the presence information `$optional` needs,
    /// so only pointer-backed types accept it. A scalar field has a fixed
    /// width and no pointer indirection, which is what a `$length` array
    /// needs, so only scalars are valid fixed-length array items.
    pub const fn is_scalar(&self) -> bool {
        matches!(
            self,
            Self::Bool
                | Self::U8
                | Self::U16
                | Self::U32
                | Self::U64
                | Self::I8
                | Self::I16
                | Self::I32
                | Self::I64
                | Self::F32
                | Self::F64
        )
    }
}

/// Common wrapper for dynamic message formats in topics, services, and
/// actions.
///
/// A format holds at least one field: an empty `{}` is rejected at parse
/// time. "No payload" therefore has exactly one spelling, the omitted key,
/// and code generation reads presence of the key alone to decide whether an
/// endpoint carries a payload.
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct MessageFormat(pub IndexMap<String, SchemaType>);

impl<'de> Deserialize<'de> for MessageFormat {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let fields = deserializer.deserialize_map(MessageFormatVisitor)?;
        if fields.is_empty() {
            return Err(de::Error::custom(
                "a message format cannot be empty; omit the key entirely when the payload \
carries no fields",
            ));
        }
        Ok(Self(fields))
    }
}

/// Reads the fields of a message format in the order they are written, and
/// refuses a field name written twice.
struct MessageFormatVisitor;

impl<'de> Visitor<'de> for MessageFormatVisitor {
    type Value = IndexMap<String, SchemaType>;

    fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("a message format: field names, each with its field")
    }

    fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
    where
        M: MapAccess<'de>,
    {
        let mut fields = IndexMap::new();
        while let Some(name) = map.next_key::<String>()? {
            if let Some(problem) = field_name_problem(&name) {
                return Err(de::Error::custom(problem));
            }
            if fields.contains_key(&name) {
                return Err(duplicate_field(&name));
            }
            let field: SchemaType = map.next_value()?;
            fields.insert(name, field);
        }
        Ok(fields)
    }
}

/// Why the generated code cannot name a field `name`, or `None` when it can.
/// The generators name a field by the ASCII letters and digits of its name,
/// and its field in the Cap'n Proto schema by their camel case, which Cap'n
/// Proto holds to begin with a lowercase letter: so the first ASCII letter or
/// digit of a field name is an ASCII letter.
fn field_name_problem(name: &str) -> Option<String> {
    let problem = match name.chars().find(char::is_ascii_alphanumeric) {
        Some(first) if first.is_ascii_alphabetic() => return None,
        Some(_) if name.chars().any(|c| c.is_ascii_alphabetic()) => {
            "has a digit before its first ASCII letter"
        }
        _ => "holds no ASCII letter",
    };
    Some(format!(
        "field name `{name}` {problem}: start it with a lowercase ASCII letter, such as `f{name}`"
    ))
}

/// The refusal of an object of a message format that writes the field
/// `name` twice.
fn duplicate_field<E: de::Error>(name: &str) -> E {
    E::custom(format!(
        "duplicate object field `{name}`: write each field name once"
    ))
}

/// A field as it is written, read before its form is known: a JSON value
/// whose objects each write a key once. A key written twice is refused while
/// the field is read, so the refusal carries the path to the object that
/// writes it.
struct WrittenField(serde_json::Value);

impl<'de> Deserialize<'de> for WrittenField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(WrittenFieldVisitor)
    }
}

struct WrittenFieldVisitor;

impl<'de> Visitor<'de> for WrittenFieldVisitor {
    type Value = WrittenField;

    fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("a field: a type name, or an object with a `$type`")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<WrittenField, E> {
        Ok(WrittenField(value.into()))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<WrittenField, E> {
        Ok(WrittenField(value.into()))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<WrittenField, E> {
        Ok(WrittenField(value.into()))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<WrittenField, E> {
        Ok(WrittenField(value.into()))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<WrittenField, E> {
        Ok(WrittenField(value.into()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<WrittenField, E> {
        Ok(WrittenField(value.into()))
    }

    fn visit_unit<E: de::Error>(self) -> Result<WrittenField, E> {
        Ok(WrittenField(serde_json::Value::Null))
    }

    fn visit_none<E: de::Error>(self) -> Result<WrittenField, E> {
        Ok(WrittenField(serde_json::Value::Null))
    }

    fn visit_some<D>(self, deserializer: D) -> Result<WrittenField, D::Error>
    where
        D: Deserializer<'de>,
    {
        WrittenField::deserialize(deserializer)
    }

    fn visit_seq<S>(self, mut seq: S) -> Result<WrittenField, S::Error>
    where
        S: de::SeqAccess<'de>,
    {
        let mut items = Vec::new();
        while let Some(WrittenField(item)) = seq.next_element()? {
            items.push(item);
        }
        Ok(WrittenField(serde_json::Value::Array(items)))
    }

    fn visit_map<M>(self, mut map: M) -> Result<WrittenField, M::Error>
    where
        M: MapAccess<'de>,
    {
        let mut entries = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if entries.contains_key(&key) {
                return Err(duplicate_field(&key));
            }
            let WrittenField(value) = map.next_value()?;
            entries.insert(key, value);
        }
        Ok(WrittenField(serde_json::Value::Object(entries)))
    }
}

impl MessageFormat {
    /// Each field of the format that has a description (`$description`),
    /// depth first in the order of the format, with its path: the key of
    /// each object it sits in, from the root of the format, with the items
    /// of an array passed through. The items of an array take no
    /// description, so each path names one description.
    pub fn field_descriptions(&self) -> Vec<(Vec<&str>, &Description)> {
        let mut found = Vec::new();
        for (key, field) in &self.0 {
            collect_field_descriptions(vec![key.as_str()], field, &mut found);
        }
        found
    }
}

fn collect_field_descriptions<'a>(
    path: Vec<&'a str>,
    field: &'a SchemaType,
    found: &mut Vec<(Vec<&'a str>, &'a Description)>,
) {
    if let Some(description) = field.description() {
        found.push((path.clone(), description));
    }
    match field {
        SchemaType::Array(array) => collect_field_descriptions(path, &array.items, found),
        SchemaType::Object(object) => {
            for (key, nested) in &object.fields {
                let mut nested_path = path.clone();
                nested_path.push(key.as_str());
                collect_field_descriptions(nested_path, nested, found);
            }
        }
        SchemaType::Type(_) | SchemaType::Primitive(_) => {}
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde calls a `skip_serializing_if` function with a reference"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InterfaceKind {
    Topic,
    Service,
    Action,
}

impl InterfaceKind {
    /// Capitalized noun for this kind (`"Topic"`, `"Service"`, `"Action"`),
    /// used in user-facing error payloads such as [`MissingInterface`].
    ///
    /// [`MissingInterface`]: crate::MissingInterface
    ///
    /// This is intentionally distinct from [`Display`], which renders the
    /// lowercase form that round-trips with [`FromStr`]. Do not replace call
    /// sites with `to_string()`/`{:?}`: the former changes the casing and the
    /// latter relies on the `Debug` derive matching the variant names.
    ///
    /// [`Display`]: std::fmt::Display
    /// [`FromStr`]: std::str::FromStr
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Topic => "Topic",
            Self::Service => "Service",
            Self::Action => "Action",
        }
    }

    /// The manifest section this kind's consumed entries live in, for error
    /// payloads. Mirrors the `SECTION` const the produced-entry enums carry.
    pub const fn consumed_section(&self) -> &'static str {
        match self {
            Self::Topic => "topics.consumes",
            Self::Service => "services.consumes",
            Self::Action => "actions.consumes",
        }
    }
}

impl fmt::Display for InterfaceKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Topic => write!(f, "topic"),
            Self::Service => write!(f, "service"),
            Self::Action => write!(f, "action"),
        }
    }
}

impl FromStr for InterfaceKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "topic" => Ok(Self::Topic),
            "service" => Ok(Self::Service),
            "action" => Ok(Self::Action),
            other => Err(format!("unknown interface kind: {other}")),
        }
    }
}

// Schema types used inside MessageFormat.
//
// A field is a type name (`"string"`) or an object whose `$type` says which
// form it takes: `"array"`, `"object"` (or no `$type`, for an object), or a
// type name. The deserializer reads `$type` first and parses the field in
// that one form, so the error of a field names its own problem at any depth.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(untagged)]
pub enum SchemaType {
    Type(TypeToken),
    Primitive(PrimitiveSchema),
    Array(ArraySchema),
    Object(ObjectSchema),
}

impl<'de> Deserialize<'de> for SchemaType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let WrittenField(value) = WrittenField::deserialize(deserializer)?;
        let form = match &value {
            serde_json::Value::String(_) => "type",
            serde_json::Value::Object(fields) => match fields.get("$type") {
                None => "object",
                Some(serde_json::Value::String(kind)) if kind == "object" => "object",
                Some(serde_json::Value::String(kind)) if kind == "array" => "array",
                Some(serde_json::Value::String(_)) => "primitive",
                Some(_) => {
                    return Err(de::Error::custom(
                        "`$type` is a string: a type name such as \"string\", \"array\" or \"object\"",
                    ));
                }
            },
            _ => {
                return Err(de::Error::custom(
                    "a field is a type name such as \"string\", or an object with a `$type`",
                ));
            }
        };
        let parsed = match form {
            "type" => TypeToken::deserialize(value).map(SchemaType::Type),
            "object" => ObjectSchema::deserialize(value).map(SchemaType::Object),
            "array" => ArraySchema::deserialize(value).map(SchemaType::Array),
            _ => PrimitiveSchema::deserialize(value).map(SchemaType::Primitive),
        };
        parsed.map_err(de::Error::custom)
    }
}

/// A primitive field in its structured form: a `$type` token plus modifiers.
///
/// `$optional` is accepted only on the pointer-backed tokens (`string`,
/// `bytes`, `time`), at any depth; [`TypeToken::is_scalar`] explains why a
/// scalar cannot carry it. `$enum` is accepted only on `string`: the closed
/// set of values the field holds. `$marks` names the marks of the field, and
/// `$description` says what the field holds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "RawPrimitiveSchema")]
pub struct PrimitiveSchema {
    #[serde(rename = "$type")]
    pub kind: TypeToken,
    #[serde(rename = "$optional", default, skip_serializing_if = "is_false")]
    pub optional: bool,
    #[serde(rename = "$enum", default, skip_serializing_if = "Option::is_none")]
    pub enum_values: Option<EnumValues>,
    #[serde(rename = "$marks", default, skip_serializing_if = "Marks::is_empty")]
    pub marks: Marks,
    #[serde(
        rename = "$description",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<Description>,
}

impl PrimitiveSchema {
    /// The structured form of `kind`, with no modifier.
    pub fn of(kind: TypeToken) -> Self {
        Self {
            kind,
            optional: false,
            enum_values: None,
            marks: Marks::default(),
            description: None,
        }
    }
}

/// Wire shape of [`PrimitiveSchema`], whose `$optional` is refused on a
/// scalar and whose `$enum` is refused on a field that is not a `string`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPrimitiveSchema {
    #[serde(rename = "$type")]
    kind: TypeToken,
    #[serde(rename = "$optional", default)]
    optional: bool,
    #[serde(rename = "$enum", default)]
    enum_values: Option<EnumValues>,
    #[serde(rename = "$marks", default)]
    marks: Marks,
    #[serde(rename = "$description", default)]
    description: Option<Description>,
}

impl TryFrom<RawPrimitiveSchema> for PrimitiveSchema {
    type Error = String;

    fn try_from(raw: RawPrimitiveSchema) -> Result<Self, String> {
        if raw.optional && raw.kind.is_scalar() {
            let kind = type_token_name(&raw.kind);
            return Err(format!(
                "`$optional` is not supported on a field of type `{kind}`: a `{kind}` is always \
present on the wire. Leave out `$optional`, or hold the value in an optional object: \
`{{ $type: \"object\", $optional: true, value: \"{kind}\" }}`"
            ));
        }
        if raw.enum_values.is_some() && raw.kind != TypeToken::String {
            return Err(format!(
                "`$enum` is only for a `string` field, and this field is a `{}`",
                type_token_name(&raw.kind)
            ));
        }
        Ok(Self {
            kind: raw.kind,
            optional: raw.optional,
            enum_values: raw.enum_values,
            marks: raw.marks,
            description: raw.description,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ArraySchema {
    #[serde(rename = "$type")]
    pub kind: ArrayKind,
    #[serde(rename = "$items", deserialize_with = "deserialize_array_items")]
    pub items: Box<SchemaType>,
    #[serde(rename = "$length", default, skip_serializing_if = "Option::is_none")]
    pub length: Option<usize>,
    #[serde(rename = "$optional", default, skip_serializing_if = "is_false")]
    pub optional: bool,
    #[serde(rename = "$marks", default, skip_serializing_if = "Marks::is_empty")]
    pub marks: Marks,
    #[serde(
        rename = "$description",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<Description>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ArrayKind {
    Array,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ObjectSchema {
    #[serde(rename = "$type")]
    pub kind: ObjectKind,
    #[serde(flatten)]
    pub fields: IndexMap<String, SchemaType>,
    #[serde(rename = "$optional", skip_serializing_if = "is_false")]
    pub optional: bool,
    #[serde(rename = "$marks", skip_serializing_if = "Marks::is_empty")]
    pub marks: Marks,
    #[serde(rename = "$description", skip_serializing_if = "Option::is_none")]
    pub description: Option<Description>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ObjectKind {
    Object,
}

fn deserialize_array_items<'de, D>(deserializer: D) -> Result<Box<SchemaType>, D::Error>
where
    D: Deserializer<'de>,
{
    // The items' `$optional` is read before their schema, so an optional
    // scalar item gets this refusal.
    let items = serde_json::Value::deserialize(deserializer)?;
    if items.get("$optional") == Some(&serde_json::Value::Bool(true)) {
        return Err(de::Error::custom(
            "`$optional` is not supported on array items: each item of an array is present. \
Put `$optional` on the array, or on a field of its object items",
        ));
    }
    let schema = SchemaType::deserialize(items).map_err(de::Error::custom)?;
    if matches!(schema, SchemaType::Array(_)) {
        return Err(de::Error::custom(
            "nested arrays (arrays of arrays) are not supported as array items",
        ));
    }
    if schema.description().is_some() {
        return Err(de::Error::custom(
            "`$description` is not supported on array items: an array and its items are one \
field, so the `$description` of the array says what its items hold",
        ));
    }
    Ok(Box::new(schema))
}

impl<'de> Deserialize<'de> for ObjectSchema {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(ObjectSchemaVisitor)
    }
}

struct ObjectSchemaVisitor;

impl<'de> Visitor<'de> for ObjectSchemaVisitor {
    type Value = ObjectSchema;

    fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("an object schema definition with a $type and typed fields")
    }

    fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
    where
        M: MapAccess<'de>,
    {
        let mut kind: Option<ObjectKind> = None;
        let mut optional = false;
        let mut marks = Marks::default();
        let mut description = None;
        let mut fields = IndexMap::<String, SchemaType>::new();

        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "$type" => {
                    if kind.is_some() {
                        return Err(de::Error::duplicate_field("$type"));
                    }
                    let value: ObjectKind = map.next_value()?;
                    kind = Some(value);
                }
                "$optional" => {
                    optional = map.next_value()?;
                }
                "$marks" => {
                    marks = map.next_value()?;
                }
                "$description" => {
                    description = Some(map.next_value()?);
                }
                modifier if modifier.starts_with('$') => {
                    return Err(de::Error::custom(format!(
                        "unknown modifier `{modifier}` on an object; an object takes `$type`, \
`$optional`, `$marks` and `$description`"
                    )));
                }
                _ => {
                    if let Some(problem) = field_name_problem(&key) {
                        return Err(de::Error::custom(problem));
                    }
                    let value: SchemaType = map
                        .next_value()
                        .map_err(|error| de::Error::custom(format!("field `{key}`: {error}")))?;
                    fields.insert(key, value);
                }
            }
        }

        let kind = kind.unwrap_or(ObjectKind::Object);
        Ok(ObjectSchema {
            kind,
            fields,
            optional,
            marks,
            description,
        })
    }
}

impl SchemaType {
    pub fn is_optional(&self) -> bool {
        match self {
            Self::Type(_) => false,
            Self::Primitive(schema) => schema.optional,
            Self::Array(schema) => schema.optional,
            Self::Object(schema) => schema.optional,
        }
    }

    pub fn as_type_token(&self) -> Option<&TypeToken> {
        match self {
            Self::Type(token) => Some(token),
            Self::Primitive(schema) => Some(&schema.kind),
            Self::Array(_) | Self::Object(_) => None,
        }
    }

    /// The closed set of strings that the field holds (`$enum`), for a
    /// `string` field that declares one.
    pub fn enum_values(&self) -> Option<&EnumValues> {
        match self {
            Self::Primitive(schema) => schema.enum_values.as_ref(),
            Self::Type(_) | Self::Array(_) | Self::Object(_) => None,
        }
    }

    /// The marks of the field (`$marks`): empty for a field with no mark.
    pub fn marks(&self) -> &Marks {
        static NO_MARKS: Marks = Marks::none();
        match self {
            Self::Type(_) => &NO_MARKS,
            Self::Primitive(schema) => &schema.marks,
            Self::Array(schema) => &schema.marks,
            Self::Object(schema) => &schema.marks,
        }
    }

    /// What the field holds (`$description`), for a field that says it.
    pub fn description(&self) -> Option<&Description> {
        match self {
            Self::Type(_) => None,
            Self::Primitive(schema) => schema.description.as_ref(),
            Self::Array(schema) => schema.description.as_ref(),
            Self::Object(schema) => schema.description.as_ref(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TopicInterfaces {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emits: Option<Vec<EmittedTopic>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumes: Option<Vec<ConsumedTopic>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ServiceInterfaces {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposes: Option<Vec<ExposedService>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumes: Option<Vec<ConsumedService>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ActionInterfaces {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposes: Option<Vec<ExposedAction>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumes: Option<Vec<ConsumedAction>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QoSProfile {
    SensorData,
    #[default]
    Standard,
    Reliable,
    Critical,
}

/// A document-backed produced-interface entry: `{link_id, name}` where
/// `link_id` names a slot and `name` selects one member of the document that
/// slot resolves to (byte-equal), plus an optional `refine` block. Shape, QoS
/// and retention come from that document, so inline `message_format` /
/// `qos_profile` / `retention` / endpoint fields are rejected at parse time;
/// `refine` declares no shape, it
/// pins the length of arrays the document leaves generic (see
/// [`FormatRefinement`]). The refinement type `R` is the kind-specific block
/// of the section the entry lives in.
///
/// The name is direction-neutral on purpose: which document backs the entry
/// depends on the slot it names. `services.exposes` and `actions.exposes`
/// admit `manifest.implements` slots only, so their entries are always
/// contract-backed. `topics.emits` and `topics.consumes` additionally admit
/// pairing slots (`depends_on.pairings` for emits and consumes,
/// `depends_on.pairing_observers` for consumes), whose member shapes come from
/// the pairing document instead. A `topics.emits` entry is a [`LinkedTopic`],
/// which also takes the rate at which the node publishes the topic.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LinkedEntry<R> {
    pub link_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refine: Option<R>,
}

/// A document-backed `topics.emits` entry: a [`LinkedEntry`] of a topic, and
/// the rate at which this node publishes it. The document declares the shape,
/// the QoS and the retention of the topic, and may declare a rate. The node
/// knows its own rate, so a `rate_hz` here takes the place of the one of the
/// document.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct LinkedTopic {
    pub link_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refine: Option<Box<TopicRefinement>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_hz: Option<TopicRate>,
}

/// A document-backed `services.exposes` entry.
pub type LinkedService = LinkedEntry<Box<ServiceRefinement>>;
/// A document-backed `actions.exposes` entry.
pub type LinkedAction = LinkedEntry<Box<ActionRefinement>>;

// Every refinement block is boxed. A block holds one `IndexMap` per format it
// names, which is wider than the whole entry it hangs off, and it is absent on
// nearly every entry: inlining it would grow each of these entries (resident
// per node config and cloned per dependency lookup) several times over to
// carry a `None`. `ExposedAction::Native` is boxed for the same reason.

/// One document-backed produced entry, tagged with the section it is
/// declared under so its refinement is the matching kind's block.
#[derive(Debug, Clone, Copy)]
pub enum LinkedMember<'a> {
    Topic(&'a LinkedTopic),
    Service(&'a LinkedService),
    Action(&'a LinkedAction),
}

impl LinkedMember<'_> {
    pub fn kind(&self) -> InterfaceKind {
        match self {
            Self::Topic(_) => InterfaceKind::Topic,
            Self::Service(_) => InterfaceKind::Service,
            Self::Action(_) => InterfaceKind::Action,
        }
    }

    pub fn link_id(&self) -> &str {
        match self {
            Self::Topic(e) => &e.link_id,
            Self::Service(e) => &e.link_id,
            Self::Action(e) => &e.link_id,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Topic(e) => &e.name,
            Self::Service(e) => &e.name,
            Self::Action(e) => &e.name,
        }
    }
}

/// A natively-declared emitted topic (no `link_id`): the node owns the shape
/// and the description.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NativeEmittedTopic {
    pub name: String,
    /// What the topic carries, and when it is published.
    pub description: Description,
    #[serde(default)]
    pub qos_profile: QoSProfile,
    #[serde(default, skip_serializing_if = "TopicRetention::is_live_only")]
    pub retention: TopicRetention,
    /// The rate at which the producer publishes the topic. The daemon flags
    /// the topic when it measures a lower rate; with no rate, it does not
    /// check the topic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_hz: Option<TopicRate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_format: Option<MessageFormat>,
}

/// One entry of `interfaces.topics.emits`. Discriminated by the presence of
/// `link_id` (mirroring the consumes convention): with `link_id` the entry is
/// document-backed, without it the entry is native and carries its own shape.
///
/// A document-backed emit names either a `manifest.implements` slot (the
/// contract declares the shape) or a `depends_on.pairings` slot (the pairing
/// document declares it, for a topic this node's role emits).
#[derive(Debug, Clone, PartialEq)]
pub enum EmittedTopic {
    Linked(LinkedTopic),
    Native(NativeEmittedTopic),
}

impl EmittedTopic {
    /// The rate the entry declares for the topic, when it declares one. For a
    /// document-backed entry, it takes the place of the rate of the document.
    pub fn rate_hz(&self) -> Option<&TopicRate> {
        match self {
            Self::Linked(linked) => linked.rate_hz.as_ref(),
            Self::Native(native) => native.rate_hz.as_ref(),
        }
    }

    /// The entry as a message names it: its name, with its `link_id` when it
    /// has one.
    pub fn label(&self) -> String {
        crate::internal::rate::emitted_topic_label(self.link_id(), self.name())
    }
}

/// A natively-declared exposed service (no `link_id`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NativeExposedService {
    pub name: String,
    /// What the service does, and what it answers.
    pub description: Description,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_message_format: Option<MessageFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_message_format: Option<MessageFormat>,
}

/// One entry of `interfaces.services.exposes`. See [`EmittedTopic`] for the
/// `link_id` discriminator rule. Pairing documents declare topics only, so a
/// document-backed entry here is always contract-backed.
#[derive(Debug, Clone, PartialEq)]
pub enum ExposedService {
    Linked(LinkedService),
    Native(NativeExposedService),
}

/// A natively-declared exposed action (no `link_id`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NativeExposedAction {
    pub name: String,
    /// The goal of the action, its feedback and its result.
    pub description: Description,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_service: Option<GoalServiceEndpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback_topic: Option<ActionTopicEndpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_service: Option<ResultServiceEndpoint>,
}

/// One entry of `interfaces.actions.exposes`. See [`EmittedTopic`] for the
/// `link_id` discriminator rule. Pairing documents declare topics only, so a
/// document-backed entry here is always contract-backed. The native payload is
/// boxed: its three optional endpoints dwarf `LinkedEntry`, and boxing keeps
/// the enum small for the common document-backed case.
#[derive(Debug, Clone, PartialEq)]
pub enum ExposedAction {
    Linked(LinkedAction),
    Native(Box<NativeExposedAction>),
}

/// Generates the shared surface of one produced-entry enum: accessors,
/// `Serialize`, and the discriminating `Deserialize`. The native shape
/// fields are declared once here: the raw mirror struct, the
/// inline-shape reject list, and the `Native` constructor are all derived
/// from that single list, so they cannot drift apart. Each field's mode
/// picks how a missing value materializes on a native entry: `default`
/// applies `unwrap_or_default()`, `keep` stores the `Option` as-is.
/// The wrap mode before the native type says how the `Native` variant holds
/// its payload: `plain` stores the struct inline, `boxed` stores it behind a
/// `Box` (for payloads large enough to trip `clippy::large_enum_variant`).
/// The linked type and the refinement type after it are the document-backed
/// entry of this section and the kind-specific `refine` block it may carry;
/// a native entry carrying one is rejected, since it owns its shape and sets
/// `$length` directly. The fields after `both`, when the section has some,
/// are the ones an entry of either form takes.
macro_rules! impl_produced_entry {
    (@native_field default $value:expr) => {
        $value.unwrap_or_default()
    };
    (@native_field keep $value:expr) => {
        $value
    };
    (@native_ref plain $native:expr) => {
        $native
    };
    (@native_ref boxed $native:expr) => {
        &**$native
    };
    (@native_wrap plain $value:expr) => {
        $value
    };
    (@native_wrap boxed $value:expr) => {
        Box::new($value)
    };
    ($entry:ident, $wrap:tt $native:ident, $linked:ident, $refine:ty, $section:literal,
     { $($field:ident : $ty:ty => $mode:tt),+ $(,)? }
     $(, both { $($both:ident : $both_ty:ty),+ $(,)? })?) => {
        impl $entry {
            /// Interface name: the document member selector for
            /// document-backed entries, the declared name for native ones.
            pub fn name(&self) -> &str {
                match self {
                    Self::Linked(e) => &e.name,
                    Self::Native(n) => &n.name,
                }
            }

            /// The slot this entry references (a `manifest.implements` or a
            /// pairing slot), or `None` for a native entry.
            pub fn link_id(&self) -> Option<&str> {
                match self {
                    Self::Linked(e) => Some(&e.link_id),
                    Self::Native(_) => None,
                }
            }

            pub fn as_linked(&self) -> Option<&$linked> {
                match self {
                    Self::Linked(e) => Some(e),
                    Self::Native(_) => None,
                }
            }

            pub fn as_native(&self) -> Option<&$native> {
                match self {
                    Self::Linked(_) => None,
                    Self::Native(n) => Some(impl_produced_entry!(@native_ref $wrap n)),
                }
            }

            pub fn is_native(&self) -> bool {
                matches!(self, Self::Native(_))
            }

            /// The manifest section this entry type lives in, for error
            /// payloads (`"topics.emits"`, `"services.exposes"`,
            /// `"actions.exposes"`).
            pub const SECTION: &'static str = $section;
        }

        impl Serialize for $entry {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                match self {
                    Self::Linked(e) => e.serialize(serializer),
                    Self::Native(n) => n.serialize(serializer),
                }
            }
        }

        impl<'de> Deserialize<'de> for $entry {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Raw {
                    link_id: Option<String>,
                    name: Option<String>,
                    refine: Option<$refine>,
                    description: Option<Description>,
                    $($field: $ty,)+
                    $($($both: $both_ty,)+)?
                }

                let raw = Raw::deserialize(deserializer)?;
                let name = require_interface_name(raw.name.as_deref(), $entry::SECTION)?;
                match raw.link_id {
                    Some(link_id) => {
                        let link_id = validate_non_empty_identifier(
                            &link_id,
                            concat!(stringify!($entry), ".link_id"),
                        )
                        .map_err(de::Error::custom)?;
                        reject_inline_shape(
                            $entry::SECTION,
                            &link_id,
                            &name,
                            &[
                                ("description", raw.description.is_some()),
                                $((stringify!($field), raw.$field.is_some()),)+
                            ],
                        )?;
                        Ok(Self::Linked($linked {
                            link_id,
                            name,
                            refine: raw.refine,
                            $($($both: raw.$both,)+)?
                        }))
                    }
                    None => {
                        reject_refine_on_native($entry::SECTION, &name, raw.refine.is_some())?;
                        let description =
                            require_native_description($entry::SECTION, &name, raw.description)?;
                        Ok(Self::Native(impl_produced_entry!(@native_wrap $wrap $native {
                            name,
                            description,
                            $($field: impl_produced_entry!(@native_field $mode raw.$field),)+
                            $($($both: raw.$both,)+)?
                        })))
                    }
                }
            }
        }
    };
}

impl_produced_entry!(EmittedTopic, plain NativeEmittedTopic, LinkedTopic, Box<TopicRefinement>, "topics.emits", {
    qos_profile: Option<QoSProfile> => default,
    retention: Option<TopicRetention> => default,
    message_format: Option<MessageFormat> => keep,
}, both {
    rate_hz: Option<TopicRate>,
});
impl_produced_entry!(ExposedService, plain NativeExposedService, LinkedService, Box<ServiceRefinement>, "services.exposes", {
    request_message_format: Option<MessageFormat> => keep,
    response_message_format: Option<MessageFormat> => keep,
});
impl_produced_entry!(ExposedAction, boxed NativeExposedAction, LinkedAction, Box<ActionRefinement>, "actions.exposes", {
    goal_service: Option<GoalServiceEndpoint> => keep,
    feedback_topic: Option<ActionTopicEndpoint> => keep,
    result_service: Option<ResultServiceEndpoint> => keep,
});

/// Rejects `refine` on a native entry: a refinement pins arrays a document
/// leaves generic, and a native entry has no document behind it.
fn reject_refine_on_native<E: de::Error>(
    section: &'static str,
    name: &str,
    present: bool,
) -> Result<(), E> {
    if !present {
        return Ok(());
    }
    Err(E::custom(
        crate::error::StructuredError::RefineWithoutLinkId {
            section: section.to_owned(),
            name: name.to_owned(),
        }
        .json5_message(),
    ))
}

/// The description of a native entry, which the entry requires: the node
/// declares the member itself, so no document describes it.
fn require_native_description<E: de::Error>(
    section: &'static str,
    name: &str,
    description: Option<Description>,
) -> Result<Description, E> {
    description.ok_or_else(|| {
        E::custom(
            crate::error::StructuredError::NativeEntryWithoutDescription {
                section: section.to_owned(),
                name: name.to_owned(),
            }
            .json5_message(),
        )
    })
}

/// Validates the (required) `name` of a produced-interface entry, surfacing
/// its refusal through the serde bridge: `StructuredError::EmptyInterfaceName`
/// for a missing or blank name, and
/// `StructuredError::InterfaceNameWithoutLetterOrDigit` for a name that holds
/// no ASCII letter or digit.
fn require_interface_name<E: de::Error>(
    name: Option<&str>,
    section: &'static str,
) -> Result<String, E> {
    let written = name.unwrap_or_default();
    validate_non_empty_identifier(written, section).map_err(|refusal| {
        let refusal = match refusal {
            IdentifierRefusal::Empty(_) => crate::error::StructuredError::EmptyInterfaceName {
                section: section.to_owned(),
            },
            IdentifierRefusal::NoAlphanumeric(_) => {
                crate::error::StructuredError::InterfaceNameWithoutLetterOrDigit {
                    section: section.to_owned(),
                    name: written.trim().to_owned(),
                }
            }
        };
        E::custom(refusal.json5_message())
    })
}

/// Rejects inline shape, QoS and retention fields on a document-backed entry:
/// they come from the referenced document, never from the manifest. `fields` pairs
/// each field name with whether it was present in the raw entry.
fn reject_inline_shape<E: de::Error>(
    section: &'static str,
    link_id: &str,
    name: &str,
    fields: &[(&'static str, bool)],
) -> Result<(), E> {
    for (field, present) in fields {
        if *present {
            return Err(E::custom(
                crate::error::StructuredError::LinkedEntryWithInlineShape {
                    section: section.to_owned(),
                    link_id: link_id.to_owned(),
                    name: name.to_owned(),
                    field: (*field).to_owned(),
                }
                .json5_message(),
            ));
        }
    }
    Ok(())
}

/// A consumed topic: `link_id` names the `depends_on` slot it comes from and
/// `name` the topic on that slot. `refine` pins the length of arrays a
/// contract or pairing document leaves generic (see [`FormatRefinement`]);
/// it is rejected when the slot names a `depends_on.nodes` producer, whose
/// native shape is taken as is.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(try_from = "RawConsumedTopic")]
pub struct ConsumedTopic {
    pub link_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refine: Option<Box<TopicRefinement>>,
}

/// A `topics.consumes` entry as written. `retention` and `rate_hz` are read
/// only to refuse them by name.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConsumedTopic {
    #[serde(deserialize_with = "deserialize_consumed_topic_link_id")]
    link_id: String,
    #[serde(deserialize_with = "deserialize_consumed_topic_name")]
    name: String,
    #[serde(default)]
    refine: Option<Box<TopicRefinement>>,
    #[serde(default, deserialize_with = "deserialize_present")]
    retention: Option<()>,
    #[serde(default, deserialize_with = "deserialize_present")]
    rate_hz: Option<()>,
}

/// Reads a key as present, whatever its value, `null` included. For a key a
/// document refuses by name.
pub fn deserialize_present<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<()>, D::Error> {
    de::IgnoredAny::deserialize(deserializer)?;
    Ok(Some(()))
}

impl TryFrom<RawConsumedTopic> for ConsumedTopic {
    type Error = String;

    fn try_from(raw: RawConsumedTopic) -> Result<Self, String> {
        if raw.retention.is_some() {
            return Err(format!(
                "consumed topic `{}` (link_id `{}`) must not carry `retention`: the topic's \
                 producer declares it, in its `topics.emits` entry or its contract, and a \
                 pairing topic is live only",
                raw.name, raw.link_id
            ));
        }
        if raw.rate_hz.is_some() {
            return Err(format!(
                "consumed topic `{}` (link_id `{}`) must not carry `rate_hz`: the topic's \
                 producer declares the rate at which it publishes, in its `topics.emits` entry, \
                 its contract or its pairing",
                raw.name, raw.link_id
            ));
        }
        Ok(Self {
            link_id: raw.link_id,
            name: raw.name,
            refine: raw.refine,
        })
    }
}

/// A consumed service; `refine` follows the [`ConsumedTopic`] rule.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ConsumedService {
    #[serde(deserialize_with = "deserialize_consumed_service_link_id")]
    pub link_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refine: Option<Box<ServiceRefinement>>,
}

/// A consumed action; `refine` follows the [`ConsumedTopic`] rule. The
/// action block is boxed for the same reason as in [`LinkedAction`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ConsumedAction {
    #[serde(deserialize_with = "deserialize_consumed_action_link_id")]
    pub link_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refine: Option<Box<ActionRefinement>>,
}

/// The goal side of an exposed action. Both the request (the goal parameters)
/// and the response (the acceptance reply) are user-defined and optional.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GoalServiceEndpoint {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_message_format: Option<MessageFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_message_format: Option<MessageFormat>,
}

/// The result side of an exposed action. It has no user-defined request: a
/// `get_result` call identifies its goal by the framework-owned `goal_id`, so
/// the only declarable payload is the response the producer retains through
/// `GoalContext::complete` / `complete_cancelled`. Declaring a
/// `request_message_format` here is rejected by `deny_unknown_fields`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ResultServiceEndpoint {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_message_format: Option<MessageFormat>,
}

fn deserialize_consumed_topic_link_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_non_empty_identifier(deserializer, "ConsumedTopic.link_id")
}

fn deserialize_consumed_topic_name<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_non_empty_identifier(deserializer, "ConsumedTopic.name")
}

fn deserialize_consumed_service_link_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_non_empty_identifier(deserializer, "ConsumedService.link_id")
}

fn deserialize_consumed_action_link_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_non_empty_identifier(deserializer, "ConsumedAction.link_id")
}

fn deserialize_node_dependency_link_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_non_empty_identifier(deserializer, "NodeDependency.link_id")
}

fn deserialize_contract_dependency_link_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_non_empty_identifier(deserializer, "ContractDependency.link_id")
}

fn deserialize_pairing_dependency_link_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_non_empty_identifier(deserializer, "PairingSlot.link_id")
}

fn deserialize_daemon_target_link_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_non_empty_identifier(deserializer, "DaemonTargetDependency.link_id")
}

fn deserialize_implements_link_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_non_empty_identifier(deserializer, "ImplementsEntry.link_id")
}

fn deserialize_non_empty_identifier<'de, D>(
    deserializer: D,
    label: &'static str,
) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    validate_non_empty_identifier(&raw, label).map_err(de::Error::custom)
}

/// Why a written identifier is not one. Each refusal names the field by its
/// label.
#[derive(Debug, thiserror::Error)]
enum IdentifierRefusal {
    #[error("{0} cannot be empty")]
    Empty(&'static str),
    #[error("{0} must contain at least one alphanumeric character")]
    NoAlphanumeric(&'static str),
}

/// The identifier `raw` writes, trimmed: refused when it is blank or holds
/// no ASCII letter or digit.
fn validate_non_empty_identifier(
    raw: &str,
    label: &'static str,
) -> Result<String, IdentifierRefusal> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(IdentifierRefusal::Empty(label));
    }
    if !trimmed.chars().any(|ch| ch.is_ascii_alphanumeric()) {
        return Err(IdentifierRefusal::NoAlphanumeric(label));
    }
    Ok(trimmed.to_string())
}

/// An action's `feedback_topic`. Declaring the block is what opts the action
/// into a feedback stream, so `message_format` is required: a feedback message
/// exists to carry progress data, and an empty payload is reserved as the
/// framework's per-goal end-of-stream signal. An action that streams no
/// progress omits `feedback_topic` entirely.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(try_from = "RawActionTopicEndpoint")]
pub struct ActionTopicEndpoint {
    #[serde(skip_serializing_if = "Option::is_none", rename = "type")]
    pub topic_type: Option<String>,
    pub qos_profile: QoSProfile,
    pub message_format: MessageFormat,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// A `feedback_topic` block as written. `retention` is read only to refuse it
/// by name.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawActionTopicEndpoint {
    #[serde(default, rename = "type")]
    topic_type: Option<String>,
    #[serde(default)]
    qos_profile: QoSProfile,
    message_format: MessageFormat,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present")]
    retention: Option<()>,
}

impl TryFrom<RawActionTopicEndpoint> for ActionTopicEndpoint {
    type Error = &'static str;

    fn try_from(raw: RawActionTopicEndpoint) -> Result<Self, &'static str> {
        if raw.retention.is_some() {
            return Err(
                "`feedback_topic` must not carry `retention`: action feedback is live only",
            );
        }
        Ok(Self {
            topic_type: raw.topic_type,
            qos_profile: raw.qos_profile,
            message_format: raw.message_format,
            name: raw.name,
        })
    }
}

/// How many sources a slot takes: bound producers for
/// `depends_on.{nodes,contracts}`, observed pairings for
/// `depends_on.pairing_observers`. On producer slots it constrains only the
/// size of the application-selected bound set, which the planner validates at
/// launch and at each join or removal that changes it; it never permits
/// undeclared or unbound launched instances, and it is not live discovery. On
/// observer slots the same spellings constrain the member count the planner
/// accepts, at launch and at each join or removal. On participant pairing slots
/// the same spellings size the set of pairs the slot holds, and pairs join and
/// leave a multi slot while the node runs.
///
/// All four spellings are valid on every slot kind that carries the key, and mean
/// the same thing on each. The two scalar spellings ([`Cardinality::One`],
/// [`Cardinality::ZeroOrOne`]) size a slot read through a singular accessor,
/// the two multi spellings one read as a set. A floor of zero is only ever
/// reached explicitly: a [`Cardinality::ZeroOrOne`] slot empties through a
/// written `{ vacant: "<why>" }`, so a slot that is deliberately empty stays
/// distinguishable from one a deployment forgot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cardinality {
    /// The slot binds exactly one producer (the default when omitted).
    #[default]
    One,
    /// The slot takes at most one source: the deployment either links one, or
    /// writes the slot vacant with the reason it stays empty. Scalar-shaped
    /// like [`Cardinality::One`], with a floor of zero.
    ZeroOrOne,
    /// The slot binds one or more producers; an empty set is a binding error.
    OneOrMore,
    /// The slot binds zero or more producers; an empty set is valid and
    /// simply produces no bound edge.
    ZeroOrMore,
}

impl Cardinality {
    pub fn is_one(&self) -> bool {
        matches!(self, Self::One)
    }

    /// Whether the slot holds at most one source, so its generated accessor is
    /// singular rather than set-valued. The one shape rule, shared by the code
    /// generator, the node runtime's producer-binding and observation-slot
    /// handles, the daemon's join and removal planning, and the launcher's
    /// error hints, so an accessor and the handle it calls can never disagree
    /// about a slot's shape. It answers the singular/set-valued split only:
    /// what each singular accessor returns is the cardinality's own business,
    /// since `one` always resolves a source and `zero_or_one` may not.
    pub fn is_scalar(&self) -> bool {
        matches!(self, Self::One | Self::ZeroOrOne)
    }

    /// Whether an empty bound set satisfies the slot without the deployment
    /// saying anything. `zero_or_one` is deliberately absent: it admits an
    /// empty set, but only where the deployment wrote the slot vacant, so an
    /// omitted `zero_or_one` slot stays uncovered.
    pub fn allows_empty(&self) -> bool {
        matches!(self, Self::ZeroOrMore)
    }

    /// Whether a pairing slot of this cardinality may hold `len` pairs, at
    /// boot and on every delivery after. Only the ceiling applies: pairs
    /// arrive after the instance commits to Running and end when a peer
    /// stops, so zero is legitimate at every cardinality, `one_or_more`
    /// included, and a scalar slot holds at most one. [`Self::admits`] is the
    /// rule for the sets a plan fixes whole (an observer's, a producer
    /// binding's).
    pub fn admits_pairs(&self, len: usize) -> bool {
        match self {
            Self::One | Self::ZeroOrOne => len <= 1,
            Self::OneOrMore | Self::ZeroOrMore => true,
        }
    }

    /// Whether a set of `len` sources satisfies the slot: exactly one for
    /// `one`, at most one for `zero_or_one`, at least one for `one_or_more`,
    /// any size for `zero_or_more`. The one size-admission rule, shared by
    /// plan-time binding validation and the node runtime's startup re-check of
    /// both bound producers and observation seeds, so a slot cannot boot holding
    /// a set its manifest does not admit.
    pub fn admits(&self, len: usize) -> bool {
        match self {
            Self::One => len == 1,
            Self::ZeroOrOne => len <= 1,
            Self::OneOrMore => len >= 1,
            Self::ZeroOrMore => true,
        }
    }

    /// The manifest spelling (`one`, `zero_or_one`, `one_or_more`,
    /// `zero_or_more`), for error messages.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::One => "one",
            Self::ZeroOrOne => "zero_or_one",
            Self::OneOrMore => "one_or_more",
            Self::ZeroOrMore => "zero_or_more",
        }
    }
}

/// The four spellings [`Cardinality::as_str`] writes, read back; anything
/// else is the spelling that was refused.
impl FromStr for Cardinality {
    type Err = String;

    fn from_str(spelling: &str) -> Result<Self, Self::Err> {
        [
            Self::One,
            Self::ZeroOrOne,
            Self::OneOrMore,
            Self::ZeroOrMore,
        ]
        .into_iter()
        .find(|cardinality| cardinality.as_str() == spelling)
        .ok_or_else(|| spelling.to_string())
    }
}

impl fmt::Display for Cardinality {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeDependency {
    pub name: Name,
    pub tag: String,
    #[serde(deserialize_with = "deserialize_node_dependency_link_id")]
    pub link_id: String,
    /// Size constraint on the slot's application-bound producer set: `one`
    /// binds exactly one producer, `zero_or_one` at most one, `one_or_more` at
    /// least one, `zero_or_more` any number. Serialized only when non-default
    /// so a manifest that omits it round-trips byte-identical.
    #[serde(default, skip_serializing_if = "Cardinality::is_one")]
    pub cardinality: Cardinality,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractDependency {
    pub name: Name,
    pub tag: String,
    #[serde(deserialize_with = "deserialize_contract_dependency_link_id")]
    pub link_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Size constraint on the slot's application-bound producer set. Same
    /// values and default as [`NodeDependency::cardinality`]; the only
    /// per-kind difference is the conformance rule applied per bound target
    /// (contract implementation instead of `(name, tag)` identity).
    #[serde(default, skip_serializing_if = "Cardinality::is_one")]
    pub cardinality: Cardinality,
}

/// One bindable contract-implementation claim in `manifest.implements`: this
/// node satisfies `{name}:{tag}` slots. Produced-interface entries reference
/// the slot via `link_id`, which shares one flat namespace with
/// `depends_on.{nodes,contracts,pairings}` `link_ids`. `sha256` optionally pins
/// the contract document, with the same semantics as
/// `ContractDependency::sha256`. Shape-identical to `ContractDependency`
/// but deliberately a distinct type, because the two point in opposite
/// directions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ImplementsEntry {
    pub name: Name,
    pub tag: String,
    #[serde(deserialize_with = "deserialize_implements_link_id")]
    pub link_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// A participant pairing slot, declared under `depends_on.pairings`: this node
/// plays `role`, owns one endpoint of every pair the slot holds, and one entry
/// covers both directions of the conversation (the topics the role emits AND
/// the counterpart-role topics it consumes) through `link_id`. Like contract
/// dependencies, a pairing slot contributes no DAG edge.
///
/// `cardinality` sizes the slot's set of pairs the way it sizes an observer
/// slot's member set: `one` holds exactly one pair, `zero_or_one` at most one,
/// `one_or_more` at least one, `zero_or_more` any number including none. Each
/// pair is one peer to this slot: established when the peer's instance
/// starts, exclusive between its two endpoints, dissolved when either instance
/// stops. The planner validates the count when the instance starts; pairs join
/// and leave a multi slot while the node runs.
///
/// `zero_or_one` is the node's own, deployment-independent statement that the
/// slot may run with no peer. It gates the launcher: only such a slot may be
/// written `{ vacant: "<why>" }` in a deployment's `links`, and a slot left
/// out of `links` entirely is uncovered either way, so forgetting to link a
/// slot stays an error. The manifest says "may be empty"; the deployment says
/// "is empty here, because".
#[derive(Debug, Clone, Serialize)]
pub struct PairingParticipantDependency {
    pub name: Name,
    pub tag: String,
    pub role: String,
    pub link_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Size constraint on the slot's set of pairs. Same four spellings and the
    /// same default as [`NodeDependency::cardinality`]. Serialized only when
    /// set so a manifest that omits it round-trips byte-identical.
    #[serde(skip_serializing_if = "Cardinality::is_one")]
    pub cardinality: Cardinality,
}

/// An observer pairing slot, declared under `depends_on.pairing_observers`:
/// this node plays no role and claims no endpoint. It passively consumes the
/// topics emitted by `role`, listed in `interfaces.topics.consumes` keyed by
/// `link_id`. The list it lives in states the referent, so `role` here names
/// the role being observed rather than one this node plays.
///
/// The `link_id` is a local-only resolution name (never stamped on the wire),
/// but it stays wire-safe like every other pairing `link_id` so both slot kinds
/// share one parser.
///
/// `cardinality` sizes the slot's observed member set the same way it sizes a
/// producer-binding slot's bound set: `one` observes exactly one pairing,
/// `zero_or_one` at most one, `one_or_more` at least one, `zero_or_more` any
/// number including none. The planner validates the count; the member set the
/// daemon delivers changes while the node runs.
///
/// `zero_or_one` is the node's own statement that the slot may observe
/// nothing, and it is the one observer cardinality a deployment may write
/// `{ vacant: "<why>" }` on. Like `one`, it is scalar-shaped, so the slot
/// still needs an explicit `links` entry: an omitted `zero_or_one` slot is
/// uncovered, which keeps "forgot" distinguishable from "decided".
#[derive(Debug, Clone, Serialize)]
pub struct PairingObserverDependency {
    pub name: Name,
    pub tag: String,
    pub role: String,
    pub link_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Size constraint on the slot's observed member set. Same four spellings
    /// and the same default as [`NodeDependency::cardinality`]; the per-kind
    /// difference is that an observed set changes while the node runs, so only
    /// the count the planner accepts is validated.
    #[serde(skip_serializing_if = "Cardinality::is_one")]
    pub cardinality: Cardinality,
}

/// The wire shape both pairing slot kinds deserialize through. `role` is
/// `Option` only so a missing one produces the targeted
/// `PairingSlotMissingRole` error instead of serde's generic message.
///
/// `optional` is read only to refuse it by name: both slot kinds say "may run
/// empty" with `cardinality: "zero_or_one"`, and the targeted
/// `OptionalOnPairingSlot` error names that spelling.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPairingSlot {
    name: Name,
    tag: String,
    role: Option<String>,
    #[serde(deserialize_with = "deserialize_pairing_dependency_link_id")]
    link_id: String,
    sha256: Option<String>,
    cardinality: Option<Cardinality>,
    optional: Option<bool>,
}

impl RawPairingSlot {
    /// The check shared by both slot kinds: a present, non-empty `role`.
    /// Returns the validated role; the caller owns whatever its own kind
    /// additionally requires.
    fn validated_role<E: de::Error>(&self, context: &'static str) -> Result<String, E> {
        let role = self.role.as_deref().ok_or_else(|| {
            de::Error::custom(
                crate::error::StructuredError::PairingSlotMissingRole {
                    link_id: self.link_id.clone(),
                }
                .json5_message(),
            )
        })?;
        validate_non_empty_identifier(role, context).map_err(de::Error::custom)
    }

    /// Both slot kinds spell "may run empty" as `cardinality: "zero_or_one"`;
    /// an `optional` key is refused by name whatever its value.
    fn reject_optional<E: de::Error>(&self, section: &'static str) -> Result<(), E> {
        if self.optional.is_none() {
            return Ok(());
        }
        Err(de::Error::custom(
            crate::error::StructuredError::OptionalOnPairingSlot {
                link_id: self.link_id.clone(),
                section: section.to_string(),
            }
            .json5_message(),
        ))
    }
}

impl<'de> Deserialize<'de> for PairingParticipantDependency {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawPairingSlot::deserialize(deserializer)?;
        let role = raw.validated_role("PairingParticipantDependency.role")?;
        raw.reject_optional("depends_on.pairings")?;
        Ok(Self {
            name: raw.name,
            tag: raw.tag,
            role,
            link_id: raw.link_id,
            sha256: raw.sha256,
            cardinality: raw.cardinality.unwrap_or_default(),
        })
    }
}

impl<'de> Deserialize<'de> for PairingObserverDependency {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawPairingSlot::deserialize(deserializer)?;
        let role = raw.validated_role("PairingObserverDependency.role")?;
        raw.reject_optional("depends_on.pairing_observers")?;
        Ok(Self {
            name: raw.name,
            tag: raw.tag,
            role,
            link_id: raw.link_id,
            sha256: raw.sha256,
            cardinality: raw.cardinality.unwrap_or_default(),
        })
    }
}

/// A daemon target, declared under `depends_on.daemon`: this node calls a
/// daemon interface, such as `robot_leases:v1`, that the peppy daemon serves
/// and no node implements. The node lists the members it calls in the
/// `consumes` lists of its `interfaces` with the slot's `link_id`, as it does
/// for a contract slot, and the launcher gives the daemon target named
/// `link_id` a scope in `daemon_scopes`.
///
/// The daemon that runs an instance of the node is the one producer of the
/// slot, so the entry takes no `cardinality`. The document of the interface
/// is compiled into peppy, so the entry takes no `sha256`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DaemonTargetDependency {
    pub name: Name,
    pub tag: String,
    pub link_id: String,
}

impl DaemonTargetDependency {
    /// The size of the producer set of every daemon target: the daemon that
    /// runs the instance, and nothing else.
    pub const CARDINALITY: Cardinality = Cardinality::One;
}

/// The wire shape of [`DaemonTargetDependency`]. `sha256` and `cardinality`
/// are read only to refuse them by name, with the reason, rather than as
/// unknown fields.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDaemonTargetDependency {
    name: Name,
    tag: String,
    #[serde(deserialize_with = "deserialize_daemon_target_link_id")]
    link_id: String,
    #[serde(default)]
    sha256: Option<de::IgnoredAny>,
    #[serde(default)]
    cardinality: Option<de::IgnoredAny>,
}

impl<'de> Deserialize<'de> for DaemonTargetDependency {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawDaemonTargetDependency::deserialize(deserializer)?;
        let refusal = if raw.sha256.is_some() {
            Some(crate::error::StructuredError::PinnedDaemonTarget {
                link_id: raw.link_id.clone(),
            })
        } else if raw.cardinality.is_some() {
            Some(crate::error::StructuredError::DaemonTargetCardinality {
                link_id: raw.link_id.clone(),
            })
        } else {
            None
        };
        if let Some(refusal) = refusal {
            return Err(de::Error::custom(refusal.json5_message()));
        }
        Ok(Self {
            name: raw.name,
            tag: raw.tag,
            link_id: raw.link_id,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DependsOn {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<NodeDependency>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contracts: Vec<ContractDependency>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub daemon: Vec<DaemonTargetDependency>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pairings: Vec<PairingParticipantDependency>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pairing_observers: Vec<PairingObserverDependency>,
}

impl DependsOn {
    /// Every slot `link_id` of every list, in list order: nodes, contracts,
    /// daemon targets, pairings, pairing observers. The lists share one
    /// `link_id` namespace with `manifest.implements`.
    pub fn link_ids(&self) -> impl Iterator<Item = &str> {
        self.producer_slots()
            .map(|(link_id, _)| link_id)
            .chain(self.pairing_link_ids())
    }

    /// The slots whose producers the daemon binds, each with the size of its
    /// producer set: the `nodes` and `contracts` slots, which the launcher
    /// binds, then the daemon targets, which the daemon that runs the
    /// instance binds to itself.
    pub fn producer_slots(&self) -> impl Iterator<Item = (&str, Cardinality)> {
        let nodes = self
            .nodes
            .iter()
            .map(|dep| (dep.link_id.as_str(), dep.cardinality));
        let contracts = self
            .contracts
            .iter()
            .map(|dep| (dep.link_id.as_str(), dep.cardinality));
        let daemon = self
            .daemon
            .iter()
            .map(|dep| (dep.link_id.as_str(), DaemonTargetDependency::CARDINALITY));
        nodes.chain(contracts).chain(daemon)
    }

    /// Every pairing slot `link_id`, participants first then observers. The two
    /// lists share one `link_id` namespace with the rest of `depends_on`, so
    /// namespace-wide rules read them together.
    pub fn pairing_link_ids(&self) -> impl Iterator<Item = &str> {
        self.pairings
            .iter()
            .map(|p| p.link_id.as_str())
            .chain(self.pairing_observers.iter().map(|o| o.link_id.as_str()))
    }
}

/// What an operator does with the URL of an endpoint a node serves. It
/// drives how every listing groups and headlines the endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndpointKind {
    /// Opened in a browser.
    Page,
    /// Attached to by an MCP client.
    Mcp,
}

impl EndpointKind {
    /// The manifest spelling of the kind.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::Mcp => "mcp",
        }
    }

    /// The accepted manifest spellings, quoted in the refusal of any other
    /// value.
    pub const ACCEPTED: &'static str =
        "`page` (opened in a browser) or `mcp` (attached to by an MCP client)";

    fn parse(kind: &str) -> Option<Self> {
        match kind {
            "page" => Some(Self::Page),
            "mcp" => Some(Self::Mcp),
            _ => None,
        }
    }
}

impl fmt::Display for EndpointKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The label of an endpoint in `execution.endpoints`: ASCII lowercase
/// letters, digits and underscores, starting with a letter. A node announces
/// the socket it bound under this label, and every listing names the endpoint
/// by it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(into = "String")]
pub struct EndpointLabel(String);

impl EndpointLabel {
    pub fn new(label: impl Into<String>) -> Result<Self, ParsingError> {
        let label = label.into();
        if Self::is_valid(&label) {
            Ok(Self(label))
        } else {
            Err(ParsingError::InvalidEndpointLabel { label })
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn is_valid(label: &str) -> bool {
        let mut chars = label.chars();
        chars.next().is_some_and(|first| first.is_ascii_lowercase())
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    }
}

impl From<EndpointLabel> for String {
    fn from(label: EndpointLabel) -> Self {
        label.0
    }
}

impl std::borrow::Borrow<str> for EndpointLabel {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for EndpointLabel {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EndpointLabel {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One socket a node binds during setup, as `execution.endpoints` declares
/// it. The declaration says that a socket is served under the label, never
/// where: the node decides the address at bind time and announces what it
/// got, and the daemon reports the URLs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EndpointDeclaration {
    pub kind: EndpointKind,
    /// Non-empty prose saying what the endpoint serves, for the reader of
    /// the manifest. It stays in the manifest: the daemon reports an
    /// endpoint by label and kind, and no listing carries this text.
    pub description: String,
}

/// The endpoint declarations of a manifest, keyed by label.
pub type EndpointDeclarations = BTreeMap<EndpointLabel, EndpointDeclaration>;

/// Deserializes `execution.endpoints`, refusing a label that breaks the label
/// rule, a kind other than the two accepted ones, and a missing or empty
/// description, each as a structured error naming the label.
fn deserialize_endpoints<'de, D>(deserializer: D) -> Result<EndpointDeclarations, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawEndpointDeclaration {
        kind: Option<String>,
        description: Option<String>,
    }

    let raw: BTreeMap<String, RawEndpointDeclaration> = BTreeMap::deserialize(deserializer)?;
    let structured =
        |error: crate::error::StructuredError| de::Error::custom(error.json5_message());
    let mut endpoints = BTreeMap::new();
    for (label, declaration) in raw {
        let label = EndpointLabel::new(label.clone()).map_err(|_| {
            structured(crate::error::StructuredError::InvalidEndpointLabel { label })
        })?;
        let kind = declaration
            .kind
            .as_deref()
            .and_then(EndpointKind::parse)
            .ok_or_else(|| {
                structured(crate::error::StructuredError::InvalidEndpointKind {
                    label: label.to_string(),
                    kind: declaration.kind.clone().unwrap_or_default(),
                })
            })?;
        let description = declaration
            .description
            .filter(|description| !description.trim().is_empty())
            .ok_or_else(|| {
                structured(crate::error::StructuredError::EmptyEndpointDescription {
                    label: label.to_string(),
                })
            })?;
        endpoints.insert(label, EndpointDeclaration { kind, description });
    }
    Ok(endpoints)
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Execution {
    pub language: PeppygenLanguage,
    pub parameters: ParameterSchema,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_cmd: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_cmd: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<ContainerConfig>,
    /// The sockets this node binds during setup, keyed by label. Empty for a
    /// node that serves nothing.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub endpoints: EndpointDeclarations,
    /// The setup budget the node declares: how long the daemon waits for its
    /// setup to end once it answers ready. `None` for a node that declares
    /// none, which gets the default setup budget. Left out of the serialized
    /// manifest when `None`, so the fingerprint of a manifest without the
    /// key does not change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup_timeout_secs: Option<SetupTimeout>,
    /// Whether the node asks for the codec API (`execution.codec_api`): the
    /// parser of contracts, the run-time codec and its clients, with the
    /// Cap'n Proto compiler that the codec runs. The code generator gives
    /// them only to a node that asks, in the build of the node. Left out of
    /// the serialized manifest when `false`, so the fingerprint of a
    /// manifest without the key does not change.
    #[serde(skip_serializing_if = "is_false")]
    pub codec_api: bool,
}

impl Execution {
    /// The setup budget of the node: its declaration, else the default
    /// setup budget.
    pub fn setup_timeout(&self) -> SetupTimeout {
        self.setup_timeout_secs.unwrap_or_default()
    }
}

/// Deserializes `execution.setup_timeout_secs`, refusing a value that is not
/// a whole number of seconds in range as a structured error naming the key
/// and the range.
fn deserialize_setup_timeout<'de, D>(deserializer: D) -> Result<Option<SetupTimeout>, D::Error>
where
    D: Deserializer<'de>,
{
    let written = serde_json::Value::deserialize(deserializer)?;
    SetupTimeout::from_written(&written)
        .map(Some)
        .map_err(|refusal| {
            de::Error::custom(
                crate::error::StructuredError::SetupTimeoutOutOfRange {
                    written: refusal.written().to_owned(),
                }
                .json5_message(),
            )
        })
}

/// Custom deserialization for [`Execution`] so a missing `language` field
/// produces a structured `MissingExecutionLanguage` error rather than the
/// generic serde "missing field" message.
impl<'de> Deserialize<'de> for Execution {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawExecution {
            language: Option<PeppygenLanguage>,
            #[serde(default)]
            parameters: ParameterSchema,
            build_cmd: Option<Vec<String>>,
            run_cmd: Option<Vec<String>>,
            container: Option<ContainerConfig>,
            #[serde(default, deserialize_with = "deserialize_endpoints")]
            endpoints: EndpointDeclarations,
            #[serde(default, deserialize_with = "deserialize_setup_timeout")]
            setup_timeout_secs: Option<SetupTimeout>,
            #[serde(default)]
            codec_api: bool,
        }

        let raw = RawExecution::deserialize(deserializer)?;
        let language = raw.language.ok_or_else(|| {
            de::Error::custom(
                crate::error::StructuredError::MissingExecutionLanguage.json5_message(),
            )
        })?;
        Ok(Self {
            language,
            parameters: raw.parameters,
            build_cmd: raw.build_cmd,
            run_cmd: raw.run_cmd,
            container: raw.container,
            endpoints: raw.endpoints,
            setup_timeout_secs: raw.setup_timeout_secs,
            codec_api: raw.codec_api,
        })
    }
}

/// The `framework` block of `peppy.json5`: knobs the framework applies the
/// same way to every node, written by the node author as the default for
/// every instance of the node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeFramework {
    /// What the daemon does when the instance's process exits on its own,
    /// when the launcher writes nothing on the instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<RestartDeclaration>,
}

impl NodeFramework {
    fn is_empty(&self) -> bool {
        self.restart.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub name: Name,
    pub tag: String,
    /// What the node does and what it needs to run, such as a GPU or a
    /// device. Notes for the implementer of the node stay comments.
    pub description: DocumentDescription,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub implements: Vec<ImplementsEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<DependsOn>,
}

impl Manifest {
    /// Every reference of the manifest to a contract or a pairing document,
    /// in manifest order: `implements`, `depends_on.contracts`,
    /// `depends_on.pairings`, `depends_on.pairing_observers`. A document that
    /// two slots name comes once for each slot. A `depends_on.daemon` entry
    /// is not a reference: the document of a daemon interface is compiled
    /// into peppy, and nothing pins or fetches it.
    pub fn document_references(&self) -> impl Iterator<Item = DocumentReference<'_>> {
        use DocumentKind::{Contract, Pairing};
        let depends_on = self.depends_on.as_ref();
        let implements = self
            .implements
            .iter()
            .map(|e| DocumentReference::new(Contract, &e.name, &e.tag, e.sha256.as_deref()));
        let contracts = depends_on.into_iter().flat_map(|d| {
            d.contracts
                .iter()
                .map(|c| DocumentReference::new(Contract, &c.name, &c.tag, c.sha256.as_deref()))
        });
        let pairings =
            depends_on.into_iter().flat_map(|d| {
                d.pairings
                    .iter()
                    .map(|p| DocumentReference::new(Pairing, &p.name, &p.tag, p.sha256.as_deref()))
                    .chain(d.pairing_observers.iter().map(|o| {
                        DocumentReference::new(Pairing, &o.name, &o.tag, o.sha256.as_deref())
                    }))
            });
        implements.chain(contracts).chain(pairings)
    }
}

/// The kind of a document that a manifest names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DocumentKind {
    Contract,
    Pairing,
}

impl fmt::Display for DocumentKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Contract => "contract",
            Self::Pairing => "pairing",
        })
    }
}

/// One reference of a manifest to a document: its kind, its name, its tag
/// and the optional `sha256` pin that the author wrote for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentReference<'a> {
    pub kind: DocumentKind,
    pub name: &'a str,
    pub tag: &'a str,
    pub sha256: Option<&'a str>,
}

impl<'a> DocumentReference<'a> {
    fn new(kind: DocumentKind, name: &'a Name, tag: &'a str, sha256: Option<&'a str>) -> Self {
        Self {
            kind,
            name: name.as_str(),
            tag,
            sha256,
        }
    }
}

// The blocked-mount-path list and predicate live in the sibling `mount_policy`
// module so this crate (config-parse-time validation) and `containers` (Lima YAML
// mutation) share one source of truth. Re-exported as
// `config::node::is_blocked_mount_source`, part of this crate's public API.
pub use super::mount_policy::is_blocked_mount_source;

use super::apptainer_run_args::ApptainerRunArgs;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerConfig {
    pub def_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apptainer_build_extra_args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apptainer_run_extra_args: Option<ApptainerRunArgs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lima_shell_extra_args: Option<Vec<String>>,
}

/// What opens a reference to a parameter of the node, in a mount path and in
/// the `rate_hz` of an emitted topic. A `}` closes it.
pub(super) const PARAMETER_REFERENCE_OPEN: &str = "${parameters:";

/// Extract all `${parameters:...}` references from a mount path string.
///
/// Returns the dot-path portion of each reference (e.g., `"device_path"` or
/// `"video.device_path"`).
fn extract_parameter_refs(mount_path: &str) -> Vec<&str> {
    let mut refs = Vec::new();
    let mut remaining = mount_path;
    while let Some(start) = remaining.find(PARAMETER_REFERENCE_OPEN) {
        let after_prefix = &remaining[start + PARAMETER_REFERENCE_OPEN.len()..];
        let Some(end) = after_prefix.find('}') else {
            break;
        };
        refs.push(&after_prefix[..end]);
        remaining = &after_prefix[end + 1..];
    }
    refs
}

impl ContainerConfig {
    /// Validate `mount_paths`, rejecting top-level system directories as mount sources.
    ///
    /// Mount paths whose source contains `${parameters:...}` are skipped because
    /// the actual host path is not known until runtime.
    ///
    /// Returns `Err((invalid_path, blocked_list_display))` on the first invalid path found.
    pub fn validate(&self) -> Result<(), (String, String)> {
        let Some(mount_paths) = &self.mount_paths else {
            return Ok(());
        };
        for mount in mount_paths {
            // Parse "host_path:container_path[:options]" and validate only the source (host) path.
            let src = mount.split(':').next().unwrap_or(mount);
            // Skip blocked-path check when the source contains parameter references
            // (the actual path is resolved at runtime).
            if src.contains(PARAMETER_REFERENCE_OPEN) {
                continue;
            }
            if is_blocked_mount_source(src) {
                return Err((
                    mount.clone(),
                    super::mount_policy::blocked_mount_paths_display(),
                ));
            }
        }
        Ok(())
    }

    /// Validate that `${parameters:...}` references in `mount_paths` point to existing
    /// string-typed parameters in the schema.
    ///
    /// Returns `Err((ref_path, reason))` on the first invalid reference found.
    pub fn validate_parameter_refs(
        &self,
        parameters: &ParameterSchema,
    ) -> Result<(), (String, String)> {
        let Some(mount_paths) = &self.mount_paths else {
            return Ok(());
        };
        for mount in mount_paths {
            for ref_path in extract_parameter_refs(mount) {
                match resolve_parameter_path(parameters, ref_path) {
                    None => {
                        return Err((
                            ref_path.to_owned(),
                            "parameter not found in schema".to_owned(),
                        ));
                    }
                    Some(ParameterSpec::Primitive {
                        kind: TypeToken::String,
                        ..
                    }) => {
                        // Valid: a string-typed parameter.
                    }
                    Some(spec) => {
                        return Err((
                            ref_path.to_owned(),
                            format!(
                                "parameter must be of type \"string\", found \"{}\"",
                                parameter_spec_display(spec)
                            ),
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Human-readable display for a [`ParameterSpec`], used in the error
/// messages of a parameter reference.
pub(super) fn parameter_spec_display(spec: &ParameterSpec) -> &'static str {
    match spec {
        ParameterSpec::Primitive { kind, .. } => type_token_name(kind),
        ParameterSpec::Array { .. } => "array",
        ParameterSpec::Group(_) => "object",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Interfaces {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topics: Option<TopicInterfaces>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub services: Option<ServiceInterfaces>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actions: Option<ActionInterfaces>,
}

impl Interfaces {
    /// The produced (emits/exposes) entries of `kind`, projected to
    /// `(link_id, name)` pairs: the shared traversal used by parse-time
    /// and plan-phase validation. Only the requested kind's section
    /// contributes entries; the chain over all three exists to give the
    /// arms a single concrete iterator type.
    pub fn produced(&self, kind: InterfaceKind) -> impl Iterator<Item = (Option<&str>, &str)> {
        let (topics, services, actions): (&[EmittedTopic], &[ExposedService], &[ExposedAction]) =
            match kind {
                InterfaceKind::Topic => (self.emitted_topics(), &[], &[]),
                InterfaceKind::Service => (&[], self.exposed_services(), &[]),
                InterfaceKind::Action => (&[], &[], self.exposed_actions()),
            };
        topics
            .iter()
            .map(|e| (e.link_id(), e.name()))
            .chain(services.iter().map(|e| (e.link_id(), e.name())))
            .chain(actions.iter().map(|e| (e.link_id(), e.name())))
    }

    /// The consumed entries of `kind`, projected to `(link_id, name,
    /// refines)`, where `refines` says the entry carries a `refine` block, which
    /// parse-time validation checks against the slot it names. Same shape as
    /// [`Interfaces::produced`].
    pub fn consumed(&self, kind: InterfaceKind) -> impl Iterator<Item = (&str, &str, bool)> {
        let (topics, services, actions): (&[ConsumedTopic], &[ConsumedService], &[ConsumedAction]) =
            match kind {
                InterfaceKind::Topic => (self.consumed_topics(), &[], &[]),
                InterfaceKind::Service => (&[], self.consumed_services(), &[]),
                InterfaceKind::Action => (&[], &[], self.consumed_actions()),
            };
        topics
            .iter()
            .map(|c| (c.link_id.as_str(), c.name.as_str(), c.refine.is_some()))
            .chain(
                services
                    .iter()
                    .map(|c| (c.link_id.as_str(), c.name.as_str(), c.refine.is_some())),
            )
            .chain(
                actions
                    .iter()
                    .map(|c| (c.link_id.as_str(), c.name.as_str(), c.refine.is_some())),
            )
    }

    /// The natively-declared entries of `topics.emits`: the node owns these
    /// shapes. Document-backed entries are skipped: their shapes live in the
    /// contract or pairing document the entry's slot resolves to.
    pub fn native_emits(&self) -> impl Iterator<Item = &NativeEmittedTopic> {
        self.emitted_topics().iter().filter_map(|e| e.as_native())
    }

    /// The natively-declared entries of `services.exposes`. Same
    /// native-only contract as [`Interfaces::native_emits`].
    pub fn native_service_exposes(&self) -> impl Iterator<Item = &NativeExposedService> {
        self.exposed_services().iter().filter_map(|e| e.as_native())
    }

    /// The natively-declared entries of `actions.exposes`. Same
    /// native-only contract as [`Interfaces::native_emits`].
    pub fn native_action_exposes(&self) -> impl Iterator<Item = &NativeExposedAction> {
        self.exposed_actions().iter().filter_map(|e| e.as_native())
    }

    /// Every document-backed produced entry across the three sections,
    /// tagged as the [`LinkedMember`] of the section it is declared under:
    /// the single traversal for the `manifest.implements` resolution and
    /// coverage checks, and for the pairing emit-coverage check.
    ///
    /// Both slot kinds are yielded: callers that care about only one
    /// partition the stream by looking each `link_id` up in the manifest.
    pub fn linked_entries(&self) -> impl Iterator<Item = LinkedMember<'_>> {
        let topics = self
            .emitted_topics()
            .iter()
            .filter_map(|e| e.as_linked())
            .map(LinkedMember::Topic);
        let services = self
            .exposed_services()
            .iter()
            .filter_map(|e| e.as_linked())
            .map(LinkedMember::Service);
        let actions = self
            .exposed_actions()
            .iter()
            .filter_map(|e| e.as_linked())
            .map(LinkedMember::Action);
        topics.chain(services).chain(actions)
    }

    /// The `topics.emits` entries, empty when the section or the list is
    /// absent. The five accessors below read their sections the same way.
    pub fn emitted_topics(&self) -> &[EmittedTopic] {
        self.topics
            .as_ref()
            .and_then(|topics| topics.emits.as_deref())
            .unwrap_or_default()
    }

    pub fn consumed_topics(&self) -> &[ConsumedTopic] {
        self.topics
            .as_ref()
            .and_then(|topics| topics.consumes.as_deref())
            .unwrap_or_default()
    }

    fn exposed_services(&self) -> &[ExposedService] {
        self.services
            .as_ref()
            .and_then(|services| services.exposes.as_deref())
            .unwrap_or_default()
    }

    fn consumed_services(&self) -> &[ConsumedService] {
        self.services
            .as_ref()
            .and_then(|services| services.consumes.as_deref())
            .unwrap_or_default()
    }

    fn exposed_actions(&self) -> &[ExposedAction] {
        self.actions
            .as_ref()
            .and_then(|actions| actions.exposes.as_deref())
            .unwrap_or_default()
    }

    fn consumed_actions(&self) -> &[ConsumedAction] {
        self.actions
            .as_ref()
            .and_then(|actions| actions.consumes.as_deref())
            .unwrap_or_default()
    }
}

/// Puts a value into canonical form so that derived `PartialEq` becomes
/// order-independent: vecs are sorted by name, `IndexMap` keys are sorted
/// recursively, and `Some(default)` is collapsed to `None`.
trait Normalize {
    fn normalize(&mut self);

    fn normalized(mut self) -> Self
    where
        Self: Sized,
    {
        self.normalize();
        self
    }
}

fn normalize_schema_map(map: &mut IndexMap<String, SchemaType>) {
    for value in map.values_mut() {
        value.normalize();
    }
    map.sort_keys();
}

fn normalize_opt<T: Normalize>(opt: &mut Option<T>) {
    if let Some(inner) = opt.as_mut() {
        inner.normalize();
    }
}

fn normalize_opt_default<T: Normalize + Default + PartialEq>(opt: &mut Option<T>) {
    if let Some(inner) = opt.as_mut() {
        inner.normalize();
        let mut def = T::default();
        def.normalize();
        if *inner == def {
            *opt = None;
        }
    }
}

fn normalize_opt_vec<T: Normalize>(
    opt: &mut Option<Vec<T>>,
    cmp: impl Fn(&T, &T) -> std::cmp::Ordering,
) {
    if let Some(items) = opt.as_mut() {
        for item in items.iter_mut() {
            item.normalize();
        }
        items.sort_by(|a, b| cmp(a, b));
        if items.is_empty() {
            *opt = None;
        }
    }
}

impl Normalize for SchemaType {
    fn normalize(&mut self) {
        match self {
            Self::Type(_) | Self::Primitive(_) => {}
            Self::Array(arr) => arr.items.normalize(),
            Self::Object(obj) => normalize_schema_map(&mut obj.fields),
        }
    }
}

impl Normalize for MessageFormat {
    fn normalize(&mut self) {
        normalize_schema_map(&mut self.0);
    }
}

impl Normalize for FieldRefinement {
    fn normalize(&mut self) {
        match self {
            Self::Length(_) => {}
            Self::Items(nested) | Self::Object(nested) => nested.normalize(),
        }
    }
}

impl Normalize for FormatRefinement {
    fn normalize(&mut self) {
        for value in self.0.values_mut() {
            value.normalize();
        }
        self.0.sort_keys();
    }
}

impl Normalize for TopicRefinement {
    fn normalize(&mut self) {
        self.message_format.normalize();
    }
}

impl Normalize for ServiceRefinement {
    fn normalize(&mut self) {
        normalize_opt(&mut self.request_message_format);
        normalize_opt(&mut self.response_message_format);
    }
}

impl Normalize for ResultServiceRefinement {
    fn normalize(&mut self) {
        self.response_message_format.normalize();
    }
}

impl Normalize for ActionRefinement {
    fn normalize(&mut self) {
        normalize_opt(&mut self.goal_service);
        normalize_opt(&mut self.feedback_topic);
        normalize_opt(&mut self.result_service);
    }
}

impl<T: Normalize> Normalize for Box<T> {
    fn normalize(&mut self) {
        (**self).normalize();
    }
}

impl<R: Normalize> Normalize for LinkedEntry<R> {
    fn normalize(&mut self) {
        normalize_opt(&mut self.refine);
    }
}

impl Normalize for LinkedTopic {
    fn normalize(&mut self) {
        normalize_opt(&mut self.refine);
    }
}

impl Normalize for EmittedTopic {
    fn normalize(&mut self) {
        match self {
            Self::Linked(linked) => linked.normalize(),
            Self::Native(native) => normalize_opt(&mut native.message_format),
        }
    }
}

impl Normalize for ConsumedTopic {
    fn normalize(&mut self) {
        normalize_opt(&mut self.refine);
    }
}

impl Normalize for ExposedService {
    fn normalize(&mut self) {
        match self {
            Self::Linked(linked) => linked.normalize(),
            Self::Native(native) => {
                normalize_opt(&mut native.request_message_format);
                normalize_opt(&mut native.response_message_format);
            }
        }
    }
}

impl Normalize for ConsumedService {
    fn normalize(&mut self) {
        normalize_opt(&mut self.refine);
    }
}

impl Normalize for ConsumedAction {
    fn normalize(&mut self) {
        normalize_opt(&mut self.refine);
    }
}

impl Normalize for GoalServiceEndpoint {
    fn normalize(&mut self) {
        normalize_opt(&mut self.request_message_format);
        normalize_opt(&mut self.response_message_format);
    }
}

impl Normalize for ResultServiceEndpoint {
    fn normalize(&mut self) {
        normalize_opt(&mut self.response_message_format);
    }
}

impl Normalize for ActionTopicEndpoint {
    fn normalize(&mut self) {
        self.message_format.normalize();
    }
}

impl Normalize for ExposedAction {
    fn normalize(&mut self) {
        match self {
            Self::Linked(linked) => linked.normalize(),
            Self::Native(native) => {
                normalize_opt(&mut native.goal_service);
                normalize_opt(&mut native.feedback_topic);
                normalize_opt(&mut native.result_service);
            }
        }
    }
}

impl Normalize for TopicInterfaces {
    fn normalize(&mut self) {
        normalize_opt_vec(&mut self.emits, |a, b| {
            a.name()
                .cmp(b.name())
                .then_with(|| format!("{a:?}").cmp(&format!("{b:?}")))
        });
        normalize_opt_vec(&mut self.consumes, |a, b| {
            a.name.cmp(&b.name).then_with(|| a.link_id.cmp(&b.link_id))
        });
    }
}

impl Normalize for ServiceInterfaces {
    fn normalize(&mut self) {
        normalize_opt_vec(&mut self.exposes, |a, b| {
            a.name()
                .cmp(b.name())
                .then_with(|| format!("{a:?}").cmp(&format!("{b:?}")))
        });
        normalize_opt_vec(&mut self.consumes, |a, b| {
            a.name.cmp(&b.name).then_with(|| a.link_id.cmp(&b.link_id))
        });
    }
}

impl Normalize for ActionInterfaces {
    fn normalize(&mut self) {
        normalize_opt_vec(&mut self.exposes, |a, b| {
            a.name()
                .cmp(b.name())
                .then_with(|| format!("{a:?}").cmp(&format!("{b:?}")))
        });
        normalize_opt_vec(&mut self.consumes, |a, b| {
            a.name.cmp(&b.name).then_with(|| a.link_id.cmp(&b.link_id))
        });
    }
}

impl Normalize for Interfaces {
    fn normalize(&mut self) {
        normalize_opt_default(&mut self.topics);
        normalize_opt_default(&mut self.services);
        normalize_opt_default(&mut self.actions);
    }
}

impl Interfaces {
    /// Compares two `Interfaces` for equivalence, ignoring the order of items
    /// within each list and the order of fields within message formats.
    pub fn matches_unordered(&self, other: &Self) -> bool {
        self.clone().normalized() == other.clone().normalized()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    #[test]
    fn extract_parameter_refs_pulls_each_dot_path() {
        // No references -> empty.
        assert!(extract_parameter_refs("/data/output").is_empty());
        // A single bare reference.
        assert_eq!(
            extract_parameter_refs("${parameters:device_path}"),
            vec!["device_path"]
        );
        // Multiple references (one nested dot-path) embedded between literals.
        assert_eq!(
            extract_parameter_refs(
                "/mnt/${parameters:video.device_path}:/in/${parameters:out_dir}"
            ),
            vec!["video.device_path", "out_dir"]
        );
        // An unterminated reference (no closing brace) is ignored, not partial.
        assert!(extract_parameter_refs("${parameters:oops").is_empty());
    }

    #[test]
    fn consumed_topic_linked_link_id_is_required() {
        let valid = r#"{ link_id: "uvc_camera", name: "video_stream" }"#;
        let topic: ConsumedTopic = serde_json5::from_str(valid).expect("valid topic should parse");
        assert_eq!(topic.link_id, "uvc_camera");
        assert_eq!(topic.name, "video_stream");

        let empty_link_id = r#"{ link_id: "", name: "video_stream" }"#;
        serde_json5::from_str::<ConsumedTopic>(empty_link_id).unwrap_err();

        let missing_name = r#"{ link_id: "uvc_camera", name: "" }"#;
        serde_json5::from_str::<ConsumedTopic>(missing_name).unwrap_err();

        let whitespace_only = r#"{ link_id: "   ", name: "video_stream" }"#;
        serde_json5::from_str::<ConsumedTopic>(whitespace_only).unwrap_err();

        let punctuation_only = r#"{ link_id: "--", name: "video_stream" }"#;
        serde_json5::from_str::<ConsumedTopic>(punctuation_only).unwrap_err();

        let missing_name_field = r#"{ link_id: "uvc_camera" }"#;
        serde_json5::from_str::<ConsumedTopic>(missing_name_field).unwrap_err();

        let trimmed = r#"{ link_id: " uvc_camera ", name: " video_stream " }"#;
        let topic: ConsumedTopic =
            serde_json5::from_str(trimmed).expect("whitespace should be trimmed");
        assert_eq!(topic.link_id, "uvc_camera");
        assert_eq!(topic.name, "video_stream");
    }

    #[test]
    fn consumed_topic_rejects_external_shape() {
        // A consumed topic always names the slot it consumes from. An entry
        // with an inline message_format and no link_id must fail to parse as
        // a consumed topic (message_format is an unknown field, link_id is
        // required).
        let external_shape = r#"{ name: "cmd_vel", description: "A test member.", message_format: { linear_x: "f64", angular_z: "f64" } }"#;
        assert!(
            serde_json5::from_str::<ConsumedTopic>(external_shape).is_err(),
            "external-shaped topic (no link_id, inline message_format) should be rejected"
        );

        // name-only (no link_id) must also fail.
        let name_only = r#"{ name: "cmd_vel", description: "A test member." }"#;
        assert!(
            serde_json5::from_str::<ConsumedTopic>(name_only).is_err(),
            "name-only (no link_id) should fail"
        );
    }

    #[test]
    fn consumed_topic_rejects_unknown_fields() {
        // A linked consumed topic with an extra message_format must fail rather
        // than silently dropping the field.
        let linked_with_extra = r#"{
            link_id: "camera",
            name: "video_stream",
            message_format: { x: "f64" }
        }"#;
        assert!(
            serde_json5::from_str::<ConsumedTopic>(linked_with_extra).is_err(),
            "consumed topic with extra message_format should be rejected"
        );
    }

    #[test]
    fn consumed_topic_refuses_retention() {
        let error = serde_json5::from_str::<ConsumedTopic>(
            r#"{ link_id: "camera", name: "video_stream", retention: { latest: 1 } }"#,
        )
        .expect_err("a topic's producer declares its retention");
        serde_json5::from_str::<ConsumedTopic>(
            r#"{ link_id: "camera", name: "video_stream", retention: null }"#,
        )
        .expect_err("a null is a present key");
        assert!(
            error.to_string().contains(
                "consumed topic `video_stream` (link_id `camera`) must not carry `retention`: \
                 the topic's producer declares it, in its `topics.emits` entry or its contract, \
                 and a pairing topic is live only"
            ),
            "{error}"
        );
    }

    #[test]
    fn consumed_topic_refuses_a_rate() {
        let error = serde_json5::from_str::<ConsumedTopic>(
            r#"{ link_id: "camera", name: "video_stream", rate_hz: 30 }"#,
        )
        .expect_err("a topic's producer declares its rate");
        serde_json5::from_str::<ConsumedTopic>(
            r#"{ link_id: "camera", name: "video_stream", rate_hz: null }"#,
        )
        .expect_err("a null is a present key");
        assert!(
            error.to_string().contains(
                "consumed topic `video_stream` (link_id `camera`) must not carry `rate_hz`: \
                 the topic's producer declares the rate at which it publishes, in its \
                 `topics.emits` entry, its contract or its pairing"
            ),
            "{error}"
        );
    }

    #[test]
    fn consumed_service_link_id_is_required() {
        let with_link_id = r#"{ link_id: "uvc_camera", name: "enable_camera" }"#;
        let service: ConsumedService =
            serde_json5::from_str(with_link_id).expect("service with link_id should parse");
        assert_eq!(service.link_id, "uvc_camera");

        let trimmed = r#"{ link_id: "  uvc_camera  ", name: "enable_camera" }"#;
        let service: ConsumedService =
            serde_json5::from_str(trimmed).expect("whitespace should be trimmed");
        assert_eq!(service.link_id, "uvc_camera");

        let without_link_id = r#"{ name: "enable_camera", description: "A test member." }"#;
        serde_json5::from_str::<ConsumedService>(without_link_id).unwrap_err();

        let blank_link_id = r#"{ link_id: "   ", name: "enable_camera" }"#;
        serde_json5::from_str::<ConsumedService>(blank_link_id).unwrap_err();
    }

    #[test]
    fn exposed_action_supports_optional_payloads() {
        let json5 = r#"{
            name: "move_arm",
            description: "A test member.",
            goal_service: {
                request_message_format: {
                    feedback_frequency: "u32",
                    desired_position: { $type: "array", $items: "f64", $length: 3 },
                    desired_orientation: { $type: "array", $items: "f64", $length: 4 },
                },
                response_message_format: {
                    accepted: "bool",
                },
            },
            result_service: {
                response_message_format: {
                    success: "bool",
                    message: "string",
                    final_joint_positions: { $type: "array", $items: "f64" },
                    final_ee_position: { $type: "array", $items: "f64", $length: 3 },
                    action_time: "f64",
                },
            },
        }"#;

        let action: ExposedAction =
            serde_json5::from_str(json5).expect("action with omitted optional payloads must parse");

        assert_eq!(action.name(), "move_arm");
        let action = action.as_native().expect("no link_id means native");
        assert!(
            action.feedback_topic.is_none(),
            "feedback_topic is optional"
        );

        let result = action
            .result_service
            .as_ref()
            .expect("result_service is present");
        assert!(
            result.response_message_format.is_some(),
            "result_service.response_message_format was provided"
        );

        let goal = action
            .goal_service
            .as_ref()
            .expect("goal_service is present");
        assert!(goal.request_message_format.is_some());
        assert!(goal.response_message_format.is_some());
    }

    #[test]
    fn result_service_accepts_only_a_response_payload() {
        let json5 = r#"{
            name: "perform_scan",
            description: "A test member.",
            result_service: {
                response_message_format: {
                    success: "bool",
                },
            },
        }"#;

        let action: ExposedAction = serde_json5::from_str(json5)
            .expect("result_service with only a response payload must parse");
        let action = action.as_native().expect("no link_id means native");
        let result = action
            .result_service
            .as_ref()
            .expect("result_service is present");
        assert!(result.response_message_format.is_some());
    }

    #[test]
    fn result_service_rejects_a_declared_request_message_format() {
        // The action protocol has no user-defined result request: `get_result`
        // is correlated by the framework-owned `goal_id`. Declaring one must
        // fail at parse time rather than being silently ignored.
        let json5 = r#"{
            name: "perform_scan",
            description: "A test member.",
            result_service: {
                request_message_format: {
                    include_diagnostics: "bool",
                },
                response_message_format: {
                    success: "bool",
                },
            },
        }"#;

        let err = serde_json5::from_str::<ExposedAction>(json5)
            .expect_err("result_service.request_message_format must be rejected");
        let message = err.to_string();
        // The message names the offending field and shows the result endpoint's
        // only supported field, so the `result_service` context is unambiguous.
        assert!(
            message.contains("request_message_format"),
            "error should name the rejected field, got: {message}"
        );
        assert!(
            message.contains("response_message_format"),
            "error should point to the supported result payload, got: {message}"
        );
    }

    #[test]
    fn exposed_action_rejects_empty_message_format_object() {
        let json5 = r#"{
            name: "calibrate",
            description: "A test member.",
            goal_service: {
                request_message_format: {},
                response_message_format: { accepted: "bool" },
            },
        }"#;

        let err = serde_json5::from_str::<ExposedAction>(json5)
            .expect_err("empty `{}` message format must be rejected");
        assert!(
            err.to_string().contains("cannot be empty"),
            "error should explain the empty format, got: {err}"
        );
    }

    #[test]
    fn type_tokens_in_message_format() {
        // A snippet similar to the camera stream message_format
        let json5 = r#"{
            header: { $type: "object", stamp: "time", frame_id: "u32" },
            encoding: "string",
            width: "u32",
            height: "u32",
            image: { $type: "array", $items: "u8", $length: 3 }
        }"#;

        let mf: MessageFormat = serde_json5::from_str(json5).unwrap();

        // header.stamp
        match mf.0.get("header").unwrap() {
            SchemaType::Object(object) => {
                assert_eq!(object.kind, ObjectKind::Object);
                let map = &object.fields;
                assert_matches!(map.get("stamp"), Some(SchemaType::Type(TypeToken::Time)));
                assert_matches!(map.get("frame_id"), Some(SchemaType::Type(TypeToken::U32)));
            }
            _ => panic!("header should be an object"),
        }

        // encoding
        assert_matches!(
            mf.0.get("encoding"),
            Some(SchemaType::Type(TypeToken::String))
        );
        // dimensions
        assert_matches!(mf.0.get("width"), Some(SchemaType::Type(TypeToken::U32)));
        assert_matches!(mf.0.get("height"), Some(SchemaType::Type(TypeToken::U32)));

        // image array of tokens
        match mf.0.get("image").unwrap() {
            SchemaType::Array(array) => {
                assert_eq!(array.kind, ArrayKind::Array);
                assert_matches!(&*array.items, SchemaType::Type(TypeToken::U8));
                assert_eq!(array.length, Some(3));
            }
            _ => panic!("image should be an array"),
        }

        // Round-trip: ensure tokens serialize back to canonical strings
        let out = serde_json5::to_string(&mf).unwrap();
        assert!(out.contains("\"u8\""));
        assert!(out.contains("\"u32\""));
        assert!(out.contains("\"time\""));
        assert!(out.contains("\"string\""));
        assert!(out.contains("\"$type\":\"array\""));
    }

    #[test]
    fn object_schema_implies_type_when_omitted() {
        let json5 = r#"{
            header: { stamp: "time", frame_id: "u32" }
        }"#;

        let parsed: MessageFormat = serde_json5::from_str(json5).expect("should parse");
        let SchemaType::Object(obj) = &parsed.0["header"] else {
            panic!("expected Object");
        };
        assert_eq!(obj.fields["stamp"], SchemaType::Type(TypeToken::Time));
        assert_eq!(obj.fields["frame_id"], SchemaType::Type(TypeToken::U32));
    }

    #[test]
    fn object_fields_can_be_arrays() {
        let json5 = r#"{
            header: {
                $type: "object",
                data: { $type: "array", $items: "u8" }
            }
        }"#;

        let parsed: MessageFormat = serde_json5::from_str(json5).expect("should parse");
        let header = &parsed.0["header"];
        let SchemaType::Object(obj) = header else {
            panic!("expected Object");
        };
        let SchemaType::Array(arr) = &obj.fields["data"] else {
            panic!("expected Array");
        };
        assert_eq!(*arr.items, SchemaType::Type(TypeToken::U8));
    }

    #[test]
    fn object_fields_can_be_objects() {
        let json5 = r#"{
            outer: {
                $type: "object",
                inner: { $type: "object", value: "u32" }
            }
        }"#;

        let parsed: MessageFormat = serde_json5::from_str(json5).expect("should parse");
        let SchemaType::Object(outer) = &parsed.0["outer"] else {
            panic!("expected Object");
        };
        let SchemaType::Object(inner) = &outer.fields["inner"] else {
            panic!("expected nested Object");
        };
        assert_eq!(inner.fields["value"], SchemaType::Type(TypeToken::U32));
    }

    /// Array items can be objects, with the item `$type: "object"` written out
    /// or left implied.
    #[test]
    fn array_items_can_be_objects() {
        let with_object_type = r#"{
            frames: {
                $type: "array",
                $items: {
                    $type: "object",
                    name: "string",
                    parent: "string",
                    position: {
                        $type: "array",
                        $items: "i32",
                        $length: 3
                    },
                    orientation: {
                        $type: "array",
                        $items: "i32",
                        $length: 4
                    },
                },
            }
        }"#;
        let without_object_type = r#"{
            frames: {
                $type: "array",
                $items: {
                    // $type: "object", This one is optional here since it's automatically implied
                    name: "string",
                    parent: "string",
                    position: {
                        $type: "array",
                        $items: "i32",
                        $length: 3
                    },
                    orientation: {
                        $type: "array",
                        $items: "i32",
                        $length: 4
                    },
                },
            }
        }"#;

        for (case, json5) in [
            ("with object type", with_object_type),
            ("without object type", without_object_type),
        ] {
            let parsed: MessageFormat = serde_json5::from_str(json5)
                .unwrap_or_else(|error| panic!("{case}: should parse: {error}"));
            let SchemaType::Array(frames_arr) = &parsed.0["frames"] else {
                panic!("{case}: expected Array");
            };
            assert!(frames_arr.length.is_none(), "{case}");

            let SchemaType::Object(frame_obj) = frames_arr.items.as_ref() else {
                panic!("{case}: expected Object items");
            };
            assert_eq!(
                frame_obj.fields["name"],
                SchemaType::Type(TypeToken::String),
                "{case}"
            );
            assert_eq!(
                frame_obj.fields["parent"],
                SchemaType::Type(TypeToken::String),
                "{case}"
            );

            let SchemaType::Array(pos) = &frame_obj.fields["position"] else {
                panic!("{case}: expected Array for position");
            };
            assert_eq!(*pos.items, SchemaType::Type(TypeToken::I32), "{case}");
            assert_eq!(pos.length, Some(3), "{case}");

            let SchemaType::Array(orient) = &frame_obj.fields["orientation"] else {
                panic!("{case}: expected Array for orientation");
            };
            assert_eq!(*orient.items, SchemaType::Type(TypeToken::I32), "{case}");
            assert_eq!(orient.length, Some(4), "{case}");
        }
    }

    #[test]
    /// Verifies that a nested schema (array of objects containing a fixed-length array)
    /// survives a serialize → deserialize roundtrip without data loss.
    fn nested_schema_roundtrip() {
        let json5 = r#"{
            frames: {
                $type: "array",
                $items: {
                    $type: "object",
                    name: "string",
                    position: { $type: "array", $items: "f32", $length: 3 }
                }
            }
        }"#;

        let parsed: MessageFormat = serde_json5::from_str(json5).expect("should parse");
        let serialized = serde_json5::to_string(&parsed).expect("should serialize");
        let reparsed: MessageFormat = serde_json5::from_str(&serialized).expect("should re-parse");
        assert_eq!(parsed, reparsed);
    }

    /// A format that holds `field` under the key `maybe`, beside a required
    /// `count`, at each depth a field takes: the root, a nested object, and
    /// the objects an array holds.
    fn formats_with_maybe_at_every_depth(field: &str) -> [String; 3] {
        [
            format!("{{ maybe: {field}, count: \"u32\" }}"),
            format!("{{ pose: {{ $type: \"object\", maybe: {field}, count: \"u32\" }} }}"),
            format!(
                "{{ poses: {{ $type: \"array\", $items: {{ $type: \"object\", maybe: {field}, \
                 count: \"u32\" }} }} }}"
            ),
        ]
    }

    /// The fields that hold `maybe` in a format of
    /// [`formats_with_maybe_at_every_depth`].
    fn fields_holding_maybe(format: &MessageFormat) -> &IndexMap<String, SchemaType> {
        if format.0.contains_key("maybe") {
            return &format.0;
        }
        let (key, field) = format.0.get_index(0).expect("the format holds one field");
        match field {
            SchemaType::Object(object) => &object.fields,
            SchemaType::Array(ArraySchema { items, .. }) => match items.as_ref() {
                SchemaType::Object(object) => &object.fields,
                other => panic!("the items of `{key}` are an object, got {other:?}"),
            },
            other => panic!("`{key}` holds `maybe`, got {other:?}"),
        }
    }

    /// `string`, `bytes` and `time` encode as Cap'n Proto pointers, and an
    /// object or an array is a pointer too, so each is null when unset and
    /// can carry `$optional`, in whatever struct it sits, while its sibling
    /// stays required. Each round-trips with its `$optional`.
    #[test]
    fn optional_pointer_backed_fields_are_accepted_at_every_depth() {
        for field in [
            r#"{ $type: "string", $optional: true }"#,
            r#"{ $type: "bytes", $optional: true }"#,
            r#"{ $type: "time", $optional: true }"#,
            r#"{ $type: "object", $optional: true, x: "f64" }"#,
            r#"{ $type: "array", $items: "f64", $length: 4, $optional: true }"#,
        ] {
            for json5 in formats_with_maybe_at_every_depth(field) {
                let parsed = serde_json5::from_str::<MessageFormat>(&json5)
                    .unwrap_or_else(|err| panic!("`{json5}` must parse: {err}"));
                let fields = fields_holding_maybe(&parsed);
                assert!(fields["maybe"].is_optional(), "in `{json5}`");
                assert!(!fields["count"].is_optional(), "in `{json5}`");
                let serialized = serde_json5::to_string(&parsed).expect("serializes");
                let reparsed: MessageFormat =
                    serde_json5::from_str(&serialized).expect("re-parses");
                assert_eq!(parsed, reparsed, "`{json5}` round-trips");
            }
        }
    }

    /// A scalar has no presence on the wire, so `$optional` on it is refused
    /// in whatever struct it sits, and the error names its type and the
    /// optional object that holds such a value.
    #[test]
    fn optional_scalar_is_rejected_at_every_depth_naming_what_to_write() {
        for token in [
            "bool", "u8", "u16", "u32", "u64", "i8", "i16", "i32", "i64", "f32", "f64",
        ] {
            let field = format!(r#"{{ $type: "{token}", $optional: true }}"#);
            for json5 in formats_with_maybe_at_every_depth(&field) {
                let message = serde_json5::from_str::<MessageFormat>(&json5)
                    .expect_err("`$optional` on a scalar is refused")
                    .to_string();
                let advice = format!(
                    "Leave out `$optional`, or hold the value in an optional object: \
                     `{{ $type: \"object\", $optional: true, value: \"{token}\" }}`"
                );
                assert!(
                    message.contains(&format!("a field of type `{token}`"))
                        && message.contains(&advice),
                    "the error of `{json5}` names `{token}` and what to write, got: {message}"
                );
            }
        }
    }

    /// Each item of an array is present, so the refusal of `$optional` on
    /// the items, scalar or not, names the places that take it.
    #[test]
    fn optional_array_items_error_names_where_optional_goes() {
        for items in [
            r#"{ $type: "string", $optional: true }"#,
            r#"{ $type: "f64", $optional: true }"#,
        ] {
            let message = serde_json5::from_str::<MessageFormat>(&format!(
                "{{ values: {{ $type: \"array\", $items: {items} }} }}"
            ))
            .expect_err("`$optional` on array items is refused")
            .to_string();
            assert!(
                message.contains("Put `$optional` on the array, or on a field of its object items"),
                "for items `{items}`, got: {message}"
            );
        }
    }

    /// A string field can hold a closed set of values, and every field form
    /// can carry marks; both round-trip.
    #[test]
    fn enums_and_marks_parse_at_any_depth_and_round_trip() {
        let json5 = r#"{
            action: { $type: "string", $enum: ["join", "remove"], $marks: ["change_kind"] },
            items: {
                $type: "array",
                $marks: ["item_list"],
                $items: { $type: "string", $enum: ["cup", "plate"], $marks: ["item_id"] },
            },
            place: {
                $type: "object",
                $marks: ["location"],
                surface: { $type: "string", $marks: ["surface_id"] },
            },
        }"#;
        let parsed: MessageFormat = serde_json5::from_str(json5).expect("should parse");
        let SchemaType::Primitive(action) = &parsed.0["action"] else {
            panic!("`action` is a structured primitive");
        };
        assert_eq!(
            action.enum_values.as_ref().map(EnumValues::values),
            Some(["join".to_owned(), "remove".to_owned()].as_slice())
        );
        assert!(action.marks.contains("change_kind"));
        let SchemaType::Array(items) = &parsed.0["items"] else {
            panic!("`items` is an array");
        };
        assert!(items.marks.contains("item_list"));
        let SchemaType::Primitive(item) = items.items.as_ref() else {
            panic!("an item of `items` is a structured primitive");
        };
        assert!(item.marks.contains("item_id"));
        let SchemaType::Object(place) = &parsed.0["place"] else {
            panic!("`place` is an object");
        };
        assert!(place.marks.contains("location"));
        assert_eq!(place.fields.len(), 1, "`$marks` is not a field");

        let serialized = serde_json5::to_string(&parsed).expect("should serialize");
        let reparsed: MessageFormat = serde_json5::from_str(&serialized).expect("should re-parse");
        assert_eq!(parsed, reparsed);
    }

    /// Each problem of an enum, a mark or a modifier is refused with its own
    /// message, inside nested objects and array items too.
    #[test]
    fn a_bad_enum_mark_or_modifier_is_refused_with_its_reason() {
        for (json5, expected) in [
            (
                r#"{ count: { $type: "u32", $enum: ["a"] } }"#,
                "`$enum` is only for a `string` field, and this field is a `u32`",
            ),
            (
                r#"{ kind: { $type: "string", $enum: [] } }"#,
                "lists no value",
            ),
            (
                r#"{ kind: { $type: "string", $enum: ["a", "a"] } }"#,
                "value \"a\" twice",
            ),
            (
                r#"{ place: { $type: "object", inner: { $type: "string", $marks: ["Bad"] } } }"#,
                "field `inner`: invalid mark name \"Bad\"",
            ),
            (
                r#"{ list: { $type: "array", $items: { $type: "string", $marks: [] } } }"#,
                "leave it out",
            ),
            (
                r#"{ place: { $type: "object", $label: "x", inner: "string" } }"#,
                "unknown modifier `$label` on an object",
            ),
            (
                r#"{ name: { $type: "string", $label: "x" } }"#,
                "unknown field `$label`",
            ),
        ] {
            let error = serde_json5::from_str::<MessageFormat>(json5)
                .expect_err(json5)
                .to_string();
            assert!(
                error.contains(expected),
                "{json5}: expected {expected:?} in {error:?}"
            );
        }
    }

    #[test]
    fn empty_message_format_is_rejected() {
        let err = serde_json5::from_str::<MessageFormat>("{}")
            .expect_err("an empty message format must be rejected");
        assert!(
            err.to_string().contains("cannot be empty"),
            "error should explain the empty format, got: {err}"
        );
    }

    #[test]
    fn feedback_topic_requires_a_message_format() {
        let json5 = r#"{
            name: "move_arm",
            description: "A test member.",
            feedback_topic: { qos_profile: "sensor_data" }
        }"#;

        assert!(
            serde_json5::from_str::<ExposedAction>(json5).is_err(),
            "a declared feedback_topic must carry a message_format"
        );
    }

    #[test]
    fn feedback_topic_refuses_retention() {
        let error = serde_json5::from_str::<ExposedAction>(
            r#"{
                name: "move_arm",
                description: "A test member.",
                feedback_topic: { retention: { latest: 1 }, message_format: { progress: "f64" } }
            }"#,
        )
        .expect_err("action feedback is live only");
        serde_json5::from_str::<ExposedAction>(
            r#"{ name: "move_arm", description: "A test member.", feedback_topic: { retention: null, message_format: { progress: "f64" } } }"#,
        )
        .expect_err("a null is a present key");
        assert!(
            error.to_string().contains(
                "`feedback_topic` must not carry `retention`: action feedback is live only"
            ),
            "{error}"
        );
    }

    #[test]
    fn feedback_topic_rejects_an_empty_message_format() {
        let json5 = r#"{
            name: "move_arm",
            description: "A test member.",
            feedback_topic: { message_format: {} }
        }"#;

        let err = serde_json5::from_str::<ExposedAction>(json5)
            .expect_err("an empty feedback message_format must be rejected");
        assert!(
            err.to_string().contains("cannot be empty"),
            "error should explain the empty format, got: {err}"
        );
    }

    #[test]
    fn feedback_topic_with_a_message_format_parses() {
        let json5 = r#"{
            name: "move_arm",
            description: "A test member.",
            feedback_topic: {
                qos_profile: "sensor_data",
                message_format: { current_position: { $type: "array", $items: "i32", $length: 3 } }
            }
        }"#;

        let action: ExposedAction = serde_json5::from_str(json5).expect("should parse");
        let feedback = action
            .as_native()
            .expect("no link_id means native")
            .feedback_topic
            .as_ref()
            .expect("feedback_topic is present");
        assert_eq!(feedback.qos_profile, QoSProfile::SensorData);
        assert!(feedback.message_format.0.contains_key("current_position"));
    }

    /// Schemas that `MessageFormat` refuses: an array without `$type`,
    /// `$optional` on array items, arrays of arrays, and a description on
    /// array items.
    #[test]
    fn message_format_rejects_invalid_schemas() {
        for (json5, reason) in [
            (
                r#"{
                    image: { $items: "u8", $length: 3 }
                }"#,
                "array without type should fail parsing",
            ),
            (
                r#"{
                    values: {
                      $type: "array",
                      $items: {
                        $type: "string",
                        $optional: true
                      }
                    }
                }"#,
                "optional on array items should fail",
            ),
            (
                r#"{
                    data: {
                      $type: "array",
                      $items: {
                        $type: "array",
                        $items: "u8"
                      }
                    }
                }"#,
                "nested arrays (arrays of arrays) should fail",
            ),
            (
                r#"{
                    points: {
                      $type: "array",
                      $description: "The way.",
                      $items: {
                        $type: "object",
                        $description: "One point.",
                        z: "f64"
                      }
                    }
                }"#,
                "a description on array items should fail",
            ),
        ] {
            assert!(
                serde_json5::from_str::<MessageFormat>(json5).is_err(),
                "{reason}"
            );
        }
    }

    #[test]
    fn manifest_with_depends_on() {
        let json5 = r#"{
            name: "slam",
            tag: "v1",
            description: ["A test node."],
            depends_on: {
                nodes: [
                    { name: "lidar_driver", tag: "v1", link_id: "lidar" },
                    { name: "nav_system", tag: "v1", link_id: "navigation" }
                ]
            }
        }"#;
        let manifest: Manifest = serde_json5::from_str(json5).expect("should parse");
        let deps = manifest.depends_on.expect("depends_on should be Some");
        assert_eq!(deps.nodes.len(), 2);
        assert_eq!(deps.nodes[0].name.as_str(), "lidar_driver");
        assert_eq!(deps.nodes[0].tag, "v1");
        assert_eq!(deps.nodes[0].link_id, "lidar");
        assert_eq!(deps.nodes[1].name.as_str(), "nav_system");
        assert_eq!(deps.nodes[1].link_id, "navigation");
        assert!(deps.contracts.is_empty());
    }

    #[test]
    fn depends_on_with_contracts_full() {
        let json5 = r#"{
            nodes: [],
            contracts: [
                { name: "depth_camera", tag: "v1", sha256: "aaa", link_id: "depth_camera" }
            ]
        }"#;
        let deps: DependsOn = serde_json5::from_str(json5).expect("should parse");
        assert!(deps.nodes.is_empty());
        assert_eq!(deps.contracts.len(), 1);
        assert_eq!(deps.contracts[0].name.as_str(), "depth_camera");
        assert_eq!(deps.contracts[0].tag, "v1");
        assert_eq!(deps.contracts[0].link_id, "depth_camera");
        assert_eq!(deps.contracts[0].sha256.as_deref(), Some("aaa"));
    }

    #[test]
    fn depends_on_with_contracts_no_sha256() {
        let json5 = r#"{
            nodes: [],
            contracts: [
                { name: "depth_camera", tag: "v1", link_id: "depth_camera" }
            ]
        }"#;
        let deps: DependsOn = serde_json5::from_str(json5).expect("should parse");
        assert_eq!(deps.contracts.len(), 1);
        assert!(deps.contracts[0].sha256.is_none());
    }

    #[test]
    fn depends_on_contracts_rejects_incomplete_or_unknown_entries() {
        for entry in [
            r#"{ tag: "v1", link_id: "depth_camera" }"#,
            r#"{ name: "depth_camera", link_id: "depth_camera" }"#,
            r#"{ name: "depth_camera", tag: "v1" }"#,
            r#"{ name: "depth_camera", tag: "v1", link_id: "depth_camera", extra: "bad" }"#,
        ] {
            let json5 = format!(r"{{ nodes: [], contracts: [{entry}] }}");
            assert!(
                serde_json5::from_str::<DependsOn>(&json5).is_err(),
                "contracts entry should be rejected: {entry}"
            );
        }
    }

    #[test]
    fn depends_on_with_only_contracts() {
        let json5 = r#"{
            contracts: [
                { name: "uvc_camera", tag: "v1", link_id: "camera" }
            ]
        }"#;
        let deps: DependsOn = serde_json5::from_str(json5).expect("nodes should be optional");
        assert!(deps.nodes.is_empty());
        assert_eq!(deps.contracts.len(), 1);
        assert_eq!(deps.contracts[0].link_id, "camera");
    }

    /// `cardinality` parses on all four slot kinds that take it, with the
    /// same values and the same default of `one` when omitted.
    #[test]
    fn depends_on_cardinality_parses_on_every_slot_kind() {
        let json5 = r#"{
            nodes: [
                { name: "robot_arm", tag: "v1", link_id: "arms", cardinality: "one_or_more" },
                { name: "logger", tag: "v1", link_id: "log" }
            ],
            contracts: [
                { name: "uvc_camera", tag: "v1", link_id: "camera", cardinality: "zero_or_more" },
                { name: "depth_camera", tag: "v1", link_id: "depth", cardinality: "one" }
            ],
            pairings: [
                { name: "arm_link", tag: "v1", role: "arm", link_id: "controllers", cardinality: "zero_or_more" },
                { name: "arm_link", tag: "v1", role: "controller", link_id: "arm" }
            ],
            pairing_observers: [
                { name: "arm_link", tag: "v1", role: "arm", link_id: "watched", cardinality: "one_or_more" },
                { name: "arm_link", tag: "v1", role: "arm", link_id: "spare", cardinality: "zero_or_more" },
                { name: "arm_link", tag: "v1", role: "arm", link_id: "sole" }
            ]
        }"#;
        let deps: DependsOn = serde_json5::from_str(json5).expect("should parse");
        assert_eq!(deps.nodes[0].cardinality, Cardinality::OneOrMore);
        assert_eq!(
            deps.nodes[1].cardinality,
            Cardinality::One,
            "omitted cardinality defaults to one"
        );
        assert_eq!(deps.contracts[0].cardinality, Cardinality::ZeroOrMore);
        assert_eq!(deps.contracts[1].cardinality, Cardinality::One);
        assert_eq!(deps.pairings[0].cardinality, Cardinality::ZeroOrMore);
        assert_eq!(
            deps.pairings[1].cardinality,
            Cardinality::One,
            "a participant slot that omits cardinality holds exactly one pair"
        );
        assert_eq!(
            deps.pairing_observers[0].cardinality,
            Cardinality::OneOrMore
        );
        assert_eq!(
            deps.pairing_observers[1].cardinality,
            Cardinality::ZeroOrMore
        );
        assert_eq!(
            deps.pairing_observers[2].cardinality,
            Cardinality::One,
            "an observer that omits cardinality observes exactly one pairing"
        );
    }

    /// Only defined spellings parse, on every slot kind that takes the key.
    #[test]
    fn depends_on_cardinality_rejects_unknown_values() {
        for value in ["many", "two", "ONE_OR_MORE", ""] {
            let contract_json5 = format!(
                r#"{{
                    contracts: [
                        {{ name: "uvc_camera", tag: "v1", link_id: "camera", cardinality: "{value}" }}
                    ]
                }}"#
            );
            assert!(
                serde_json5::from_str::<DependsOn>(&contract_json5).is_err(),
                "cardinality `{value}` should be rejected on a contract slot"
            );

            let observer_json5 = format!(
                r#"{{
                    pairing_observers: [
                        {{ name: "arm_link", tag: "v1", role: "arm", link_id: "watch", cardinality: "{value}" }}
                    ]
                }}"#
            );
            assert!(
                serde_json5::from_str::<DependsOn>(&observer_json5).is_err(),
                "cardinality `{value}` should be rejected on an observer slot"
            );

            let participant_json5 = format!(
                r#"{{
                    pairings: [
                        {{ name: "arm_link", tag: "v1", role: "controller", link_id: "arm", cardinality: "{value}" }}
                    ]
                }}"#
            );
            assert!(
                serde_json5::from_str::<DependsOn>(&participant_json5).is_err(),
                "cardinality `{value}` should be rejected on a participant slot"
            );
        }
    }

    /// `zero_or_one` sizes any slot that takes at most one source or peer,
    /// whichever list declares it: an observer slot, a participant slot, a
    /// `depends_on.nodes` slot and a `depends_on.contracts` slot all parse it
    /// into the same variant.
    #[test]
    fn zero_or_one_parses_on_every_slot_kind_that_carries_a_cardinality() {
        let participant_json5 = r#"{
            pairings: [
                { name: "arm_link", tag: "v1", role: "controller", link_id: "arm", cardinality: "zero_or_one" }
            ]
        }"#;
        let deps: DependsOn = serde_json5::from_str(participant_json5).expect("should parse");
        assert_eq!(deps.pairings[0].cardinality, Cardinality::ZeroOrOne);

        let observer_json5 = r#"{
            pairing_observers: [
                { name: "arm_link", tag: "v1", role: "arm", link_id: "watch", cardinality: "zero_or_one" }
            ]
        }"#;
        let deps: DependsOn = serde_json5::from_str(observer_json5).expect("should parse");
        assert_eq!(
            deps.pairing_observers[0].cardinality,
            Cardinality::ZeroOrOne
        );

        let node_json5 = r#"{ nodes: [ { name: "arm", tag: "v1", link_id: "arm", cardinality: "zero_or_one" } ] }"#;
        let deps: DependsOn = serde_json5::from_str(node_json5).expect("should parse");
        assert_eq!(deps.nodes[0].cardinality, Cardinality::ZeroOrOne);

        let contract_json5 = r#"{ contracts: [ { name: "uvc_camera", tag: "v1", link_id: "camera", cardinality: "zero_or_one" } ] }"#;
        let deps: DependsOn = serde_json5::from_str(contract_json5).expect("should parse");
        assert_eq!(deps.contracts[0].cardinality, Cardinality::ZeroOrOne);
    }

    /// `zero_or_one` is not the default, so it round-trips explicitly, and the
    /// observer accessor shape follows `is_scalar` rather than `is_one`.
    #[test]
    fn zero_or_one_round_trips_and_is_scalar_shaped() {
        let slot: PairingObserverDependency = serde_json5::from_str(
            r#"{ name: "arm_link", tag: "v1", role: "arm", link_id: "watch", cardinality: "zero_or_one" }"#,
        )
        .unwrap();
        let serialized = serde_json5::to_string(&slot).unwrap();
        assert!(
            serialized.contains("\"cardinality\":\"zero_or_one\""),
            "zero_or_one must round-trip: {serialized}"
        );
        let reparsed: PairingObserverDependency = serde_json5::from_str(&serialized).unwrap();
        assert_eq!(reparsed.cardinality, Cardinality::ZeroOrOne);

        assert!(Cardinality::ZeroOrOne.is_scalar());
        assert!(Cardinality::One.is_scalar());
        assert!(!Cardinality::OneOrMore.is_scalar());
        assert!(!Cardinality::ZeroOrMore.is_scalar());
        assert!(
            !Cardinality::ZeroOrOne.is_one(),
            "`zero_or_one` is not the default, so it serializes"
        );
        assert!(
            !Cardinality::ZeroOrOne.allows_empty(),
            "an omitted `zero_or_one` slot stays uncovered: only a written vacancy empties it"
        );
        assert!(Cardinality::ZeroOrOne.admits(0) && Cardinality::ZeroOrOne.admits(1));
        assert!(!Cardinality::ZeroOrOne.admits(2));

        // A seed is sized by the ceiling alone, which is what separates a slot
        // whose whole set is known up front from a pairing slot whose pairs
        // arrive after it starts.
        assert!(
            !Cardinality::OneOrMore.admits(0),
            "a whole set of none does not satisfy a floor of one"
        );
        assert!(
            Cardinality::OneOrMore.admits_pairs(0),
            "a floored pairing slot still seeds empty and is paired after Running"
        );
        assert!(Cardinality::One.admits_pairs(0) && Cardinality::One.admits_pairs(1));
        assert!(
            !Cardinality::One.admits_pairs(2),
            "a scalar slot cannot seed two pairs whatever the floor"
        );
    }

    /// An omitted cardinality is not serialized (existing manifests stay
    /// byte-identical) and an explicit non-default value round-trips.
    #[test]
    fn depends_on_cardinality_serialization_round_trip() {
        let default_dep: NodeDependency =
            serde_json5::from_str(r#"{ name: "logger", tag: "v1", link_id: "log" }"#).unwrap();
        let serialized = serde_json5::to_string(&default_dep).unwrap();
        assert!(
            !serialized.contains("cardinality"),
            "default cardinality must not be serialized: {serialized}"
        );

        let multi_dep: ContractDependency = serde_json5::from_str(
            r#"{ name: "uvc_camera", tag: "v1", link_id: "camera", cardinality: "one_or_more" }"#,
        )
        .unwrap();
        let serialized = serde_json5::to_string(&multi_dep).unwrap();
        assert!(
            serialized.contains("\"cardinality\":\"one_or_more\""),
            "non-default cardinality must round-trip: {serialized}"
        );
        let reparsed: ContractDependency = serde_json5::from_str(&serialized).unwrap();
        assert_eq!(reparsed.cardinality, Cardinality::OneOrMore);

        let optional_dep: NodeDependency = serde_json5::from_str(
            r#"{ name: "camera", tag: "v1", link_id: "wrist_camera", cardinality: "zero_or_one" }"#,
        )
        .unwrap();
        let serialized = serde_json5::to_string(&optional_dep).unwrap();
        assert!(
            serialized.contains("\"cardinality\":\"zero_or_one\""),
            "a producer slot's zero_or_one must round-trip: {serialized}"
        );
        let reparsed: NodeDependency = serde_json5::from_str(&serialized).unwrap();
        assert_eq!(reparsed.cardinality, Cardinality::ZeroOrOne);

        let default_observer: PairingObserverDependency = serde_json5::from_str(
            r#"{ name: "arm_link", tag: "v1", role: "arm", link_id: "watch" }"#,
        )
        .unwrap();
        let serialized = serde_json5::to_string(&default_observer).unwrap();
        assert!(
            !serialized.contains("cardinality"),
            "default cardinality must not be serialized on an observer: {serialized}"
        );

        let multi_observer: PairingObserverDependency = serde_json5::from_str(
            r#"{ name: "arm_link", tag: "v1", role: "arm", link_id: "watch", cardinality: "zero_or_more" }"#,
        )
        .unwrap();
        let serialized = serde_json5::to_string(&multi_observer).unwrap();
        assert!(
            serialized.contains("\"cardinality\":\"zero_or_more\""),
            "non-default observer cardinality must round-trip: {serialized}"
        );
        let reparsed: PairingObserverDependency = serde_json5::from_str(&serialized).unwrap();
        assert_eq!(reparsed.cardinality, Cardinality::ZeroOrMore);
    }

    /// An `optional` key on either pairing slot kind is a manifest error with
    /// a targeted message naming the spelling that says "may run empty".
    #[test]
    fn optional_is_rejected_on_both_pairing_slot_kinds() {
        for value in ["true", "false"] {
            for (list, section, link_id) in [
                ("pairings", "depends_on.pairings", "arm"),
                ("pairing_observers", "depends_on.pairing_observers", "watch"),
            ] {
                let role = if list == "pairings" {
                    "controller"
                } else {
                    "arm"
                };
                let json5 = format!(
                    r#"{{
                        {list}: [
                            {{ name: "arm_link", tag: "v1", role: "{role}", link_id: "{link_id}", optional: {value} }}
                        ]
                    }}"#
                );
                let parsing_err = ParsingError::from(
                    serde_json5::from_str::<DependsOn>(&json5)
                        .expect_err("optional on a pairing slot must be rejected"),
                );
                let ParsingError::OptionalOnPairingSlot {
                    link_id: got_link_id,
                    section: got_section,
                } = &parsing_err
                else {
                    panic!("expected OptionalOnPairingSlot, got {parsing_err:?}");
                };
                assert_eq!(
                    (got_link_id.as_str(), got_section.as_str()),
                    (link_id, section)
                );
                let msg = parsing_err.to_string();
                assert!(
                    msg.contains(r#"cardinality: "zero_or_one""#),
                    "message should name the spelling to use: {msg}"
                );
            }
        }

        // Other unknown keys still get the plain unknown-field rejection.
        let other_unknown = r#"{
            pairings: [
                { name: "arm_link", tag: "v1", role: "controller", link_id: "arm", extra: true }
            ]
        }"#;
        serde_json5::from_str::<DependsOn>(other_unknown).unwrap_err();

        // A well-formed pairing entry still parses.
        let valid = r#"{
            pairings: [
                { name: "arm_link", tag: "v1", role: "controller", link_id: "arm" }
            ]
        }"#;
        let deps: DependsOn = serde_json5::from_str(valid).expect("valid pairing should parse");
        assert_eq!(deps.pairings[0].role, "controller");
    }

    /// Which list an entry lives in is the whole participant/observer
    /// discriminator, and both lists carry the same `role` key naming the role
    /// played or observed. Both round-trip through serialization back to the
    /// same flat shape.
    #[test]
    fn slot_kind_is_selected_by_the_depends_on_list() {
        let json5 = r#"{
            pairings: [
                { name: "arm_link", tag: "v1", role: "controller", link_id: "arm" }
            ],
            pairing_observers: [
                { name: "arm_link", tag: "v1", role: "arm", link_id: "observed_arm" }
            ]
        }"#;
        let deps: DependsOn = serde_json5::from_str(json5).expect("both lists should parse");

        assert_eq!(deps.pairings[0].role, "controller");
        assert_eq!(deps.pairings[0].link_id, "arm");
        assert_eq!(deps.pairing_observers[0].role, "arm");
        assert_eq!(deps.pairing_observers[0].link_id, "observed_arm");
        assert_eq!(
            deps.pairing_link_ids().collect::<Vec<_>>(),
            ["arm", "observed_arm"],
            "pairing_link_ids must cover both lists, participants first"
        );

        // Serialization stays flat and keeps each entry in its own list, so
        // manifests round-trip byte-identically.
        let serialized = serde_json5::to_string(&deps).expect("serialize");
        let reparsed: DependsOn = serde_json5::from_str(&serialized).expect("round-trip");
        assert_eq!(reparsed.pairings[0].role, "controller");
        assert_eq!(reparsed.pairing_observers[0].role, "arm");
    }

    /// `role` is required on both slot kinds, and gets a targeted error rather
    /// than serde's generic missing-field message.
    #[test]
    fn pairing_entry_requires_a_role() {
        for json5 in [
            r#"{ pairings: [ { name: "arm_link", tag: "v1", link_id: "x" } ] }"#,
            r#"{ pairing_observers: [ { name: "arm_link", tag: "v1", link_id: "x" } ] }"#,
        ] {
            let err = ParsingError::from(
                serde_json5::from_str::<DependsOn>(json5)
                    .expect_err("a missing role must be rejected"),
            );
            assert_matches!(&err, ParsingError::PairingSlotMissingRole { link_id } if link_id == "x",
                "expected PairingSlotMissingRole, got {err:?}"
            );
        }
    }

    /// An omitted `cardinality` is the default and is not serialized, so a
    /// manifest that never mentions the key round-trips byte-identical; an
    /// explicit one survives the round trip.
    #[test]
    fn participant_cardinality_serialization_round_trip() {
        let sole: PairingParticipantDependency = serde_json5::from_str(
            r#"{ name: "arm_link", tag: "v1", role: "controller", link_id: "arm" }"#,
        )
        .unwrap();
        assert_eq!(sole.cardinality, Cardinality::One);
        let serialized = serde_json5::to_string(&sole).unwrap();
        assert!(
            !serialized.contains("cardinality"),
            "the default cardinality must not be serialized: {serialized}"
        );

        let many: PairingParticipantDependency = serde_json5::from_str(
            r#"{ name: "arm_link", tag: "v1", role: "arm", link_id: "controllers", cardinality: "zero_or_more" }"#,
        )
        .unwrap();
        let serialized = serde_json5::to_string(&many).unwrap();
        assert!(
            serialized.contains("\"cardinality\":\"zero_or_more\""),
            "a non-default cardinality must round-trip: {serialized}"
        );
        let reparsed: PairingParticipantDependency = serde_json5::from_str(&serialized).unwrap();
        assert_eq!(reparsed.cardinality, Cardinality::ZeroOrMore);
    }

    #[test]
    fn manifest_with_implements_full() {
        let json5 = r#"{
            name: "camera_node",
            tag: "v1",
            description: ["A test node."],
            implements: [
                { name: "depth_camera", tag: "v1", link_id: "cam", sha256: "aaaa" }
            ]
        }"#;
        let manifest: Manifest = serde_json5::from_str(json5).expect("should parse");
        assert_eq!(manifest.implements.len(), 1);
        assert_eq!(manifest.implements[0].name.as_str(), "depth_camera");
        assert_eq!(manifest.implements[0].tag, "v1");
        assert_eq!(manifest.implements[0].link_id, "cam");
        assert_eq!(manifest.implements[0].sha256.as_deref(), Some("aaaa"));
    }

    #[test]
    fn manifest_implements_no_sha256() {
        let json5 = r#"{
            name: "camera_node",
            tag: "v1",
            description: ["A test node."],
            implements: [
                { name: "depth_camera", tag: "v1", link_id: "cam" }
            ]
        }"#;
        let manifest: Manifest = serde_json5::from_str(json5).expect("should parse");
        assert!(manifest.implements[0].sha256.is_none());
    }

    #[test]
    fn implements_requires_name_tag_and_link_id() {
        for entry in [
            r#"{ tag: "v1", link_id: "cam" }"#,
            r#"{ name: "depth_camera", link_id: "cam" }"#,
            r#"{ name: "depth_camera", tag: "v1" }"#,
            r#"{ name: "depth_camera", tag: "v1", link_id: "" }"#,
            r#"{ name: "depth_camera", tag: "v1", link_id: "--" }"#,
        ] {
            let json5 = format!(
                r#"{{ name: "n", tag: "v1", description: ["A test node."], implements: [{entry}] }}"#
            );
            assert!(
                serde_json5::from_str::<Manifest>(&json5).is_err(),
                "implements entry should be rejected: {entry}"
            );
        }
    }

    #[test]
    fn implements_rejects_unknown_fields() {
        let json5 = r#"{
            name: "n",
            tag: "v1",
            description: ["A test node."],
            implements: [
                { name: "depth_camera", tag: "v1", link_id: "cam", extra: "bad" }
            ]
        }"#;
        serde_json5::from_str::<Manifest>(json5).unwrap_err();
    }

    #[test]
    fn interfaces_rejects_conforms_to_as_unknown_field() {
        // `conforms_to` is not a field of `interfaces`: plain serde
        // unknown-field rejection is the intended UX (no alias, no friendlier
        // error).
        let json5 = r#"{
            conforms_to: [
                { name: "depth_camera", tag: "v1" }
            ]
        }"#;
        serde_json5::from_str::<Interfaces>(json5).unwrap_err();
    }

    /// Each field with a `$description` is found by its path, at any
    /// depth, a field of an array item included; a field with none is left
    /// out.
    #[test]
    fn a_format_gives_the_description_of_each_field_by_its_path() {
        let format: MessageFormat = serde_json5::from_str(
            r#"{
                speed: { $type: "f64", $description: "Meters per second." },
                stamp: "time",
                target: {
                    $description: "Where to go.",
                    x: { $type: "f64", $description: "Forward." },
                    y: "f64",
                },
                points: {
                    $type: "array",
                    $description: "The way.",
                    $items: { $type: "object", z: { $type: "f64", $description: "Up." } },
                },
            }"#,
        )
        .expect("the format parses");
        let found: Vec<(Vec<&str>, &str)> = format
            .field_descriptions()
            .into_iter()
            .map(|(path, description)| (path, description.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                (vec!["speed"], "Meters per second."),
                (vec!["target"], "Where to go."),
                (vec!["target", "x"], "Forward."),
                (vec!["points"], "The way."),
                (vec!["points", "z"], "Up."),
            ]
        );
    }

    /// The items of an array take no description: the array and its items
    /// are one field, with one path, and the array says what they hold.
    #[test]
    fn a_description_on_the_items_of_an_array_is_refused() {
        for items in [
            r#"{ $type: "f64", $description: "One." }"#,
            r#"{ $type: "object", $description: "One point.", z: "f64" }"#,
        ] {
            let error = serde_json5::from_str::<MessageFormat>(&format!(
                r#"{{ points: {{ $type: "array", $items: {items} }} }}"#
            ))
            .expect_err("a description on array items is refused");
            assert!(
                error
                    .to_string()
                    .contains("`$description` is not supported on array items"),
                "{error}"
            );
        }
    }

    /// The description of a field survives a serialization and a second
    /// parse, and a blank one is refused.
    #[test]
    fn a_field_description_round_trips_and_is_not_blank() {
        let format: MessageFormat =
            serde_json5::from_str(r#"{ x: { $type: "f64", $description: "Forward." } }"#).unwrap();
        let text = serde_json5::to_string(&format).unwrap();
        let again: MessageFormat = serde_json5::from_str(&text).unwrap();
        assert_eq!(format, again);
        assert_eq!(
            again.0["x"].description().map(Description::as_str),
            Some("Forward.")
        );
        let blank =
            serde_json5::from_str::<MessageFormat>(r#"{ x: { $type: "f64", $description: " " } }"#)
                .expect_err("a blank description is refused");
        assert!(blank.to_string().contains("blank"), "{blank}");
    }

    #[test]
    fn emitted_topic_two_variants_parse() {
        let contract: EmittedTopic =
            serde_json5::from_str(r#"{ link_id: "cam", name: "video_stream" }"#)
                .expect("contract-backed emit should parse");
        assert_eq!(contract.name(), "video_stream");
        assert_eq!(contract.link_id(), Some("cam"));
        assert!(!contract.is_native());

        let native: EmittedTopic = serde_json5::from_str(
            r#"{ name: "debug_stream", description: "A test member.", qos_profile: "sensor_data", message_format: { x: "f64" } }"#,
        )
        .expect("native emit should parse");
        assert_eq!(native.name(), "debug_stream");
        assert!(native.link_id().is_none());
        let native = native.as_native().unwrap();
        assert_eq!(native.qos_profile, QoSProfile::SensorData);
        assert!(native.message_format.is_some());
    }

    #[test]
    fn native_emit_states_its_retention() {
        let retention_of = |entry: &str| {
            serde_json5::from_str::<EmittedTopic>(entry)
                .expect("native emit should parse")
                .as_native()
                .expect("an entry with no link_id is native")
                .retention
        };
        let latest = |depth| TopicRetention::latest(depth).expect("a depth in range");

        assert_eq!(
            retention_of(r#"{ name: "robot_mode", description: "A test member." }"#),
            TopicRetention::LiveOnly
        );
        assert_eq!(
            retention_of(
                r#"{ name: "robot_mode", description: "A test member.", retention: { latest: 0 } }"#
            ),
            TopicRetention::LiveOnly
        );
        assert_eq!(
            retention_of(
                r#"{ name: "robot_mode", description: "A test member.", retention: { latest: 1 } }"#
            ),
            latest(1)
        );
        assert_eq!(
            retention_of(
                r#"{ name: "robot_mode", description: "A test member.", retention: { latest: 5 } }"#
            ),
            latest(5)
        );
    }

    /// Equal policies serialize to equal bytes, so the manifest fingerprint
    /// does not depend on which form the author wrote.
    #[test]
    fn equal_retention_policies_serialize_to_equal_entries() {
        let serialized = |entry: &str| {
            let parsed: EmittedTopic = serde_json5::from_str(entry).expect("should parse");
            serde_json5::to_string(&parsed).expect("should serialize")
        };

        let live_only = serialized(r#"{ name: "robot_mode", description: "A test member." }"#);
        assert!(!live_only.contains("retention"), "{live_only}");
        assert_eq!(
            serialized(
                r#"{ name: "robot_mode", description: "A test member.", retention: { latest: 0 } }"#
            ),
            live_only
        );
        assert!(
            serialized(
                r#"{ name: "robot_mode", description: "A test member.", retention: { latest: 1 } }"#
            )
            .contains(r#""retention":{"latest":1}"#)
        );
    }

    fn hertz(hz: f64) -> TopicRate {
        TopicRate::Hz(crate::internal::rate::RateHz::new(hz).expect("a rate above zero"))
    }

    #[test]
    fn an_emit_of_either_form_states_its_rate_as_a_number_or_as_a_parameter() {
        let rate_of = |entry: &str| {
            serde_json5::from_str::<EmittedTopic>(entry)
                .expect("the emit should parse")
                .rate_hz()
                .cloned()
        };

        assert_eq!(
            rate_of(r#"{ name: "joint_state", description: "A test member." }"#),
            None
        );
        assert_eq!(
            rate_of(r#"{ name: "joint_state", description: "A test member.", rate_hz: 100 }"#),
            Some(hertz(100.0))
        );
        assert_eq!(
            rate_of(
                r#"{ name: "frames", description: "A test member.", rate_hz: "${parameters:fps}" }"#
            ),
            Some(TopicRate::Parameter("fps".to_owned()))
        );
        assert_eq!(rate_of(r#"{ link_id: "arm", name: "state" }"#), None);
        assert_eq!(
            rate_of(r#"{ link_id: "arm", name: "state", rate_hz: 29.97 }"#),
            Some(hertz(29.97))
        );
        assert_eq!(
            rate_of(r#"{ link_id: "arm", name: "state", rate_hz: "${parameters:state_rate_hz}" }"#),
            Some(TopicRate::Parameter("state_rate_hz".to_owned()))
        );
    }

    #[test]
    fn an_emit_refuses_a_rate_that_is_no_rate() {
        for entry in [
            r#"{ name: "joint_state", description: "A test member.", rate_hz: 0 }"#,
            r#"{ name: "joint_state", description: "A test member.", rate_hz: -5 }"#,
            r#"{ name: "joint_state", description: "A test member.", rate_hz: "fast" }"#,
            r#"{ link_id: "arm", name: "state", rate_hz: 0 }"#,
            r#"{ link_id: "arm", name: "state", rate_hz: "${fps}" }"#,
        ] {
            let error = serde_json5::from_str::<EmittedTopic>(entry)
                .expect_err(entry)
                .to_string();
            assert!(error.contains("a rate"), "{entry}: {error}");
        }
    }

    /// An entry that states no rate serializes without the key, so the
    /// manifest fingerprint of a node that states none does not change, and
    /// an entry that states one keeps the form its author wrote.
    #[test]
    fn an_emit_serializes_its_rate_only_when_it_states_one() {
        let serialized = |entry: &str| {
            let parsed: EmittedTopic = serde_json5::from_str(entry).expect("should parse");
            serde_json5::to_string(&parsed).expect("should serialize")
        };

        for unrated in [
            r#"{ name: "joint_state", description: "A test member." }"#,
            r#"{ link_id: "arm", name: "state" }"#,
        ] {
            let written = serialized(unrated);
            assert!(!written.contains("rate_hz"), "{written}");
        }
        for (rated, expected) in [
            (
                r#"{ name: "joint_state", description: "A test member.", rate_hz: 100 }"#,
                r#""rate_hz":100"#,
            ),
            (
                r#"{ link_id: "arm", name: "state", rate_hz: "${parameters:fps}" }"#,
                r#""rate_hz":"${parameters:fps}""#,
            ),
        ] {
            let written = serialized(rated);
            assert!(written.contains(expected), "{written}");
            let again: EmittedTopic = serde_json5::from_str(&written).expect("should parse again");
            assert_eq!(
                again,
                serde_json5::from_str::<EmittedTopic>(rated).expect("should parse")
            );
        }
    }

    #[test]
    fn contract_backed_emit_rejects_inline_shape() {
        for entry in [
            r#"{ link_id: "cam", name: "video_stream", message_format: { x: "f64" } }"#,
            r#"{ link_id: "cam", name: "video_stream", qos_profile: "sensor_data" }"#,
            r#"{ link_id: "cam", name: "video_stream", retention: { latest: 1 } }"#,
        ] {
            assert!(
                serde_json5::from_str::<EmittedTopic>(entry).is_err(),
                "inline shape on contract-backed emit should be rejected: {entry}"
            );
        }
    }

    #[test]
    fn contract_backed_service_and_action_reject_inline_shape() {
        serde_json5::from_str::<ExposedService>(
            r#"{ link_id: "cam", name: "is_ready", request_message_format: {} }"#,
        )
        .unwrap_err();
        serde_json5::from_str::<ExposedAction>(
            r#"{ link_id: "arm", name: "do_move", goal_service: {} }"#,
        )
        .unwrap_err();
    }

    #[test]
    fn produced_entries_require_non_empty_name() {
        serde_json5::from_str::<EmittedTopic>(r#"{ name: "", description: "A test member." }"#)
            .unwrap_err();
        serde_json5::from_str::<EmittedTopic>(r"{}").unwrap_err();
        serde_json5::from_str::<EmittedTopic>(r#"{ link_id: "cam", name: "" }"#).unwrap_err();
        serde_json5::from_str::<ExposedService>(
            r#"{ name: "   ", description: "A test member." }"#,
        )
        .unwrap_err();
        serde_json5::from_str::<ExposedAction>(r#"{ name: "", description: "A test member." }"#)
            .unwrap_err();
    }

    #[test]
    fn produced_entries_round_trip_both_variants() {
        for source in [
            r#"{ link_id: "cam", name: "video_stream" }"#,
            r#"{ name: "debug_stream", description: "A test member.", qos_profile: "sensor_data", message_format: { x: "f64" } }"#,
            r#"{ name: "robot_mode", description: "A test member.", retention: { latest: 1 }, message_format: { mode: "string" } }"#,
            r#"{ name: "calibration", description: "A test member.", retention: { latest: 5 }, message_format: { x: "f64" } }"#,
        ] {
            let parsed: EmittedTopic = serde_json5::from_str(source).expect("should parse");
            let serialized = serde_json5::to_string(&parsed).expect("should serialize");
            let reparsed: EmittedTopic =
                serde_json5::from_str(&serialized).expect("round-trip should re-parse");
            assert_eq!(parsed, reparsed, "round-trip mismatch for {source}");
        }

        let svc: ExposedService = serde_json5::from_str(
            r#"{ name: "native_svc", description: "A test member.", request_message_format: { id: "u8" }, response_message_format: { ok: "bool" } }"#,
        )
        .expect("should parse");
        let reparsed: ExposedService =
            serde_json5::from_str(&serde_json5::to_string(&svc).unwrap()).unwrap();
        assert_eq!(svc, reparsed);

        let action: ExposedAction =
            serde_json5::from_str(r#"{ link_id: "arm", name: "do_move" }"#).expect("should parse");
        let reparsed: ExposedAction =
            serde_json5::from_str(&serde_json5::to_string(&action).unwrap()).unwrap();
        assert_eq!(action, reparsed);
    }

    /// Each accessor of `Interfaces` reads its own section, keeps declaration
    /// order, and reads an absent section or list as empty.
    #[test]
    fn interfaces_accessors_read_each_section() {
        let interfaces: Interfaces = serde_json5::from_str(
            r#"{
                topics: {
                    emits: [
                        { name: "native_topic", description: "A test topic.", message_format: { x: "f64" } },
                        { link_id: "cam", name: "linked_topic" },
                    ],
                    consumes: [{ link_id: "dep", name: "consumed_topic" }],
                },
                services: {
                    exposes: [
                        { link_id: "cam", name: "linked_service" },
                        {
                            name: "native_service",
                            description: "A test service.",
                            request_message_format: { id: "u8" },
                            response_message_format: { ok: "bool" },
                        },
                    ],
                    consumes: [{ link_id: "dep", name: "consumed_service" }],
                },
                actions: {
                    exposes: [
                        {
                            name: "native_action",
                            description: "A test action.",
                            result_service: { response_message_format: { ok: "bool" } },
                        },
                        { link_id: "arm", name: "linked_action" },
                    ],
                },
            }"#,
        )
        .expect("interfaces parse");

        let produced = |kind| interfaces.produced(kind).collect::<Vec<_>>();
        assert_eq!(
            produced(InterfaceKind::Topic),
            [(None, "native_topic"), (Some("cam"), "linked_topic")]
        );
        assert_eq!(
            produced(InterfaceKind::Service),
            [(Some("cam"), "linked_service"), (None, "native_service")]
        );
        assert_eq!(
            produced(InterfaceKind::Action),
            [(None, "native_action"), (Some("arm"), "linked_action")]
        );

        let consumed = |kind| interfaces.consumed(kind).collect::<Vec<_>>();
        assert_eq!(
            consumed(InterfaceKind::Topic),
            [("dep", "consumed_topic", false)]
        );
        assert_eq!(
            consumed(InterfaceKind::Service),
            [("dep", "consumed_service", false)]
        );
        assert_eq!(consumed(InterfaceKind::Action), []);

        let native_emits: Vec<&str> = interfaces.native_emits().map(|e| e.name.as_str()).collect();
        assert_eq!(native_emits, ["native_topic"]);
        let native_services: Vec<&str> = interfaces
            .native_service_exposes()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(native_services, ["native_service"]);
        let native_actions: Vec<&str> = interfaces
            .native_action_exposes()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(native_actions, ["native_action"]);

        let linked: Vec<(InterfaceKind, String, String)> = interfaces
            .linked_entries()
            .map(|member| {
                let link_id = member.link_id().to_owned();
                (member.kind(), link_id, member.name().to_owned())
            })
            .collect();
        let expected = [
            (InterfaceKind::Topic, "cam", "linked_topic"),
            (InterfaceKind::Service, "cam", "linked_service"),
            (InterfaceKind::Action, "arm", "linked_action"),
        ]
        .map(|(kind, link_id, name)| (kind, link_id.to_owned(), name.to_owned()));
        assert_eq!(linked, expected);

        let empty = Interfaces::default();
        for kind in [
            InterfaceKind::Topic,
            InterfaceKind::Service,
            InterfaceKind::Action,
        ] {
            assert_eq!(empty.produced(kind).count(), 0);
            assert_eq!(empty.consumed(kind).count(), 0);
        }
        assert_eq!(empty.native_emits().count(), 0);
        assert_eq!(empty.native_service_exposes().count(), 0);
        assert_eq!(empty.native_action_exposes().count(), 0);
        assert_eq!(empty.linked_entries().count(), 0);
    }

    #[test]
    fn depends_on_rejects_unknown_fields() {
        let json5 = r#"{
            name: "node",
            tag: "v1",
            description: ["A test node."],
            depends_on: {
                nodes: [{ name: "dep", tag: "v1", link_id: "d", extra: "bad" }]
            }
        }"#;
        serde_json5::from_str::<Manifest>(json5).unwrap_err();
    }

    /// A manifest of only a name and a tag parses, with no `depends_on` and an
    /// empty `implements`.
    #[test]
    fn manifest_parses_minimal() {
        let json5 = r#"{
            name: "simple_node",
            tag: "v1",
            description: ["A test node."],
        }"#;
        let manifest: Manifest = serde_json5::from_str(json5).expect("should parse");
        assert_eq!(manifest.name.as_str(), "simple_node");
        assert_eq!(manifest.tag, "v1");
        assert!(manifest.depends_on.is_none());
        assert!(manifest.implements.is_empty());
    }

    /// A node manifest has a description: the parser refuses a manifest
    /// without one, with a blank paragraph, or with a single string.
    #[test]
    fn manifest_requires_a_description() {
        for (manifest, expected) in [
            (r#"{ name: "n", tag: "v1" }"#, "missing field `description`"),
            (
                r#"{ name: "n", tag: "v1", description: [] }"#,
                "no paragraph",
            ),
            (
                r#"{ name: "n", tag: "v1", description: ["A node.", ""] }"#,
                "blank",
            ),
            (
                r#"{ name: "n", tag: "v1", description: "A node." }"#,
                "sequence",
            ),
        ] {
            let error = serde_json5::from_str::<Manifest>(manifest)
                .expect_err(manifest)
                .to_string();
            assert!(error.contains(expected), "{manifest}: {error}");
        }
    }

    /// A member that the node declares itself has a description, and a
    /// document-backed entry has none: its document describes the member.
    #[test]
    fn a_native_entry_requires_a_description_and_a_linked_one_refuses_it() {
        for (section, entry) in [
            (
                "topics.emits",
                serde_json5::from_str::<EmittedTopic>(r#"{ name: "beat" }"#).map(|_| ()),
            ),
            (
                "services.exposes",
                serde_json5::from_str::<ExposedService>(r#"{ name: "gain" }"#).map(|_| ()),
            ),
            (
                "actions.exposes",
                serde_json5::from_str::<ExposedAction>(r#"{ name: "move" }"#).map(|_| ()),
            ),
        ] {
            let error = entry.expect_err(section).to_string();
            assert!(
                error.contains("NativeEntryWithoutDescription"),
                "{section}: {error}"
            );
            assert!(error.contains(section), "{section}: {error}");
        }
        let blank = serde_json5::from_str::<EmittedTopic>(r#"{ name: "beat", description: " " }"#)
            .expect_err("a blank description");
        assert!(blank.to_string().contains("blank"), "{blank}");

        let linked = serde_json5::from_str::<EmittedTopic>(
            r#"{ link_id: "cam", name: "video_stream", description: "Frames." }"#,
        )
        .expect_err("a document-backed entry takes its description from its document");
        assert!(linked.to_string().contains("description"), "{linked}");
        assert!(
            linked.to_string().contains("LinkedEntryWithInlineShape"),
            "{linked}"
        );

        let parsed: ExposedService =
            serde_json5::from_str(r#"{ name: "gain", description: "Set the gain." }"#).unwrap();
        assert_eq!(
            parsed.as_native().map(|native| native.description.as_str()),
            Some("Set the gain.")
        );
    }

    /// The parser of a whole node document turns the refusal of a native
    /// entry with no description into its error, which names the section
    /// and the entry.
    #[test]
    fn a_node_document_with_an_undescribed_member_is_refused_by_name() {
        let error = super::super::parse::NodeConfigParser::from_content(
            r#"{
                peppy_schema: "node/v1",
                manifest: { name: "n", tag: "v1", description: ["A node."] },
                interfaces: { topics: { emits: [{ name: "beat", message_format: { n: "u32" } }] } },
                execution: { language: "rust", run_cmd: ["./run"] },
            }"#,
        )
        .expect_err("the topic has no description")
        .to_string();
        assert!(error.contains("`beat`"), "{error}");
        assert!(error.contains("`topics.emits`"), "{error}");
        assert!(error.contains("has no `description`"), "{error}");
    }

    #[test]
    fn node_config_rejects_unknown_fields() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: { name: "node", tag: "v1", description: ["A test node."] },
            execution: { language: "rust", run_cmd: ["./run"] },
            extra: "bad"
        }"#;
        serde_json5::from_str::<NodeConfig>(json5).unwrap_err();
    }

    /// A node-shaped document that mislabels itself as a launcher must
    /// be rejected: the schema field is the source of truth, not just
    /// the field names.
    #[test]
    fn node_config_rejects_non_node_schema() {
        let json5 = r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            manifest: { name: "node", tag: "v1" },
            execution: { language: "rust", build_cmd: ["true"], run_cmd: ["true"] }
        }"#;
        let err = serde_json5::from_str::<NodeConfig>(json5)
            .expect_err("launcher/v1 schema must be rejected");
        assert!(
            err.to_string().contains("node/v1"),
            "error should mention the expected schema, got: {err}"
        );
    }

    #[test]
    fn consume_normalization_sorts_by_name_and_link_id() {
        // TopicInterfaces: two linked consumed topics with same name, different link_id
        let mut topics_a = TopicInterfaces {
            emits: None,
            consumes: Some(vec![
                ConsumedTopic {
                    link_id: "node_b".into(),
                    name: "topic".into(),
                    refine: None,
                },
                ConsumedTopic {
                    link_id: "node_a".into(),
                    name: "topic".into(),
                    refine: None,
                },
            ]),
        };
        let mut topics_b = TopicInterfaces {
            emits: None,
            consumes: Some(vec![
                ConsumedTopic {
                    link_id: "node_a".into(),
                    name: "topic".into(),
                    refine: None,
                },
                ConsumedTopic {
                    link_id: "node_b".into(),
                    name: "topic".into(),
                    refine: None,
                },
            ]),
        };
        topics_a.normalize();
        topics_b.normalize();
        assert_eq!(topics_a, topics_b);
        // Verify sorted order: node_a before node_b
        let consumes = topics_a.consumes.unwrap();
        assert_eq!(consumes[0].link_id, "node_a");
        assert_eq!(consumes[1].link_id, "node_b");

        // ServiceInterfaces: same name, different link_id
        let mut services_a = ServiceInterfaces {
            exposes: None,
            consumes: Some(vec![
                ConsumedService {
                    link_id: "node_b".into(),
                    name: "svc".into(),
                    refine: None,
                },
                ConsumedService {
                    link_id: "node_a".into(),
                    name: "svc".into(),
                    refine: None,
                },
            ]),
        };
        let mut services_b = ServiceInterfaces {
            exposes: None,
            consumes: Some(vec![
                ConsumedService {
                    link_id: "node_a".into(),
                    name: "svc".into(),
                    refine: None,
                },
                ConsumedService {
                    link_id: "node_b".into(),
                    name: "svc".into(),
                    refine: None,
                },
            ]),
        };
        services_a.normalize();
        services_b.normalize();
        assert_eq!(services_a, services_b);
        let consumes = services_a.consumes.unwrap();
        assert_eq!(consumes[0].link_id, "node_a");
        assert_eq!(consumes[1].link_id, "node_b");

        // ActionInterfaces: same name, different link_id
        let mut actions_a = ActionInterfaces {
            exposes: None,
            consumes: Some(vec![
                ConsumedAction {
                    link_id: "node_b".into(),
                    name: "act".into(),
                    refine: None,
                },
                ConsumedAction {
                    link_id: "node_a".into(),
                    name: "act".into(),
                    refine: None,
                },
            ]),
        };
        let mut actions_b = ActionInterfaces {
            exposes: None,
            consumes: Some(vec![
                ConsumedAction {
                    link_id: "node_a".into(),
                    name: "act".into(),
                    refine: None,
                },
                ConsumedAction {
                    link_id: "node_b".into(),
                    name: "act".into(),
                    refine: None,
                },
            ]),
        };
        actions_a.normalize();
        actions_b.normalize();
        assert_eq!(actions_a, actions_b);
        let consumes = actions_a.consumes.unwrap();
        assert_eq!(consumes[0].link_id, "node_a");
        assert_eq!(consumes[1].link_id, "node_b");
    }

    #[test]
    fn manifest_framework_restart_round_trips() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: { name: "cam", tag: "v1", description: ["A test node."] },
            execution: { language: "rust", run_cmd: ["./cam"] },
            framework: { restart: { policy: "on_failure", max_restarts: 4 } },
        }"#;
        let config: NodeConfig = serde_json5::from_str(json5).unwrap();
        let restart = config.framework.restart.expect("declared");
        assert_eq!(restart.policy(), super::super::RestartPolicy::OnFailure);
        assert_eq!(restart.max_restarts(), std::num::NonZeroU32::new(4));

        let without = r#"{
            peppy_schema: "node/v1",
            manifest: { name: "cam", tag: "v1", description: ["A test node."] },
            execution: { language: "rust", run_cmd: ["./cam"] },
        }"#;
        let config: NodeConfig = serde_json5::from_str(without).unwrap();
        assert!(config.framework.is_empty());
        let rendered = serde_json::to_string(&config).unwrap();
        assert!(!rendered.contains("framework"), "{rendered}");

        let unknown = r#"{
            peppy_schema: "node/v1",
            manifest: { name: "cam", tag: "v1", description: ["A test node."] },
            execution: { language: "rust", run_cmd: ["./cam"] },
            framework: { clock: "wall" },
        }"#;
        let err = serde_json5::from_str::<NodeConfig>(unknown)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown field `clock`"), "{err}");
    }
}
