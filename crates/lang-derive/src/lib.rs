//! `#[derive(StripSpans)]` — the by-construction span walk for `afkd-lang`.
//!
//! [`afkd_lang::StripSpans`](../afkd_lang/trait.StripSpans.html) reduces a model
//! value to its canonical semantic form: every source-span field zeroed, everything
//! else recursed into. Hand-writing that walk (one `impl` per reachable type) made the
//! *exhaustiveness contract* — "every field of every reachable type is visited" — a
//! matter of discipline: forgetting a field's line silently made two configs that
//! differ only there compare equal. This derive makes the walk **total by
//! construction** instead: every field is emitted, so a new field cannot escape it.
//!
//! For each field the derive emits one of three things, chosen by attribute:
//!
//! - **no attribute** → `StripSpans::strip_spans(&mut field)`. A field whose type is
//!   not `StripSpans` (every scalar: `usize`, `String`, `PathBuf`, `Duration`, `bool`)
//!   fails to compile here, forcing the author to classify it. That failure *is* the
//!   contract — a new scalar field cannot be silently dropped.
//! - **`#[strip_spans(span)]`** → `field = Default::default()`. Resets a source span to
//!   its zero value (a `line` to `0`, a `file: PathBuf` to empty, an `order` to `0`).
//! - **`#[strip_spans(keep)]`** → nothing. Leaves a semantic scalar (a name, a kept
//!   flag, the keymap) untouched, so it still participates in the comparison.
//!
//! Two attributes are irreducible: the derive sees *tokens*, not types, so it cannot
//! tell a span scalar (`line: usize`, zero it) from a semantic one (`timeout: Duration`,
//! keep it). Enums are walked with a `match` over every variant and no `_` arm, so a new
//! span-carrying variant breaks the build the same way a new field does.
//!
//! This crate handles only the struct/enum shapes present in `afkd-lang`'s runtime
//! model. The genuinely non-mechanical impls (those that *sort* a list or reach through
//! opaque accessors) stay hand-written in `afkd-lang`'s `semantic` module.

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

/// Read a field's `#[strip_spans(...)]` classification, defaulting to [`Mode::Recurse`]
/// when the field carries no such attribute. Any content other than the bare word
/// `span` or `keep` is a compile error — the single error surface this crate exposes.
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

/// Derive `StripSpans` for a struct or enum reachable from `Config`. See the crate docs
/// for the field-attribute vocabulary and the by-construction guarantee.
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
