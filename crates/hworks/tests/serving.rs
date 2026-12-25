#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hworks::axum::Router;
use hworks::axum::body::{Body, to_bytes};
use hworks::axum::middleware::map_request;
use hworks::axum::routing::get;
use hworks::http::{HeaderName, HeaderValue, Method, Request};
use hworks::prelude::*;
use hworks::{BeforeAuth, BeforeRequest, Tasks};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use tower::ServiceExt;
use tower_http::set_header::SetResponseHeaderLayer;

#[derive(Clone, Default)]
pub struct Gate {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    finished: Arc<AtomicBool>,
    dropped: Arc<Notify>,
}

#[endpoint]
pub struct Hello;

impl Endpoint for Hello {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/hello").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok("hello".into())
    }
}

#[endpoint]
pub struct Slow {
    gate: Gate,
}

impl Endpoint for Slow {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/slow").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        self.gate.entered.notify_one();
        self.gate.release.notified().await;
        Ok("finished".into())
    }
}

#[endpoint]
pub struct Later {
    gate: Gate,
    tasks: Tasks,
}

impl Endpoint for Later {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/later").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        let gate = self.gate.clone();
        self.tasks.spawn(async move {
            gate.release.notified().await;
            gate.finished.store(true, Ordering::SeqCst);
        });
        Ok(NoContent)
    }
}

struct Server {
    address: SocketAddr,
    stop: oneshot::Sender<()>,
    task: JoinHandle<Result<(), hworks::StartupError>>,
}

async fn serve(app: App) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(app.serve_listener(listener, async move {
        let _ = stopped.await;
    }));
    Server {
        address,
        stop,
        task,
    }
}

async fn send(address: SocketAddr, method: &str, path: &str) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(address).await?;
    let request = format!(
        "{method} {path} HTTP/1.1\r\nhost: test\r\nconnection: close\r\ncontent-length: 0\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    Ok(response)
}

fn app(gate: &Gate) -> App {
    App::new().service(gate.clone())
}

#[tokio::test]
async fn the_router_merges_into_an_axum_application_with_layers() {
    let api = app(&Gate::default())
        .route_prefix("/api")
        .into_router()
        .await
        .unwrap();
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(api)
        .fallback(|| async { "the outer fallback" })
        .layer(SetResponseHeaderLayer::overriding(
            HeaderName::from_static("x-layered"),
            HeaderValue::from_static("yes"),
        ));

    for (path, expected) in [
        ("/health", "ok"),
        ("/api/hello", "\"hello\""),
        ("/elsewhere", "the outer fallback"),
    ] {
        let request = Request::builder().uri(path).body(Body::empty()).unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.headers()["x-layered"], "yes", "{path}");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body, expected, "{path}");
    }
}

struct RecordClient(Arc<std::sync::Mutex<Option<SocketAddr>>>);

impl BeforeAuth for RecordClient {
    async fn check(&self, request: BeforeRequest<'_>) -> Result<()> {
        *self.0.lock().unwrap() = request.client;
        Ok(())
    }
}

#[tokio::test]
async fn serving_gives_the_client_address_and_problem_fallbacks() {
    let client = Arc::new(std::sync::Mutex::new(None));
    let server = serve(app(&Gate::default()).before_auth(RecordClient(client.clone()))).await;

    let response = send(server.address, "GET", "/hello").await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("\"hello\""), "{response}");
    assert!(client.lock().unwrap().is_some_and(|a| a.ip().is_loopback()));

    let response = send(server.address, "GET", "/missing").await.unwrap();
    assert!(response.starts_with("HTTP/1.1 404"), "{response}");
    assert!(response.contains("application/problem+json"), "{response}");
    let response = send(server.address, "PUT", "/hello").await.unwrap();
    assert!(response.starts_with("HTTP/1.1 405"), "{response}");

    server.stop.send(()).unwrap();
    server.task.await.unwrap().unwrap();
    assert!(send(server.address, "GET", "/hello").await.is_err());
}

#[tokio::test]
async fn shutdown_lets_running_requests_and_work_finish() {
    let gate = Gate::default();
    let stopping = Arc::new(AtomicBool::new(false));
    let seen = stopping.clone();
    let app = app(&gate).background(|s| async move {
        s.tasks().stopping().await;
        seen.store(true, Ordering::SeqCst);
    });
    let server = serve(app).await;

    let address = server.address;
    let request = tokio::spawn(async move { send(address, "GET", "/slow").await });
    gate.entered.notified().await;
    server.stop.send(()).unwrap();

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!server.task.is_finished(), "a request is still running");
    assert!(
        stopping.load(Ordering::SeqCst),
        "background work was told to stop"
    );
    gate.release.notify_one();

    let response = request.await.unwrap().unwrap();
    assert!(response.ends_with("\"finished\""), "{response}");
    server.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn spawned_work_outlives_its_request_and_shutdown_waits_for_it() {
    let gate = Gate::default();
    let server = serve(app(&gate)).await;
    let response = send(server.address, "POST", "/later").await.unwrap();
    assert!(response.starts_with("HTTP/1.1 204"), "{response}");

    server.stop.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!server.task.is_finished());
    gate.release.notify_one();
    server.task.await.unwrap().unwrap();
    assert!(gate.finished.load(Ordering::SeqCst));
}

