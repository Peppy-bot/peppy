//! Generators of message formats for property tests: the JSON of a format
//! as a contract writes it, over every token of the format language, with
//! the names of its fields drawn by the caller.

use config::node::{MessageFormat, TypeToken};
use hegel::TestCase;
use hegel::generators as gs;
use serde_json::{Map, Value, json};

/// Every type token a field may name.
pub const TYPE_TOKENS: [TypeToken; 14] = [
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

/// Objects nest at most this deep below the root of a drawn format.
pub const MAX_NESTING: usize = 2;
/// The longest `$length` of a drawn fixed-length array.
pub const MAX_LENGTH: usize = 4;

/// The names of the fields of one object of a drawn format.
pub trait FieldNames: Copy {
    /// Distinct names of at least `min_fields` fields, in the order that
    /// the object writes them.
    fn draw(self, tc: &TestCase, min_fields: usize) -> Vec<String>;
}

/// The form of a drawn field.
#[derive(Debug, Clone, Copy)]
enum Shape {
    Token,
    Array,
    Object,
}

/// The JSON of a format of at least `min_fields` fields.
#[hegel::composite]
pub fn formats<N: FieldNames>(tc: &TestCase, names: N, min_fields: usize) -> Value {
    Value::Object(tc.draw(field_maps(names, 0, min_fields)))
}

/// The fields of an object `nesting` deep below the root of a format: a
/// drawn field for each name that `names` draws.
#[hegel::composite]
pub fn field_maps<N: FieldNames>(
    tc: &TestCase,
    names: N,
    nesting: usize,
    min_fields: usize,
) -> Map<String, Value> {
    names
        .draw(tc, min_fields)
        .into_iter()
        .map(|name| (name, tc.draw(fields(names, nesting))))
        .collect()
}

/// A field `nesting` deep below the root of a format: a token, an array,
/// or an object while objects may nest deeper.
#[hegel::composite]
pub fn fields<N: FieldNames>(tc: &TestCase, names: N, nesting: usize) -> Value {
    let shapes: &[Shape] = if nesting < MAX_NESTING {
        &[Shape::Token, Shape::Array, Shape::Object]
    } else {
        &[Shape::Token, Shape::Array]
    };
    match tc.draw(gs::sampled_from(shapes)) {
        Shape::Token => tc.draw(token_fields()),
        Shape::Array => tc.draw(array_fields(names, nesting)),
        Shape::Object => tc.draw(object_fields(names, nesting, true)),
    }
}

/// A field of one token: the token alone, or a `$type` with an `$optional`
/// that a token behind a pointer can set.
#[hegel::composite]
fn token_fields(tc: &TestCase) -> Value {
    let token = tc.draw(gs::sampled_from(&TYPE_TOKENS[..]));
    if tc.draw(gs::booleans()) {
        return json!(token);
    }
    let optional = !token.is_scalar() && tc.draw(gs::booleans());
    json!({ "$type": token, "$optional": optional })
}

/// An array of objects or of any token but `time`: the codec lays out no
/// array of times. Only an array of scalars takes a `$length`.
#[hegel::composite]
fn array_fields<N: FieldNames>(tc: &TestCase, names: N, nesting: usize) -> Value {
    let item_tokens: Vec<TypeToken> = TYPE_TOKENS
        .into_iter()
        .filter(|token| *token != TypeToken::Time)
        .collect();
    let (items, scalar) = if nesting < MAX_NESTING && tc.draw(gs::booleans()) {
        let items = tc.draw(object_fields(names, nesting, false));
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
        array["$length"] = json!(tc.draw(gs::integers::<usize>().max_value(MAX_LENGTH)));
    }
    array
}

/// An object of any number of fields, with or without its `$type`, and
/// `$optional` when `may_be_optional`.
#[hegel::composite]
fn object_fields<N: FieldNames>(
    tc: &TestCase,
    names: N,
    nesting: usize,
    may_be_optional: bool,
) -> Value {
    let mut object = tc.draw(field_maps(names, nesting + 1, 0));
    if tc.draw(gs::booleans()) {
        object.insert("$type".into(), json!("object"));
    }
    if may_be_optional && tc.draw(gs::booleans()) {
        object.insert("$optional".into(), json!(true));
    }
    Value::Object(object)
}

/// The format that `written` declares.
pub fn parsed_format(written: &Value) -> MessageFormat {
    serde_json::from_value(written.clone())
        .unwrap_or_else(|error| panic!("the parser refuses {written}: {error}"))
}
