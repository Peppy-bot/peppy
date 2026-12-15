use super::identifiers::{sanitize_rust_identifier, suffixed_rust_identifier};
use crate::generator::naming::sanitize_component;
use crate::{error::Error, error::Result};
use config::node::{MessageFormat, SchemaType, TypeToken};
use encoding::{FunctionParam, OPTIONAL_SCALAR_VALUE_FIELD};
use indexmap::IndexMap;
use proc_macro2::{Ident, Literal, Span, TokenStream};
use quote::quote;
use std::collections::HashMap;

pub(super) struct MessageEncodingSpec {
    pub builder_type: TokenStream,
    pub assignments: Vec<TokenStream>,
    pub reader_type: TokenStream,
}

#[derive(Default)]
pub(super) struct NameGenerator {
    counter: usize,
}

impl NameGenerator {
    pub(super) fn new() -> Self {
        Self { counter: 0 }
    }

    /// A local named after `hint` (`tmp` when `hint` sanitizes to nothing)
    /// and suffixed with the next number of this generator, so that no two
    /// locals it names are the same.
    pub(super) fn next(&mut self, hint: &str) -> Ident {
        let suffix = self.counter;
        self.counter += 1;
        let base = if sanitize_component(hint).is_empty() {
            "tmp"
        } else {
            hint
        };
        suffixed_rust_identifier(base, &suffix.to_string())
    }
}

