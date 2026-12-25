use hworks::prelude::*;

#[request]
pub struct Field {
    #[cfg_attr(all(), serde(skip))]
    pub skipped: u32,
}

#[dto]
pub enum Variant {
    #[cfg_attr(any(), serde(rename = "b"))]
    A,
}

#[dto]
pub enum VariantField {
    A {
        #[cfg_attr(all(), doc = "kept", serde(default))]
        held: u32,
    },
}

#[response]
pub struct Nested {
    #[cfg_attr(all(), cfg_attr(all(), serde(skip_serializing)))]
    pub held: u32,
}

#[request]
pub struct Claimed {
    #[cfg_attr(all(), claim("sub"))]
    pub caller: Option<String>,
}

// Anything else may be conditional, and so may what is said of the type itself.
#[dto]
#[cfg_attr(all(), derive(Clone), serde(rename_all = "camelCase"))]
pub struct Fine {
    #[cfg_attr(all(), doc = "serde")]
    pub held: u32,
}

fn main() {}
