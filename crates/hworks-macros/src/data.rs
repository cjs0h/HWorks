use std::collections::HashSet;

use proc_macro2::{Delimiter, Group, Span, TokenStream, TokenTree};
use quote::quote;
use syn::ext::IdentExt;
use syn::punctuated::Punctuated;
use syn::{Attribute, Data, DeriveInput, Fields, Ident, Meta, Path, Token};

use crate::built::with_error;
use crate::validate;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Flavor {
    Request,
    Response,
    Dto,
}

impl Flavor {
    fn name(self) -> &'static str {
        match self {
            Flavor::Request => "request",
            Flavor::Response => "response",
            Flavor::Dto => "dto",
        }
    }
}

pub(crate) fn expand(flavor: Flavor, args: TokenStream, item: TokenStream) -> TokenStream {
    let name = flavor.name();
    let form = match syn::parse2::<Option<Ident>>(args) {
        Ok(None) => false,
        Ok(Some(ident)) if flavor == Flavor::Request && ident == "form" => true,
        _ => {
            let expected = if flavor == Flavor::Request {
                "#[request] takes no argument or `form`".to_owned()
            } else {
                format!("#[{name}] takes no arguments")
            };
            return with_error(item, expected);
        }
    };

    let Ok(mut input) = syn::parse2::<DeriveInput>(item.clone()) else {
        return with_error(item, format!("#[{name}] goes on a struct or an enum"));
    };
    // Before anything reads an attribute, here or in the derives.
    attributes(&mut input).into_iter().for_each(unraw);
    match (&input.data, flavor) {
        (Data::Union(_), _) => {
            return with_error(item, format!("#[{name}] does not support unions"));
        }
        (Data::Struct(data), Flavor::Request) if matches!(data.fields, Fields::Named(_)) => {}
        (_, Flavor::Request) => {
            return with_error(
                item,
                "#[request] goes on a struct with named fields; for no input use `type Request = ();`"
                    .to_owned(),
            );
        }
        _ => {}
    }

    // schemars tells types apart by module and published name alone, so each type is
    // recorded for the startup check that no two share them.
    let cfgs = input.attrs.iter().filter(|a| a.path().is_ident("cfg"));
    let rust_name = input.ident.to_string();
    let published = crate::serde_attrs::published(&input.ident, &input.attrs);
    let request = flavor == Flavor::Request;
    let record = quote! {
        #(#cfgs)*
        ::hworks::__private::inventory::submit! {
            ::hworks::__private::TypeEntry {
                module: ::core::module_path!(),
                name: #rust_name,
                published: #published,
                request: #request,
            }
        }
    };

    let existing = derived(&input);
    // A type with fields that come from elsewhere than the body is made by binding alone.
    let guarded = flavor == Flavor::Request && input.generics.params.is_empty() && marked(&input);
    // Said beside the type, which is still made, so that nothing else goes wrong over it.
    let refused = if guarded
        && (existing.contains("Deserialize") || existing.contains("JsonSchema"))
    {
        let message = "a request with a #[header], #[claim] or #[query] field is made by binding \
                       alone: do not derive Deserialize or JsonSchema on it";
        Some(message.to_owned())
    } else if flavor != Flavor::Response && existing.contains("Deserialize") {
        Some(format!(
            "remove `Deserialize` from the derive: #[{name}] writes it itself, which is how what \
             a body costs is counted"
        ))
    } else {
        None
    };
    let error =
        refused.map(|message| syn::Error::new(Span::call_site(), message).into_compile_error());
    // Binding then provides a Deserialize that refuses everything but binding itself.
    let sealed = (guarded && !existing.contains("Deserialize")).then(|| quote!(#[hworks(sealed)]));

    let form = form.then(|| quote!(#[hworks(form)]));
    // A response is not validated, so its schema may say what it likes.
    let unrun = (flavor != Flavor::Response).then(|| {
        let errors = validate::unrun_rules(&input).into_iter().map(|(attr, rule)| {
            let message = format!(
                "HWorks does not run `{rule}`: write the rule as #[validate(..)], which reaches \
                 the schema too"
            );
            syn::Error::new_spanned(attr, message).into_compile_error()
        });
        quote!(#(#errors)*)
    });
    let hidden = hidden_attributes(&input);
    // Its rules would be published, and nothing would ever run them.
    let unvalidated = (flavor == Flavor::Response).then(|| {
        let errors = validate::written_rules(attributes(&mut input)).map(|attr| {
            let message = "a response is not validated, so this rule would never run: put it on \
                           the request, or remove it";
            syn::Error::new_spanned(attr, message).into_compile_error()
        });
        quote!(#(#errors)*)
    });
    // What serde would not take, the derives report.
    let other_names = crate::serde_attrs::other_names(&input).unwrap_or_default();
    validate::prepare_for_schema(&mut input);
    let serialize = !existing.contains("Serialize");
    let deserialize = !existing.contains("Deserialize");
    let schema = !existing.contains("JsonSchema");
    // A sealed request is read by binding alone, field by field.
    let shim = if guarded || !deserialize {
        Ok(crate::shim::Shim::default())
    } else {
        crate::shim::apply(&mut input, schema)
    };
    // What serde would not take, the derives report.
    let shim = shim.unwrap_or_default();
    let derived_here = deserialize && !guarded && !shim.mirrored;
    let before = additions(flavor, guarded && schema);

    let mut derives = Vec::new();
    // First, so that a forgotten #[dto] is reported before serde's advice to derive its traits.
    match flavor {
        Flavor::Request => derives.push(quote!(::hworks::__private::RequestType)),
        Flavor::Dto => derives.push(quote!(::hworks::__private::DtoType)),
        Flavor::Response => {}
    }
    if serialize {
        derives.push(quote!(::hworks::__private::serde::Serialize));
    }
    if derived_here {
        derives.push(quote!(::hworks::__private::serde::Deserialize));
    }
    if schema {
        derives.push(quote!(::hworks::__private::schemars::JsonSchema));
    }

    let derive = (!derives.is_empty()).then(|| quote!(#[derive(#(#derives),*)]));
    let serde_crate = ((serialize || derived_here) && !names_crate(&input, "serde"))
        .then(|| quote!(#[serde(crate = "::hworks::__private::serde")]));
    let schema_crate = (schema && !names_crate(&input, "schemars"))
        .then(|| quote!(#[schemars(crate = "::hworks::__private::schemars")]));
    let shim = shim.items;

    quote! {
        #derive
        #serde_crate
        #schema_crate
        #before
        #form
        #sealed
        #input
        #record
        #unrun
        #unvalidated
        #error
        #(#hidden)*
        #other_names
        #shim
    }
}

// The attributes of the type, of its variants and of its fields, each list apart.
fn attributes(input: &mut DeriveInput) -> Vec<&mut Vec<Attribute>> {
    let mut all = vec![&mut input.attrs];
    match &mut input.data {
        Data::Struct(data) => all.extend(data.fields.iter_mut().map(|f| &mut f.attrs)),
        Data::Enum(data) => {
            for variant in &mut data.variants {
                all.push(&mut variant.attrs);
                all.extend(variant.fields.iter_mut().map(|f| &mut f.attrs));
            }
        }
        Data::Union(_) => {}
    }
    all
}

// `r#validate` is `validate`, and `r#length` inside it is `length`: serde and schemars would
// take such a name for another, and pass over what it says.
fn unraw(attrs: &mut Vec<Attribute>) {
    for attr in attrs {
        let path = match &mut attr.meta {
            Meta::Path(path) => path,
            Meta::List(list) => &mut list.path,
            Meta::NameValue(pair) => &mut pair.path,
        };
        let Some(name) = path.get_ident().map(IdentExt::unraw) else {
            continue;
        };
        if name != "cfg_attr" && !READ.iter().any(|read| name == read) {
            continue;
        }
        *path = name.into();
        // Only a list with such a name is written anew: what is written anew loses the groups
        // that a `macro_rules` leaves around its values.
        if let Meta::List(list) = &mut attr.meta
            && ["validate", "schemars", "serde"]
                .iter()
                .any(|name| list.path.is_ident(name))
            && list.tokens.to_string().contains("r#")
        {
            list.tokens = unraw_names(list.tokens.clone());
        }
    }
}

// The first token of each part of a list is a name, and so is that of a list right after it.
fn unraw_names(tokens: TokenStream) -> TokenStream {
    let mut at = 0;
    let unrawed = tokens.into_iter().map(|token| {
        at += 1;
        match token {
            TokenTree::Punct(punct) if punct.as_char() == ',' => {
                at = 0;
                punct.into()
            }
            TokenTree::Ident(name) if at == 1 => name.unraw().into(),
            // A group without brackets is what a `macro_rules` of the developer's leaves.
            TokenTree::Group(group)
                if at == 1 && group.delimiter() == Delimiter::None
                    || at == 2 && group.delimiter() == Delimiter::Parenthesis =>
            {
                let mut inner = Group::new(group.delimiter(), unraw_names(group.stream()));
                inner.set_span(group.span());
                inner.into()
            }
            other => other,
        }
    });
    unrawed.collect()
}

// On a field or a variant, `cfg_attr` reaches a macro unopened, so nothing here would see what
// it adds. On the type itself the compiler opens it first.
fn hidden_attributes(input: &DeriveInput) -> Vec<TokenStream> {
    let mut all: Vec<&Attribute> = Vec::new();
    match &input.data {
        Data::Struct(data) => all.extend(data.fields.iter().flat_map(|field| &field.attrs)),
        Data::Enum(data) => {
            for variant in &data.variants {
                all.extend(&variant.attrs);
                all.extend(variant.fields.iter().flat_map(|field| &field.attrs));
            }
        }
        Data::Union(_) => {}
    }
    let conditional = all.into_iter().filter(|a| a.path().is_ident("cfg_attr"));
    let errors = conditional.filter_map(|attr| {
        let name = added(attr.meta.require_list().ok()?.tokens.clone())?;
        let message = format!(
            "write `#[{name}(..)]` directly: HWorks does not see what `cfg_attr` adds, so it \
             cannot follow or check it"
        );
        Some(syn::Error::new_spanned(attr, message).into_compile_error())
    });
    errors.collect()
}

// The attributes HWorks reads.
const READ: [&str; 7] = [
    "serde", "header", "claim", "query", "validate", "schemars", "garde",
];

// The first of them among those that `cfg_attr(condition, ..)` adds.
fn added(tokens: TokenStream) -> Option<String> {
    let mut tokens = ungrouped(tokens).into_iter();
    while let Some(token) = tokens.next() {
        // Each of them follows a comma.
        if !matches!(&token, TokenTree::Punct(punct) if punct.as_char() == ',') {
            continue;
        }
        let Some(TokenTree::Ident(name)) = tokens.next() else {
            continue;
        };
        let name = name.to_string();
        let name = name.trim_start_matches("r#");
        if READ.contains(&name) {
            return Some(name.to_owned());
        }
        if name == "cfg_attr"
            && let Some(TokenTree::Group(inner)) = tokens.next()
            && let Some(found) = added(inner.stream())
        {
            return Some(found);
        }
    }
    None
}

// Without the groups that show no brackets, which a `macro_rules` of the developer's leaves.
pub(crate) fn ungrouped(tokens: TokenStream) -> Vec<TokenTree> {
    let mut found = Vec::new();
    for token in tokens {
        match token {
            TokenTree::Group(group) if group.delimiter() == Delimiter::None => {
                found.extend(ungrouped(group.stream()));
            }
            token => found.push(token),
        }
    }
    found
}

// What goes before the type, besides the traits it derives.
fn additions(flavor: Flavor, guarded: bool) -> TokenStream {
    if flavor == Flavor::Dto {
        // How it behaves when a request flattens it.
        return quote!(#[derive(::hworks::__private::FlattenType)]);
    }
    if !guarded {
        return TokenStream::new();
    }
    quote!(#[schemars(transform = ::hworks::__private::mark_bound)])
}

fn marked(input: &DeriveInput) -> bool {
    let Data::Struct(data) = &input.data else {
        return false;
    };
    data.fields.iter().flat_map(|field| &field.attrs).any(|a| {
        ["header", "claim", "query"]
            .iter()
            .any(|name| a.path().is_ident(name))
    })
}

// A macro cannot see derives written above its attribute.
pub(crate) fn derived(input: &DeriveInput) -> HashSet<String> {
    let mut names = HashSet::new();
    for attr in &input.attrs {
        if !attr.path().is_ident("derive") {
            continue;
        }
        let Ok(paths) = attr.parse_args_with(Punctuated::<Path, Token![,]>::parse_terminated)
        else {
            continue;
        };
        for path in paths {
            if let Some(segment) = path.segments.last() {
                names.insert(segment.ident.to_string());
            }
        }
    }
    names
}

pub(crate) fn names_crate(input: &DeriveInput, attribute: &str) -> bool {
    crate::serde_attrs::metas(&input.attrs, attribute)
        .iter()
        .any(|meta| meta.path().is_ident("crate"))
}
