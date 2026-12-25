// serde builds some fields out of a buffer of its own, where binding's budget does not see them,
// and reads some types without asking for a value of that type. So HWorks writes the
// `Deserialize` of its types: serde derives it on a copy of the type, in which such a field is
// read on the budget, and a little code around that says how large the type is.

use std::collections::HashSet;

use proc_macro2::{Group, Literal, TokenStream, TokenTree};
use quote::{ToTokens, format_ident, quote};
use syn::punctuated::Punctuated;
use syn::{
    Attribute, Data, DeriveInput, Field, GenericArgument, Generics, Ident, Member, Meta,
    PathArguments, Token, Type, WherePredicate, parse_quote,
};

use crate::{serde_attrs, types, validate};

const COUNTED: &str = "::hworks::__private::counted";
const ADJACENT: &str = "::hworks::__private::counted_adjacent";

#[derive(Clone, Copy, PartialEq)]
enum Buffer {
    // serde has buffered it before the field is read.
    Always,
    // An adjacently tagged enum, which serde buffers only when the content comes before the tag.
    Sometimes,
}

#[derive(Default)]
pub(crate) struct Shim {
    // Whether the type's `Deserialize` is written here instead of derived.
    pub(crate) mirrored: bool,
    pub(crate) items: TokenStream,
}

fn serde_has(attrs: &[Attribute], name: &str) -> bool {
    let metas = serde_attrs::metas(attrs, "serde");
    metas.iter().any(|meta| meta.path().is_ident(name))
}

// serde's values are all strings. What it cannot read, the derives report, and a copy of the type
// would only report it again. So would a copy with a field that borrows.
fn unreadable(input: &DeriveInput) -> bool {
    let mut places = vec![&input.attrs];
    match &input.data {
        Data::Struct(data) => places.extend(data.fields.iter().map(|f| &f.attrs)),
        Data::Enum(data) => {
            for variant in &data.variants {
                places.push(&variant.attrs);
                places.extend(variant.fields.iter().map(|f| &f.attrs));
            }
        }
        Data::Union(_) => {}
    }
    places.into_iter().any(|attrs| {
        let Ok(metas) = serde_attrs::metas_checked(attrs, "serde") else {
            return true;
        };
        metas.iter().any(|meta| {
            meta.path().is_ident("borrow")
                || matches!(meta, Meta::NameValue(pair) if serde_attrs::text(&pair.value).is_err())
        })
    })
}

