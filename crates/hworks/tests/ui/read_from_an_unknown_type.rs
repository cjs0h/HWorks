use hworks::prelude::*;

#[derive(hworks::serde::Deserialize, hworks::schemars::JsonSchema)]
#[serde(crate = "hworks::serde")]
#[schemars(crate = "hworks::schemars")]
pub struct Plain(String);

#[dto]
#[serde(from = "Plain")]
pub struct Name {
    pub text: String,
}

impl From<Plain> for Name {
    fn from(plain: Plain) -> Self {
        Name { text: plain.0 }
    }
}

fn main() {}
