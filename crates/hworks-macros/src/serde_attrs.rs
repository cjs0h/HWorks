use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::punctuated::Punctuated;
use syn::{Attribute, Data, DeriveInput, Expr, ExprLit, Fields, Ident, Lit, Meta, Token};

use crate::validate::variant_name;

// An item that cannot be parsed is an error: a wrongly guessed field name would let a
// client fill a header or claim field.
pub(crate) fn metas_checked(attrs: &[Attribute], name: &str) -> syn::Result<Vec<Meta>> {
    let mut all = Vec::new();
    for attr in attrs.iter().filter(|a| a.path().is_ident(name)) {
        all.extend(attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?);
    }
    Ok(all)
}

pub(crate) fn metas(attrs: &[Attribute], name: &str) -> Vec<Meta> {
    metas_checked(attrs, name).unwrap_or_default()
}

// Without the groups and brackets around a value, such as a `macro_rules` leaves.
pub(crate) fn bare(expr: &Expr) -> &Expr {
    match expr {
        Expr::Group(group) => bare(&group.expr),
        Expr::Paren(paren) => bare(&paren.expr),
        other => other,
    }
}

pub(crate) fn text(expr: &Expr) -> syn::Result<String> {
    match bare(expr) {
        Expr::Lit(ExprLit {
            lit: Lit::Str(s), ..
        }) => Ok(s.value()),
        other => Err(syn::Error::new_spanned(other, "expected a string")),
    }
}

pub(crate) fn pair(meta: &Meta) -> syn::Result<(Option<String>, Option<String>)> {
    match meta {
        Meta::NameValue(value) => {
            let value = text(&value.value)?;
            Ok((Some(value.clone()), Some(value)))
        }
        Meta::List(list) => {
            let (mut serialize, mut deserialize) = (None, None);
            for inner in list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)? {
                if let Meta::NameValue(value) = &inner {
                    if value.path.is_ident("serialize") {
                        serialize = Some(text(&value.value)?);
                    } else if value.path.is_ident("deserialize") {
                        deserialize = Some(text(&value.value)?);
                    }
                }
            }
            Ok((serialize, deserialize))
        }
        Meta::Path(path) => Err(syn::Error::new_spanned(path, "expected a value")),
    }
}

// The name schemars gives a type: what it is renamed to when read, else its own.
pub(crate) fn published(ident: &syn::Ident, attrs: &[Attribute]) -> String {
    // A `#[schemars]` attribute overrides the `#[serde]` one.
    let renamed = ["schemars", "serde"].iter().find_map(|name| {
        let metas = metas(attrs, name);
        let rename = metas.iter().find(|meta| meta.path().is_ident("rename"))?;
        pair(rename).ok()?.1
    });
    renamed.unwrap_or_else(|| ident.to_string().trim_start_matches("r#").to_owned())
}

// `#[serde(default)]` or `#[serde(default = "path")]`.
pub(crate) type Fallback = Option<Option<String>>;

#[derive(Default)]
pub(crate) struct Container {
    pub rename_all_serialize: Option<String>,
    pub rename_all_deserialize: Option<String>,
    pub default: Fallback,
    pub deny_unknown_fields: bool,
    // The first attribute that binding cannot follow.
    pub unsupported: Option<syn::Path>,
}

fn path_text(meta: &Meta) -> syn::Result<Option<String>> {
    match meta {
        Meta::NameValue(value) => text(&value.value).map(Some),
        _ => Ok(None),
    }
}

// The two sides may be given apart, as two attributes, so neither erases the other.
fn merge(
    meta: &Meta,
    serialize: &mut Option<String>,
    deserialize: &mut Option<String>,
) -> syn::Result<()> {
    let (new_serialize, new_deserialize) = pair(meta)?;
    if new_serialize.is_some() {
        *serialize = new_serialize;
    }
    if new_deserialize.is_some() {
        *deserialize = new_deserialize;
    }
    Ok(())
}

pub(crate) fn container(attrs: &[Attribute]) -> syn::Result<Container> {
    let mut out = Container::default();
    for meta in metas_checked(attrs, "serde")? {
        let path = meta.path();
        if path.is_ident("rename_all") {
            merge(
                &meta,
                &mut out.rename_all_serialize,
                &mut out.rename_all_deserialize,
            )?;
        } else if path.is_ident("default") {
            out.default = Some(path_text(&meta)?);
        } else if path.is_ident("deny_unknown_fields") {
            out.deny_unknown_fields = true;
        } else if !["rename", "crate"].iter().any(|name| path.is_ident(name)) {
            out.unsupported.get_or_insert(path.clone());
        }
    }
    Ok(out)
}

#[derive(Default)]
pub(crate) struct Field {
    pub rename_serialize: Option<String>,
    pub rename_deserialize: Option<String>,
    pub aliases: Vec<String>,
    pub default: Fallback,
    pub flatten: bool,
    pub skip_deserializing: bool,
    // The function that reads the field, from `deserialize_with` or `with`.
    pub read_with: Option<String>,
    pub unsupported: Option<syn::Path>,
}

pub(crate) fn field(attrs: &[Attribute]) -> syn::Result<Field> {
    let mut out = Field::default();
    for meta in metas_checked(attrs, "serde")? {
        let path = meta.path();
        if path.is_ident("rename") {
            merge(
                &meta,
                &mut out.rename_serialize,
                &mut out.rename_deserialize,
            )?;
        } else if path.is_ident("alias") {
            out.aliases.extend(path_text(&meta)?);
        } else if path.is_ident("default") {
            out.default = Some(path_text(&meta)?);
        } else if path.is_ident("flatten") {
            out.flatten = true;
        } else if path.is_ident("skip") || path.is_ident("skip_deserializing") {
            out.skip_deserializing = true;
        } else if path.is_ident("deserialize_with") {
            out.read_with = path_text(&meta)?;
        } else if path.is_ident("with") {
            out.read_with = path_text(&meta)?.map(|module| format!("{module}::deserialize"));
        } else if ![
            "skip_serializing",
            "skip_serializing_if",
            "serialize_with",
            "bound",
        ]
        .iter()
        .any(|name| path.is_ident(name))
        {
            out.unsupported.get_or_insert(path.clone());
        }
    }
    Ok(out)
}

