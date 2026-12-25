use hworks::prelude::*;
use hworks::serde::{Deserialize, Serialize};
use hworks::schemars::JsonSchema;

#[dto]
pub struct Inner {
    #[validate(length(min = 1))]
    pub name: String,
}

// Rules and a dto, and nothing that would run either.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(crate = "hworks::serde")]
#[schemars(crate = "hworks::schemars")]
pub struct Wrapper {
    #[validate(length(min = 1))]
    pub title: String,
    #[serde(flatten)]
    pub inner: Inner,
}

#[request]
pub struct WrappedRequest {
    pub wrapper: Wrapper,
}

fn main() {}
