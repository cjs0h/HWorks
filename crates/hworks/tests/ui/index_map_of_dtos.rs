use hworks::prelude::*;
use indexmap::IndexMap;

#[derive(PartialEq, Eq, Hash)]
#[dto]
pub struct Sku {
    #[validate(length(min = 1))]
    pub code: String,
}

#[request]
pub struct StockRequest {
    pub stock: IndexMap<Sku, u8>,
}

fn main() {}
