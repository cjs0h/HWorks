// What the shop and the orders service say to each other.
#![forbid(unsafe_code)]

use hworks::prelude::*;

#[command(result = OrderAccepted)]
pub struct PlaceOrder {
    pub product: String,
    pub quantity: u32,
}

#[dto]
#[derive(Debug)]
pub struct OrderAccepted {
    pub order_id: i32,
    pub total_cents: i64,
}

#[event]
pub struct OrderPlaced {
    pub order_id: i32,
    pub product: String,
    pub quantity: u32,
    pub total_cents: i64,
}