pub(super) fn generate_assignments_for_format(
    builder_ident: &Ident,
    format: &MessageFormat,
    params: &[FunctionParam],
) -> Result<Vec<TokenStream>> {
    let mut param_lookup: HashMap<String, Ident> = HashMap::new();
    for param in params {
        param_lookup.insert(param.ident.to_string(), param.ident.clone());
    }

    let mut assignments = Vec::with_capacity(format.0.len());
    let mut name_gen = NameGenerator::new();
    let builder_expr = quote!(#builder_ident);

    for (field_name, schema) in &format.0 {
        let sanitized = sanitize_rust_identifier(field_name);
        let param_ident =
            param_lookup
                .get(&sanitized)
                .cloned()
                .ok_or_else(|| Error::InvariantViolation {
                    context: format!("missing parameter for field `{field_name}`"),
                })?;
        let value_expr = quote!(#param_ident);
        assignments.push(generate_field_assignment(
            &builder_expr,
            field_name,
            schema,
            &value_expr,
            &mut name_gen,
        )?);
    }

    Ok(assignments)
}

pub(super) fn generate_assignments_from_struct(
    builder_ident: &Ident,
    format: &MessageFormat,
    struct_ident: &Ident,
) -> Result<Vec<TokenStream>> {
    let mut assignments = Vec::with_capacity(format.0.len());
    let mut name_gen = NameGenerator::new();
    let builder_expr = quote!(#builder_ident);

    for (field_name, schema) in &format.0 {
        let field_ident = Ident::new(&sanitize_rust_identifier(field_name), Span::call_site());
        let value_expr = quote!(#struct_ident.#field_ident);
        assignments.push(generate_field_assignment(
            &builder_expr,
            field_name,
            schema,
            &value_expr,
            &mut name_gen,
        )?);
    }

    Ok(assignments)
}

pub(super) fn generate_field_assignment(
    builder_expr: &TokenStream,
    field_name: &str,
    schema: &SchemaType,
    value_expr: &TokenStream,
    names: &mut NameGenerator,
) -> Result<TokenStream> {
    generate_field_assignment_inner(builder_expr, field_name, schema, value_expr, names, false)
}

/// Assigns `value_expr` to the field, behind an `if let Some(..)` when the
/// schema is optional.
fn generate_field_assignment_inner(
    builder_expr: &TokenStream,
    field_name: &str,
    schema: &SchemaType,
    value_expr: &TokenStream,
    names: &mut NameGenerator,
    value_is_ref: bool,
) -> Result<TokenStream> {
    if !schema.is_optional() {
        return generate_present_field_assignment(
            builder_expr,
            field_name,
            schema,
            value_expr,
            names,
            value_is_ref,
        );
    }

    let binding = names.next("value");
    let inner = generate_present_field_assignment(
        builder_expr,
        field_name,
        schema,
        &quote!(#binding),
        names,
        true,
    )?;
    Ok(quote! {
        if let Some(#binding) = (#value_expr).as_ref() {
            #inner
        }
    })
}

/// Assigns a value that is present: `value_expr` holds the field's value
/// itself, never an `Option` of it.
fn generate_present_field_assignment(
    builder_expr: &TokenStream,
    field_name: &str,
    schema: &SchemaType,
    value_expr: &TokenStream,
    names: &mut NameGenerator,
    value_is_ref: bool,
) -> Result<TokenStream> {
    let method_component = sanitize_component(field_name);
    let set_method = Ident::new(&format!("set_{method_component}"), Span::call_site());
    let init_method = Ident::new(&format!("init_{method_component}"), Span::call_site());

    match schema {
        SchemaType::Type(token) => Ok(primitive_field_assignment(
            builder_expr,
            &set_method,
            &init_method,
            value_expr,
            names,
            value_is_ref,
            token,
            false,
        )),
        SchemaType::Primitive(primitive) => Ok(primitive_field_assignment(
            builder_expr,
            &set_method,
            &init_method,
            value_expr,
            names,
            value_is_ref,
            &primitive.kind,
            primitive.optional,
        )),
        SchemaType::Array(array) => {
            if let SchemaType::Object(object) = array.items.as_ref() {
                let length_expr = make_length_expr(array.length, value_expr, field_name)?;
                generate_object_list_assignment(
                    builder_expr,
                    &init_method,
                    value_expr,
                    &object.fields,
                    names,
                    value_is_ref,
                    &length_expr,
                )
            } else {
                let item_token = array.items.as_ref().as_type_token();
                if matches!(item_token, Some(TypeToken::U8)) {
                    Ok(quote!(#builder_expr.#set_method(#value_expr.as_ref());))
                } else if let Some(token) = item_token {
                    generate_list_assignment(
                        builder_expr,
                        &init_method,
                        value_expr,
                        field_name,
                        array.length,
                        token,
                        names,
                    )
                } else {
                    Err(Error::UnsupportedArrayItemSchema {
                        field: field_name.to_string(),
                    })
                }
            }
        }
        SchemaType::Object(object) => generate_object_assignment(
            builder_expr,
            &init_method,
            value_expr,
            &object.fields,
            value_is_ref,
            names,
        ),
    }
}

/// Assigns the value of a primitive field. An `optional` scalar is written
/// into the value of the wrapper struct that its field points to.
#[expect(
    clippy::too_many_arguments,
    reason = "the parts of one assignment, each read by one of its arms"
)]
fn primitive_field_assignment(
    builder_expr: &TokenStream,
    set_method: &Ident,
    init_method: &Ident,
    value_expr: &TokenStream,
    names: &mut NameGenerator,
    value_is_ref: bool,
    token: &TypeToken,
    optional: bool,
) -> TokenStream {
    match token {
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
        | TypeToken::F64 => {
            let value_tokens = if value_is_ref {
                quote!(*#value_expr)
            } else {
                quote!(#value_expr)
            };
            if optional {
                let set_value = Ident::new(
                    &format!("set_{OPTIONAL_SCALAR_VALUE_FIELD}"),
                    Span::call_site(),
                );
                return quote!(#builder_expr.reborrow().#init_method().#set_value(#value_tokens););
            }
            quote!(#builder_expr.#set_method(#value_tokens);)
        }
        TypeToken::String => {
            quote!(#builder_expr.#set_method(#value_expr.as_str());)
        }
        TypeToken::Bytes => {
            quote!(#builder_expr.#set_method(#value_expr.as_ref());)
        }
        TypeToken::Time => {
            let time_expr = if value_is_ref {
                quote!(*#value_expr)
            } else {
                quote!(#value_expr)
            };
            generate_time_assignment(builder_expr, init_method, &time_expr, names)
        }
    }
}

fn generate_time_assignment(
    builder_expr: &TokenStream,
    init_method: &Ident,
    value_expr: &TokenStream,
    names: &mut NameGenerator,
) -> TokenStream {
    let timestamp_ident = names.next("timestamp");
    let builder_ident = names.next("timestamp_builder");

    quote! {
        let #timestamp_ident = peppylib::encoding::convert_time(#value_expr);
        let mut #builder_ident = #builder_expr.reborrow().#init_method();
        #builder_ident.set_sec(#timestamp_ident.sec);
        #builder_ident.set_nsec(#timestamp_ident.nsec);
    }
}

fn make_length_expr(
    length: Option<usize>,
    value_expr: &TokenStream,
    field_name: &str,
) -> Result<TokenStream> {
    match length {
        Some(len) => {
            let len_lit = Literal::u32_unsuffixed(u32::try_from(len).map_err(|_| {
                Error::InvariantViolation {
                    context: format!("list length {len} for field `{field_name}` exceeds u32::MAX"),
                }
            })?);
            Ok(quote!(#len_lit))
        }
        None => Ok(quote!(
            u32::try_from((#value_expr).len()).expect("list length exceeds u32::MAX")
        )),
    }
}

/// Serializes a list of scalars, strings or byte strings into the list that
/// `init_method` creates, one element at a time. Refuses a list of `time`
/// values.
fn generate_list_assignment(
    builder_expr: &TokenStream,
    init_method: &Ident,
    value_expr: &TokenStream,
    field_name: &str,
    length: Option<usize>,
    token: &TypeToken,
    names: &mut NameGenerator,
) -> Result<TokenStream> {
    let list_ident = names.next("list");
    let idx_ident = names.next("idx");
    let element_ident = names.next("value");

    let length_expr = make_length_expr(length, value_expr, field_name)?;

    let element_setter = match token {
        TypeToken::String => quote!(#list_ident.set(#idx_ident as u32, #element_ident.as_str());),
        TypeToken::Bytes => quote!(#list_ident.set(#idx_ident as u32, #element_ident.as_ref());),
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
        | TypeToken::F64 => quote!(#list_ident.set(#idx_ident as u32, *#element_ident);),
        TypeToken::Time => {
            return Err(Error::InvariantViolation {
                context: format!("time arrays are not supported for field `{field_name}`"),
            });
        }
    };

    Ok(quote! {
        let mut #list_ident = #builder_expr.reborrow().#init_method(#length_expr);
        for (#idx_ident, #element_ident) in (#value_expr).iter().enumerate() {
            #element_setter
        }
    })
}

fn generate_object_assignment(
    builder_expr: &TokenStream,
    init_method: &Ident,
    value_expr: &TokenStream,
    fields: &IndexMap<String, SchemaType>,
    value_is_ref: bool,
    names: &mut NameGenerator,
) -> Result<TokenStream> {
    let builder_ident = names.next("builder");
    let nested = generate_nested_field_assignments(
        &builder_ident,
        &quote!((#value_expr)),
        fields,
        names,
        value_is_ref,
    )?;

    Ok(quote! {
        let mut #builder_ident = #builder_expr.reborrow().#init_method();
        #(#nested)*
    })
}

fn generate_object_list_assignment(
    builder_expr: &TokenStream,
    init_method: &Ident,
    value_expr: &TokenStream,
    fields: &IndexMap<String, SchemaType>,
    names: &mut NameGenerator,
    value_is_ref: bool,
    length_expr: &TokenStream,
) -> Result<TokenStream> {
    let list_ident = names.next("list");
    let idx_ident = names.next("idx");
    let element_ident = names.next("element");

    let element_builder_ident = names.next("builder");
    let nested = generate_nested_field_assignments(
        &element_builder_ident,
        &quote!(#element_ident),
        fields,
        names,
        value_is_ref,
    )?;

    Ok(quote! {
        let mut #list_ident = #builder_expr.reborrow().#init_method(#length_expr);
        for (#idx_ident, #element_ident) in (#value_expr).iter().enumerate() {
            let mut #element_builder_ident = #list_ident.reborrow().get(#idx_ident as u32);
            #(#nested)*
        }
    })
}

/// Assigns every field of a nested object, read from `parent_expr`, through
/// `builder_ident`. `parent_expr` must be a single token tree (an ident or a
/// parenthesized expression) so that `.field` applies to all of it.
fn generate_nested_field_assignments(
    builder_ident: &Ident,
    parent_expr: &TokenStream,
    fields: &IndexMap<String, SchemaType>,
    names: &mut NameGenerator,
    value_is_ref: bool,
) -> Result<Vec<TokenStream>> {
    let mut nested = Vec::with_capacity(fields.len());
    for (nested_name, nested_schema) in fields {
        let nested_ident = Ident::new(
            &sanitize_rust_identifier(nested_name.as_str()),
            Span::call_site(),
        );
        let nested_value_expr = if value_is_ref {
            quote!(&#parent_expr.#nested_ident)
        } else {
            quote!(#parent_expr.#nested_ident)
        };
        nested.push(generate_field_assignment_inner(
            &quote!(#builder_ident),
            nested_name,
            nested_schema,
            &nested_value_expr,
            names,
            value_is_ref,
        )?);
    }
    Ok(nested)
}

/// Generates a block expression that serializes fields into a Cap'n Proto message
/// and returns `peppylib::Payload`.
///
/// `pre_statements` are emitted before `init_root` (e.g. struct field unpacking).
/// `error_context` must evaluate to `String` at runtime.
pub(super) fn build_serialize_payload(
    builder_type: &TokenStream,
    pre_statements: &[TokenStream],
    assignments: &[TokenStream],
    error_context: &TokenStream,
) -> TokenStream {
    let init_root_tokens = if assignments.is_empty() {
        quote!(let _ = capnp_msg.init_root::<#builder_type>();)
    } else {
        quote! {
            let mut root = capnp_msg.init_root::<#builder_type>();
            #(#assignments)*
        }
    };

    quote!({
        let mut capnp_msg = capnp::message::Builder::new_default();
        {
            #(#pre_statements)*
            #init_root_tokens
        }
        let mut buffer = Vec::new();
        capnp::serialize::write_message(&mut buffer, &capnp_msg).map_err(|source| {
            let context = #error_context;
            crate::Error::Serialization(
                format!("{}: {}", context, source)
            )
        })?;
        peppylib::Payload::from(buffer)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each local is named after its hint and numbered in the order it is
    /// asked for. A keyword hint keeps one underscore before its number, and
    /// a hint with no letter or digit becomes `tmp`.
    #[test]
    fn the_name_generator_numbers_each_local_after_its_hint() {
        let mut names = NameGenerator::new();
        let named: Vec<String> = ["frame_id", "box", "type", "?!"]
            .into_iter()
            .map(|hint| names.next(hint).to_string())
            .collect();
        assert_eq!(named, ["frame_id_0", "box_1", "type_2", "tmp_3"]);
    }

    /// A present `$optional` scalar is written into the `value` of the
    /// wrapper struct its field points to, and an absent one writes nothing.
    #[test]
    fn an_optional_scalar_writes_the_value_of_its_wrapper_when_present() {
        let schema = SchemaType::Primitive(config::node::PrimitiveSchema {
            optional: true,
            ..config::node::PrimitiveSchema::of(TypeToken::F64)
        });
        let mut names = NameGenerator::new();

        let tokens = generate_field_assignment(
            &quote!(root),
            "max_effort",
            &schema,
            &quote!(max_effort),
            &mut names,
        )
        .unwrap();

        let expected = quote! {
            if let Some(value_0) = (max_effort).as_ref() {
                root.reborrow().init_max_effort().set_value(*value_0);
            }
        };
        assert_eq!(tokens.to_string(), expected.to_string());
    }

    /// When `length` is `Some`, the generated code must use the fixed literal
    /// instead of a runtime `.len()` call.
    #[test]
    fn object_list_assignment_uses_fixed_length_literal() {
        let builder = quote!(root);
        let init = Ident::new("init_frames", Span::call_site());
        let value = quote!(self.frames);
        let mut fields = IndexMap::new();
        fields.insert("x".to_string(), SchemaType::Type(TypeToken::I32));
        let mut names = NameGenerator::new();

        let length_expr = make_length_expr(Some(4), &value, "frames").unwrap();
        let tokens = generate_object_list_assignment(
            &builder,
            &init,
            &value,
            &fields,
            &mut names,
            true,
            &length_expr,
        )
        .unwrap();

        let code = tokens.to_string();
        // Must use the literal 4, not a runtime .len() call.
        assert!(
            code.contains("init_frames (4"),
            "expected fixed literal 4 in generated code, got: {code}"
        );
        assert!(
            !code.contains("assert_eq"),
            "fixed-length path must not emit a runtime length check, got: {code}"
        );
    }

    /// When `length` is `None`, the generated code must fall back to runtime
    /// `.len()`.
    #[test]
    fn object_list_assignment_uses_runtime_len_when_no_fixed_length() {
        let builder = quote!(root);
        let init = Ident::new("init_frames", Span::call_site());
        let value = quote!(self.frames);
        let mut fields = IndexMap::new();
        fields.insert("x".to_string(), SchemaType::Type(TypeToken::I32));
        let mut names = NameGenerator::new();

        let length_expr = make_length_expr(None, &value, "frames").unwrap();
        let tokens = generate_object_list_assignment(
            &builder,
            &init,
            &value,
            &fields,
            &mut names,
            true,
            &length_expr,
        )
        .unwrap();

        let code = tokens.to_string();
        assert!(
            code.contains("len"),
            "dynamic-length path must use .len(), got: {code}"
        );
    }
}
