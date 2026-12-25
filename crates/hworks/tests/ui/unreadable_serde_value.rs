use hworks::prelude::*;

#[dto]
#[serde(rename_all = concat!("camel", "Case"))]
pub struct Renamed {
    pub full_name: String,
}

#[dto]
#[serde(tag = 1)]
pub enum Tagged {
    One,
}

fn main() {}
