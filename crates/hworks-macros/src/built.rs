use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::{Data, DeriveInput, Fields, Ident, ItemStruct, LitStr};

pub(crate) fn with_error(item: TokenStream, message: String) -> TokenStream {
    let error = syn::Error::new(Span::call_site(), message).into_compile_error();
    quote!(#item #error)
}

pub(crate) fn attribute(
    args: TokenStream,
    item: TokenStream,
    kind: &str,
    register: Option<&str>,
) -> TokenStream {
    let name = kind.to_lowercase();
    if !args.is_empty() {
        return with_error(item, format!("#[{name}] takes no arguments"));
    }
    let Ok(input) = syn::parse2::<ItemStruct>(item.clone()) else {
        return with_error(item, format!("#[{name}] goes on a struct"));
    };
    if !input.generics.params.is_empty() {
        return with_error(item, format!("#[{name}] does not support generic types"));
    }
    let register = register.map(|entry| quote!(, register = #entry));
    quote! {
        #[derive(::hworks::__private::Built)]
        #[hworks(kind = #kind #register)]
        #item
    }
}

pub(crate) fn derive(input: &DeriveInput) -> syn::Result<TokenStream> {
    let (mut kind, mut register) = (None, None);
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("hworks")) {
        attr.parse_nested_meta(|meta| {
            let value: LitStr = meta.value()?.parse()?;
            let ident = Ident::new(&value.value(), value.span());
            if meta.path.is_ident("kind") {
                kind = Some(ident);
            } else if meta.path.is_ident("register") {
                register = Some(ident);
            }
            Ok(())
        })?;
    }
    let (Some(kind), Data::Struct(data)) = (kind, &input.data) else {
        return Err(syn::Error::new_spanned(
            input,
            "use #[endpoint], #[service], #[processor] or #[mapper]",
        ));
    };

    let name = &input.ident;
    let types: Vec<_> = data.fields.iter().map(|f| &f.ty).collect();
    let labels: Vec<String> = data
        .fields
        .iter()
        .enumerate()
        .map(|(index, field)| match &field.ident {
            Some(ident) => ident.to_string().trim_start_matches("r#").to_owned(),
            None => index.to_string(),
        })
        .collect();
    let values = types
        .iter()
        .map(|ty| quote!((&::hworks::__private::Probe::<#ty>::new()).resolve(scope)?));
    let construct = match &data.fields {
        Fields::Named(fields) => {
            let idents = fields.named.iter().map(|f| &f.ident);
            quote!(Self { #(#idents: #values),* })
        }
        Fields::Unnamed(_) => quote!(Self(#(#values),*)),
        Fields::Unit => quote!(Self),
    };
    let imports = quote! {
        #[allow(unused_imports)]
        use ::hworks::__private::{ViaProvide as _, ViaRegistry as _};
    };
    let scope = if types.is_empty() {
        quote!(_scope)
    } else {
        quote!(scope)
    };
    let registration = register.map(|entry| {
        quote! {
            ::hworks::__private::inventory::submit! {
                ::hworks::__private::#entry::new::<#name>(::core::module_path!())
            }
        }
    });

    // These can be asked for by their type alone.
    let by_type = matches!(&*kind.to_string(), "Service" | "Mapper").then(|| {
        quote! {
            ::hworks::__private::inventory::submit! {
                ::hworks::__private::ByType::new::<#name>()
            }
        }
    });

    Ok(quote! {
        #[automatically_derived]
        impl ::hworks::__private::Inject for #name {
            const KIND: ::hworks::__private::Kind = ::hworks::__private::Kind::#kind;

            fn dependencies() -> ::std::vec::Vec<::hworks::__private::Dependency> {
                #imports
                ::std::vec![
                    #((&::hworks::__private::Probe::<#types>::new()).dependency(#labels)),*
                ]
            }

            fn inject(
                #scope: &::hworks::__private::Scope,
            ) -> ::core::result::Result<Self, ::hworks::ApiError> {
                #imports
                ::core::result::Result::Ok(#construct)
            }
        }

        #[automatically_derived]
        impl ::hworks::__private::Provide for #name {
            fn dependency(field: &'static str) -> ::hworks::__private::Dependency {
                ::hworks::__private::Dependency::built::<Self>(field)
            }

            fn provide(
                scope: &::hworks::__private::Scope,
            ) -> ::core::result::Result<Self, ::hworks::ApiError> {
                scope.build::<Self>()
            }
        }

        #registration
        #by_type
    })
}
