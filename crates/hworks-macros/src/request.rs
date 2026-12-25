use std::collections::HashSet;

use proc_macro2::TokenStream;
use quote::quote;
use syn::punctuated::Punctuated;
use syn::{Data, DeriveInput, Fields, Ident, LitStr, Token, Type};

use crate::serde_attrs::{self, Container, Fallback};
use crate::{types, validate};

enum Marker {
    Header(String),
    Claim(String),
    Query,
}

fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

fn marker(field: &syn::Field) -> syn::Result<Option<Marker>> {
    let mut found = None;
    for attr in &field.attrs {
        let marker = if attr.path().is_ident("header") {
            let name: LitStr = attr.parse_args()?;
            if !is_header_name(&name.value()) {
                return Err(syn::Error::new(name.span(), "not a valid header name"));
            }
            Marker::Header(name.value())
        } else if attr.path().is_ident("claim") {
            let name: LitStr = attr.parse_args()?;
            if name.value().is_empty() {
                return Err(syn::Error::new(name.span(), "a claim needs a name"));
            }
            Marker::Claim(name.value())
        } else if attr.path().is_ident("query") {
            attr.meta.require_path_only().map_err(|error| {
                syn::Error::new(
                    error.span(),
                    "#[query] takes no arguments; use #[serde(rename = \"..\")] to change the name",
                )
            })?;
            Marker::Query
        } else {
            continue;
        };
        if found.replace(marker).is_some() {
            return Err(syn::Error::new_spanned(
                attr,
                "a field has one source: keep one of #[header], #[claim] and #[query]",
            ));
        }
    }
    Ok(found)
}

// What the binder needs to know of a struct's fields, and how to build the struct from them.
struct Plan {
    declarations: Vec<TokenStream>,
    values: Vec<TokenStream>,
}

