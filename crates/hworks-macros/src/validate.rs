use proc_macro2::{Span, TokenStream, TokenTree};
use quote::{ToTokens, format_ident, quote, quote_spanned};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{
    Attribute, Data, DataEnum, DataStruct, DeriveInput, Expr, ExprLit, Field, Fields,
    GenericArgument, Generics, Ident, Lit, LitStr, Member, Meta, PathArguments, Token, Type,
    parse_quote,
};

use crate::data::ungrouped;
use crate::{serde_attrs, types};

const RULES: &str = "email, url, length, range, must_match, contains, does_not_contain, regex, \
                     credit_card, required and custom";

// The constants `RULED0` to `RULED8` of `Validate`.
const LEVELS: usize = 9;

// How the arguments of `required(..)` reach this derive: schemars rejects them.
const REQUIRED_WITH: &str = "hworks_required";

struct Rule {
    name: Ident,
    args: Vec<(Ident, Expr)>,
}

impl Rule {
    fn check_args(&self, allowed: &[&str]) -> syn::Result<()> {
        for (index, (key, _)) in self.args.iter().enumerate() {
            let known = key == "message" || allowed.iter().any(|a| key == a);
            let problem = if !known || self.name == "nested" || self.name == "skip" {
                "does not take"
            } else if self.args[..index].iter().any(|(other, _)| other == key) {
                "has more than one"
            } else {
                continue;
            };
            return Err(syn::Error::new(
                key.span(),
                format!("#[validate({})] {problem} `{key}`", self.name),
            ));
        }
        Ok(())
    }

    fn arg(&self, name: &str) -> Option<&Expr> {
        self.args
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }

