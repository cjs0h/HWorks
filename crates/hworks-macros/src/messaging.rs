use proc_macro2::{TokenStream, TokenTree};
use quote::{quote, quote_spanned};
use syn::parse::{ParseStream, Parser};
use syn::{Attribute, Data, DeriveInput, Fields, Ident, ItemStruct, LitStr, Meta, Token, Type};

use crate::built::{self, with_error};
use crate::data::{derived, names_crate};

#[derive(Default)]
struct Arguments {
    name: Option<LitStr>,
    result: Option<Type>,
    stream: Option<Type>,
}

fn arguments(input: ParseStream) -> syn::Result<Arguments> {
    let mut out = Arguments::default();
    while !input.is_empty() {
        let key: Ident = input.parse()?;
        input.parse::<Token![=]>()?;
        if key == "name" && out.name.is_none() {
            out.name = Some(input.parse()?);
        } else if key == "result" && out.result.is_none() {
            out.result = Some(input.parse()?);
        } else if key == "stream" && out.stream.is_none() {
            out.stream = Some(input.parse()?);
        } else {
            return Err(syn::Error::new(
                key.span(),
                "expected `name = \"..\"`, `result = T` or `stream = T`, each once",
            ));
        }
        if !input.is_empty() {
            input.parse::<Token![,]>()?;
        }
    }
    Ok(out)
}

