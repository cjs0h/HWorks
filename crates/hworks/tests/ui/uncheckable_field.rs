use hworks::prelude::*;
use hworks::{schemars, serde};

// A type from another crate: serde and schemars know it, HWorks cannot check it.
#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(crate = "hworks::serde")]
#[schemars(crate = "hworks::schemars")]
pub struct Timestamp(String);

#[request]
pub struct ImportRequest {
    #[validate(nested)]
    pub at: Timestamp,
}

fn main() {}
