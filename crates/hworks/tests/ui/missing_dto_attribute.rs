use hworks::prelude::*;
use hworks::serde::{Deserialize, Deserializer, de::Error};

pub struct Address {
    pub city: String,
}

// Without this, rustc lists every type serde can read, under names that change with the features
// that are on. With it, rustc names this one, which is close to the type it asked about.
impl<'de> Deserialize<'de> for &'static Address {
    fn deserialize<D: Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Err(D::Error::custom("never read"))
    }
}

#[request]
pub struct CreateUserRequest {
    #[serde(default)]
    pub addresses: Option<Vec<Address>>,
}

fn main() {}
