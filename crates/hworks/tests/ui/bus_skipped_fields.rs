use hworks::prelude::*;

#[command]
pub struct Login {
    #[serde(skip)]
    pub password: String,
}

#[command]
pub struct Order {
    #[serde(default, skip_serializing)]
    pub total: u32,
}

#[event]
pub struct LoggedIn {
    #[serde(rename = "who", skip_deserializing)]
    pub user: String,
}

#[command(result = u32)]
pub struct Unnamed(#[serde(skip)] u32);

#[command]
pub struct Hidden {
    #[cfg_attr(all(), serde(skip))]
    pub password: String,
}

#[event]
pub struct Nested {
    #[cfg_attr(all(), allow(dead_code), cfg_attr(all(), serde(rename = "who")))]
    pub user: String,
}

#[event]
pub struct Allowed {
    #[cfg_attr(all(), allow(dead_code))]
    pub user: String,
}

fn main() {}
