// The orders service on its own. The tests need no environment.
use example_orders_contracts::{OrderPlaced, PlaceOrder};
use hworks::StatusCode;
use hworks::prelude::*;

use crate::features::orders::announce_order::AnnounceOrder;
use crate::features::orders::enter::{EnterOrder, StaffOrderRequest};
use crate::features::orders::list::{ListOrders, OrderLine};

async fn start() -> TestApp {
    let app = crate::app()
        .database("sqlite::memory:")
        .jwt(Jwt::hs256("a-test-secret-that-is-long-enough-for-hs256"))
        .remote_server(crate::remote("a-test-key-that-is-32-bytes-long!!"));
    TestApp::new(app).await
}

fn order(product: &str, quantity: u32) -> PlaceOrder {
    PlaceOrder {
        product: product.into(),
        quantity,
    }
}

async fn orders(app: &TestApp) -> Vec<OrderLine> {
    let staff = app.as_user(Principal::new("s1").role("staff"));
    staff.call::<ListOrders>(()).await.body().orders
}

#[tokio::test]
async fn an_order_is_stored_with_a_job_that_publishes_it() {
    let app = start().await;
    let accepted = app.bus().send(order("lamp", 2)).await.unwrap();
    assert_eq!(accepted.total_cents, 3600);
    assert_eq!(app.queued::<AnnounceOrder>().await.len(), 1);
    assert!(app.published::<OrderPlaced>().is_empty());
    assert!(!orders(&app).await[0].announced);

    app.run_jobs().await;

    let published = app.published::<OrderPlaced>();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].order_id, accepted.order_id);
    let stored = orders(&app).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(
        (stored[0].product.as_str(), stored[0].quantity),
        ("lamp", 2)
    );
    assert!(stored[0].announced);
}

#[tokio::test]
async fn a_refused_order_takes_no_stock_and_says_why() {
    let app = start().await;
    let unknown = app.bus().send(order("piano", 1)).await.unwrap_err();
    assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
    assert!(unknown.errors().get("product").is_some());

    let none = app.bus().send(order("lamp", 0)).await.unwrap_err();
    assert!(none.errors().get("quantity").is_some());

    let many = app.bus().send(order("lamp", 4)).await.unwrap_err();
    assert_eq!(many.status(), StatusCode::CONFLICT);
    assert_eq!(many.detail(), Some("only 3 of `lamp` left"));

    // All three are still there.
    app.bus().send(order("lamp", 3)).await.unwrap();
    assert_eq!(app.queued::<AnnounceOrder>().await.len(), 1);
}

#[tokio::test]
async fn an_order_whose_job_cannot_be_queued_is_not_kept() {
    let app = start().await;
    let db: Db = app.services().get().unwrap();
    db.execute_unprepared("DROP TABLE hworks_jobs")
        .await
        .unwrap();

    app.bus().send(order("lamp", 1)).await.unwrap_err();

    assert!(orders(&app).await.is_empty());
}

#[tokio::test]
async fn only_staff_enter_orders() {
    let app = start().await;
    let request = || StaffOrderRequest {
        product: "kettle".into(),
        quantity: 1,
    };
    assert_eq!(app.call::<EnterOrder>(request()).await.status(), 401);
    let customer = app.as_user(Principal::new("c1"));
    assert_eq!(customer.call::<EnterOrder>(request()).await.status(), 403);
    let staff = app.as_user(Principal::new("s1").role("staff"));
    assert_eq!(staff.call::<EnterOrder>(request()).await.status(), 201);
}
