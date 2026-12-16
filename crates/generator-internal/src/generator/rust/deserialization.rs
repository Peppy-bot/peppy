use super::identifiers::sanitize_rust_identifier;
use super::serialization::NameGenerator;
use super::type_mapping::primitive_type_token;
use crate::error::{Error, Result};
use crate::generator::naming::{array_item_type_name, nested_type_name, sanitize_component};
use config::node::{ArraySchema, MessageFormat, SchemaType, TypeToken};
use encoding::OPTIONAL_SCALAR_VALUE_FIELD;
use indexmap::IndexMap;
use proc_macro2::{Ident, Literal, Span, TokenStream};
use quote::quote;

/// Generates the statements that read one field into a local and returns
/// them with the local's name. An optional field reads into an `Option`,
/// guarded by the field's presence check.
pub(super) fn generate_field_reader_statements(
    reader_expr: &TokenStream,
    field_name: &str,
    schema: &SchemaType,
    struct_prefix: &str,
    context_expr: &TokenStream,
    names: &mut NameGenerator,
) -> Result<(Vec<TokenStream>, Ident)> {
    if !schema.is_optional() {
        return generate_present_field_reader_statements(
            reader_expr,
            field_name,
            schema,
            struct_prefix,
            context_expr,
            names,
        );
    }

    let option_ident = names.next(&format!("{field_name}_opt"));
    let (inner_statements, value_ident) = generate_present_field_reader_statements(
        reader_expr,
        field_name,
        schema,
        struct_prefix,
        context_expr,
        names,
    )?;

    let has_method = Ident::new(
        &format!("has_{}", sanitize_component(field_name)),
        Span::call_site(),
    );
    let statements = vec![quote! {
        let #option_ident = if #reader_expr.reborrow().#has_method() {
            #( #inner_statements )*
            Some(#value_ident)
        } else {
            None
        };
    }];
    Ok((statements, option_ident))
}

/// Generates a complete deserialization function:
/// `fn name(payload: &[u8]) -> crate::Result<T> { ... }`.
///
/// `context_expr` must evaluate to `String` at runtime (e.g. `format!(...)`).
pub(super) fn build_deserialize_fn(
    fn_name: &Ident,
    format: &MessageFormat,
    reader_type: &TokenStream,
    context_expr: &TokenStream,
    return_type: &TokenStream,
    field_statements: &[TokenStream],
    result_expr: &TokenStream,
) -> TokenStream {
    let budget = format.0.values().any(uses_object_budget).then(|| {
        quote! {
            let mut object_budget = peppylib::encoding::ObjectBudget::of_message(payload);
        }
    });
    let root_stmt = if field_statements.is_empty() {
        quote! {
            message_reader
                .get_root::<#reader_type>()
                .map_err(|source| crate::Error::Deserialization(
                    format!("{}: {}", context, source)
                ))?;
        }
    } else {
        quote! {
            let root = message_reader
                .get_root::<#reader_type>()
                .map_err(|source| crate::Error::Deserialization(
                    format!("{}: {}", context, source)
                ))?;
        }
    };

    quote! {
        fn #fn_name(payload: &[u8]) -> crate::Result<#return_type> {
            #[allow(clippy::all)]
            let context = #context_expr;
            #budget
            let options = peppylib::encoding::reader_options(payload);
            let mut payload = payload;
            let message_reader = capnp::serialize::read_message_from_flat_slice(
                    &mut payload,
                    options,
                )
                .map_err(|source| crate::Error::Deserialization(
                    format!("{}: {}", context, source)
                ))?;

            #root_stmt

            #(#field_statements)*

            Ok(#result_expr)
        }
    }
}

fn uses_object_budget(schema: &SchemaType) -> bool {
    match schema {
        SchemaType::Array(array) => matches!(
            array.items.as_ref(),
            SchemaType::Object(item) if !item.fields.is_empty()
        ),
        SchemaType::Object(object) => object.fields.values().any(uses_object_budget),
        SchemaType::Type(_) | SchemaType::Primitive(_) => false,
    }
}

