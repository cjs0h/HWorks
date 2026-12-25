#![forbid(unsafe_code)]

use hworks::axum::Router;
use hworks::axum::body::Body;
use hworks::http::{HeaderName, HeaderValue, Method, Request};
use hworks::prelude::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;
use tower_http::set_header::SetResponseHeaderLayer;

#[endpoint]
pub struct Ping;

impl Endpoint for Ping {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/ping").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

// A success, a method the path does not take and an unknown path.
const ANSWERS: [(Method, &str, u16); 3] = [
    (Method::GET, "/ping", 204),
    (Method::OPTIONS, "/ping", 405),
    (Method::GET, "/nowhere", 404),
];

fn app() -> App {
    App::new().layer(SetResponseHeaderLayer::overriding(
        HeaderName::from_static("x-layer"),
        HeaderValue::from_static("on"),
    ))
}

#[tokio::test]
async fn a_layer_wraps_every_answer_of_a_test_app() {
    let app = TestApp::new(app()).await;
    for (method, path, status) in ANSWERS {
        let res = app.request(method, path).send().await;
        assert_eq!(res.status(), status, "{path}");
        assert_eq!(res.header("x-layer"), Some("on"), "{status}");
    }
}

#[tokio::test]
async fn a_layer_wraps_every_answer_of_a_served_app() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(app().serve_listener(listener, std::future::pending()));
    for (method, path, status) in ANSWERS {
        let mut stream = TcpStream::connect(address).await.unwrap();
        let request = format!("{method} {path} HTTP/1.1\r\nhost: t\r\nconnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut got = String::new();
        stream.read_to_string(&mut got).await.unwrap();
        assert!(got.starts_with(&format!("HTTP/1.1 {status}")), "{got}");
        assert!(got.contains("\r\nx-layer: on\r\n"), "{got}");
    }
    server.abort();
}

#[tokio::test]
async fn a_layer_is_part_of_the_router_that_is_handed_out() {
    let router: Router = app().into_router().await.unwrap();
    for (method, path, status) in ANSWERS {
        let request = Request::builder().method(method).uri(path);
        let request = request.body(Body::empty()).unwrap();
        let res = router.clone().oneshot(request).await.unwrap();
        assert_eq!(res.status(), status, "{path}");
        assert_eq!(res.headers()["x-layer"], "on", "{status}");
    }
}
