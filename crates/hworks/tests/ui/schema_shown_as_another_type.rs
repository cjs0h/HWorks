use hworks::prelude::*;
use hworks::serde::{Deserialize, Serialize};

#[dto]
pub struct Card {
    #[validate(length(min = 1))]
    pub number: String,
}

// The schema shows a dto, and what is read holds one.
#[derive(Serialize, Deserialize)]
#[serde(crate = "hworks::serde")]
pub struct Opaque(Card);

#[request]
pub struct ShownRequest {
    #[schemars(with = "Card")]
    pub opaque: Opaque,
}

fn main() {}