// `#[command]` and `#[event]`.
pub(crate) fn message(attribute: &str, args: TokenStream, item: TokenStream) -> TokenStream {
    match expand(attribute, args, &item) {
        Ok(tokens) => tokens,
        Err(error) => {
            let error = error.into_compile_error();
            quote!(#item #error)
        }
    }
}

fn expand(attribute: &str, args: TokenStream, item: &TokenStream) -> syn::Result<TokenStream> {
    let args = arguments.parse2(args)?;
    let input: DeriveInput = syn::parse2(item.clone()).map_err(|error| {
        syn::Error::new(error.span(), format!("#[{attribute}] goes on a struct"))
    })?;
    let fail = |message: String| Err(syn::Error::new_spanned(&input.ident, message));
    if !matches!(input.data, Data::Struct(_)) {
        return fail(format!("#[{attribute}] goes on a struct"));
    }
    if !input.generics.params.is_empty() {
        return fail(format!("#[{attribute}] does not support generic types"));
    }
    let event = attribute == "event";
    if event && (args.result.is_some() || args.stream.is_some()) {
        return fail("an event has no result: #[event] takes only `name = \"..\"`".to_owned());
    }
    if args.result.is_some() && args.stream.is_some() {
        return fail("a command has a `result` or a `stream`, not both".to_owned());
    }

    let name = &input.ident;
    let wire = match &args.name {
        Some(given) if given.value().trim().is_empty() => {
            return Err(syn::Error::new_spanned(
                given,
                format!("the name of this {attribute} is empty"),
            ));
        }
        Some(given) => given.value(),
        None => name.to_string().trim_start_matches("r#").to_owned(),
    };

    let existing = derived(&input);
    let mut derives = Vec::new();
    if !existing.contains("Serialize") {
        derives.push(quote!(::hworks::__private::serde::Serialize));
    }
    if !existing.contains("Deserialize") {
        derives.push(quote!(::hworks::__private::serde::Deserialize));
    }
    let derive = (!derives.is_empty()).then(|| quote!(#[derive(#(#derives),*)]));
    let serde_crate = (!derives.is_empty() && !names_crate(&input, "serde"))
        .then(|| quote!(#[serde(crate = "::hworks::__private::serde")]));

    let constant = quote!(const NAME: &'static str = #wire;);
    let implementations = if event {
        quote! {
            #[automatically_derived]
            impl ::hworks::__private::Event for #name {
                #constant
            }
        }
    } else {
        let kind = match &args.stream {
            Some(item) => quote! {
                impl ::hworks::__private::StreamCommand for #name {
                    type Item = #item;
                }
            },
            None => {
                let result = match &args.result {
                    Some(result) => quote!(#result),
                    None => quote!(()),
                };
                quote! {
                    impl ::hworks::__private::Command for #name {
                        type Output = #result;
                    }
                }
            }
        };
        let streams = args.stream.is_some();
        quote! {
            #[automatically_derived]
            impl ::hworks::__private::AnyCommand for #name {
                #constant
                const STREAMS: bool = #streams;
            }
            #[automatically_derived]
            #kind
        }
    };

    // Reported next to the rest, so that the derives still know the `serde` attributes.
    let skipped = match &input.data {
        Data::Struct(data) => refuse_skips(attribute, &data.fields).err(),
        _ => None,
    };
    let skipped = skipped.map(syn::Error::into_compile_error);

    // The bus validates nothing, so a rule written here would never be run. Taken off the item,
    // so that this is all that is said about it.
    let mut checked = input.clone();
    let rule = take_validate(&mut checked);
    let item = match rule {
        Some(_) => quote!(#checked),
        None => item.clone(),
    };
    let rule = rule.map(|rule| {
        let why = format!(
            "#[{attribute}] takes no #[validate]: commands and events are not validated by \
             the bus. Check the value in the handler and answer with an `ApiError`"
        );
        syn::Error::new_spanned(rule, why).into_compile_error()
    });

    Ok(quote! {
        #derive
        #serde_crate
        #item
        #implementations
        #skipped
        #rule
    })
}

// Whether a `#[cfg_attr(..)]` may add the attribute: what follows its condition names it.
fn cfg_attr_names(attribute: &Attribute, name: &str) -> bool {
    fn names(token: TokenTree, name: &str) -> bool {
        match token {
            TokenTree::Ident(ident) => ident == name,
            TokenTree::Group(group) => group.stream().into_iter().any(|t| names(t, name)),
            _ => false,
        }
    }
    let Meta::List(list) = &attribute.meta else {
        return false;
    };
    let is_comma = |token: &TokenTree| matches!(token, TokenTree::Punct(p) if p.as_char() == ',');
    attribute.path().is_ident("cfg_attr")
        && list
            .tokens
            .clone()
            .into_iter()
            .skip_while(|token| !is_comma(token))
            .any(|token| names(token, name))
}

// The first `#[validate]` of the type or a field, also one inside `cfg_attr`. All are taken off.
fn take_validate(input: &mut DeriveInput) -> Option<Attribute> {
    let Data::Struct(data) = &mut input.data else {
        return None;
    };
    let of_fields = data.fields.iter_mut().map(|field| &mut field.attrs);
    let mut found = None;
    for attributes in std::iter::once(&mut input.attrs).chain(of_fields) {
        attributes.retain(|attribute| {
            let validates =
                attribute.path().is_ident("validate") || cfg_attr_names(attribute, "validate");
            if validates {
                found.get_or_insert_with(|| attribute.clone());
            }
            !validates
        });
    }
    found
}

// What a command or event leaves out of its JSON is lost in a queue and between services.
fn refuse_skips(attribute: &str, fields: &Fields) -> syn::Result<()> {
    let attributes = fields.iter().flat_map(|field| &field.attrs);
    for serde in attributes {
        if cfg_attr_names(serde, "serde") {
            return Err(syn::Error::new_spanned(
                serde,
                format!(
                    "write this `serde` attribute on the field directly: inside `cfg_attr`, \
                     #[{attribute}] cannot tell whether it skips the field"
                ),
            ));
        }
        if !serde.path().is_ident("serde") {
            continue;
        }
        serde.parse_nested_meta(|meta| {
            let skips = ["skip", "skip_serializing", "skip_deserializing"];
            if skips.iter().any(|skip| meta.path.is_ident(skip)) {
                return Err(meta.error(format!(
                    "a field of #[{attribute}] cannot be skipped: its value would be lost in a \
                     queue or between services"
                )));
            }
            // Whatever the other settings take is for serde to judge.
            meta.input.step(|cursor| {
                let mut rest = *cursor;
                while let Some((token, next)) = rest.token_tree() {
                    if matches!(&token, TokenTree::Punct(p) if p.as_char() == ',') {
                        break;
                    }
                    rest = next;
                }
                Ok(((), rest))
            })
        })?;
    }
    Ok(())
}

// `#[command_handler]`, `#[event_handler]` and `#[command_middleware]`.
pub(crate) fn built_type(
    attribute: &str,
    kind: &str,
    register: Option<&str>,
    args: TokenStream,
    item: TokenStream,
) -> TokenStream {
    if !args.is_empty() {
        return with_error(item, format!("#[{attribute}] takes no arguments"));
    }
    let Ok(input) = syn::parse2::<ItemStruct>(item.clone()) else {
        return with_error(item, format!("#[{attribute}] goes on a struct"));
    };
    if !input.generics.params.is_empty() {
        return with_error(
            item,
            format!("#[{attribute}] does not support generic types"),
        );
    }
    let built = built::attribute(args, item, kind, register);
    // One attribute serves both kinds of command handler, so the trait it implements is
    // found by the compiler.
    let handler = (kind == "CommandHandler").then(|| {
        let name = &input.ident;
        // Two constants of one name, each there only if the type has that trait: a type with
        // both is told so by the name, ahead of the failure to tell which is meant. `for<'a>`
        // lets the compiler accept the one whose bound does not hold.
        let only = [quote!(CommandHandler), quote!(StreamHandler)].map(|handler| {
            quote_spanned! {name.span()=>
                impl #name
                where
                    for<'a> #name: ::hworks::#handler,
                {
                    #[allow(dead_code)]
                    const IMPLEMENTS_BOTH_COMMAND_HANDLER_AND_STREAM_HANDLER: () = ();
                }
            }
        });
        let declared = quote_spanned! {name.span()=>
            #[automatically_derived]
            impl ::hworks::__private::DeclaredCommandHandler for #name {
                fn define() -> ::hworks::__private::CommandDef {
                    ::hworks::__private::command_def::<#name, _>()
                }
            }
        };
        quote!(#(#only)* #declared)
    });
    quote!(#built #handler)
}