    // The argument as code. A string holds the code, as in `path = "CODE"`.
    fn expr(&self, name: &str) -> syn::Result<Option<TokenStream>> {
        Ok(match self.arg(name).map(serde_attrs::bare) {
            None => None,
            Some(Expr::Lit(ExprLit {
                lit: Lit::Str(text),
                ..
            })) => {
                let expr: Expr = text.parse()?;
                Some(quote!(#expr))
            }
            Some(expr) => Some(quote!(#expr)),
        })
    }

    // What a URL may start with besides `http` and `https`.
    fn schemes(&self) -> syn::Result<Vec<LitStr>> {
        let Some(Expr::Array(list)) = self.arg("schemes") else {
            return Ok(Vec::new());
        };
        let mut names = Vec::new();
        for element in &list.elems {
            let Expr::Lit(ExprLit {
                lit: Lit::Str(name),
                ..
            }) = element
            else {
                continue;
            };
            let text = name.value();
            if !text.starts_with(|c: char| c.is_ascii_alphabetic())
                || !text
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
            {
                return Err(syn::Error::new(
                    name.span(),
                    format!("`{text}` is not a URL scheme: write the name alone, as in \"ftp\""),
                ));
            }
            names.push(name.clone());
        }
        if names.is_empty() {
            return Err(syn::Error::new(
                self.name.span(),
                "#[validate(url(schemes(..)))] needs a scheme",
            ));
        }
        Ok(names)
    }

    fn missing(&self, name: &str) -> syn::Error {
        syn::Error::new(
            self.name.span(),
            format!("#[validate({})] needs `{name} = ..`", self.name),
        )
    }

    fn required(&self, name: &str) -> syn::Result<TokenStream> {
        self.expr(name)?.ok_or_else(|| self.missing(name))
    }

    // Records a failure through `report`, with the rule's own message if it has one.
    fn fail(&self, report: &Report, default: TokenStream) -> TokenStream {
        let message = self
            .arg("message")
            .map_or(default, |message| quote!(#message));
        let Report { method, to } = report;
        quote!(__checker.#method(#to, #message);)
    }
}

// The method of `Checker` that records a failure, and where it records it.
struct Report {
    method: Ident,
    to: TokenStream,
}

impl Report {
    fn key(key: &str) -> Self {
        Self {
            method: format_ident!("fail"),
            to: quote!(#key),
        }
    }

    // Under each of the entries, or under `field` if there are none.
    fn entries(entries: TokenStream, field: &str) -> Self {
        Self {
            method: format_ident!("fail_entries"),
            to: quote!(#entries, #field),
        }
    }
}

fn rules(attrs: &[Attribute]) -> syn::Result<Vec<Rule>> {
    let mut rules = Vec::new();
    for attr in attrs.iter().filter(|a| a.path().is_ident("validate")) {
        attr.parse_nested_meta(|meta| {
            let name = meta.path.require_ident()?.clone();
            let mut args = Vec::new();
            if meta.input.peek(syn::token::Paren) {
                meta.parse_nested_meta(|arg| {
                    let key = arg.path.require_ident()?.clone();
                    let value = if key == "schemes" {
                        let list;
                        syn::parenthesized!(list in arg.input);
                        let names = Punctuated::<LitStr, Token![,]>::parse_terminated(&list)?;
                        let names = names.iter();
                        parse_quote!([#(#names),*])
                    } else {
                        arg.value()?.parse::<Expr>()?
                    };
                    args.push((key, value));
                    Ok(())
                })?;
            }
            rules.push(Rule { name, args });
            Ok(())
        })?;
    }
    if rules.iter().any(|r| r.name == REQUIRED_WITH) {
        rules.retain(|r| r.name != "required");
        for rule in rules.iter_mut().filter(|r| r.name == REQUIRED_WITH) {
            rule.name = Ident::new("required", rule.name.span());
        }
    }
    Ok(rules)
}

// schemars reads the same attributes but does not cover all of them. This adapts the struct
// before any derive sees it, and leaves mistakes for the derive to report.
pub(crate) fn prepare_for_schema(input: &mut DeriveInput) {
    let Data::Struct(DataStruct {
        fields: Fields::Named(fields),
        ..
    }) = &mut input.data
    else {
        return;
    };
    for field in &mut fields.named {
        let mut extensions = Vec::new();
        let mut keywords = Vec::new();
        for rule in rules(&field.attrs).unwrap_or_default() {
            let name = rule.name.to_string();
            match name.as_str() {
                "url" => {
                    // A mistake in the schemes is the derive's to report.
                    let schemes = rule.schemes().unwrap_or_default();
                    keywords.push(quote! {
                        ::hworks::__private::Keyword::Schemes(&[#(#schemes),*])
                    });
                }
                "range" => {
                    for (bound, keyword) in [
                        ("exclusive_min", "exclusiveMinimum"),
                        ("exclusive_max", "exclusiveMaximum"),
                    ] {
                        if let Ok(Some(bound)) = rule.expr(bound) {
                            extensions.push(quote!(#keyword = #bound));
                        }
                    }
                }
                // For a map, however its type is written.
                "length" => {
                    for (bound, kind) in [
                        ("min", "MinEntries"),
                        ("max", "MaxEntries"),
                        ("equal", "MinEntries"),
                        ("equal", "MaxEntries"),
                    ] {
                        if let Ok(Some(bound)) = rule.expr(bound) {
                            let kind = format_ident!("{kind}");
                            keywords.push(quote!(::hworks::__private::Keyword::#kind(#bound)));
                        }
                    }
                }
                "contains" | "does_not_contain" => {
                    if let Some(pattern) = rule.arg("pattern") {
                        let kind = if name == "contains" {
                            format_ident!("Holds")
                        } else {
                            format_ident!("Lacks")
                        };
                        keywords.push(quote! {
                            ::hworks::__private::Keyword::#kind(
                                ::std::string::ToString::to_string(&(#pattern))
                            )
                        });
                    }
                }
                _ => {}
            }
        }
        for attr in &mut field.attrs {
            hide_required_arguments(attr);
        }
        if !extensions.is_empty() {
            field
                .attrs
                .push(parse_quote!(#[schemars(extend(#(#extensions),*))]));
        }
        for keyword in keywords {
            field
                .attrs
                .push(parse_quote!(#[schemars(transform = #keyword)]));
        }
    }
}

// What `#[schemars(..)]` takes that asks something of a value.
const SCHEMARS_RULES: [&str; 12] = [
    "contains", "email", "inner", "ip", "ipv4", "ipv6", "length", "pattern", "range", "regex",
    "required", "url",
];

// The same, as keywords of JSON Schema for `extend(..)`.
const RULE_KEYWORDS: [&str; 20] = [
    "const",
    "contains",
    "dependentRequired",
    "enum",
    "exclusiveMaximum",
    "exclusiveMinimum",
    "maxContains",
    "maxItems",
    "maxLength",
    "maxProperties",
    "maximum",
    "minContains",
    "minItems",
    "minLength",
    "minProperties",
    "minimum",
    "multipleOf",
    "pattern",
    "required",
    "uniqueItems",
];

// The rules written for schemars or garde, which reach the schema and are never run.
pub(crate) fn unrun_rules(input: &DeriveInput) -> Vec<(&Attribute, String)> {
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
    places
        .into_iter()
        .flatten()
        .filter_map(|attr| Some((attr, unrun_rule(attr)?)))
        .collect()
}

fn unrun_rule(attr: &Attribute) -> Option<String> {
    if attr.path().is_ident("garde") {
        return Some("#[garde(..)]".to_owned());
    }
    if !attr.path().is_ident("schemars") {
        return None;
    }
    // Not as `Meta`: schemars takes more, such as `!default`, which would hide what follows.
    let tokens = attr.meta.require_list().ok()?.tokens.clone();
    items(tokens).into_iter().find_map(|item| {
        let mut item = item.into_iter();
        let TokenTree::Ident(name) = item.next()? else {
            return None;
        };
        let name = name.to_string();
        if SCHEMARS_RULES.contains(&name.as_str()) {
            return Some(format!("#[schemars({name})]"));
        }
        match item.next() {
            Some(TokenTree::Group(list)) if name == "extend" => {
                let keyword = rule_keyword(list.stream())?;
                Some(format!("#[schemars(extend(\"{keyword}\" = ..))]"))
            }
            _ => None,
        }
    })
}

// The parts of a list between its commas.
fn items(tokens: TokenStream) -> Vec<Vec<TokenTree>> {
    ungrouped(tokens)
        .split(|token| matches!(token, TokenTree::Punct(punct) if punct.as_char() == ','))
        .map(<[_]>::to_vec)
        .collect()
}

// The first keyword in `extend(..)` that asks something of a value. Each part is a keyword,
// `=` and a value, which is JSON and need not be Rust.
fn rule_keyword(tokens: TokenStream) -> Option<String> {
    let text = |token: &TokenTree| {
        let token = TokenStream::from(token.clone());
        syn::parse2::<LitStr>(token).ok().map(|text| text.value())
    };
    items(tokens).iter().find_map(|item| {
        let keyword = text(item.first()?)?;
        let claims_format = keyword == "format"
            && item
                .get(2)
                .and_then(text)
                .is_some_and(|format| format == "email" || format == "uri");
        (claims_format || RULE_KEYWORDS.contains(&keyword.as_str())).then_some(keyword)
    })
}

fn hide_required_arguments(attr: &mut Attribute) -> bool {
    if !attr.path().is_ident("validate") {
        return false;
    }
    let Ok(mut metas) = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
    else {
        return false;
    };
    let mut hidden: Vec<Meta> = Vec::new();
    for meta in &mut metas {
        if let Meta::List(list) = meta
            && list.path.is_ident("required")
        {
            let name = Ident::new(REQUIRED_WITH, list.path.span());
            let args = &list.tokens;
            hidden.push(parse_quote!(#name(#args)));
            *meta = Meta::Path(list.path.clone());
        }
    }
    if hidden.is_empty() {
        return false;
    }
    metas.extend(hidden);
    if let Meta::List(list) = &mut attr.meta {
        list.tokens = quote!(#metas);
    }
    true
}

// `skip` turns validation off for a field, so a rule beside it would never run.
fn skips(attrs: &[Attribute]) -> syn::Result<bool> {
    let rules = rules(attrs)?;
    let Some(skip) = rules.iter().find(|r| r.name == "skip") else {
        return Ok(false);
    };
    if let Some(other) = rules.iter().find(|r| r.name != "skip") {
        return Err(syn::Error::new(
            other.name.span(),
            "#[validate(skip)] turns validation off for the field, so no rule goes with it",
        ));
    }
    skip.check_args(&[])?;
    Ok(true)
}

// What the test for rules cannot tell from a rule.
const COUNTED: &str = "a type that holds itself, or nests more than 8 types deep, counts as \
                       having rules";

// A constant that fails the build if a rule is written anywhere inside the type.
fn free_of_rules(span: Span, ty: &Type, message: &str) -> TokenStream {
    quote_spanned! {span=>
        ::core::assert!(!<::hworks::__private::Ruled<#ty>>::RULED8, "{}", #message)
    }
}

const REMOTE: &str = "a rule here never runs, as `serde(remote = ..)` makes the other crate's \
                      type: put the rule on the field that uses it";
const CONVERTED: &str = "a type read `from` or `try_from` another takes no #[validate] rules: \
                         check the value in the conversion";
const SKIPPED: &str = "a rule on a field that serde skips never runs, as the client cannot send \
                       it: remove one of the two";

// Whether a field has a rule. `skip` and `nested` ask nothing of a value.
fn has_rules(attrs: &[Attribute]) -> syn::Result<bool> {
    let rules = rules(attrs)?;
    Ok(rules.iter().any(|r| r.name != "skip" && r.name != "nested"))
}

// The `validate` attributes that hold a rule, or what cannot be read as one.
pub(crate) fn written_rules(places: Vec<&mut Vec<Attribute>>) -> impl Iterator<Item = &Attribute> {
    let all = places.into_iter().flat_map(|attrs| attrs.iter());
    all.filter(|attr| {
        attr.path().is_ident("validate") && has_rules(std::slice::from_ref(*attr)).unwrap_or(true)
    })
}

// A rule that is written runs, or the build fails.
fn never_run(attrs: &[Attribute], why: &str) -> syn::Result<()> {
    if skips(attrs)? || !has_rules(attrs)? {
        return Ok(());
    }
    match attrs.iter().find(|a| a.path().is_ident("validate")) {
        Some(attr) => Err(syn::Error::new_spanned(attr, why)),
        None => Ok(()),
    }
}

// `skip` is not a rule, so it is allowed on the fields that can have no rules.
fn reject_rules(attrs: &[Attribute], place: &str) -> syn::Result<()> {
    if skips(attrs)? {
        return Ok(());
    }
    reject(attrs, place)
}

fn reject(attrs: &[Attribute], place: &str) -> syn::Result<()> {
    match attrs.iter().find(|a| a.path().is_ident("validate")) {
        Some(attr) => Err(syn::Error::new_spanned(
            attr,
            format!("#[validate] is not supported on {place}; put it on a named struct field"),
        )),
        None => Ok(()),
    }
}

pub(crate) fn implementation(input: &DeriveInput) -> syn::Result<TokenStream> {
    reject(&input.attrs, "a type")?;
    let sources = read_from(&input.attrs)?;
    // Serde builds such a type from the other, filling even what it would skip.
    let converted = !sources.is_empty();
    // A mirror of another crate's type, which is what arrives in its place. With "Self" the
    // type is its own.
    let mirror = has(&serde_attrs::metas(&input.attrs, "serde"), "remote")
        && serde_attrs::read_as(&input.attrs, "remote").as_deref() != Some("Self");
    // Why no field of the type may have a rule.
    let refused = if mirror {
        Some(REMOTE)
    } else {
        converted.then_some(CONVERTED)
    };
    let body = match &input.data {
        Data::Struct(data) => struct_checks(&input.attrs, &data.fields, refused, converted)?,
        Data::Enum(data) => enum_checks(&input.attrs, data, converted)?,
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(input, "unions are not supported"));
        }
    };

    let fields = checked_fields(&input.data, converted)?;
    let mut needed = Vec::new();
    for field in &fields {
        bounds_of(&input.generics, &field.ty, &mut needed);
    }

    // What a type is read `from` is never validated, and nor is what a mirror holds, so
    // neither may hold a rule.
    let mut source_checks = Vec::new();
    let mut beside_it = Vec::new();
    let mut source_types = Vec::new();
    for source in &sources {
        let ty: Type = source.parse()?;
        let message = format!(
            "a #[dto] cannot be read from `{}`: the rules in it would never run ({COUNTED})",
            source.value()
        );
        let free = free_of_rules(source.span(), &ty, &message);
        source_checks.push(quote_spanned!(source.span()=> ::hworks::__private::source::<#ty>();));
        // A constant of its own fails `cargo check`, but it cannot name a parameter.
        if input.generics.params.is_empty() {
            beside_it.push(quote!(const _: () = #free;));
        } else {
            source_checks.push(quote!(const { #free };));
        }
        source_types.push(ty);
    }
    for ty in &source_types {
        bounds_of(&input.generics, ty, &mut needed);
    }
    if mirror {
        // Nothing calls a mirror's checks, so a generic one could not be looked into.
        if !input.generics.params.is_empty() {
            return Err(syn::Error::new_spanned(
                &input.generics,
                "a #[dto] with `serde(remote = ..)` cannot be generic: HWorks could not tell \
                 that no rule is lost in it",
            ));
        }
        for (index, field) in fields.iter().enumerate() {
            let name = field
                .ident
                .as_ref()
                .map_or_else(|| index.to_string(), ToString::to_string);
            let message = format!(
                "a rule in the type of field `{name}` would never run, as `serde(remote = ..)` \
                 makes the other crate's type ({COUNTED})"
            );
            let free = free_of_rules(beside(&field.ty), &field.ty, &message);
            beside_it.push(quote!(const _: () = #free;));
        }
    }

    let mut ruled = false;
    for field in &fields {
        ruled |= has_rules(&field.attrs)?;
    }
    let types: Vec<_> = fields.iter().map(|field| &field.ty).collect();
    let constants = (0..LEVELS).map(|level| {
        let name = format_ident!("RULED{level}");
        let value = match level.checked_sub(1) {
            _ if ruled => quote!(true),
            // Past the last level, whatever holds something counts.
            None => {
                let holds = !types.is_empty();
                quote!(#holds)
            }
            Some(below) => {
                let below = format_ident!("RULED{below}");
                quote!(false #(|| <::hworks::__private::Ruled<#types>>::#below)*)
            }
        };
        quote!(const #name: bool = #value;)
    });

    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    let predicates: Vec<_> = where_clause.iter().flat_map(|w| &w.predicates).collect();

    Ok(quote! {
        const _: () = {
            #[allow(unused_imports)]
            use ::hworks::__private::Unruled as _;

            #[automatically_derived]
            #[allow(clippy::all, deprecated)]
            impl #impl_generics ::hworks::__private::Validate for #name #type_generics
            where
                #(#predicates,)*
                #(#needed:
                    ::hworks::__private::Validate + ::hworks::__private::serde::Serialize,)*
            {
                #(#constants)*

                // The checks carry the fields' spans for the sake of errors, so clippy sees
                // them.
                #[allow(clippy::all, deprecated, unused_imports)]
                fn validate(&self, __checker: &mut ::hworks::__private::Checker<'_>) {
                    use ::hworks::__private::{
                        ViaKeys as _, ViaList as _, ViaNoKeys as _, ViaText as _,
                    };
                    #(#source_checks)*
                    #body
                }
            }

            #(#beside_it)*
        };
    })
}

// What serde reads a type from, when that is another type.
pub(crate) fn read_from(attrs: &[Attribute]) -> syn::Result<Vec<LitStr>> {
    let metas = serde_attrs::metas(attrs, "serde");
    let sources = metas.iter().filter_map(|meta| match meta {
        Meta::NameValue(pair) if pair.path.is_ident("from") || pair.path.is_ident("try_from") => {
            match serde_attrs::bare(&pair.value) {
                Expr::Lit(ExprLit {
                    lit: Lit::Str(source),
                    ..
                }) => Some(source.clone()),
                _ => None,
            }
        }
        _ => None,
    });
    Ok(sources.collect())
}

// The name serde reads a variant by.
fn read_as(variant: &Ident, own: &serde_attrs::Field, rule: Option<&str>) -> String {
    own.rename_deserialize.clone().unwrap_or_else(|| {
        let name = variant.to_string();
        variant_name(name.trim_start_matches("r#"), rule)
    })
}

// The fields whose values are checked.
fn checked_fields(data: &Data, converted: bool) -> syn::Result<Vec<&Field>> {
    let mut all: Vec<&Field> = Vec::new();
    match data {
        Data::Struct(data) => all.extend(&data.fields),
        Data::Enum(data) => {
            for variant in &data.variants {
                if converted || !serde_attrs::field(&variant.attrs)?.skip_deserializing {
                    all.extend(&variant.fields);
                }
            }
        }
        Data::Union(_) => {}
    }
    let mut fields = Vec::new();
    for field in all {
        let sent = converted || !serde_attrs::field(&field.attrs)?.skip_deserializing;
        if sent && !skips(&field.attrs)? {
            fields.push(field);
        }
    }
    Ok(fields)
}

fn mentions_parameter(generics: &Generics, tokens: TokenStream) -> bool {
    tokens.into_iter().any(|token| match token {
        TokenTree::Ident(ident) => generics.type_params().any(|p| p.ident == ident),
        TokenTree::Group(group) => mentions_parameter(generics, group.stream()),
        TokenTree::Punct(_) | TokenTree::Literal(_) => false,
    })
}

// What must be `Validate` for a field's type to be: each type parameter it holds, and each type
// named through one, as in `K::Payload`. A `PhantomData` holds nothing.
pub(crate) fn bounds_of<'a>(generics: &Generics, ty: &'a Type, found: &mut Vec<&'a Type>) {
    let parameter = |name: &Ident| generics.type_params().any(|p| p.ident == *name);
    match ty {
        Type::Path(path) => {
            let segments = &path.path.segments;
            let through_parameter = match &path.qself {
                Some(_) => mentions_parameter(generics, ty.to_token_stream()),
                None => segments.len() > 1 && parameter(&segments[0].ident),
            };
            if through_parameter || path.path.get_ident().is_some_and(parameter) {
                found.push(ty);
            } else if segments.last().is_some_and(|s| s.ident != "PhantomData") {
                for segment in segments {
                    if let PathArguments::AngleBracketed(args) = &segment.arguments {
                        for arg in &args.args {
                            if let GenericArgument::Type(inner) = arg {
                                bounds_of(generics, inner, found);
                            }
                        }
                    }
                }
            }
        }
        Type::Tuple(tuple) => {
            for element in &tuple.elems {
                bounds_of(generics, element, found);
            }
        }
        Type::Reference(reference) => bounds_of(generics, &reference.elem, found),
        Type::Array(array) => bounds_of(generics, &array.elem, found),
        Type::Slice(slice) => bounds_of(generics, &slice.elem, found),
        Type::Group(group) => bounds_of(generics, &group.elem, found),
        Type::Paren(paren) => bounds_of(generics, &paren.elem, found),
        _ => {}
    }
}

// The place of a field's type, for errors. Its names resolve as the rest of the code does, even
// when the type came through a `macro_rules` of the developer's.
fn beside(ty: &Type) -> Span {
    ty.span().resolved_at(Span::call_site())
}

// Looks into the value of a field, and then runs `then` with it as `__nested`.
fn descend(field: &Field, value: TokenStream, then: TokenStream) -> syn::Result<TokenStream> {
    if skips(&field.attrs)? {
        return Ok(TokenStream::new());
    }
    let ty = &field.ty;
    Ok(quote_spanned! {beside(ty)=> {
        let __nested = ::hworks::__private::checked::<#ty>(#value);
        #then
    }})
}

fn struct_checks(
    attrs: &[Attribute],
    fields: &Fields,
    refused: Option<&str>,
    converted: bool,
) -> syn::Result<TokenStream> {
    let mut checks = Vec::new();
    match fields {
        Fields::Named(fields) => {
            let container = serde_attrs::container(attrs)?;
            // A transparent struct is its one field, so that field adds no name.
            let transparent = has(&serde_attrs::metas(attrs, "serde"), "transparent");
            let mut named = Vec::new();
            for field in &fields.named {
                let Some(ident) = &field.ident else { continue };
                let serde = serde_attrs::field(&field.attrs)?;
                let key = serde_attrs::names(ident, &container, &serde).deserialize;
                named.push((field, ident, serde, key));
            }
            for (field, ident, serde, key) in &named {
                if let Some(why) = refused.or(serde.skip_deserializing.then_some(SKIPPED)) {
                    never_run(&field.attrs, why)?;
                }
                // The client cannot send a skipped field, so it has nothing to correct,
                // unless a conversion fills it with what the client sent.
                if serde.skip_deserializing && !converted {
                    continue;
                }
                // Rules of a flattened field are reported under its entries, or else its name.
                let inside = if serde.flatten || transparent {
                    ""
                } else {
                    key
                };
                let rule_key = if serde.flatten { key } else { inside };
                let flattened = serde.flatten;
                checks.extend(field_checks(field, ident, rule_key, flattened, &|other| {
                    named
                        .iter()
                        .find(|(_, name, ..)| *name == other)
                        .map(|(.., key)| key.clone())
                })?);
                let key = inside;
                checks.push(descend(
                    field,
                    quote!(&self.#ident),
                    quote!(__checker.field(#key, __nested);),
                )?);
            }
        }
        Fields::Unnamed(fields) => {
            let newtype = fields.unnamed.len() == 1;
            let mut position = 0usize;
            for (index, field) in fields.unnamed.iter().enumerate() {
                reject_rules(&field.attrs, "a tuple struct")?;
                if serde_attrs::field(&field.attrs)?.skip_deserializing && !converted {
                    continue;
                }
                let index = syn::Index::from(index);
                let then = if newtype {
                    quote!(__checker.field("", __nested);)
                } else {
                    quote!(__checker.item(#position, __nested);)
                };
                let value = quote!(&self.#index);
                checks.push(descend(field, value, then)?);
                position += 1;
            }
        }
        Fields::Unit => {}
    }
    Ok(quote!(#(#checks)*))
}

fn has(metas: &[Meta], name: &str) -> bool {
    metas.iter().any(|m| m.path().is_ident(name))
}

// serde's `rename_all` for variants, whose Rust names are in PascalCase.
pub(crate) fn variant_name(variant: &str, rule: Option<&str>) -> String {
    let snake = || {
        let mut out = String::new();
        for (index, c) in variant.char_indices() {
            if index > 0 && c.is_uppercase() {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        }
        out
    };
    match rule {
        Some("lowercase") => variant.to_ascii_lowercase(),
        Some("UPPERCASE") => variant.to_ascii_uppercase(),
        Some("camelCase") => {
            let mut chars = variant.chars();
            chars
                .next()
                .map(|first| first.to_ascii_lowercase().to_string() + chars.as_str())
                .unwrap_or_default()
        }
        Some("snake_case") => snake(),
        Some("SCREAMING_SNAKE_CASE") => snake().to_ascii_uppercase(),
        Some("kebab-case") => snake().replace('_', "-"),
        Some("SCREAMING-KEBAB-CASE") => snake().to_ascii_uppercase().replace('_', "-"),
        _ => variant.to_owned(),
    }
}

// Error keys follow the document the client sent, so they depend on how serde tags the enum.
fn enum_checks(attrs: &[Attribute], data: &DataEnum, converted: bool) -> syn::Result<TokenStream> {
    let metas = serde_attrs::metas(attrs, "serde");
    let variants_rule = serde_attrs::container(attrs)?.rename_all_deserialize;
    let fields_rule = serde_attrs::read_as(attrs, "rename_all_fields");
    let tag = serde_attrs::read_as(attrs, "tag");
    let content = serde_attrs::read_as(attrs, "content");

    let mut arms = Vec::new();
    for variant in &data.variants {
        reject(&variant.attrs, "an enum variant")?;
        for field in &variant.fields {
            reject_rules(&field.attrs, "an enum variant field")?;
        }
        let name = &variant.ident;
        let own = serde_attrs::field(&variant.attrs)?;
        let key = if has(&metas, "untagged")
            || has(&serde_attrs::metas(&variant.attrs, "serde"), "untagged")
        {
            String::new()
        } else if tag.is_some() {
            content.clone().unwrap_or_default()
        } else {
            read_as(name, &own, variants_rule.as_deref())
        };
        let names = serde_attrs::Container {
            rename_all_deserialize: serde_attrs::container(&variant.attrs)?
                .rename_all_deserialize
                .or_else(|| fields_rule.clone()),
            ..Default::default()
        };

        let mut bindings = Vec::new();
        let mut checks = Vec::new();
        let mut position = 0usize;
        for (index, field) in variant.fields.iter().enumerate() {
            let serde = serde_attrs::field(&field.attrs)?;
            if (own.skip_deserializing || serde.skip_deserializing) && !converted {
                continue;
            }
            let binding = format_ident!("__field{index}");
            let (member, then) = match &field.ident {
                Some(ident) => {
                    let key = if serde.flatten {
                        String::new()
                    } else {
                        serde_attrs::names(ident, &names, &serde).deserialize
                    };
                    (
                        Member::Named(ident.clone()),
                        quote!(__checker.field(#key, __nested);),
                    )
                }
                None => {
                    let then = if variant.fields.len() == 1 {
                        quote!(__checker.field("", __nested);)
                    } else {
                        quote!(__checker.item(#position, __nested);)
                    };
                    (Member::Unnamed(index.into()), then)
                }
            };
            bindings.push(quote!(#member: #binding));
            let value = quote!(#binding);
            checks.push(descend(field, value, then)?);
            position += 1;
        }

        let body = (!checks.is_empty()).then(|| {
            quote! {
                __checker.under(#key, |__checker| { #(#checks)* });
            }
        });
        arms.push(quote!(Self::#name { #(#bindings,)* .. } => { #body }));
    }

    if arms.is_empty() {
        return Ok(TokenStream::new());
    }
    Ok(quote!(match self { #(#arms)* }))
}

// The schema must not be looser than what is checked, and it holds one of each of these.
fn one_of_each(rules: &[Rule]) -> syn::Result<()> {
    for (names, advice) in [
        (
            ["length", "length"],
            "one `length` rule: write its bounds together",
        ),
        (
            ["range", "range"],
            "one `range` rule: write its bounds together",
        ),
        (
            ["regex", "contains"],
            "one `regex` or `contains` rule, as a schema holds one pattern: write one `regex` \
             that asks for all of it",
        ),
        (["email", "url"], "one of `email` and `url`, once"),
    ] {
        let mut found = rules.iter().filter(|r| names.iter().any(|n| r.name == n));
        if let (Some(_), Some(second)) = (found.next(), found.next()) {
            return Err(syn::Error::new(
                second.name.span(),
                format!("a field takes {advice}"),
            ));
        }
    }
    Ok(())
}

fn field_checks(
    field: &Field,
    ident: &Ident,
    key: &str,
    flattened: bool,
    other_key: &dyn Fn(&Ident) -> Option<String>,
) -> syn::Result<Vec<TokenStream>> {
    let lib = quote!(::hworks::__private::validator);
    let (depth, inner_type) = types::unwrap_options(&field.ty);
    let rules = rules(&field.attrs)?;
    one_of_each(&rules)?;
    // Rules on the field itself, and rules on the value inside its `Option`s: the bounds, then
    // the rules that only run within them, as they cost more the longer the value is.
    let mut outer = Vec::new();
    let mut bounds = Vec::new();
    let mut inner = Vec::new();
    let mut costly = Vec::new();
    let stops = rules.iter().any(|r| {
        ["email", "url", "regex", "custom"]
            .iter()
            .any(|n| r.name == n)
    });
    let stop = stops.then(|| quote!(__within = false;));

    for rule in &rules {
        // A rule on the value of a flattened map.
        let report = if flattened {
            Report::entries(quote!(&__entries), key)
        } else {
            Report::key(key)
        };
        match rule.name.to_string().as_str() {
            // The checker reads host names, as it bounds their cost over the whole request.
            "email" | "url" => {
                let check = if rule.name == "url" {
                    rule.check_args(&["schemes"])?;
                    let schemes = rule.schemes()?;
                    quote!(url_failure(__value, &[#(#schemes),*]))
                } else {
                    rule.check_args(&[])?;
                    quote!(email_failure(__value))
                };
                let failure = rule.fail(&report, quote!(_why));
                costly.push(quote! {
                    if let ::core::option::Option::Some(_why) = __checker.#check {
                        #failure
                    }
                });
            }
            "credit_card" => {
                rule.check_args(&[])?;
                let failure = rule.fail(&report, quote!("must be a valid card number"));
                inner.push(quote! {
                    if !#lib::ValidateCreditCard::validate_credit_card(__value) {
                        #failure
                    }
                });
            }
            "required" => {
                rule.check_args(&[])?;
                let failure = rule.fail(&Report::key(key), quote!("is required"));
                outer.push(quote! {
                    if !#lib::ValidateRequired::validate_required(&self.#ident) {
                        #failure
                    }
                });
            }
            "length" => {
                rule.check_args(&["min", "max", "equal"])?;
                if rule.arg("equal").is_some()
                    && (rule.arg("min").is_some() || rule.arg("max").is_some())
                {
                    return Err(syn::Error::new(
                        rule.name.span(),
                        "#[validate(length)] takes `equal` alone, without `min` or `max`",
                    ));
                }
                let mut any = false;
                for (name, phrase, position) in [
                    ("min", "at least", 0),
                    ("max", "at most", 1),
                    ("equal", "exactly", 2),
                ] {
                    let Some(bound) = rule.expr(name)? else {
                        continue;
                    };
                    any = true;
                    let mut args = [
                        quote!(::core::option::Option::None),
                        quote!(::core::option::Option::None),
                        quote!(::core::option::Option::None),
                    ];
                    args[position] = quote!(::core::option::Option::Some(#bound));
                    let failure = rule.fail(
                        &report,
                        quote!(::hworks::__private::length_message(
                            #phrase,
                            #bound,
                            (&&::hworks::__private::Nested(__value)).items(),
                        )),
                    );
                    bounds.push(quote! {
                        if !#lib::ValidateLength::validate_length(__value, #(#args),*) {
                            #stop
                            #failure
                        }
                    });
                }
                if !any {
                    return Err(syn::Error::new(
                        rule.name.span(),
                        "#[validate(length)] needs `min`, `max` or `equal`",
                    ));
                }
            }
            "range" => {
                let names = [
                    ("min", "must be at least"),
                    ("max", "must be at most"),
                    ("exclusive_min", "must be greater than"),
                    ("exclusive_max", "must be less than"),
                ];
                rule.check_args(&["min", "max", "exclusive_min", "exclusive_max"])?;
                let mut any = false;
                for (position, (name, phrase)) in names.iter().enumerate() {
                    let Some(bound) = rule.expr(name)? else {
                        continue;
                    };
                    any = true;
                    let mut args: [TokenStream; 4] =
                        std::array::from_fn(|_| quote!(::core::option::Option::None));
                    args[position] = quote!(::core::option::Option::Some(#bound));
                    let default = format!("{phrase} {{}}");
                    let failure = rule.fail(&report, quote!(::std::format!(#default, #bound)));
                    // A value that is not a number is outside every range.
                    bounds.push(quote! {
                        if ::core::cmp::PartialOrd::partial_cmp(__value, __value).is_none()
                            || !#lib::ValidateRange::validate_range(__value, #(#args),*)
                        {
                            #stop
                            #failure
                        }
                    });
                }
                if !any {
                    return Err(syn::Error::new(
                        rule.name.span(),
                        "#[validate(range)] needs a bound",
                    ));
                }
            }
            "contains" | "does_not_contain" => {
                rule.check_args(&["pattern"])?;
                let Some(pattern) = rule.arg("pattern") else {
                    return Err(rule.missing("pattern"));
                };
                let (test, default) = if rule.name == "contains" {
                    (
                        quote!(#lib::ValidateContains::validate_contains(__value, #pattern)),
                        "must contain `{}`",
                    )
                } else {
                    (
                        quote!(#lib::ValidateDoesNotContain::validate_does_not_contain(__value, #pattern)),
                        "must not contain `{}`",
                    )
                };
                let failure = if flattened {
                    // In a flattened map the pattern is the key of the entry at fault.
                    let entry = quote!(&[::std::string::ToString::to_string(&(#pattern))]);
                    let default = if rule.name == "contains" {
                        "is required"
                    } else {
                        "is not allowed"
                    };
                    rule.fail(&Report::entries(entry, key), quote!(#default))
                } else {
                    rule.fail(&report, quote!(::std::format!(#default, #pattern)))
                };
                inner.push(quote!(if !#test { #failure }));
            }
            "regex" => {
                rule.check_args(&["path"])?;
                let path = rule.required("path")?;
                let failure = rule.fail(&report, quote!("has the wrong format"));
                // The static builds the regex once, however the path is written.
                costly.push(quote! {{
                    static __REGEX: ::std::sync::LazyLock<::hworks::regex::Regex> =
                        ::std::sync::LazyLock::new(|| {
                            #lib::AsRegex::as_regex(&&(#path)).into_owned()
                        });
                    if !#lib::ValidateRegex::validate_regex(__value, &*__REGEX) {
                        #failure
                    }
                }});
            }
            "must_match" => {
                rule.check_args(&["other"])?;
                let other: Ident = syn::parse2(rule.required("other")?)?;
                let Some(name) = other_key(&other) else {
                    return Err(syn::Error::new(other.span(), "no field has this name"));
                };
                let failure = rule.fail(
                    &Report::key(key),
                    quote!(::std::format!("must match `{}`", __checker.name(#name))),
                );
                outer.push(quote!(if self.#ident != self.#other { #failure }));
            }
            "custom" => {
                rule.check_args(&["function"])?;
                let function = rule.required("function")?;
                let argument = if types::is_number(inner_type) {
                    quote!(*__value)
                } else {
                    quote!(__value)
                };
                let failure = rule.fail(
                    &report,
                    quote!(::hworks::__private::custom_message(__error)),
                );
                costly.push(if rule.arg("message").is_some() {
                    quote!(if #function(#argument).is_err() { #failure })
                } else {
                    quote! {
                        if let ::core::result::Result::Err(__error) = #function(#argument) {
                            #failure
                        }
                    }
                });
            }
            // Nested types are always checked; `descend` reads these.
            "nested" | "skip" => rule.check_args(&[])?,
            unknown => {
                return Err(syn::Error::new(
                    rule.name.span(),
                    format!("unknown validation rule `{unknown}`: HWorks has {RULES}"),
                ));
            }
        }
    }

    if !(bounds.is_empty() && inner.is_empty() && costly.is_empty()) {
        let entries = flattened
            .then(|| quote!(let __entries = (&&::hworks::__private::Nested(__value)).keys();));
        let (within, costly) = if bounds.is_empty() || costly.is_empty() {
            (None, quote!(#(#costly)*))
        } else {
            (
                Some(quote!(let mut __within = true;)),
                quote!(if __within { #(#costly)* }),
            )
        };
        let body = quote!(#entries #within #(#bounds)* #(#inner)* #costly);
        outer.push(match depth {
            0 => quote!({ let __value = &self.#ident; #body }),
            1 => quote!(if let ::core::option::Option::Some(__value) = &self.#ident { #body }),
            2 => quote! {
                if let ::core::option::Option::Some(::core::option::Option::Some(__value)) =
                    &self.#ident
                {
                    #body
                }
            },
            _ => {
                return Err(syn::Error::new_spanned(
                    &field.ty,
                    "validation reaches through at most two `Option`s",
                ));
            }
        });
    }
    Ok(outer)
}
