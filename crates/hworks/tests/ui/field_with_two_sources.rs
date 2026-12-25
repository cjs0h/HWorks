use hworks::prelude::*;

#[request]
pub struct Both {
    #[header("x-user")]
    #[claim("sub")]
    pub user: String,
}

#[request]
pub struct BadHeader {
    #[header("not a header")]
    pub user: String,
}

#[request]
pub struct WholeType {
    #[serde(flatten)]
    #[header("x-rest")]
    pub rest: std::collections::HashMap<String, String>,
}

#[request]
#[serde(try_from = "String")]
pub struct Converted {
    #[claim("sub")]
    pub user: String,
}

impl TryFrom<String> for Converted {
    type Error = String;

    fn try_from(user: String) -> std::result::Result<Self, String> {
        Ok(Self { user })
    }
}

#[request]
pub struct SameName {
    pub name: String,
    #[serde(rename = "name")]
    pub other: Option<String>,
}

fn main() {}
