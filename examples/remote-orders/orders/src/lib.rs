#![forbid(unsafe_code)]

mod catalogue;
mod entities;
pub mod features;

use example_orders_contracts::{OrderPlaced, PlaceOrder};
use hworks::prelude::*;
use hworks::{Phase, Setting};

pub fn app() -> App {
    App::new()
        .database(Env("ORDERS_DATABASE_URL").or("sqlite:orders.db?mode=rwc"))
        .sync_schema("example_orders::entities::*")
        .jwt(Jwt::hs256(Env("JWT_SECRET")))
        .remote_server(remote(Env("REMOTE_KEY")))
        .on_start(Phase::AfterServices, catalogue::seed)
        .openapi("Orders service", "1.0.0")
}

// What the shop may call and receive.
pub fn remote(key: impl Into<Setting>) -> RemoteServer {
    RemoteServer::new(key)
        .command::<PlaceOrder>()
        .event::<OrderPlaced>()
        .known_subscribers(["shop"])
}

#[cfg(test)]
mod tests;
