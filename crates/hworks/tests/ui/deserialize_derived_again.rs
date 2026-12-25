// What a body costs is counted by the `Deserialize` that `#[dto]` writes, so no other may be.
use hworks::prelude::*;
use serde::Deserialize;

#[dto]
#[derive(Deserialize)]
pub struct Below {
    pub name: String,
}

#[derive(Deserialize)]
#[dto]
pub struct Above {
    pub name: String,
}

#[request]
#[derive(Deserialize)]
pub struct Sent {
    pub name: String,
}

fn main() {}
