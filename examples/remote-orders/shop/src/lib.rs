#![forbid(unsafe_code)]

mod entities;
pub mod features;

use example_orders_contracts::{OrderPlaced, PlaceOrder};
use hworks::Setting;
use hworks::prelude::*;

// The orders service is at `orders_url`, and shares `key` with this one.
pub fn app(orders_url: impl Into<Setting>, key: impl Into<Setting>) -> App {
    App::new()
        .database(Env("SHOP_DATABASE_URL").or("sqlite:shop.db?mode=rwc"))
        .sync_schema("example_shop::entities::*")
        .remote(
            Remote::new(orders_url, key)
                .command::<PlaceOrder>()
                .subscribe::<OrderPlaced>("shop"),
        )
        .openapi("Shop", "1.0.0")
}

#[cfg(test)]
mod tests;
