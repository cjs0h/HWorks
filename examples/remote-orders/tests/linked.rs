// Both services in this process, linked without a socket (design 7.13).
#![forbid(unsafe_code)]

use example_orders::features::orders::announce_order::AnnounceOrder;
use example_orders::features::orders::list::ListOrders;
use example_orders_contracts::PlaceOrder;
use example_shop::features::confirmations::list::ListConfirmations;
use example_shop::features::orders::submit::{OrderRequest, SubmitOrder};
use hworks::prelude::*;

const KEY: &str = "a-test-key-that-is-32-bytes-long!!";

// Each is limited to its own crate, as both are linked into this program.
async fn orders() -> TestApp {
    let app = example_orders::app()
        .discover_in(["example-orders"])
        .database("sqlite::memory:")
        .jwt(Jwt::hs256("a-test-secret-that-is-long-enough-for-hs256"))
        .remote_server(example_orders::remote(KEY));
    TestApp::new(app).await
}

async fn shop(orders_url: &str) -> TestApp {
    let app = example_shop::app(orders_url, KEY)
        .discover_in(["example-shop"])
        .database("sqlite::memory:");
    TestApp::new(app).await
}

async fn linked() -> (TestApp, TestApp) {
    let orders = orders().await;
    let shop = shop("http://orders.test").await;
    shop.link(&orders).await;
    (shop, orders)
}

fn order(product: &str, quantity: u32) -> OrderRequest {
    OrderRequest {
        product: product.into(),
        quantity,
    }
}

fn staff() -> Principal {
    Principal::new("s1").role("staff")
}

#[tokio::test]
async fn an_order_runs_in_the_orders_service_and_its_result_comes_back() {
    let (shop, orders) = linked().await;

    let res = shop.call::<SubmitOrder>(order("kettle", 2)).await;

    assert_eq!(res.status(), 201, "{}", res.text());
    let accepted = res.body();
    assert_eq!(accepted.total_cents, 5000);
    let stored = orders.as_user(staff()).call::<ListOrders>(()).await.body();
    assert_eq!(stored.orders[0].order_id, accepted.order_id);
}

#[tokio::test]
async fn a_refusal_of_the_orders_service_comes_back_as_it_was() {
    let (shop, orders) = linked().await;

    let unknown = shop.call::<SubmitOrder>(order("piano", 1)).await;
    assert_eq!(unknown.status(), 400);
    assert_eq!(unknown.problem().errors["product"], ["is not sold here"]);

    let sold_out = shop.call::<SubmitOrder>(order("anvil", 1)).await;
    assert_eq!(sold_out.status(), 409);
    let detail = sold_out.problem().detail;
    assert_eq!(detail.as_deref(), Some("only 0 of `anvil` left"));

    assert!(orders.queued::<AnnounceOrder>().await.is_empty());
}

#[tokio::test]
async fn the_shop_records_the_event_of_the_orders_service() {
    let (shop, orders) = linked().await;
    let accepted = shop.call::<SubmitOrder>(order("lamp", 1)).await.body();

    orders.run_jobs().await;
    shop.receive_remote_events().await;

    let list = shop.call::<ListConfirmations>(()).await.body();
    assert_eq!(list.confirmations.len(), 1);
    assert_eq!(list.confirmations[0].order_id, accepted.order_id);
    assert_eq!(list.confirmations[0].product, "lamp");
}

// An address on which nothing listens.
fn nobody() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

#[tokio::test]
async fn an_orders_service_that_cannot_be_reached_is_a_503() {
    let shop = shop(&nobody()).await;

    let res = shop.call::<SubmitOrder>(order("kettle", 1)).await;

    assert_eq!(res.status(), 503);
    let detail = res.problem().detail.unwrap();
    assert!(detail.ends_with("nothing was ordered"), "{detail}");
    assert!(!res.text().contains("127.0.0.1"), "{}", res.text());
}

#[tokio::test]
async fn a_shop_can_tell_an_unreachable_service_from_a_failed_command() {
    let unreachable = shop(&nobody()).await;
    let failing = shop("http://orders.test").await;
    failing.fake_handler::<PlaceOrder>(|_| Err(ApiError::internal("broken")));
    let send = async |shop: &TestApp| {
        let command = PlaceOrder {
            product: "kettle".into(),
            quantity: 1,
        };
        remote_failure(&shop.bus().send(command).await.unwrap_err())
    };

    assert_eq!(send(&unreachable).await, Some(RemoteFailure::NotSent));
    assert_eq!(send(&failing).await, None);
}

#[test]
fn a_forgotten_discover_in_is_named() {
    let assembled = example_shop::app("http://orders.test", KEY).assemble();

    let problems = assembled.problems().join("\n");

    assert!(problems.contains("discover_in"), "{problems}");
}

#[tokio::test]
async fn a_weak_key_is_reported_plainly() {
    let weak = Env("HWORKS_EXAMPLE_UNSET").or("short");
    let app = example_orders::app()
        .discover_in(["example-orders"])
        .database("sqlite::memory:")
        .jwt(Jwt::hs256("a-test-secret-that-is-long-enough-for-hs256"))
        .remote_server(example_orders::remote(weak));

    let error = app.into_router().await.unwrap_err().to_string();

    assert!(!error.contains("hworks::"), "{error}");
}
