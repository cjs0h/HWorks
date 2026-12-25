use hworks::prelude::*;

#[derive(serde::Deserialize, hworks::schemars::JsonSchema)]
pub struct Plain {
    pub a: u32,
}

impl hworks::Validate for Plain {}

#[dto]
pub struct Paging {
    pub page: u32,
}

#[request]
pub struct Opaque {
    #[serde(flatten)]
    pub plain: Plain,
}

#[request]
pub struct Optional {
    #[serde(flatten)]
    pub paging: Option<Paging>,
}

fn main() {}