/// Deserializes all fields from a `MessageFormat`, iterating directly over format fields.
///
/// Returns `(field_statements, field_inits)` where:
/// - `field_statements`: variable binding statements for each deserialized field
/// - `field_inits`: struct field initializers (`field_name: value_ident`)
pub(super) fn deserialize_format_fields(
    format: &MessageFormat,
    struct_prefix: &str,
    context_expr: &TokenStream,
) -> Result<(Vec<TokenStream>, Vec<TokenStream>)> {
    generate_struct_field_readers(
        &quote!(root),
        &format.0,
        struct_prefix,
        context_expr,
        &mut NameGenerator::new(),
    )
}

/// Generates the readers of every field of a struct read from
/// `reader_expr`, in field order, and returns their statements with the
/// `field: value` initializers of the struct. The structs nested in the
/// fields take `struct_prefix`.
fn generate_struct_field_readers(
    reader_expr: &TokenStream,
    fields: &IndexMap<String, SchemaType>,
    struct_prefix: &str,
    context_expr: &TokenStream,
    names: &mut NameGenerator,
) -> Result<(Vec<TokenStream>, Vec<TokenStream>)> {
    let mut field_statements = Vec::new();
    let mut field_inits = Vec::with_capacity(fields.len());

    for (field_name, schema) in fields {
        let (mut statements, value_ident) = generate_field_reader_statements(
            reader_expr,
            field_name,
            schema,
            struct_prefix,
            context_expr,
            names,
        )?;
        field_statements.append(&mut statements);
        let field_ident = Ident::new(&sanitize_rust_identifier(field_name), Span::call_site());
        field_inits.push(quote!(#field_ident: #value_ident));
    }

    Ok((field_statements, field_inits))
}

/// Generates the statements that read one present field: the wire value
/// itself, without a presence check.
fn generate_present_field_reader_statements(
    reader_expr: &TokenStream,
    field_name: &str,
    schema: &SchemaType,
    struct_prefix: &str,
    context_expr: &TokenStream,
    names: &mut NameGenerator,
) -> Result<(Vec<TokenStream>, Ident)> {
    match schema {
        SchemaType::Type(_) | SchemaType::Primitive(_) => {
            generate_primitive_reader(reader_expr, field_name, schema, context_expr, names)
        }
        SchemaType::Array(array) => generate_array_reader(
            reader_expr,
            field_name,
            array,
            struct_prefix,
            context_expr,
            names,
        ),
        SchemaType::Object(object) => generate_object_reader(
            reader_expr,
            field_name,
            &object.fields,
            struct_prefix,
            context_expr,
            names,
        ),
    }
}

/// The `get_<field>` reader method of a capnp field.
fn build_getter_ident(field_name: &str) -> Ident {
    Ident::new(
        &format!("get_{}", sanitize_component(field_name)),
        Span::call_site(),
    )
}

/// The closure that turns a read error of a field into the generated
/// crate's deserialization error. Every reader maps through it, so the
/// message a user sees names the field and the message context the same
/// way for every field shape.
fn build_field_error_mapper(field_literal: &Literal, context_expr: &TokenStream) -> TokenStream {
    quote! {
        |source| {
            #[allow(clippy::all)]
            let context = #context_expr;
            crate::Error::Deserialization(
                format!("field '{}' in {}: {}", #field_literal, context, source)
            )
        }
    }
}

/// The statement that reads a pointer field (text, data, a list or a
/// struct) into `target`, failing with the field's deserialization error.
fn build_pointer_field_read(
    target: &Ident,
    reader_expr: &TokenStream,
    getter: &Ident,
    field_literal: &Literal,
    context_expr: &TokenStream,
) -> TokenStream {
    let error_mapper = build_field_error_mapper(field_literal, context_expr);
    quote! {
        let #target = #reader_expr
            .reborrow()
            .#getter()
            .map_err(#error_mapper)?;
    }
}

/// Generates the statements that read a present primitive field. A
/// present `optional` scalar is the value of the wrapper struct that its
/// field points to.
fn generate_primitive_reader(
    reader_expr: &TokenStream,
    field_name: &str,
    schema: &SchemaType,
    context_expr: &TokenStream,
    names: &mut NameGenerator,
) -> Result<(Vec<TokenStream>, Ident)> {
    let Some(token) = schema.as_type_token() else {
        return Err(Error::InvariantViolation {
            context: format!("`{field_name}` is read as a primitive field, which has a type token"),
        });
    };
    let method_ident = build_getter_ident(field_name);
    let value_ident = names.next(field_name);
    let field_literal = Literal::string(field_name);

    let read = match token {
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
            if schema.optional_scalar().is_some() {
                let wrapper_ident = names.next("wrapper");
                let get_value = Ident::new(
                    &format!("get_{OPTIONAL_SCALAR_VALUE_FIELD}"),
                    Span::call_site(),
                );
                let statements = vec![
                    build_pointer_field_read(
                        &wrapper_ident,
                        reader_expr,
                        &method_ident,
                        &field_literal,
                        context_expr,
                    ),
                    quote!(let #value_ident = #wrapper_ident.#get_value();),
                ];
                return Ok((statements, value_ident));
            }
            let statement = quote! {
                let #value_ident = #reader_expr.reborrow().#method_ident();
            };
            (vec![statement], value_ident)
        }
        TypeToken::String => {
            let reader_ident = names.next("text");
            let error_mapper = build_field_error_mapper(&field_literal, context_expr);
            let statements = vec![
                build_pointer_field_read(
                    &reader_ident,
                    reader_expr,
                    &method_ident,
                    &field_literal,
                    context_expr,
                ),
                quote! {
                    let #value_ident = #reader_ident
                        .to_str()
                        .map_err(#error_mapper)?
                        .to_owned();
                },
            ];
            (statements, value_ident)
        }
        TypeToken::Bytes => {
            let reader_ident = names.next("data");
            let statements = vec![
                build_pointer_field_read(
                    &reader_ident,
                    reader_expr,
                    &method_ident,
                    &field_literal,
                    context_expr,
                ),
                quote! {
                    let #value_ident = #reader_ident.to_vec();
                },
            ];
            (statements, value_ident)
        }
        TypeToken::Time => {
            let reader_ident = names.next("timestamp");
            let capnp_ident = names.next("capnp_timestamp");
            let statements = vec![
                build_pointer_field_read(
                    &reader_ident,
                    reader_expr,
                    &method_ident,
                    &field_literal,
                    context_expr,
                ),
                quote! {
                    let #capnp_ident = peppylib::encoding::CapnpTimestamp {
                        sec: #reader_ident.get_sec(),
                        nsec: #reader_ident.get_nsec(),
                    };
                    let #value_ident = peppylib::encoding::convert_time_from_capnp(#capnp_ident);
                },
            ];
            (statements, value_ident)
        }
    };
    Ok(read)
}

fn generate_array_reader(
    reader_expr: &TokenStream,
    field_name: &str,
    array: &ArraySchema,
    struct_prefix: &str,
    context_expr: &TokenStream,
    names: &mut NameGenerator,
) -> Result<(Vec<TokenStream>, Ident)> {
    let method_ident = build_getter_ident(field_name);
    match array.items.as_ref() {
        SchemaType::Object(object) => generate_object_array_reader(
            reader_expr,
            field_name,
            &object.fields,
            struct_prefix,
            context_expr,
            names,
            array.length,
        ),
        _ => match array.items.as_ref().as_type_token() {
            Some(TypeToken::U8) => Ok(generate_u8_array_reader(
                reader_expr,
                field_name,
                &method_ident,
                array.length,
                context_expr,
                names,
            )),
            Some(token) => Ok(generate_primitive_array_reader(
                reader_expr,
                field_name,
                token,
                &method_ident,
                array.length,
                context_expr,
                names,
            )),
            None => Err(Error::UnsupportedArrayItemSchema {
                field: field_name.to_string(),
            }),
        },
    }
}

fn generate_u8_array_reader(
    reader_expr: &TokenStream,
    field_name: &str,
    method_ident: &Ident,
    length: Option<usize>,
    context_expr: &TokenStream,
    names: &mut NameGenerator,
) -> (Vec<TokenStream>, Ident) {
    let reader_ident = names.next("data");
    let value_ident = names.next(field_name);
    let field_literal = Literal::string(field_name);

    let mut statements = vec![build_pointer_field_read(
        &reader_ident,
        reader_expr,
        method_ident,
        &field_literal,
        context_expr,
    )];

    match length {
        Some(len) => {
            let len_lit = Literal::usize_unsuffixed(len);
            let array_ident = names.next("bytes");
            statements.push(quote! {
                if #reader_ident.len() as usize != #len_lit {
                    let actual = #reader_ident.len() as usize;
                    return Err(crate::Error::Deserialization(
                        format!("invalid fixed bytes length for field '{}': expected {}, got {}", #field_literal, #len_lit, actual)
                    ));
                }
            });
            statements.push(quote! {
                let mut #array_ident = [0u8; #len_lit];
                for (idx, byte) in #reader_ident.iter().enumerate() {
                    #array_ident[idx] = *byte;
                }
                let #value_ident = #array_ident;
            });
        }
        None => {
            statements.push(quote! {
                let #value_ident = #reader_ident.to_vec();
            });
        }
    }

    (statements, value_ident)
}

fn generate_primitive_array_reader(
    reader_expr: &TokenStream,
    field_name: &str,
    token: &TypeToken,
    method_ident: &Ident,
    length: Option<usize>,
    context_expr: &TokenStream,
    names: &mut NameGenerator,
) -> (Vec<TokenStream>, Ident) {
    let reader_ident = names.next("list");
    let value_ident = names.next(field_name);
    let field_literal = Literal::string(field_name);

    let element_ty = primitive_type_token(token);

    let mut statements = vec![build_pointer_field_read(
        &reader_ident,
        reader_expr,
        method_ident,
        &field_literal,
        context_expr,
    )];

    // A text or data list's iterator yields `Result<_, capnp::Error>` per
    // element (each pointer can fail to resolve on its own), unlike a
    // numeric list's plain values, so those elements convert through the
    // same fallible path the scalar string and bytes readers use.
    let pointer_element_expr = match token {
        TypeToken::String => Some(quote! {
            element
                .map_err(|source| source.to_string())
                .and_then(|text| {
                    text.to_str().map(str::to_owned).map_err(|source| source.to_string())
                })
        }),
        TypeToken::Bytes => Some(quote! {
            element.map(|data| data.to_vec()).map_err(|source| source.to_string())
        }),
        _ => None,
    };
    let error_mapper = build_field_error_mapper(&field_literal, context_expr);
    let collect_pointer_elements = |vec_ident: &Ident, element_expr: &TokenStream| {
        quote! {
            let #vec_ident = #reader_ident
                .iter()
                .map(|element| {
                    (#element_expr).map_err(#error_mapper)
                })
                .collect::<::std::result::Result<Vec<#element_ty>, crate::Error>>()?;
        }
    };

    if let Some(len) = length {
        let len_lit = Literal::usize_unsuffixed(len);
        statements.push(quote! {
            if #reader_ident.len() as usize != #len_lit {
                let actual = #reader_ident.len() as usize;
                return Err(crate::Error::Deserialization(
                    format!("invalid fixed list length for field '{}': expected {}, got {}", #field_literal, #len_lit, actual)
                ));
            }
        });
        if let Some(element_expr) = &pointer_element_expr {
            let vec_ident = names.next("elements");
            statements.push(collect_pointer_elements(&vec_ident, element_expr));
            statements.push(quote! {
                let #value_ident: [#element_ty; #len_lit] = match #vec_ident.try_into() {
                    Ok(array) => array,
                    // Unreachable: the length was checked above.
                    Err(elements) => {
                        return Err(crate::Error::Deserialization(
                            format!("invalid fixed list length for field '{}': expected {}, got {}", #field_literal, #len_lit, elements.len())
                        ));
                    }
                };
            });
        } else {
            statements.push(quote! {
                let mut #value_ident: [#element_ty; #len_lit] = [#element_ty::default(); #len_lit];
                for (idx, element) in #reader_ident.iter().enumerate() {
                    #value_ident[idx] = element;
                }
            });
        }
    } else if let Some(element_expr) = &pointer_element_expr {
        statements.push(collect_pointer_elements(&value_ident, element_expr));
    } else {
        statements.push(quote! {
            let #value_ident = #reader_ident.iter().collect::<Vec<#element_ty>>();
        });
    }

    (statements, value_ident)
}

fn generate_object_reader(
    reader_expr: &TokenStream,
    field_name: &str,
    object: &IndexMap<String, SchemaType>,
    struct_prefix: &str,
    context_expr: &TokenStream,
    names: &mut NameGenerator,
) -> Result<(Vec<TokenStream>, Ident)> {
    let method_ident = build_getter_ident(field_name);
    let reader_ident = names.next("reader");
    let field_literal = Literal::string(field_name);
    let mut statements = vec![build_pointer_field_read(
        &reader_ident,
        reader_expr,
        &method_ident,
        &field_literal,
        context_expr,
    )];

    // The struct this reader builds and the prefix its own nested structs
    // continue from are the same name, so it is computed once: the declared
    // type and the constructed type cannot drift apart.
    let nested_prefix = nested_type_name(struct_prefix, field_name);
    let (field_statements, field_inits) = generate_struct_field_readers(
        &quote!(#reader_ident),
        object,
        &nested_prefix,
        context_expr,
        names,
    )?;
    statements.extend(field_statements);

    let struct_ident = Ident::new(&nested_prefix, Span::call_site());
    let value_ident = names.next(field_name);
    statements.push(quote! {
        let #value_ident = #struct_ident {
            #( #field_inits ),*
        };
    });

    Ok((statements, value_ident))
}

fn generate_object_array_reader(
    reader_expr: &TokenStream,
    field_name: &str,
    fields: &IndexMap<String, SchemaType>,
    struct_prefix: &str,
    context_expr: &TokenStream,
    names: &mut NameGenerator,
    length: Option<usize>,
) -> Result<(Vec<TokenStream>, Ident)> {
    let method_ident = build_getter_ident(field_name);
    let list_ident = names.next("list");
    let result_ident = names.next("result");
    let value_ident = names.next(field_name);
    let field_literal = Literal::string(field_name);

    let nested_prefix = array_item_type_name(struct_prefix, field_name);
    let struct_ident = Ident::new(&nested_prefix, Span::call_site());

    let element_ident = names.next("element");
    let (field_statements, field_inits) = generate_struct_field_readers(
        &quote!(#element_ident),
        fields,
        &nested_prefix,
        context_expr,
        names,
    )?;

    let mut statements = vec![build_pointer_field_read(
        &list_ident,
        reader_expr,
        &method_ident,
        &field_literal,
        context_expr,
    )];

    if !fields.is_empty() {
        statements.push(quote! {
            object_budget
                .take(#list_ident.len(), #field_literal)
                .map_err(crate::Error::Deserialization)?;
        });
    }

    if let Some(len) = length {
        let len_lit = Literal::usize_unsuffixed(len);
        let idx_ident = names.next("idx");
        statements.push(quote! {
            if #list_ident.len() != #len_lit as u32 {
                return Err(crate::Error::Deserialization(
                    format!("invalid fixed list length for field '{}': expected {}, got {}", #field_literal, #len_lit, #list_ident.len())
                ));
            }
            let #value_ident: [#struct_ident; #len_lit] = core::array::try_from_fn(|#idx_ident| {
                let #element_ident = #list_ident.get(#idx_ident as u32);
                #( #field_statements )*
                Ok::<_, crate::Error>(#struct_ident {
                    #( #field_inits ),*
                })
            })?;
        });
    } else {
        statements.push(quote! {
            let mut #result_ident = Vec::with_capacity(#list_ident.len() as usize);
            for #element_ident in #list_ident.iter() {
                #( #field_statements )*
                #result_ident.push(#struct_ident {
                    #( #field_inits ),*
                });
            }
            let #value_ident = #result_ident;
        });
    }

    Ok((statements, value_ident))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call_object_array_reader(length: Option<usize>) -> String {
        let reader_expr = quote!(reader);
        let mut fields = IndexMap::new();
        fields.insert("x".to_string(), SchemaType::Type(TypeToken::I32));
        let context_expr = quote!("TestMsg");
        let mut names = NameGenerator::new();

        let (statements, _) = generate_object_array_reader(
            &reader_expr,
            "frames",
            &fields,
            "Test",
            &context_expr,
            &mut names,
            length,
        )
        .unwrap();

        let combined = quote! { #( #statements )* };
        combined.to_string()
    }

    /// An `$optional` scalar is read only when its field has its wrapper
    /// struct, and its value is the `value` of that struct; an absent one
    /// reads as `None`.
    #[test]
    fn an_optional_scalar_reads_the_value_of_its_wrapper_when_present() {
        let schema = SchemaType::Primitive(config::node::PrimitiveSchema {
            optional: true,
            ..config::node::PrimitiveSchema::of(TypeToken::U32)
        });
        let mut names = NameGenerator::new();

        let (statements, value_ident) = generate_field_reader_statements(
            &quote!(root),
            "count",
            &schema,
            "Test",
            &quote!("TestMsg"),
            &mut names,
        )
        .unwrap();

        // The `Option` local takes its name before the values it reads.
        let code = quote! { #( #statements )* }.to_string();
        assert_eq!(value_ident, "count_opt_0");
        let expected = quote! {
            let count_opt_0 = if root.reborrow().has_count() {
                let wrapper_2 = root
                    .reborrow()
                    .get_count()
                    .map_err(|source| {
                        #[allow(clippy::all)]
                        let context = "TestMsg";
                        crate::Error::Deserialization(
                            format!("field '{}' in {}: {}", "count", context, source)
                        )
                    })?;
                let count_1 = wrapper_2.get_value();
                Some(count_1)
            } else {
                None
            };
        };
        assert_eq!(code, expected.to_string());
    }

    #[test]
    fn object_array_reader_fixed_length_uses_array() {
        let code = call_object_array_reader(Some(4));
        assert!(
            code.contains("[TestFramesItem ; 4]"),
            "fixed-length path must produce a [T; N] array, got: {code}"
        );
        assert!(
            code.contains("try_from_fn"),
            "fixed-length path must use core::array::try_from_fn, got: {code}"
        );
        assert!(
            code.contains(r#""frames" , 4"#),
            "error message must reference field name and expected length, got: {code}"
        );
    }

    #[test]
    fn object_array_reader_dynamic_length_uses_vec() {
        let code = call_object_array_reader(None);
        assert!(
            !code.contains("try_into"),
            "dynamic-length path must not use try_into, got: {code}"
        );
        assert!(
            code.contains("Vec :: with_capacity"),
            "dynamic-length path must use Vec::with_capacity, got: {code}"
        );
    }
}
