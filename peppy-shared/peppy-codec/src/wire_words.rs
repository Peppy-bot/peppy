//! The words that a JSON value takes on the wire, counted from its layout
//! before the message is written (see [`peppylib::encoding::WireMessage`]).
//!
//! The count is exact for every value that the codec encodes. It stops with
//! `None` at the first value whose shape the codec refuses, so that a refused
//! message takes no memory for the values behind that one.

use crate::value;
use crate::wire_layout::{
    FieldKind, FieldLayout, ListItems, POINTER_WORDS, PointerTarget, STRUCT_LIST_TAG_WORDS,
    StructLayout, StructShape,
};
use peppylib::encoding::{data_words, scalar_list_words, text_words};
use serde_json::Value;

pub(crate) fn message_words(layout: &StructLayout, value: &Value) -> Option<usize> {
    Some(POINTER_WORDS + struct_words(layout, value)?)
}

fn struct_words(layout: &StructLayout, value: &Value) -> Option<usize> {
    let object = value.as_object()?;
    let behind_pointers = layout
        .fields
        .iter()
        .map(|field| match object.get(&field.name) {
            Some(value) => words_behind_pointer(field, value),
            None => field.is_optional().then_some(0),
        })
        .sum::<Option<usize>>()?;
    Some(shape_words(layout.shape) + behind_pointers)
}

fn shape_words(shape: StructShape) -> usize {
    usize::from(shape.data_words) + usize::from(shape.pointer_count) * POINTER_WORDS
}

fn words_behind_pointer(field: &FieldLayout, value: &Value) -> Option<usize> {
    match &field.kind {
        FieldKind::Data(_) => Some(0),
        FieldKind::OptionalScalar { wrapper, .. } => Some(shape_words(wrapper.shape)),
        FieldKind::Pointer { target, .. } => target_words(target, value),
    }
}

fn target_words(target: &PointerTarget, value: &Value) -> Option<usize> {
    match target {
        PointerTarget::Text => string_words(value),
        PointerTarget::Bytes { .. } => bytes_words(value),
        PointerTarget::Time(timestamp) => Some(shape_words(timestamp.shape)),
        PointerTarget::Struct(layout) => struct_words(layout, value),
        PointerTarget::List { items, length } => {
            let elements = value.as_array()?;
            if length.is_some_and(|length| elements.len() != length) {
                return None;
            }
            list_words(items, elements)
        }
    }
}

fn list_words(items: &ListItems, elements: &[Value]) -> Option<usize> {
    let sum_of = |words: fn(&Value) -> Option<usize>| -> Option<usize> {
        elements
            .iter()
            .map(|element| Some(POINTER_WORDS + words(element)?))
            .sum()
    };
    match items {
        ListItems::Bool => Some(scalar_list_words(elements.len(), 1)),
        ListItems::Scalar(scalar) => Some(scalar_list_words(elements.len(), scalar.bits())),
        ListItems::Text => sum_of(string_words),
        ListItems::Bytes => sum_of(bytes_words),
        ListItems::Struct(layout) => {
            let elements = elements.iter().map(|element| struct_words(layout, element));
            Some(STRUCT_LIST_TAG_WORDS + elements.sum::<Option<usize>>()?)
        }
    }
}

fn string_words(value: &Value) -> Option<usize> {
    Some(text_words(value.as_str()?.len()))
}

fn bytes_words(value: &Value) -> Option<usize> {
    Some(data_words(value::decoded_length_of_base64(value.as_str()?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MessageCodec;
    use config::node::MessageFormat;
    use serde_json::json;

    const EVERYTHING: &str = include_str!("../tests/fixtures/everything.json5");

    /// The words that are counted for `value`, and the words of the one
    /// segment of its message. `None` for a value that is not encoded.
    fn counted_and_encoded(format: &str, value: &Value) -> (Option<usize>, Option<usize>) {
        let format: MessageFormat = json5::from_str(format).expect("the format parses");
        let layout = StructLayout::of("wire_words", &format).expect("the format lays out");
        let codec = MessageCodec::new("wire_words", &format).expect("the format lays out");
        let segment_words = codec.encode(value).ok().map(|bytes| {
            assert!(bytes.starts_with(&[0; 4]), "the message has one segment");
            bytes.len() / size_of::<capnp::Word>() - 1
        });
        (message_words(&layout, value), segment_words)
    }

    #[test]
    fn the_count_is_the_words_of_the_message() {
        for (format, values) in [
            (
                EVERYTHING,
                [
                    include_str!("../tests/fixtures/everything.full.json"),
                    include_str!("../tests/fixtures/everything.minimal.json"),
                ],
            ),
            (
                include_str!("../tests/fixtures/optional_scalars.json5"),
                [
                    include_str!("../tests/fixtures/optional_scalars.present.json"),
                    include_str!("../tests/fixtures/optional_scalars.absent.json"),
                ],
            ),
        ] {
            for value in values {
                let value: Value = serde_json::from_str(value).expect("fixture json");
                let (counted, encoded) = counted_and_encoded(format, &value);
                assert!(encoded.is_some(), "{value} is encoded");
                assert_eq!(counted, encoded, "{value}");
            }
        }
        for length in 0..=17 {
            let value = json!({
                "text": "x".repeat(length),
                "chunks": vec![value::bytes_to_base64(&vec![0; length]); 3],
                "flags": vec![true; length],
                "empty": vec![json!({}); length],
            });
            let format = r#"{
                text: "string",
                chunks: { $type: "array", $items: "bytes" },
                flags: { $type: "array", $items: "bool" },
                empty: { $type: "array", $items: { $type: "object" } },
            }"#;
            let (counted, encoded) = counted_and_encoded(format, &value);
            assert!(encoded.is_some(), "{value} is encoded");
            assert_eq!(counted, encoded, "{value}");
        }
    }

    /// The items of the list would take far more memory than their JSON.
    #[test]
    fn the_count_stops_at_a_value_that_the_codec_refuses() {
        let format = r#"{
            armed: "bool",
            items: { $type: "array", $items: {
                $type: "object",
                a: { $type: "u64", $optional: true },
                b: { $type: "u64", $optional: true },
            } },
            pair: { $type: "array", $items: "string", $length: 2, $optional: true },
        }"#;
        let items = vec![json!({}); 1000];
        for refused in [
            json!(null),
            json!({ "items": items }),
            json!({ "armed": true }),
            json!({ "armed": true, "items": "none" }),
            json!({ "armed": true, "items": [null] }),
            json!({ "armed": true, "items": items, "pair": ["one"] }),
            json!({ "armed": true, "items": items, "pair": ["one", 2] }),
        ] {
            assert_eq!(
                counted_and_encoded(format, &refused),
                (None, None),
                "{refused}"
            );
        }
    }
}
