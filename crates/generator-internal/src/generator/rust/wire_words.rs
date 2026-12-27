//! The words of a message on the wire, which the generated code counts
//! before it writes the first field (see `peppylib::encoding::WireMessage`).
//!
//! The count is exact: the words of a struct follow from its fields, and the
//! length of each text, byte string and list is read from the value.

use super::identifiers::sanitize_rust_identifier;
use crate::error::{Error, Result};
use config::node::{SchemaType, TypeToken};
use encoding::{POINTER_WORDS, STRUCT_LIST_TAG_WORDS, Scalar};
use indexmap::IndexMap;
use proc_macro2::{Ident, Literal, Span, TokenStream};
use quote::{ToTokens, quote};

const WORD_BITS: usize = u64::BITS as usize;
/// `Timestamp`: an `Int64` and a `UInt32`.
const TIMESTAMP_WORDS: usize = 2;
/// The struct that an optional scalar points to, whose one field is the
/// scalar.
const SCALAR_WRAPPER_WORDS: usize = 1;

/// The words of a value: the ones known when the code is generated, and an
/// expression for each count that depends on the value.
#[derive(Default)]
pub(super) struct WireWords {
    known: usize,
    counted: Vec<TokenStream>,
}

impl WireWords {
    /// The words of the message whose root struct has `fields`. `value_of`
    /// gives the expression that holds the value of a field.
    pub(super) fn of_message(
        fields: &IndexMap<String, SchemaType>,
        value_of: impl Fn(&Ident) -> TokenStream,
    ) -> Result<Self> {
        let mut words = Self::of_struct(fields, value_of)?;
        words.known += POINTER_WORDS;
        Ok(words)
    }

    fn of_struct(
        fields: &IndexMap<String, SchemaType>,
        value_of: impl Fn(&Ident) -> TokenStream,
    ) -> Result<Self> {
        let mut words = Self::default();
        let mut in_place_bits = 0;
        for (name, schema) in fields {
            if let Some(bits) = in_place_bits_of(schema) {
                in_place_bits += bits;
                continue;
            }
            let field = Ident::new(&sanitize_rust_identifier(name), Span::call_site());
            words.known += POINTER_WORDS;
            words.add(Self::behind_pointer(name, schema, &value_of(&field))?);
        }
        words.known += in_place_bits.div_ceil(WORD_BITS);
        Ok(words)
    }

    /// The words that the pointer of the field `name` leads to.
    fn behind_pointer(name: &str, schema: &SchemaType, value: &TokenStream) -> Result<Self> {
        if !schema.is_optional() {
            return Self::of_present(name, schema, value);
        }
        Ok(Self::of_present(name, schema, &quote!(value))?.when_present(value))
    }

