// The shop on its own, with the orders service faked. The tests need no environment.
use example_orders_contracts::{OrderAccepted, OrderPlaced, PlaceOrder};
use hworks::prelude::*;

use crate::features::confirmations::list::ListConfirmations;
use crate::features::orders::submit::{OrderRequest, SubmitOrder};

async fn start() -> TestApp {
    let app = crate::app("http://orders.test", "a-test-key-that-is-32-bytes-long!!")
        .database("sqlite::memory:");
    TestApp::new(app).await
}

#[tokio::test]
async fn answers_with_what_the_orders_service_answers() {
    let app = start().await;
    app.fake_handler::<PlaceOrder>(|order| match order.product.as_str() {
        "kettle" => Ok(OrderAccepted {
            order_id: 7,
            total_cents: 2500,
        }),
        _ => Err(ApiError::conflict("none left")),
    });
    let request = |product: &str, quantity| OrderRequest {
        product: product.into(),
        quantity,
    };

    let accepted = app.call::<SubmitOrder>(request("kettle", 1)).await;
    assert_eq!(accepted.status(), 201, "{}", accepted.text());
    assert_eq!(accepted.body().order_id, 7);

    let refused = app.call::<SubmitOrder>(request("anvil", 1)).await;
    assert_eq!(refused.status(), 409);
    assert_eq!(refused.problem().detail.as_deref(), Some("none left"));

    let invalid = app.call::<SubmitOrder>(request("kettle", 0)).await;
    assert_eq!(invalid.status(), 400);
    assert_eq!(app.sent::<PlaceOrder>().len(), 2);
}

#[tokio::test]
async fn an_event_that_comes_twice_is_one_confirmation() {
    let app = start().await;
    let event = || OrderPlaced {
        order_id: 1,
        product: "lamp".into(),
        quantity: 1,
        total_cents: 1800,
    };
    app.bus().publish(event()).await.unwrap();
    app.bus().publish(event()).await.unwrap();

    let list = app.call::<ListConfirmations>(()).await.body();
    assert_eq!(list.confirmations.len(), 1);
    assert_eq!(list.confirmations[0].deliveries, 2);
}
