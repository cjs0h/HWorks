use hworks::prelude::*;

#[request]
#[derive(serde::Deserialize)]
pub struct Signed {
    #[claim("sub")]
    pub user: String,
}

#[request]
#[derive(hworks::schemars::JsonSchema)]
pub struct Described {
    #[header("x-user")]
    pub user: Option<String>,
}

fn main() {}