#[tokio::test]
async fn the_grace_period_bounds_shutdown() {
    let gate = Gate::default();
    let server = serve(app(&gate).shutdown_grace(Duration::from_millis(200))).await;
    send(server.address, "POST", "/later").await.unwrap();
    let address = server.address;
    let request = tokio::spawn(async move { send(address, "GET", "/slow").await });
    gate.entered.notified().await;

    let started = Instant::now();
    server.stop.send(()).unwrap();
    server.task.await.unwrap().unwrap();
    assert!(started.elapsed() >= Duration::from_millis(200));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(!gate.finished.load(Ordering::SeqCst));
    let response = request.await.unwrap().unwrap();
    assert!(response.starts_with("HTTP/1.1 503"), "{response}");
}

#[tokio::test]
async fn a_request_is_cut_off_whenever_it_reaches_its_handler() {
    let gate = Gate::default();
    let server = serve(app(&gate).shutdown_grace(Duration::from_millis(200))).await;

    let mut late = TcpStream::connect(server.address).await.unwrap();
    late.write_all(b"GET /slow HTTP/1.1\r\n").await.unwrap();
    // Not the first request of its connection.
    let mut second = TcpStream::connect(server.address).await.unwrap();
    let hello = b"GET /hello HTTP/1.1\r\nhost: test\r\n\r\n";
    second.write_all(hello).await.unwrap();
    let mut answer = Vec::new();
    while !answer.ends_with(b"\"hello\"") {
        assert!(second.read_buf(&mut answer).await.unwrap() > 0);
    }
    let slow = b"GET /slow HTTP/1.1\r\nhost: test\r\n\r\n";
    second.write_all(slow).await.unwrap();
    gate.entered.notified().await;
    server.stop.send(()).unwrap();

    let mut answer = String::new();
    second.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");

    // The rest of this one comes after the grace period has run out.
    late.write_all(b"host: test\r\n\r\n").await.unwrap();
    let mut answer = String::new();
    late.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");
    assert!(answer.contains("the server is shutting down"), "{answer}");
    let entered = tokio::time::timeout(Duration::ZERO, gate.entered.notified()).await;
    assert!(entered.is_err(), "the late request was run");
    server.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_request_that_a_layer_stripped_of_its_extensions_is_cut_off() {
    let entered = Arc::new(Notify::new());
    let reached = entered.clone();
    let hang = move || async move {
        reached.notify_one();
        std::future::pending::<()>().await;
    };
    let app = app(&Gate::default())
        .shutdown_grace(Duration::from_millis(200))
        .route(Method::GET, "/hang", move |_| get(hang.clone()))
        .layer(map_request(|mut request: Request<Body>| async {
            request.extensions_mut().clear();
            request
        }));
    let server = serve(app).await;
    let address = server.address;
    let request = tokio::spawn(async move { send(address, "GET", "/hang").await });
    entered.notified().await;
    server.stop.send(()).unwrap();
    let response = request.await.unwrap().unwrap();
    assert!(response.starts_with("HTTP/1.1 503"), "{response}");
    server.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn an_address_that_cannot_be_bound_is_a_startup_error() {
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let error = app(&Gate::default())
        .serve(taken.local_addr().unwrap())
        .await
        .unwrap_err();
    assert!(
        error.problems()[0].starts_with("cannot listen: "),
        "{error}"
    );
}

#[tokio::test]
async fn ctrl_c_is_not_needed_to_build_the_router() {
    let router = app(&Gate::default()).into_router().await.unwrap();
    let request = Request::builder()
        .method(Method::GET)
        .uri("/nowhere")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), 404);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(
        body.is_empty(),
        "the router leaves fallbacks to the application"
    );
}

struct OnDrop(Arc<Notify>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[endpoint]
pub struct Endless {
    gate: Gate,
}

impl Endpoint for Endless {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/endless").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        let _dropped = OnDrop(self.gate.dropped.clone());
        self.gate.entered.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_client_that_leaves_drops_its_handler() {
    let gate = Gate::default();
    let server = serve(app(&gate)).await;
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    let request = b"GET /endless HTTP/1.1\r\nhost: test\r\n\r\n";
    stream.write_all(request).await.unwrap();
    gate.entered.notified().await;

    drop(stream);
    tokio::time::timeout(Duration::from_secs(5), gate.dropped.notified())
        .await
        .expect("handle is still running");
    server.stop.send(()).unwrap();
    server.task.await.unwrap().unwrap();
}
