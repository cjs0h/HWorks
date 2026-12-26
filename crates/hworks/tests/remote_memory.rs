#![cfg(feature = "remote")]
#![forbid(unsafe_code)]

// What a call between two applications costs in memory beyond its body. One test, so that nothing
// else allocates meanwhile.

use hworks::axum::Router;
use hworks::axum::body::{Body, Bytes};
use hworks::axum::extract::Request;
use hworks::axum::routing::any;
use hworks::prelude::*;
use hworks::{Remote, RemoteServer};
use peak_alloc::PeakAlloc;
use tokio::net::TcpListener;
use tower::ServiceExt;

#[global_allocator]
static ALLOCATED: PeakAlloc = PeakAlloc;

const MB: usize = 1024 * 1024;
const KEY: &str = "0123456789abcdef-0123456789abcdef";

// 384 bytes each, however little of it is sent.
macro_rules! wide {
    ($($field:ident)*) => {
        #[dto]
        pub struct Wide {
            $(pub $field: Option<String>,)*
        }
    };
}

wide!(a0 a1 a2 a3 a4 a5 a6 a7 a8 a9 b0 b1 b2 b3 b4 b5);

#[dto]
pub struct Placed {
    pub number: u32,
}

#[command(result = Placed)]
pub struct Order {
    pub sku: String,
    pub wide: Option<Vec<Wide>>,
}

#[command_handler]
pub struct OrderHandler;

impl CommandHandler for OrderHandler {
    type Command = Order;

    async fn handle(&self, _: Order) -> Result<Placed> {
        Ok(Placed { number: 1 })
    }
}

#[command(stream = Placed)]
pub struct Lines {
    pub sku: String,
}

#[command_handler]
pub struct LinesHandler;

impl StreamHandler for LinesHandler {
    type Command = Lines;

    async fn handle(&self, _: Lines, out: Sender<Placed>) -> Result<()> {
        out.send(Placed { number: 1 }).await
    }
}

// What another application answers: far more than its type has.
#[command(result = Placed)]
pub struct Elsewhere;

// An object of this size that starts with `head` and goes on with a list of `item`.
fn object(head: &str, item: &str, size: usize) -> Bytes {
    let count = (size - head.len() - 4) / (item.len() + 1);
    let items = vec![item; count].join(",");
    format!("{{{head}[{items}]}}").into()
}

// The status of the answer to this call, and how much memory it took at most.
async fn post(router: &Router, route: &str, body: &Bytes) -> (u16, usize) {
    let request = Request::post(format!("/_hworks/remote/{route}"))
        .header("authorization", format!("Bearer {KEY}"))
        .header("content-type", "application/json")
        .body(Body::from(body.clone()))
        .unwrap();
    let before = ALLOCATED.current_usage();
    ALLOCATED.reset_peak_usage();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let answer = hworks::axum::body::to_bytes(response.into_body(), MB).await;
    assert!(!answer.unwrap().is_empty());
    (status, ALLOCATED.peak_usage() - before)
}

#[tokio::test]
async fn a_call_takes_little_more_memory_than_what_was_sent() {
    let server = RemoteServer::new(KEY).command::<Order>().command::<Lines>();
    let app = App::new()
        .without_discovery()
        .command_handler::<OrderHandler>()
        .command_handler::<LinesHandler>()
        .remote_server(server);
    let router = app.into_router().await.unwrap();

    // What a command does not have is not built.
    let body = object(r#""sku":"a","more":"#, r#"{"":0}"#, 2 * MB);
    assert!(body.len() > 2 * MB - 100);
    for route in ["commands/Order", "queued/Order", "streams/Lines"] {
        let (status, peak) = post(&router, route, &body).await;
        assert_eq!(status, 200, "{route}");
        assert!(peak < 3 * MB, "{route}: {peak}");
    }
    // What it has may be built, up to 8 times what a body may be.
    let body = object(r#""sku":"a","wide":"#, "{}", 40 * 1024);
    let (status, _) = post(&router, "commands/Order", &body).await;
    assert_eq!(status, 200);
    let body = object(r#""sku":"a","wide":"#, "{}", 2 * MB);
    let (status, peak) = post(&router, "commands/Order", &body).await;
    assert_eq!(status, 413);
    assert!(peak < 20 * MB, "{peak}");
    // The routes for events are read the same way.
    let body = object(
        r#""subscriber":"a","max":1,"wait_ms":0,"events":"#,
        "\"\"",
        2 * MB,
    );
    let (status, peak) = post(&router, "events/claim", &body).await;
    assert_eq!(status, 413);
    assert!(peak < 20 * MB, "{peak}");

    // And what the other application answers.
    let answer = object(r#""number":7,"more":"#, r#"{"":0}"#, 2 * MB);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let elsewhere = any(async move || ([("hworks-remote", "1")], answer));
    let serving = hworks::axum::serve(listener, Router::new().fallback(elsewhere));
    let serving = tokio::spawn(async move { serving.await });
    let remote = Remote::new(format!("http://{address}"), KEY).command::<Elsewhere>();
    let app = TestApp::new(App::new().without_discovery().remote(remote)).await;
    let bus = app.bus();
    let before = ALLOCATED.current_usage();
    ALLOCATED.reset_peak_usage();
    assert_eq!(bus.send(Elsewhere).await.unwrap().number, 7);
    let peak = ALLOCATED.peak_usage() - before;
    assert!(peak < 8 * MB, "{peak}");
    serving.abort();
}
