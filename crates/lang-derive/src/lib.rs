//! `#[derive(StripSpans)]`: the span walk for `afkd-lang`'s model, total by construction
//! so a new field cannot escape it. An unattributed field recurses, and a scalar field
//! fails to compile until classified: `#[strip_spans(span)]` resets a source span to its
//! `Default`, `#[strip_spans(keep)]` leaves a semantic scalar alone. Two attributes are
//! needed because a derive sees tokens, not types. Enums match every variant with no `_`
//! arm, so a new variant breaks the build the same way.

#![allow(clippy::needless_pass_by_value, reason = "cleared by the next change")]

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::{Data, DeriveInput, Fields, Ident};

/// What the derive emits for one field (see the crate docs).
enum Mode {
    /// No attribute: recurse into the field's own `StripSpans` walk.
    Recurse,
    /// `#[strip_spans(span)]`: reset the field to `Default::default()`.
    Span,
    /// `#[strip_spans(keep)]`: leave the field untouched.
    Keep,
}

/// Reads a field's `#[strip_spans(...)]` classification, [`Mode::Recurse`] without one; any
/// content other than `span` or `keep` is a compile error.
fn field_mode(attrs: &[syn::Attribute]) -> syn::Result<Mode> {
    for attr in attrs {
        if !attr.path().is_ident("strip_spans") {
            continue;
        }
        let word: Ident = attr.parse_args()?;
        return match word.to_string().as_str() {
            "span" => Ok(Mode::Span),
            "keep" => Ok(Mode::Keep),
            _ => Err(syn::Error::new(
                word.span(),
                "expected `#[strip_spans(span)]` or `#[strip_spans(keep)]`",
            )),
        };
    }
    Ok(Mode::Recurse)
}

/// Derives `StripSpans` for a struct or enum reachable from `Config`.
#[proc_macro_derive(StripSpans, attributes(strip_spans))]
pub fn derive_strip_spans(input: TokenStream) -> TokenStream {
    let input = syn::parse_macro_input!(input as DeriveInput);
    expand(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand(input: DeriveInput) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    let body = match &input.data {
        Data::Struct(data) => struct_body(&data.fields)?,
        Data::Enum(data) => enum_body(name, data)?,
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                name,
                "StripSpans cannot be derived for a union",
            ))
        }
    };
    Ok(quote! {
        impl #impl_generics crate::semantic::StripSpans for #name #ty_generics #where_clause {
            fn strip_spans(&mut self) {
                #body
            }
        }
    })
}

/// The `strip_spans` body for a struct: one statement per field, in declaration order.
fn struct_body(fields: &Fields) -> syn::Result<TokenStream2> {
    let Fields::Named(fields) = fields else {
        return Err(syn::Error::new_spanned(
            fields,
            "StripSpans derive supports only structs with named fields",
        ));
    };
    let mut stmts = Vec::new();
    for field in &fields.named {
        let ident = field.ident.as_ref().expect("named field");
        match field_mode(&field.attrs)? {
            Mode::Recurse => stmts.push(quote! {
                crate::semantic::StripSpans::strip_spans(&mut self.#ident);
            }),
            Mode::Span => stmts.push(quote! {
                self.#ident = ::core::default::Default::default();
            }),
            Mode::Keep => {}
        }
    }
    Ok(quote! { #(#stmts)* })
}

/// The `strip_spans` body for an enum: a `match` over every variant with no `_` arm, so a
/// new variant is forced into the walk.
fn enum_body(name: &Ident, data: &syn::DataEnum) -> syn::Result<TokenStream2> {
    let mut arms = Vec::new();
    for variant in &data.variants {
        let vname = &variant.ident;
        let arm = match &variant.fields {
            Fields::Named(fields) => {
                let mut binds = Vec::new();
                let mut body = Vec::new();
                for field in &fields.named {
                    let ident = field.ident.as_ref().expect("named field");
                    match field_mode(&field.attrs)? {
                        Mode::Recurse => {
                            binds.push(quote! { #ident });
                            body.push(quote! {
                                crate::semantic::StripSpans::strip_spans(#ident);
                            });
                        }
                        Mode::Span => {
                            binds.push(quote! { #ident });
                            body.push(quote! { *#ident = ::core::default::Default::default(); });
                        }
                        Mode::Keep => binds.push(quote! { #ident: _ }),
                    }
                }
                quote! { #name::#vname { #(#binds),* } => { #(#body)* } }
            }
            Fields::Unnamed(fields) => {
                let mut binds = Vec::new();
                let mut body = Vec::new();
                for (i, field) in fields.unnamed.iter().enumerate() {
                    let ident = format_ident!("__field{i}");
                    match field_mode(&field.attrs)? {
                        Mode::Recurse => {
                            binds.push(quote! { #ident });
                            body.push(quote! {
                                crate::semantic::StripSpans::strip_spans(#ident);
                            });
                        }
                        Mode::Span => {
                            binds.push(quote! { #ident });
                            body.push(quote! { *#ident = ::core::default::Default::default(); });
                        }
                        Mode::Keep => binds.push(quote! { _ }),
                    }
                }
                quote! { #name::#vname ( #(#binds),* ) => { #(#body)* } }
            }
            Fields::Unit => quote! { #name::#vname => {} },
        };
        arms.push(arm);
    }
    Ok(quote! {
        match self {
            #(#arms)*
        }
    })
}