pub(crate) fn apply(input: &mut DeriveInput, schema: bool) -> syn::Result<Shim> {
    // Nothing that borrows is read from what a client sends.
    let borrows = input.generics.lifetimes().next().is_some();
    if borrows || serde_has(&input.attrs, "remote") || unreadable(input) {
        return Ok(Shim::default());
    }
    if schema {
        skip_flattened_itself(input)?;
    }
    let has = |name| serde_has(&input.attrs, name);
    let converted = has("from") || has("try_from");
    let (tagged, content) = (has("tag"), has("content"));
    let mut untagged = has("untagged");
    let mut fields = Fields {
        name: input.ident.clone(),
        generics: input.generics.clone(),
        bounded: has("bound"),
        helpers: Vec::new(),
    };
    let mut copy = input.clone();
    strip_all(&mut copy);
    // The fields of the copy that have a type of their own.
    let mut wrapped = HashSet::new();
    let mut reader = quote!(sized);
    let mut variants_tried = None;

    match &mut copy.data {
        // Read as another type, so its own fields are never read.
        _ if converted => {}
        Data::Struct(data) => {
            for field in &mut data.fields {
                fields.shim(field, None, false)?;
            }
        }
        Data::Enum(data) => {
            // With one untagged variant, serde buffers the value and lends it to all of them.
            let mut variants = data.variants.iter();
            untagged |= variants.any(|v| serde_has(&v.attrs, "untagged"));
            let buffer = match (untagged || (tagged && !content), tagged) {
                (true, _) => Some(Buffer::Always),
                (false, true) => Some(Buffer::Sometimes),
                (false, false) => None,
            };
            reader = match (untagged, tagged && !content) {
                (true, _) => {
                    variants_tried = Some(data.variants.len());
                    quote!(untagged)
                }
                (false, true) => quote!(tagged),
                (false, false) => quote!(sized),
            };
            for (v, variant) in data.variants.iter_mut().enumerate() {
                if serde_attrs::field(&variant.attrs)?.skip_deserializing {
                    continue;
                }
                for (f, field) in variant.fields.iter_mut().enumerate() {
                    if fields.shim(field, buffer, true)? {
                        wrapped.insert((v, f));
                    }
                }
            }
        }
        Data::Union(_) => {}
    }

    let helpers = fields.helpers;
    let helpers = (!helpers.is_empty()).then(|| {
        let name = &input.ident;
        let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
        quote! {
            #[automatically_derived]
            #[allow(clippy::all, deprecated)]
            impl #impl_generics #name #type_generics #where_clause {
                #(#helpers)*
            }
        }
    });
    let tried = variants_tried.map(|count| quote!(#count,));
    let reader = quote!(::hworks::__private::#reader);
    let mirror = mirror(input, copy, (reader, tried), &wrapped)?;
    Ok(Shim {
        mirrored: true,
        items: quote!(#helpers #mirror),
    })
}

// schemars would write a type flattened into itself without end, and it adds nothing.
fn skip_flattened_itself(input: &mut DeriveInput) -> syn::Result<()> {
    let name = input.ident.clone();
    let fields: Vec<&mut Field> = match &mut input.data {
        Data::Struct(data) => data.fields.iter_mut().collect(),
        Data::Enum(data) => data
            .variants
            .iter_mut()
            .flat_map(|v| &mut v.fields)
            .collect(),
        Data::Union(_) => Vec::new(),
    };
    for field in fields {
        if serde_attrs::field(&field.attrs)?.flatten && is_itself(&field.ty, &name) {
            field.attrs.push(parse_quote!(#[schemars(skip)]));
        }
    }
    Ok(())
}

fn is_itself(ty: &Type, name: &Ident) -> bool {
    let Type::Path(path) = types::unwrap_options(ty).1 else {
        return false;
    };
    let Some(last) = path.path.segments.last() else {
        return false;
    };
    match &last.arguments {
        PathArguments::AngleBracketed(held) if last.ident == "Box" => held
            .args
            .iter()
            .any(|a| matches!(a, GenericArgument::Type(t) if is_itself(t, name))),
        _ => last.ident == *name || last.ident == "Self",
    }
}

struct Fields {
    name: Ident,
    generics: Generics,
    // Whether the type gives serde its bounds itself.
    bounded: bool,
    helpers: Vec<TokenStream>,
}

impl Fields {
    // Has a field of the copy read on the budget. `true` if it is given a type of its own.
    fn shim(
        &mut self,
        field: &mut Field,
        buffer: Option<Buffer>,
        in_variant: bool,
    ) -> syn::Result<bool> {
        let own = serde_attrs::field(&field.attrs)?;
        let buffer = if own.flatten {
            Some(Buffer::Always)
        } else {
            buffer
        };
        let (Some(buffer), false) = (buffer, own.skip_deserializing) else {
            return Ok(false);
        };

        // serde does not let a field that has a function of its own be left out, and only the
        // field's type knows whether it may be. So a named field of a variant is given a type
        // that reads as its own does, and not a function.
        let named = in_variant && field.ident.is_some() && !own.flatten;
        if named && own.default.is_none() && own.read_with.is_none() {
            let ty = &field.ty;
            field.ty = match buffer {
                Buffer::Always => parse_quote!(::hworks::__private::FromBuffer<#ty>),
                Buffer::Sometimes => parse_quote!(::hworks::__private::FromAdjacent<#ty>),
            };
            return Ok(true);
        }

        let path = match &own.read_with {
            None => match buffer {
                Buffer::Always => COUNTED.to_owned(),
                Buffer::Sometimes => ADJACENT.to_owned(),
            },
            // A function of the developer's is handed the counted deserializer.
            Some(function) => {
                without_read_with(&mut field.attrs)?;
                self.helper(&field.ty, function, buffer)?
            }
        };
        field
            .attrs
            .push(parse_quote!(#[serde(deserialize_with = #path)]));

        // serde does not work out bounds for such a field.
        let mut needed = Vec::new();
        validate::bounds_of(&self.generics, &field.ty, &mut needed);
        if !needed.is_empty() && !self.bounded && !serde_has(&field.attrs, "bound") {
            let bounds =
                quote!(#(#needed: ::hworks::__private::serde::Deserialize<'de>),*).to_string();
            field
                .attrs
                .push(parse_quote!(#[serde(bound(deserialize = #bounds))]));
        }
        Ok(false)
    }

    // A function that reads a field as `function` does, on the budget.
    fn helper(&mut self, ty: &Type, function: &str, buffer: Buffer) -> syn::Result<String> {
        let function: syn::ExprPath = syn::parse_str(function)?;
        let name = format_ident!("__hworks_read_{}", self.helpers.len());
        let ty = ty.to_token_stream();
        let mut needed = Vec::new();
        for param in self.generics.type_params() {
            let param = &param.ident;
            needed.push(quote!(#param: ::hworks::__private::serde::Deserialize<'de>));
        }
        let read = match buffer {
            Buffer::Always => quote! {
                ::core::option::Option::Some(__budget) => {
                    __budget.field(__deserializer, |d| #function(d))
                }
            },
            Buffer::Sometimes => quote! {
                ::core::option::Option::Some(__budget)
                    if !::hworks::__private::is_counted::<__D>() =>
                {
                    __budget.replayed(__deserializer, |d| #function(d))
                }
            },
        };
        self.helpers.push(quote! {
            #[doc(hidden)]
            fn #name<'de, __D: ::hworks::__private::serde::Deserializer<'de>>(
                __deserializer: __D,
            ) -> ::core::result::Result<#ty, __D::Error>
            where
                #(#needed,)*
            {
                match ::hworks::__private::budget() {
                    #read
                    _ => #function(__deserializer),
                }
            }
        });
        let type_name = &self.name;
        let params = self.generics.split_for_impl().1;
        let params = params.as_turbofish();
        Ok(quote!(#type_name #params :: #name).to_string())
    }
}

// Takes `deserialize_with` and `with` out of a field's `#[serde(..)]`.
fn without_read_with(attrs: &mut Vec<Attribute>) -> syn::Result<()> {
    let mut kept = serde_attrs::metas_checked(attrs, "serde")?;
    kept.retain(|m| !m.path().is_ident("with") && !m.path().is_ident("deserialize_with"));
    attrs.retain(|a| !a.path().is_ident("serde"));
    if !kept.is_empty() {
        attrs.push(parse_quote!(#[serde(#(#kept),*)]));
    }
    Ok(())
}

// Without `Self`, which would name the copy or nothing at all outside the type.
fn unself(tokens: TokenStream, name: &Ident, generics: &Generics) -> TokenStream {
    let params = generics.split_for_impl().1;
    let mut out = TokenStream::new();
    let mut rest = tokens.into_iter().peekable();
    while let Some(token) = rest.next() {
        match token {
            TokenTree::Ident(ident) if ident == "Self" => {
                name.to_tokens(&mut out);
                let path = matches!(rest.peek(), Some(TokenTree::Punct(p)) if p.as_char() == ':');
                if path {
                    params.as_turbofish().to_tokens(&mut out);
                } else {
                    params.to_tokens(&mut out);
                }
            }
            TokenTree::Group(group) => {
                let inner = unself(group.stream(), name, generics);
                let mut new = Group::new(group.delimiter(), inner);
                new.set_span(group.span());
                out.extend([TokenTree::Group(new)]);
            }
            TokenTree::Literal(literal) => {
                let text = literal.to_string();
                if text.starts_with('"') && text.contains("Self::") {
                    let text = text
                        .trim_matches('"')
                        .replace("Self::", &format!("{name}::"));
                    let mut new = Literal::string(&text);
                    new.set_span(literal.span());
                    out.extend([TokenTree::Literal(new)]);
                } else {
                    out.extend([TokenTree::Literal(literal)]);
                }
            }
            other => out.extend([other]),
        }
    }
    out
}

// What the copy keeps: what serde reads, and what removes a part.
fn strip(attrs: &mut Vec<Attribute>) {
    attrs.retain(|a| a.path().is_ident("serde") || a.path().is_ident("cfg"));
}

fn strip_all(input: &mut DeriveInput) {
    strip(&mut input.attrs);
    match &mut input.data {
        Data::Struct(data) => data.fields.iter_mut().for_each(|f| strip(&mut f.attrs)),
        Data::Enum(data) => {
            for variant in &mut data.variants {
                strip(&mut variant.attrs);
                variant.fields.iter_mut().for_each(|f| strip(&mut f.attrs));
            }
        }
        Data::Union(_) => {}
    }
}

// The type's `Deserialize`, derived by serde on a copy of it. If the copy has the type's own
// fields, serde makes the type itself of them. If not, the copy is made and turned into the type.
fn mirror(
    input: &DeriveInput,
    mut copy: DeriveInput,
    // The function that says how the type is read, and what it takes beside the deserializer.
    (reader, tried): (TokenStream, Option<TokenStream>),
    wrapped: &HashSet<(usize, usize)>,
) -> syn::Result<TokenStream> {
    let name = &input.ident;
    let plain = name.to_string();
    let plain = plain.trim_start_matches("r#");
    let read = format_ident!("__Read{plain}");

    let mut bounds = bounds(input, &copy)?;
    copy.ident = read.clone();
    if wrapped.is_empty() {
        let remote = name.to_string();
        copy.attrs.push(parse_quote!(#[serde(remote = #remote)]));
    }
    // serde's errors name the type, and not the copy.
    if !serde_has(&input.attrs, "rename") {
        copy.attrs.push(parse_quote!(#[serde(rename = #plain)]));
    }
    if !crate::data::names_crate(input, "serde") {
        let serde = parse_quote!(#[serde(crate = "::hworks::__private::serde")]);
        copy.attrs.push(serde);
    }
    let copy = unself(copy.to_token_stream(), name, &input.generics);

    let mut generics = input.generics.clone();
    generics.params.insert(0, parse_quote!('de));
    let (impl_generics, _, where_clause) = generics.split_for_impl();
    let type_generics = input.generics.split_for_impl().1;
    bounds.extend(
        where_clause
            .iter()
            .flat_map(|w| &w.predicates)
            .map(|p| quote!(#p)),
    );
    let reading = match wrapped.is_empty() {
        true => quote!(<#read #type_generics>::deserialize),
        false => {
            let arms = arms(input, &read, wrapped)?;
            quote! {
                |__d| {
                    <#read #type_generics as ::hworks::__private::serde::Deserialize<'de>>
                        ::deserialize(__d)
                        .map(|__read| match __read { #(#arms)* })
                }
            }
        }
    };
    let default = default_of_copy(input, &read);
    if default.is_some() {
        bounds.push(quote!(#name #type_generics: ::core::default::Default));
    }
    Ok(quote! {
        const _: () = {
            #[derive(::hworks::__private::serde::Deserialize)]
            #[allow(dead_code, deprecated, non_camel_case_types, clippy::all)]
            #copy

            #default

            #[automatically_derived]
            #[allow(deprecated, clippy::all)]
            impl #impl_generics ::hworks::__private::serde::Deserialize<'de>
                for #name #type_generics
            where
                #(#bounds,)*
            {
                fn deserialize<__D: ::hworks::__private::serde::Deserializer<'de>>(
                    __deserializer: __D,
                ) -> ::core::result::Result<Self, __D::Error> {
                    #reader(__deserializer, #tried #reading)
                }
            }
        };
    })
}

// serde fills what a struct with `#[serde(default)]` is not sent from the default of what it
// derives on, which is the copy.
fn default_of_copy(input: &DeriveInput, copy: &Ident) -> Option<TokenStream> {
    let Data::Struct(data) = &input.data else {
        return None;
    };
    let metas = serde_attrs::metas(&input.attrs, "serde");
    let default = |m: &Meta| matches!(m, Meta::Path(path) if path.is_ident("default"));
    if !metas.iter().any(default) {
        return None;
    }
    let name = &input.ident;
    let fields = data.fields.iter().enumerate().map(|(f, field)| {
        let only = cfg(&field.attrs);
        let member = field
            .ident
            .clone()
            .map_or_else(|| Member::from(f), Member::Named);
        quote!(#only #member: __default.#member)
    });
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    let bounds = where_clause.iter().flat_map(|w| &w.predicates);
    Some(quote! {
        #[automatically_derived]
        #[allow(deprecated, clippy::all)]
        impl #impl_generics ::core::default::Default for #copy #type_generics
        where
            #name #type_generics: ::core::default::Default,
            #(#bounds,)*
        {
            fn default() -> Self {
                let __default: #name #type_generics = ::core::default::Default::default();
                #copy { #(#fields),* }
            }
        }
    })
}

fn cfg(attrs: &[Attribute]) -> TokenStream {
    let cfg = attrs.iter().filter(|a| a.path().is_ident("cfg"));
    cfg.map(ToTokens::to_token_stream).collect()
}

// Turns each variant of the copy of an enum into the type's.
fn arms(
    input: &DeriveInput,
    copy: &Ident,
    wrapped: &HashSet<(usize, usize)>,
) -> syn::Result<Vec<TokenStream>> {
    let name = &input.ident;
    let Data::Enum(data) = &input.data else {
        return Ok(Vec::new());
    };
    let mut arms = Vec::new();
    for (v, variant) in data.variants.iter().enumerate() {
        let (mut taken, mut given) = (Vec::new(), Vec::new());
        for (f, field) in variant.fields.iter().enumerate() {
            let only = cfg(&field.attrs);
            let member = match &field.ident {
                Some(ident) => Member::Named(ident.clone()),
                None if only.is_empty() => Member::from(f),
                None => {
                    let message = "name the fields of this variant: HWorks cannot follow a \
                                   #[cfg] on a field of a tuple variant here";
                    return Err(syn::Error::new_spanned(field, message));
                }
            };
            let bound = format_ident!("__{f}");
            let value = match wrapped.contains(&(v, f)) {
                true => quote!(#bound.0),
                false => quote!(#bound),
            };
            taken.push(quote!(#only #member: #bound));
            given.push(quote!(#only #member: #value));
        }
        let (only, ident) = (cfg(&variant.attrs), &variant.ident);
        arms.push(quote!(#only #copy::#ident { #(#taken),* } => #name::#ident { #(#given),* },));
    }
    Ok(arms)
}

// What the derived copy asks of the type's parameters.
fn bounds(input: &DeriveInput, copy: &DeriveInput) -> syn::Result<Vec<TokenStream>> {
    let mut bounds = Vec::new();
    if input.generics.type_params().next().is_none() {
        return Ok(bounds);
    }
    let fields: Vec<&Field> = match &input.data {
        Data::Struct(data) => data.fields.iter().collect(),
        Data::Enum(data) => data.variants.iter().flat_map(|v| &v.fields).collect(),
        Data::Union(_) => Vec::new(),
    };
    let given = serde_has(&input.attrs, "bound");
    // What the type is read from, as a whole: its parameters need not be in any field.
    for source in validate::read_from(&input.attrs)? {
        let source = source.parse::<Type>()?;
        let mut found = Vec::new();
        validate::bounds_of(&input.generics, &source, &mut found);
        if !found.is_empty() {
            bounds.push(quote!(#source: ::hworks::__private::serde::Deserialize<'de>));
        }
    }
    let (mut needed, mut defaulted) = (Vec::new(), Vec::new());
    for field in fields {
        let own = serde_attrs::field(&field.attrs)?;
        let bound = serde_has(&field.attrs, "bound");
        if !own.skip_deserializing && !bound && !given {
            validate::bounds_of(&input.generics, &field.ty, &mut needed);
        }
        if !bound && (own.default == Some(None) || own.skip_deserializing) {
            validate::bounds_of(&input.generics, &field.ty, &mut defaulted);
        }
    }
    bounds.extend(
        needed
            .iter()
            .map(|ty| quote!(#ty: ::hworks::__private::serde::Deserialize<'de>)),
    );
    bounds.extend(
        defaulted
            .iter()
            .map(|ty| quote!(#ty: ::core::default::Default)),
    );

    // Bounds that the type gives serde itself, and those that the shims gave the copy's fields.
    let mut places = vec![&copy.attrs];
    match &copy.data {
        Data::Struct(data) => places.extend(data.fields.iter().map(|f| &f.attrs)),
        Data::Enum(data) => {
            places.extend(
                data.variants
                    .iter()
                    .flat_map(|v| &v.fields)
                    .map(|f| &f.attrs),
            );
        }
        Data::Union(_) => {}
    }
    for meta in places
        .into_iter()
        .flat_map(|a| serde_attrs::metas(a, "serde"))
    {
        if !meta.path().is_ident("bound") {
            continue;
        }
        if let Some(text) = serde_attrs::pair(&meta)?.1 {
            let parser = Punctuated::<WherePredicate, Token![,]>::parse_terminated;
            let predicates = syn::parse::Parser::parse_str(parser, &text)?;
            bounds.extend(predicates.iter().map(|p| quote!(#p)));
        }
    }
    Ok(bounds)
}