fn unsupported(path: &syn::Path) -> syn::Error {
    let name = quote!(#path).to_string();
    syn::Error::new_spanned(
        path,
        format!("`#[serde({name})]` is not supported on #[request]: binding does not follow it"),
    )
}

fn function(path: &str) -> syn::Result<syn::ExprPath> {
    syn::parse_str(path)
}

fn fallback(default: &Fallback) -> syn::Result<Option<TokenStream>> {
    Ok(match default {
        None => None,
        Some(None) => Some(quote!(::core::default::Default::default())),
        Some(Some(path)) => {
            let path = function(path)?;
            Some(quote!(#path()))
        }
    })
}

// `strict` for #[request], where mistakes stop the build and a flattened type must be one that
// binding can follow. A #[dto] is only looked at when it is flattened, at startup.
fn plan(
    fields: &Punctuated<syn::Field, Token![,]>,
    container: &Container,
    strict: bool,
) -> syn::Result<Plan> {
    let mut used = HashSet::new();
    let mut declarations = Vec::new();
    let mut values = Vec::new();
    for field in fields {
        let Some(ident) = &field.ident else { continue };
        let serde = serde_attrs::field(&field.attrs)?;
        let marker = marker(field)?;
        if let (true, Some(path)) = (strict, &serde.unsupported) {
            return Err(unsupported(path));
        }
        let from_container = || container.default.as_ref().map(|_| quote!(__default.#ident));
        let absent = match fallback(&serde.default)? {
            Some(value) => Some(value),
            None => from_container(),
        };
        if serde.skip_deserializing {
            if marker.is_some() {
                return Err(syn::Error::new_spanned(
                    ident,
                    "serde skips this field, so it cannot be bound from the request",
                ));
            }
            let value = absent.unwrap_or_else(|| quote!(::core::default::Default::default()));
            values.push(quote!(#ident: #value));
            continue;
        }
        if serde.flatten && matches!(marker, Some(Marker::Header(_) | Marker::Claim(_))) {
            return Err(syn::Error::new_spanned(
                ident,
                "a flattened field cannot come from a header or a claim",
            ));
        }
        if serde.flatten && serde.read_with.is_some() {
            return Err(syn::Error::new_spanned(
                ident,
                "a flattened field is bound field by field, so it cannot have `with` or \
                 `deserialize_with`",
            ));
        }

        let names = serde_attrs::names(ident, container, &serde);
        if !serde.flatten {
            for name in std::iter::once(&names.deserialize).chain(&serde.aliases) {
                if !used.insert(name.clone()) {
                    return Err(syn::Error::new_spanned(
                        ident,
                        format!("two fields are both read from `{name}`"),
                    ));
                }
            }
        }

        let ty = &field.ty;
        let (depth, inner) = types::unwrap_options(ty);
        let optional = depth > 0 || serde.default.is_some() || container.default.is_some();
        let repeated = types::is_sequence(inner);
        let probe = quote!((&::hworks::__private::FlatProbe::<#ty>::new()));
        let opaque = quote! {
            #[allow(unused_imports)]
            use ::hworks::__private::{ViaFlatten as _, ViaOpaque as _};
        };
        let flatten = match (serde.flatten, strict) {
            (false, _) => quote!(::core::option::Option::None),
            (true, true) => {
                quote!(::core::option::Option::Some(::hworks::__private::flat::<#ty>()))
            }
            (true, false) => quote!(::core::option::Option::Some({ #opaque #probe.flat() })),
        };
        values.push(if serde.flatten {
            if strict {
                quote!(#ident: <#ty as ::hworks::__private::Flatten>::bind(__binder)?)
            } else {
                quote!(#ident: { #opaque #probe.bind(__binder)? })
            }
        } else {
            let read = match &serde.read_with {
                Some(path) => {
                    let path = function(path)?;
                    quote!(__slot.read_with(|node| #path(node))?)
                }
                None => quote!(__slot.read()?),
            };
            let read = match absent {
                Some(value) => quote!(if __slot.present() { #read } else { #value }),
                None => read,
            };
            quote!(#ident: {
                let __slot = __binder.field();
                #read
            })
        });

        let aliases = &serde.aliases;
        let (name, serde_name, serialize_name) =
            (&names.rust, &names.deserialize, &names.serialize);
        let marker = match marker {
            None => quote!(::core::option::Option::None),
            Some(Marker::Header(header)) => {
                quote!(::core::option::Option::Some(::hworks::__private::Marker::Header(#header)))
            }
            Some(Marker::Claim(claim)) => {
                quote!(::core::option::Option::Some(::hworks::__private::Marker::Claim(#claim)))
            }
            Some(Marker::Query) => {
                quote!(::core::option::Option::Some(
                    ::hworks::__private::Marker::Query
                ))
            }
        };

        declarations.push(quote! {
            ::hworks::__private::FieldDecl {
                name: #name,
                serde_name: #serde_name,
                serialize_name: #serialize_name,
                aliases: &[#(#aliases),*],
                marker: #marker,
                optional: #optional,
                repeated: #repeated,
                flatten: #flatten,
                kind: || {
                    #[allow(unused_imports)]
                    use ::hworks::__private::{ViaSpecial as _, ViaValue as _};
                    (&::hworks::__private::KindProbe::<#ty>::new()).kind()
                },
            }
        });
    }
    Ok(Plan {
        declarations,
        values,
    })
}

fn flatten_impl(
    input: &DeriveInput,
    bounds: &[TokenStream],
    shape: TokenStream,
    bind: TokenStream,
) -> TokenStream {
    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    let existing = where_clause.map(|w| w.predicates.iter());
    let existing = existing.into_iter().flatten();
    quote! {
        #[automatically_derived]
        #[allow(unused_variables, unused_mut, deprecated, clippy::all)]
        impl #impl_generics ::hworks::__private::Flatten for #name #type_generics
        where #(#existing,)* #(#bounds),*
        {
            fn shape() -> ::hworks::__private::Shape {
                #shape
            }

            fn bind(
                __binder: &mut ::hworks::__private::Binder,
            ) -> ::core::result::Result<Self, ::hworks::__private::BindError> {
                #bind
            }
        }
    }
}

fn from_fields(container: &Container, plan: &Plan) -> syn::Result<(TokenStream, TokenStream)> {
    let default = match &container.default {
        None => quote!(),
        Some(None) => quote!(let __default = <Self as ::core::default::Default>::default();),
        Some(Some(path)) => {
            let path = function(path)?;
            quote!(let __default: Self = #path();)
        }
    };
    let (declarations, values) = (&plan.declarations, &plan.values);
    let shape = quote!(::hworks::__private::Shape::Fields(
        ::std::vec![#(#declarations),*]
    ));
    let bind = quote! {
        #default
        ::core::result::Result::Ok(Self { #(#values),* })
    };
    Ok((shape, bind))
}

pub(crate) fn derive(input: &DeriveInput) -> syn::Result<TokenStream> {
    let fields = match &input.data {
        Data::Struct(data) => match &data.fields {
            Fields::Named(named) => Some(&named.named),
            _ => None,
        },
        _ => None,
    };
    let Some(fields) = fields else {
        return Err(syn::Error::new_spanned(
            input,
            "#[request] goes on a struct with named fields",
        ));
    };
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "#[request] does not support generic types",
        ));
    }

    let (mut form, mut sealed) = (false, false);
    for attr in &input.attrs {
        if ["header", "claim", "query"]
            .iter()
            .any(|name| attr.path().is_ident(name))
        {
            return Err(syn::Error::new_spanned(
                attr,
                "#[header], #[claim] and #[query] go on a field",
            ));
        }
        if attr.path().is_ident("hworks") {
            let word = attr.parse_args::<Ident>()?;
            form |= word == "form";
            sealed |= word == "sealed";
        }
    }

    let container = serde_attrs::container(&input.attrs)?;
    if let Some(path) = &container.unsupported {
        return Err(unsupported(path));
    }
    let plan = plan(fields, &container, true)?;
    let (shape, bind) = from_fields(&container, &plan)?;
    let flatten = flatten_impl(input, &[], shape, bind);

    let validation = validate::implementation(input)?;
    let name = &input.ident;
    let type_name = name.to_string();
    let deny_unknown_fields = container.deny_unknown_fields;

    let deserialize = sealed.then(|| {
        quote! {
            #[automatically_derived]
            impl<'de> ::hworks::__private::serde::Deserialize<'de> for #name {
                fn deserialize<D: ::hworks::__private::serde::Deserializer<'de>>(
                    deserializer: D,
                ) -> ::core::result::Result<Self, D::Error> {
                    ::hworks::__private::outside_binding(deserializer)
                }
            }
        }
    });

    Ok(quote! {
        #validation
        #flatten
        #deserialize

        #[automatically_derived]
        impl ::hworks::Request for #name {
            fn declaration() -> ::hworks::__private::RequestDecl {
                ::hworks::__private::RequestDecl {
                    type_name: #type_name,
                    form: #form,
                    deny_unknown_fields: #deny_unknown_fields,
                }
            }
        }
    })
}

// A borrowed field cannot be filled from data that is gone once it has been read.
fn borrows(ty: &Type) -> bool {
    match ty {
        Type::Reference(_) => true,
        Type::Array(array) => borrows(&array.elem),
        Type::Slice(slice) => borrows(&slice.elem),
        Type::Group(group) => borrows(&group.elem),
        Type::Paren(paren) => borrows(&paren.elem),
        Type::Tuple(tuple) => tuple.elems.iter().any(borrows),
        Type::Path(path) => path.path.segments.iter().any(|segment| {
            let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
                return false;
            };
            args.args.iter().any(|arg| match arg {
                syn::GenericArgument::Type(ty) => borrows(ty),
                syn::GenericArgument::Lifetime(_) => true,
                _ => false,
            })
        }),
        _ => false,
    }
}

// How a #[dto] behaves when it is flattened into a request.
pub(crate) fn derive_flatten(input: &DeriveInput) -> syn::Result<TokenStream> {
    let fields: Vec<&syn::Field> = match &input.data {
        Data::Struct(data) => data.fields.iter().collect(),
        Data::Enum(data) => data.variants.iter().flat_map(|v| &v.fields).collect(),
        Data::Union(_) => return Ok(quote!()),
    };
    if input.generics.lifetimes().next().is_some() || fields.iter().any(|f| borrows(&f.ty)) {
        return Ok(quote!());
    }

    let mut bounds: Vec<TokenStream> = input
        .generics
        .type_params()
        .map(|param| {
            let name = &param.ident;
            quote!(#name: ::hworks::__private::serde::de::DeserializeOwned)
        })
        .collect();
    let refused = |reason: &str| {
        let shape = quote!(::hworks::__private::Shape::Unsupported(#reason));
        let bind = quote!(::core::result::Result::Err(
            ::hworks::__private::BindError::unsupported()
        ));
        (shape, bind)
    };
    let (shape, bind) = match &input.data {
        Data::Enum(_) => (
            quote!(::hworks::__private::Shape::Enum),
            quote!(__binder.rest()),
        ),
        Data::Struct(data) => match &data.fields {
            Fields::Named(named) => {
                let container = serde_attrs::container(&input.attrs)?;
                let mut followed = container.unsupported.is_none();
                for field in &named.named {
                    let serde = serde_attrs::field(&field.attrs)?;
                    followed &= serde.unsupported.is_none();
                    if serde.skip_deserializing && !input.generics.params.is_empty() {
                        let ty = &field.ty;
                        bounds.push(quote!(#ty: ::core::default::Default));
                    }
                }
                if followed {
                    from_fields(&container, &plan(&named.named, &container, false)?)?
                } else {
                    refused("it uses a #[serde] attribute that binding does not follow")
                }
            }
            Fields::Unnamed(unnamed) if unnamed.unnamed.len() == 1 => {
                let ty = unnamed.unnamed.first().map(|f| &f.ty);
                let probe = quote! {
                    #[allow(unused_imports)]
                    use ::hworks::__private::{ViaFlatten as _, ViaOpaque as _};
                    (&::hworks::__private::FlatProbe::<#ty>::new())
                };
                (
                    quote!(({ #probe.flat() }.shape)()),
                    quote!(::core::result::Result::Ok(Self({ #probe.bind(__binder)? }))),
                )
            }
            _ => refused("it has no named fields"),
        },
        Data::Union(_) => return Ok(quote!()),
    };
    if !input.generics.params.is_empty() {
        bounds.push(quote!(Self: ::hworks::__private::serde::de::DeserializeOwned));
    }
    Ok(flatten_impl(input, &bounds, shape, bind))
}