pub(crate) struct Names {
    pub rust: String,
    pub deserialize: String,
    pub serialize: String,
}

pub(crate) fn names(ident: &syn::Ident, container: &Container, field: &Field) -> Names {
    let rust = ident.to_string();
    let rust = rust.strip_prefix("r#").unwrap_or(&rust).to_owned();
    let apply = |own: &Option<String>, rule: &Option<String>| match (own, rule) {
        (Some(name), _) => name.clone(),
        (None, Some(rule)) => rename(&rust, rule),
        (None, None) => rust.clone(),
    };
    Names {
        deserialize: apply(&field.rename_deserialize, &container.rename_all_deserialize),
        serialize: apply(&field.rename_serialize, &container.rename_all_serialize),
        rust,
    }
}

fn rename(field: &str, rule: &str) -> String {
    let pascal = || {
        let mut out = String::new();
        let mut upper = true;
        for c in field.chars() {
            if c == '_' {
                upper = true;
            } else if upper {
                out.push(c.to_ascii_uppercase());
                upper = false;
            } else {
                out.push(c);
            }
        }
        out
    };
    match rule {
        "UPPERCASE" | "SCREAMING_SNAKE_CASE" => field.to_ascii_uppercase(),
        "PascalCase" => pascal(),
        "camelCase" => {
            let pascal = pascal();
            let mut chars = pascal.chars();
            chars
                .next()
                .map(|first| first.to_ascii_lowercase().to_string() + chars.as_str())
                .unwrap_or_default()
        }
        "kebab-case" => field.replace('_', "-"),
        "SCREAMING-KEBAB-CASE" => field.to_ascii_uppercase().replace('_', "-"),
        _ => field.to_owned(),
    }
}

// What `name = ".."` or `name(deserialize = "..")` says.
pub(crate) fn read_as(attrs: &[Attribute], name: &str) -> Option<String> {
    let mut all = metas(attrs, "serde").into_iter();
    all.find_map(|meta| meta.path().is_ident(name).then(|| pair(&meta).ok()?.1)?)
}

fn unraw(ident: &Ident) -> String {
    let name = ident.to_string();
    name.strip_prefix("r#").unwrap_or(&name).to_owned()
}

// For each other name a client may use: that name, what an error then says in a path, and what it
// says of a map key.
type Others = Vec<(String, String, String)>;

fn field_names(fields: &Fields, rules: &Container) -> syn::Result<Others> {
    let mut others = Others::new();
    let Fields::Named(fields) = fields else {
        return Ok(others);
    };
    for declared in &fields.named {
        let Some(ident) = &declared.ident else {
            continue;
        };
        let own = field(&declared.attrs)?;
        if own.skip_deserializing || own.flatten {
            continue;
        }
        let name = names(ident, rules, &own).deserialize;
        let aliases = own.aliases.into_iter();
        others.extend(aliases.map(|alias| (alias, name.clone(), name.clone())));
    }
    Ok(others)
}

// Submits the names a client may use that errors do not report: aliases, and variants that are
// written otherwise than they are read.
pub(crate) fn other_names(input: &DeriveInput) -> syn::Result<TokenStream> {
    let rules = container(&input.attrs)?;
    // A type beside this one, whose full name says where this one is, however many share its name.
    let beside = format_ident!("__NamesOf{}", unraw(&input.ident));
    let mut out = TokenStream::new();
    let mut submit = |variant: &str, others: Others| {
        if others.is_empty() {
            return;
        }
        let others = others
            .iter()
            .map(|(sent, path, key)| quote!((#sent, #path, #key)));
        out.extend(quote! {
            ::hworks::__private::inventory::submit! {
                ::hworks::__private::Renamed {
                    beside: ::core::any::type_name::<#beside>,
                    variant: #variant,
                    sent: &[#(#others),*],
                }
            }
        });
    };
    match &input.data {
        Data::Struct(data) => submit("", field_names(&data.fields, &rules)?),
        Data::Enum(data) => {
            let all_fields = read_as(&input.attrs, "rename_all_fields");
            let mut others = Others::new();
            for variant in &data.variants {
                let own = field(&variant.attrs)?;
                if own.skip_deserializing {
                    continue;
                }
                let rust = unraw(&variant.ident);
                let published = own.rename_deserialize.unwrap_or_else(|| {
                    variant_name(&rust, rules.rename_all_deserialize.as_deref())
                });
                let written = own
                    .rename_serialize
                    .unwrap_or_else(|| variant_name(&rust, rules.rename_all_serialize.as_deref()));
                if written != published {
                    others.push((published.clone(), published.clone(), written.clone()));
                }
                let aliases = own.aliases.into_iter();
                others.extend(aliases.map(|alias| (alias, published.clone(), written.clone())));
                let mut inner = container(&variant.attrs)?;
                inner.rename_all_deserialize =
                    inner.rename_all_deserialize.or_else(|| all_fields.clone());
                submit(&published, field_names(&variant.fields, &inner)?);
            }
            submit("", others);
        }
        Data::Union(_) => {}
    }
    let marker = (!out.is_empty()).then(|| {
        quote!(
            #[doc(hidden)]
            #[allow(non_camel_case_types)]
            struct #beside;
        )
    });
    Ok(quote!(#marker #out))
}
