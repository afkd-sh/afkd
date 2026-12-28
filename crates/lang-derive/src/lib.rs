//! `#[derive(StripSpans)]`: the span walk for `afkd-lang`'s model, total by construction
//! so a new field cannot escape it. An unattributed field recurses, and a scalar field
//! fails to compile until classified: `#[strip_spans(span)]` resets a source span to its
//! `Default`, `#[strip_spans(keep)]` leaves a semantic scalar alone. Two attributes are
//! needed because a derive sees tokens, not types. Only a struct with named fields can derive
//! it: an enum or a union is refused.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{Data, DeriveInput, Fields, Ident};

/// What the derive emits for one field (see the crate docs).
enum Mode {
    /// No attribute: recurses into the field's own `StripSpans` walk.
    Recurse,
    /// `#[strip_spans(span)]`: resets the field to `Default::default()`.
    Span,
    /// `#[strip_spans(keep)]`: leaves the field untouched.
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

/// Derives `StripSpans` for a struct reachable from `Config`.
#[proc_macro_derive(StripSpans, attributes(strip_spans))]
pub fn derive_strip_spans(input: TokenStream) -> TokenStream {
    let input = syn::parse_macro_input!(input as DeriveInput);
    expand(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    let body = match &input.data {
        Data::Struct(data) => struct_body(&data.fields)?,
        Data::Enum(_) | Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                name,
                "StripSpans can be derived only for a struct",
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