    fn of_present(name: &str, schema: &SchemaType, value: &TokenStream) -> Result<Self> {
        match schema {
            SchemaType::Type(token) => Ok(Self::of_token(token, value)),
            SchemaType::Primitive(primitive) => Ok(Self::of_token(&primitive.kind, value)),
            SchemaType::Object(object) => {
                Self::of_struct(&object.fields, |field| quote!(#value.#field))
            }
            SchemaType::Array(array) => Self::of_list(name, &array.items, value),
        }
    }

    fn of_token(token: &TypeToken, value: &TokenStream) -> Self {
        match token {
            TypeToken::String => {
                Self::counted(quote!(peppylib::encoding::text_words(#value.len())))
            }
            TypeToken::Bytes => Self::counted(quote!(peppylib::encoding::data_words(#value.len()))),
            TypeToken::Time => Self::known(TIMESTAMP_WORDS),
            TypeToken::Bool
            | TypeToken::U8
            | TypeToken::U16
            | TypeToken::U32
            | TypeToken::U64
            | TypeToken::I8
            | TypeToken::I16
            | TypeToken::I32
            | TypeToken::I64
            | TypeToken::F32
            | TypeToken::F64 => Self::known(SCALAR_WRAPPER_WORDS),
        }
    }

    fn of_list(name: &str, items: &SchemaType, list: &TokenStream) -> Result<Self> {
        if let SchemaType::Object(object) = items {
            let mut words = Self::of_struct(&object.fields, |field| quote!(item.#field))?
                .for_each_item_of(list);
            words.known += STRUCT_LIST_TAG_WORDS;
            return Ok(words);
        }
        let Some(token) = items.as_type_token() else {
            return Err(Error::UnsupportedArrayItemSchema {
                field: name.to_string(),
            });
        };
        if let Some(bits) = scalar_bits(token) {
            let bits = Literal::usize_unsuffixed(bits);
            return Ok(Self::counted(
                quote!(peppylib::encoding::scalar_list_words(#list.len(), #bits)),
            ));
        }
        let mut words = Self::of_token(token, &quote!(item));
        words.known += POINTER_WORDS;
        Ok(words.for_each_item_of(list))
    }

    fn known(words: usize) -> Self {
        Self {
            known: words,
            counted: Vec::new(),
        }
    }

    fn counted(words: TokenStream) -> Self {
        Self {
            known: 0,
            counted: vec![words],
        }
    }

    fn add(&mut self, other: Self) {
        self.known += other.known;
        self.counted.extend(other.counted);
    }

    /// These words, counted on `value`, when `option` holds one.
    fn when_present(self, option: &TokenStream) -> Self {
        match (self.known, self.counted.is_empty()) {
            (0, true) => self,
            (_, true) => Self::counted(quote!(if #option.is_some() { #self } else { 0 })),
            (_, false) => Self::counted(quote!(#option.as_ref().map_or(0, |value| #self))),
        }
    }

    /// These words, counted on `item`, for each item of `list`.
    fn for_each_item_of(self, list: &TokenStream) -> Self {
        match (self.known, self.counted.is_empty()) {
            (0, true) => self,
            (1, true) => Self::counted(quote!(#list.len())),
            (_, true) => Self::counted(quote!(#self * #list.len())),
            (_, false) => Self::counted(quote!(#list.iter().map(|item| #self).sum::<usize>())),
        }
    }
}

impl ToTokens for WireWords {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let known = Literal::usize_unsuffixed(self.known);
        let counted = &self.counted;
        tokens.extend(match (self.known, counted.is_empty()) {
            (0, false) => quote!(#(#counted)+*),
            _ => quote!(#known #(+ #counted)*),
        });
    }
}

/// The bits that a field takes in the data section of its struct. `None` for
/// a field that travels behind a pointer.
///
/// The data section has no gap: each field takes a power of two bits, and
/// Cap'n Proto fills the hole that a small field leaves before it adds a
/// word.
fn in_place_bits_of(schema: &SchemaType) -> Option<usize> {
    if schema.is_optional() {
        return None;
    }
    schema.as_type_token().and_then(scalar_bits)
}

/// The bits of a scalar. `None` for a type that travels behind a pointer.
fn scalar_bits(token: &TypeToken) -> Option<usize> {
    match token {
        TypeToken::Bool => Some(1),
        token => Scalar::from_token(token).map(Scalar::bits),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::node::MessageFormat;
    use peppy_codec::wire_layout::StructLayout;

    const SCALARS: [TypeToken; 11] = [
        TypeToken::Bool,
        TypeToken::F64,
        TypeToken::U8,
        TypeToken::U32,
        TypeToken::I16,
        TypeToken::I64,
        TypeToken::I8,
        TypeToken::F32,
        TypeToken::U16,
        TypeToken::I32,
        TypeToken::U64,
    ];

    fn parsed(written: &str) -> MessageFormat {
        json5::from_str(written).expect("the format parses")
    }

    fn words_of(format: &MessageFormat) -> String {
        WireWords::of_message(&format.0, |field| quote!(message.#field))
            .expect("the words are counted")
            .into_token_stream()
            .to_string()
    }

    /// The words of a struct of scalars are the ones the Cap'n Proto compiler
    /// gives it, whatever the order of their widths.
    #[test]
    fn scalars_take_the_data_words_of_the_compiled_struct() {
        for start in 0..SCALARS.len() {
            for count in 1..=2 * SCALARS.len() {
                let fields: IndexMap<String, SchemaType> = SCALARS
                    .iter()
                    .cycle()
                    .skip(start)
                    .step_by(3)
                    .take(count)
                    .enumerate()
                    .map(|(index, token)| (format!("f{index}"), SchemaType::Type(token.clone())))
                    .collect();
                let words = WireWords::of_struct(&fields, |field| quote!(#field))
                    .expect("the words are counted");
                let layout = StructLayout::of("scalars", &MessageFormat(fields))
                    .expect("the format lays out");
                assert!(words.counted.is_empty());
                assert_eq!(
                    words.known,
                    usize::from(layout.shape.data_words),
                    "{count} scalars from {start}"
                );
            }
        }
    }

    /// A message whose words depend on no value counts nothing at run time.
    /// Its root pointer takes one word.
    #[test]
    fn a_message_of_fixed_size_has_known_words() {
        assert_eq!(words_of(&MessageFormat::default()), "1");
        let format = parsed(r#"{ x: "f64", stamp: "time", pose: { $type: "object", y: "bool" } }"#);
        let (x, stamp, pose) = (1, 1 + 2, 1 + 1);
        assert_eq!(words_of(&format), (1 + x + stamp + pose).to_string());
    }

    /// Each value that gives its size at run time is counted once, on the
    /// name that holds it.
    #[test]
    fn a_message_of_variable_size_counts_each_value() {
        let words_of = |written| words_of(&parsed(written));
        let text = |value: TokenStream| quote!(peppylib::encoding::text_words(#value.len()));

        let name = text(quote!(message.name));
        assert_eq!(
            words_of(r#"{ name: "string" }"#),
            quote!(2 + #name).to_string()
        );

        let value = text(quote!(value));
        assert_eq!(
            words_of(r#"{ name: { $type: "string", $optional: true } }"#),
            quote!(2 + message.name.as_ref().map_or(0, |value| #value)).to_string()
        );
        assert_eq!(
            words_of(r#"{ stamp: { $type: "time", $optional: true } }"#),
            quote!(2 + if message.stamp.is_some() { 2 } else { 0 }).to_string()
        );

        let item = text(quote!(item));
        assert_eq!(
            words_of(r#"{ names: { $type: "array", $items: "string" } }"#),
            quote!(2 + message.names.iter().map(|item| 1 + #item).sum::<usize>()).to_string()
        );
        let points = r#"{ points: { $type: "array", $items: { $type: "object", x: "f64" } } }"#;
        assert_eq!(
            words_of(points),
            quote!(3 + message.points.len()).to_string()
        );
        let items = r#"{ items: { $type: "array", $items: { $type: "object" } } }"#;
        assert_eq!(words_of(items), "3");
    }
}
