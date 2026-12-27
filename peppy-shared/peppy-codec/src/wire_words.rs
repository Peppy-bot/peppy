//! The words that a JSON value takes on the wire, counted from its layout
//! before the message is written (see [`peppylib::encoding::WireMessage`]).
//!
//! The count covers every value that the codec encodes. A value that the
//! codec refuses counts for no words, because its message is never sent.

use crate::value;
use crate::wire_layout::{
    FieldKind, FieldLayout, ListItems, POINTER_WORDS, PointerTarget, STRUCT_LIST_TAG_WORDS,
    StructLayout, StructShape,
};
use peppylib::encoding::{data_words, scalar_list_words, text_words};
use serde_json::Value;

pub(crate) fn message_words(layout: &StructLayout, value: &Value) -> usize {
    POINTER_WORDS + struct_words(layout, value)
}

fn struct_words(layout: &StructLayout, value: &Value) -> usize {
    let behind_pointers: usize = layout
        .fields
        .iter()
        .filter_map(|field| Some(words_behind_pointer(field, value.get(&field.name)?)))
        .sum();
    shape_words(layout.shape) + behind_pointers
}

fn shape_words(shape: StructShape) -> usize {
    usize::from(shape.data_words) + usize::from(shape.pointer_count) * POINTER_WORDS
}

fn words_behind_pointer(field: &FieldLayout, value: &Value) -> usize {
    match &field.kind {
        FieldKind::Data(_) => 0,
        FieldKind::OptionalScalar { wrapper, .. } => shape_words(wrapper.shape),
        FieldKind::Pointer { target, .. } => target_words(target, value),
    }
}

fn target_words(target: &PointerTarget, value: &Value) -> usize {
    match target {
        PointerTarget::Text => string_words(value),
        PointerTarget::Bytes { .. } => bytes_words(value),
        PointerTarget::Time(timestamp) => shape_words(timestamp.shape),
        PointerTarget::Struct(layout) => struct_words(layout, value),
        PointerTarget::List { items, .. } => value
            .as_array()
            .map_or(0, |elements| list_words(items, elements)),
    }
}

fn list_words(items: &ListItems, elements: &[Value]) -> usize {
    let sum_of = |words: fn(&Value) -> usize| -> usize {
        elements
            .iter()
            .map(|element| POINTER_WORDS + words(element))
            .sum()
    };
    match items {
        ListItems::Bool => scalar_list_words(elements.len(), 1),
        ListItems::Scalar(scalar) => scalar_list_words(elements.len(), scalar.bits()),
        ListItems::Text => sum_of(string_words),
        ListItems::Bytes => sum_of(bytes_words),
        ListItems::Struct(layout) => {
            let elements = elements.iter().map(|element| struct_words(layout, element));
            STRUCT_LIST_TAG_WORDS + elements.sum::<usize>()
        }
    }
}

fn string_words(value: &Value) -> usize {
    value.as_str().map_or(0, |text| text_words(text.len()))
}

fn bytes_words(value: &Value) -> usize {
    value
        .as_str()
        .map_or(0, |text| data_words(value::most_bytes_of_base64(text)))
}
