use hworks::prelude::*;

#[request]
#[serde(from = "u32")]
pub struct FromAnother {
    pub a: u32,
}

#[request]
#[serde(tag = "type")]
pub struct Tagged {
    pub a: u32,
}

#[request]
#[serde(remote = "Tagged")]
pub struct Remote {
    pub a: u32,
}

#[request]
#[serde(transparent)]
pub struct Transparent {
    pub a: u32,
}

#[request]
pub struct Borrowed {
    #[serde(borrow)]
    pub a: u32,
}

#[request]
pub struct SkippedClaim {
    #[claim("sub")]
    #[serde(skip)]
    pub user: String,
}

#[request]
pub struct SkippedHeader {
    #[header("x-user")]
    #[serde(skip_deserializing)]
    pub user: Option<String>,
}

fn main() {}
