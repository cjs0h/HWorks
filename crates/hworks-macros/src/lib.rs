#![forbid(unsafe_code)]

mod built;
mod data;
mod request;
mod serde_attrs;
mod shim;
mod types;
mod validate;

use proc_macro::TokenStream;
use syn::{DeriveInput, parse_macro_input};

/// A request: one struct filled from the route, the query string, headers, token claims and the
/// body, and validated before `handle` runs.
///
/// - A field cannot be read from a named cookie.
/// - The types of the `time` crate have no schema and do not compile here or in a response. Use
///   those of `chrono`.
/// - Reading a body keeps to a memory budget and a work limit, which makes it slower than
///   `axum::Json`, most of all for many small values.
#[proc_macro_attribute]
pub fn request(args: TokenStream, item: TokenStream) -> TokenStream {
    data::expand(data::Flavor::Request, args.into(), item.into()).into()
}

#[proc_macro_attribute]
pub fn response(args: TokenStream, item: TokenStream) -> TokenStream {
    data::expand(data::Flavor::Response, args.into(), item.into()).into()
}

#[proc_macro_attribute]
pub fn dto(args: TokenStream, item: TokenStream) -> TokenStream {
    data::expand(data::Flavor::Dto, args.into(), item.into()).into()
}

#[proc_macro_attribute]
pub fn endpoint(args: TokenStream, item: TokenStream) -> TokenStream {
    built::attribute(args.into(), item.into(), "Endpoint", Some("EndpointEntry")).into()
}

#[proc_macro_attribute]
pub fn service(args: TokenStream, item: TokenStream) -> TokenStream {
    built::attribute(args.into(), item.into(), "Service", None).into()
}

#[proc_macro_attribute]
pub fn processor(args: TokenStream, item: TokenStream) -> TokenStream {
    built::attribute(args.into(), item.into(), "Processor", None).into()
}

#[proc_macro_attribute]
pub fn mapper(args: TokenStream, item: TokenStream) -> TokenStream {
    built::attribute(args.into(), item.into(), "Mapper", None).into()
}

#[proc_macro_derive(Built, attributes(hworks))]
pub fn derive_built(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    built::derive(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

#[proc_macro_derive(RequestType, attributes(hworks, serde, header, claim, query, validate))]
pub fn derive_request(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    request::derive(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

#[proc_macro_derive(FlattenType, attributes(serde, validate))]
pub fn derive_flatten(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    request::derive_flatten(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

#[proc_macro_derive(DtoType, attributes(serde, validate))]
pub fn derive_dto(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    validate::implementation(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

mod messaging;

#[proc_macro_attribute]
pub fn command(args: TokenStream, item: TokenStream) -> TokenStream {
    messaging::message("command", args.into(), item.into()).into()
}

#[proc_macro_attribute]
pub fn event(args: TokenStream, item: TokenStream) -> TokenStream {
    messaging::message("event", args.into(), item.into()).into()
}

#[proc_macro_attribute]
pub fn command_handler(args: TokenStream, item: TokenStream) -> TokenStream {
    let register = Some("CommandHandlerEntry");
    messaging::built_type(
        "command_handler",
        "CommandHandler",
        register,
        args.into(),
        item.into(),
    )
    .into()
}

#[proc_macro_attribute]
pub fn event_handler(args: TokenStream, item: TokenStream) -> TokenStream {
    let register = Some("EventHandlerEntry");
    messaging::built_type(
        "event_handler",
        "EventHandler",
        register,
        args.into(),
        item.into(),
    )
    .into()
}

#[proc_macro_attribute]
pub fn command_middleware(args: TokenStream, item: TokenStream) -> TokenStream {
    messaging::built_type(
        "command_middleware",
        "CommandMiddleware",
        None,
        args.into(),
        item.into(),
    )
    .into()
}
