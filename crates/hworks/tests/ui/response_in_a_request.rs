use hworks::prelude::*;

#[response]
pub struct Receipt {
    pub reference: String,
}

#[request]
pub struct RefundRequest {
    pub receipt: Receipt,
}

fn main() {}
