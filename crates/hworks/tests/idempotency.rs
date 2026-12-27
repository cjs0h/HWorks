#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::future::join_all;
use hworks::axum::Router;
use hworks::axum::body::{Body, Bytes};
use hworks::axum::response::Response;
use hworks::http::{HeaderMap, HeaderName, HeaderValue, Method, Request};
use hworks::prelude::*;
use hworks::serde::{Deserialize, Deserializer};
use hworks::serde_json::{Value, json};
use hworks::{
    Around, Call, EndpointMeta, FieldKind, Finisher, Next, Reply, RequestHead, Respond,
    ResponseDoc, SpecialField, StatusCode, Tasks, TestResponse, ValidationError,
};
use hyper::body::{Frame, SizeHint};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use tower::ServiceExt;

#[derive(Clone, Default)]
pub struct Probe {
    runs: Arc<AtomicU32>,
    pre: Arc<AtomicU32>,
    post: Arc<AtomicU32>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    finished: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
}

impl Probe {
    fn run(&self) -> u32 {
        self.runs.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn runs(&self) -> u32 {
        self.runs.load(Ordering::SeqCst)
    }

    async fn gate(&self) {
        self.entered.notify_one();
        self.release.notified().await;
        self.finished.store(true, Ordering::SeqCst);
    }
}

#[request]
pub struct PayRequest {
    #[validate(range(min = 1))]
    pub amount: u32,
    #[serde(default)]
    pub wait: bool,
}

#[response]
pub struct Receipt {
    pub number: u32,
    pub amount: u32,
    pub note: String,
}

#[processor]
pub struct Gatekeeper {
    probe: Probe,
}

impl PreProcessor<Pay> for Gatekeeper {
    async fn run(&self, ctx: &mut PreContext<'_, Pay>) -> Result<()> {
        self.probe.pre.fetch_add(1, Ordering::SeqCst);
        if ctx.header("x-slow").is_some() {
            self.probe.gate().await;
        }
        match ctx.header("x-refuse") {
            Some(_) => Err(ApiError::forbidden()),
            None => Ok(()),
        }
    }
}

#[processor]
pub struct Stamp {
    probe: Probe,
}

impl PostProcessor<Pay> for Stamp {
    async fn run(&self, ctx: &mut PostContext<'_, Pay>) -> Result<()> {
        self.probe.post.fetch_add(1, Ordering::SeqCst);
        match &mut ctx.result {
            Ok(created) if created.body.amount == 13 => Err(ApiError::conflict("unlucky")),
            Ok(created) => {
                created.body.note = "checked".into();
                Ok(())
            }
            Err(_) => Ok(()),
        }
    }
}

#[endpoint]
pub struct Pay {
    probe: Probe,
}

impl Endpoint for Pay {
    type Request = PayRequest;
    type Response = Created<Receipt>;

    fn configure(c: &mut Config<Self>) {
        c.post("/pay")
            .idempotent()
            .idempotent()
            .pre_processor::<Gatekeeper>()
            .post_processor::<Stamp>();
    }

    async fn handle(&self, req: PayRequest) -> Result<Created<Receipt>> {
        let number = self.probe.run();
        if req.wait {
            self.probe.gate().await;
        }
        Ok(Created::at(
            format!("/receipts/{number}"),
            Receipt {
                number,
                amount: req.amount,
                note: String::new(),
            },
        ))
    }
}

#[request]
pub struct OrderRequest {
    pub id: u32,
    #[query]
    pub mode: Option<String>,
}

#[endpoint]
pub struct Order {
    probe: Probe,
}

impl Endpoint for Order {
    type Request = OrderRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/orders/{id}").idempotent();
    }

    async fn handle(&self, req: OrderRequest) -> Result<String> {
        Ok(format!("{} {:?} {}", req.id, req.mode, self.probe.run()))
    }
}

#[endpoint]
pub struct Open {
    probe: Probe,
}

impl Endpoint for Open {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/open").allow_anonymous().idempotent();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(self.probe.run().to_string())
    }
}

#[endpoint]
pub struct Refund {
    probe: Probe,
}

impl Endpoint for Refund {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/refund").roles(["clerk"]).idempotent();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(self.probe.run().to_string())
    }
}

#[endpoint]
pub struct Brief {
    probe: Probe,
}

impl Endpoint for Brief {
    type Request = PayRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/brief")
            .allow_anonymous()
            .idempotent_for(Duration::from_secs(60));
    }

    async fn handle(&self, req: PayRequest) -> Result<String> {
        let number = self.probe.run();
        if req.wait {
            self.probe.gate().await;
        }
        Ok(number.to_string())
    }
}

#[request]
pub struct FailRequest {
    pub how: String,
}

#[endpoint]
pub struct Fail {
    probe: Probe,
}

impl Endpoint for Fail {
    type Request = FailRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/fail").allow_anonymous().idempotent();
    }

    async fn handle(&self, req: FailRequest) -> Result<NoContent> {
        let number = self.probe.run();
        match req.how.as_str() {
            "panic" => panic!("the handler broke"),
            "internal" => Err(ApiError::internal("the ledger is gone")),
            _ => Err(ApiError::not_found().with_header(
                HeaderName::from_static("x-attempt"),
                HeaderValue::from(number),
            )),
        }
    }
}

static BOUND: AtomicU32 = AtomicU32::new(0);
static VALIDATED: AtomicU32 = AtomicU32::new(0);

fn counted<'de, D: Deserializer<'de>>(value: D) -> Result<u32, D::Error> {
    BOUND.fetch_add(1, Ordering::SeqCst);
    u32::deserialize(value)
}

fn checked(_: u32) -> Result<(), ValidationError> {
    VALIDATED.fetch_add(1, Ordering::SeqCst);
    Ok(())
}

#[request]
pub struct CountedRequest {
    #[serde(deserialize_with = "counted")]
    #[validate(custom(function = checked))]
    pub value: u32,
}

#[endpoint]
pub struct Counted;

impl Endpoint for Counted {
    type Request = CountedRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/counted").allow_anonymous().idempotent();
    }

    async fn handle(&self, _: CountedRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[request]
pub struct BigRequest {
    #[query]
    pub size: usize,
}

#[endpoint]
pub struct Big {
    probe: Probe,
}

impl Endpoint for Big {
    type Request = BigRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/big").allow_anonymous().idempotent();
    }

    async fn handle(&self, req: BigRequest) -> Result<String> {
        self.probe.run();
        Ok("a".repeat(req.size))
    }
}

#[endpoint]
pub struct Endless {
    probe: Probe,
}

impl Endpoint for Endless {
    type Request = ();
    type Response = Raw;

    fn configure(c: &mut Config<Self>) {
        c.post("/endless").allow_anonymous().idempotent();
    }

    async fn handle(&self, _: ()) -> Result<Raw> {
        self.probe.run();
        let flag = Flag(self.probe.dropped.clone());
        let ticks = futures_util::stream::unfold(flag, |flag| async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Some((Ok::<_, std::io::Error>(vec![b't'; 64 * 1024]), flag))
        });
        Ok(Raw(Response::new(Body::from_stream(ticks))))
    }
}

struct Flag(Arc<AtomicBool>);

impl Drop for Flag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

// Says it holds less than it does.
struct Understates(Option<Bytes>);

impl hyper::body::Body for Understates {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        Poll::Ready(self.get_mut().0.take().map(|data| Ok(Frame::data(data))))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(5)
    }
}

#[request]
pub struct StreamedRequest {
    #[query]
    pub how: String,
}

// Answers with a body whose length is not known from the start.
#[endpoint]
pub struct Streamed {
    probe: Probe,
}

impl Endpoint for Streamed {
    type Request = StreamedRequest;
    type Response = Raw;

    fn configure(c: &mut Config<Self>) {
        c.post("/streamed").allow_anonymous().idempotent();
    }

    async fn handle(&self, req: StreamedRequest) -> Result<Raw> {
        self.probe.run();
        type Chunk = std::io::Result<Vec<u8>>;
        let chunk = |size: usize| -> Chunk { Ok(vec![b'x'; size]) };
        let parts = |parts: Vec<Chunk>| futures_util::stream::iter(parts);
        let one = || parts(vec![chunk(1)]);
        let mib = || parts((0..16).map(|_| chunk(64 * 1024)).collect());
        // A chunk every 29 seconds, so never long without progress.
        let paced = |parts: futures_util::stream::BoxStream<'static, Chunk>| {
            Body::from_stream(parts.then(|part| async {
                tokio::time::sleep(Duration::from_secs(29)).await;
                part
            }))
        };
        // What is kept of an answer with no headers: 1 MiB less its status, the length of its
        // headers, and the tag and the nonce that seal it.
        let exactly = |more: usize| Body::from(vec![b'x'; 1024 * 1024 - 34 + more]);
        // With what seals it, still within the 1 MiB kept.
        let nearly = || {
            let mut chunks: Vec<_> = (0..15).map(|_| chunk(64 * 1024)).collect();
            chunks.push(chunk(64 * 1024 - 100));
            parts(chunks)
        };
        let body = match req.how.as_str() {
            "finite" => Body::from_stream(parts(vec![chunk(1), chunk(0), chunk(2)])),
            // Longer than a stall in all, never long without progress.
            "slow" => Body::from_stream(one().chain(parts(vec![chunk(1), chunk(1)])).then(
                |part| async {
                    tokio::time::sleep(Duration::from_secs(20)).await;
                    part
                },
            )),
            "full" => Body::from_stream(nearly()),
            "over" => Body::from_stream(mib().chain(one())),
            "error" => Body::from_stream(parts(vec![chunk(1), Err(std::io::Error::other("cut"))])),
            "panic" => Body::from_stream(one().chain(futures_util::stream::once(async {
                panic!("the body broke")
            }))),
            "stall" => Body::from_stream(one().chain(futures_util::stream::pending())),
            "long" => paced(parts((0..10).map(|_| chunk(1)).collect()).boxed()),
            "drip" => paced(futures_util::stream::repeat_with(move || chunk(1)).boxed()),
            "fits" => exactly(0),
            "past" => exactly(1),
            "nothing" => Body::from_stream(futures_util::stream::repeat_with(move || chunk(0))),
            _ => Body::new(Understates(Some(vec![b'x'; 2_000_000].into()))),
        };
        Ok(Raw(Response::new(body)))
    }
}

const ONE_MESSAGE_ONLY: [&str; 9] = [
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "set-cookie",
];

// Passes on a response that was made elsewhere, headers and all.
#[endpoint]
pub struct Proxy {
    probe: Probe,
}

impl Endpoint for Proxy {
    type Request = ();
    type Response = Raw;

    fn configure(c: &mut Config<Self>) {
        c.post("/proxy").allow_anonymous().idempotent();
    }

    async fn handle(&self, _: ()) -> Result<Raw> {
        self.probe.run();
        let mut response = Response::new(Body::from("hello"));
        let headers = response.headers_mut();
        for name in ONE_MESSAGE_ONLY {
            headers.insert(name, HeaderValue::from_static("x"));
        }
        for (name, value) in [
            ("connection", "close, X-Hop"),
            ("x-hop", "1"),
            ("content-length", "999"),
            ("date", "Thu, 01 Jan 1970 00:00:00 GMT"),
            ("idempotent-replayed", "true"),
            ("x-kept", "yes"),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        Ok(Raw(response))
    }
}

#[request]
pub struct KeyedRequest {
    #[header("idempotency-key")]
    pub key: String,
}

#[endpoint]
pub struct Keyed {
    probe: Probe,
}

impl Endpoint for Keyed {
    type Request = KeyedRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/keyed").allow_anonymous().idempotent();
    }

    async fn handle(&self, req: KeyedRequest) -> Result<String> {
        Ok(format!("{} {}", req.key, self.probe.run()))
    }
}

#[request]
pub struct StatementRequest {
    #[header("x-account")]
    pub account: String,
}

#[endpoint]
pub struct Statement {
    probe: Probe,
}

impl Endpoint for Statement {
    type Request = StatementRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/statement").idempotent();
    }

    async fn handle(&self, req: StatementRequest) -> Result<String> {
        self.probe.run();
        Ok(req.account)
    }
}

#[request]
pub struct TenantRequest {
    #[claim("tenant")]
    pub tenant: String,
}

#[endpoint]
pub struct ByTenant {
    probe: Probe,
}

impl Endpoint for ByTenant {
    type Request = TenantRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/by-tenant").idempotent();
    }

    async fn handle(&self, req: TenantRequest) -> Result<String> {
        self.probe.run();
        Ok(req.tenant)
    }
}

#[request]
pub struct ByTokenRequest {
    #[claim("jti")]
    pub jti: String,
}

#[endpoint]
pub struct ByToken {
    probe: Probe,
}

impl Endpoint for ByToken {
    type Request = ByTokenRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/by-token").idempotent();
    }

    async fn handle(&self, req: ByTokenRequest) -> Result<String> {
        self.probe.run();
        Ok(req.jti)
    }
}

#[endpoint]
pub struct Plain {
    probe: Probe,
}

impl Endpoint for Plain {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/plain").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        let _flag = Flag(self.probe.dropped.clone());
        self.probe.gate().await;
        Ok("ran".into())
    }
}

fn app(probe: &Probe) -> App {
    App::new()
        .without_discovery()
        .jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"))
        .service(probe.clone())
        .endpoint::<Pay>()
        .endpoint::<Order>()
        .endpoint::<Open>()
        .endpoint::<Refund>()
        .endpoint::<Brief>()
        .endpoint::<Fail>()
        .endpoint::<Counted>()
        .endpoint::<Big>()
        .endpoint::<Endless>()
        .endpoint::<Proxy>()
        .endpoint::<Keyed>()
        .endpoint::<Statement>()
        .endpoint::<ByTenant>()
        .endpoint::<ByToken>()
        .endpoint::<Streamed>()
}

async fn start() -> (Probe, TestApp) {
    let probe = Probe::default();
    let app = TestApp::new(app(&probe)).await;
    (probe, app)
}

fn user(app: &TestApp) -> TestApp {
    app.as_user(Principal::new("ann"))
}

async fn send(app: &TestApp, path: &str, key: &str, body: Value) -> TestResponse<Value> {
    app.request(Method::POST, path)
        .header("idempotency-key", key)
        .json(&body)
        .send()
        .await
}

fn replayed(response: &TestResponse<Value>) -> bool {
    response.header("idempotent-replayed") == Some("true")
}

fn detail(response: &TestResponse<Value>) -> String {
    response.problem().detail.unwrap_or_default()
}

fn sent_in_the_background(
    app: &TestApp,
    path: &'static str,
    key: &'static str,
    body: Value,
) -> tokio::task::JoinHandle<TestResponse<Value>> {
    let app = app.clone();
    tokio::spawn(async move { send(&app, path, key, body).await })
}

#[tokio::test]
async fn a_repeat_is_answered_from_the_store_without_running_anything() {
    let (probe, app) = start().await;
    let app = user(&app);
    let first = send(&app, "/pay", "k", json!({"amount": 5})).await;
    assert_eq!(first.status(), 201);
    assert!(!replayed(&first));
    assert_eq!(first.json()["note"], "checked", "after the post-processor");

    let again = send(&app, "/pay", "k", json!({"amount": 5})).await;
    assert_eq!(again.status(), 201);
    assert!(replayed(&again));
    assert_eq!(again.bytes(), first.bytes());
    assert_eq!(again.header("location"), Some("/receipts/1"));
    assert_eq!(again.header("content-type"), Some("application/json"));
    assert_eq!(probe.runs(), 1);
    assert_eq!(probe.pre.load(Ordering::SeqCst), 1);
    assert_eq!(probe.post.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_repeat_is_neither_bound_nor_validated() {
    let (_, app) = start().await;
    for _ in 0..3 {
        let res = send(&app, "/counted", "k", json!({"value": 1})).await;
        assert_eq!(res.status(), 204);
    }
    assert_eq!(BOUND.load(Ordering::SeqCst), 1);
    assert_eq!(VALIDATED.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_key_is_required_and_has_a_longest_length() {
    let (probe, app) = start().await;
    let without = app.request(Method::POST, "/open").send().await;
    let long = "k".repeat(257);
    let refused = [
        without,
        send(&app, "/open", "", json!({})).await,
        send(&app, "/open", &long, json!({})).await,
        send(&app, "/open", "clé", json!({})).await,
    ];
    for res in refused {
        assert_eq!(res.status(), 400);
        assert_eq!(
            detail(&res),
            "send an Idempotency-Key header of 1 to 256 ASCII characters"
        );
    }
    assert_eq!(probe.runs(), 0);
    let res = send(&app, "/open", &"k".repeat(256), json!({})).await;
    assert_eq!(res.status(), 200);
}

#[tokio::test]
async fn a_typed_call_makes_up_a_key() {
    let (probe, app) = start().await;
    for number in 1..=2 {
        let res = user(&app)
            .call::<Pay>(PayRequest {
                amount: 1,
                wait: false,
            })
            .await;
        assert_eq!(res.body().number, number);
    }
    assert_eq!(probe.runs(), 2);
}

#[tokio::test]
async fn a_key_with_a_different_request_is_refused() {
    let (probe, app) = start().await;
    let app = user(&app);
    let raw = async |path: &str, body: &str| {
        app.request(Method::POST, path)
            .header("idempotency-key", "k")
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
    };
    assert_eq!(raw("/orders/1?mode=a", "{}").await.status(), 200);
    assert!(replayed(&raw("/orders/1?mode=a", "{}").await));
    for (path, body) in [
        ("/orders/2?mode=a", "{}"),
        ("/orders/1?mode=b", "{}"),
        ("/orders/1", "{}"),
        ("/orders/1?mode=a", "{ }"),
        ("/orders/1?mode=a", ""),
    ] {
        let res = raw(path, body).await;
        assert_eq!(res.status(), 422, "{path} {body:?}");
        assert_eq!(
            detail(&res),
            "this Idempotency-Key was used for a different request"
        );
    }
    assert_eq!(probe.runs(), 1);
}

// As a layer in front of an application may put what a header says into the query.
async fn tenant_in_query(
    mut request: hworks::axum::extract::Request,
    next: hworks::axum::middleware::Next,
) -> Response {
    let tenant = request
        .headers()
        .get("x-tenant")
        .and_then(|tenant| tenant.to_str().ok());
    if let Some(tenant) = tenant {
        let uri = format!("{}?mode={tenant}", request.uri().path());
        *request.uri_mut() = uri.parse().unwrap();
    }
    next.run(request).await
}

#[tokio::test]
async fn what_a_layer_in_front_puts_into_the_uri_is_compared() {
    let probe = Probe::default();
    let layer = hworks::axum::middleware::from_fn(tenant_in_query);
    let app = user(&TestApp::new(app(&probe).layer(layer)).await);
    let order = async |tenant: &str| {
        app.request(Method::POST, "/orders/1")
            .header("idempotency-key", "k")
            .header("x-tenant", tenant)
            .json(&json!({}))
            .send()
            .await
    };
    let first = order("one").await;
    assert_eq!(first.body().as_str(), Some(r#"1 Some("one") 1"#));
    assert!(replayed(&order("one").await));
    let other = order("two").await;
    assert_eq!(other.status(), 422, "{}", other.text());
    assert_eq!(
        detail(&other),
        "this Idempotency-Key was used for a different request"
    );
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn a_key_belongs_to_one_caller_and_one_endpoint() {
    let (probe, app) = start().await;
    let ann = user(&app);
    let bob = app.as_user(Principal::new("bob"));
    assert_eq!(send(&ann, "/orders/1", "k", json!({})).await.status(), 200);
    let res = send(&bob, "/orders/1", "k", json!({})).await;
    assert!(!replayed(&res));
    assert_eq!(probe.runs(), 2);
    assert!(replayed(&send(&ann, "/orders/1", "k", json!({})).await));
    assert!(replayed(&send(&bob, "/orders/1", "k", json!({})).await));

    let res = send(&ann, "/pay", "k", json!({"amount": 1})).await;
    assert_eq!(res.status(), 201);
    assert_eq!(probe.runs(), 3);
}

#[tokio::test]
async fn on_an_anonymous_endpoint_a_key_stands_alone_and_the_caller_is_compared() {
    let (probe, app) = start().await;
    let ann = user(&app);
    let bob = app.as_user(Principal::new("bob"));
    let open = async |app: &TestApp, key| send(app, "/open", key, json!({})).await;

    assert_eq!(open(&app, "a").await.status(), 200);
    assert!(replayed(&open(&app, "a").await));
    assert_eq!(open(&ann, "a").await.status(), 422);

    // A token that ran out counts as none: the retry is refused, not run as somebody else's.
    assert_eq!(open(&ann, "b").await.status(), 200);
    assert_eq!(open(&app, "b").await.status(), 422);
    let bad = app
        .request(Method::POST, "/open")
        .header("idempotency-key", "b")
        .header("authorization", "Bearer not-a-token")
        .json(&json!({}))
        .send()
        .await;
    assert_eq!(bad.status(), 422);
    assert_eq!(open(&bob, "b").await.status(), 422);
    assert!(replayed(&open(&ann, "b").await));
    assert_eq!(probe.runs(), 2);
}

#[tokio::test]
async fn a_replay_needs_the_same_access_as_the_first_request() {
    let (probe, app) = start().await;
    let clerk = app.as_user(Principal::new("ann").role("clerk"));
    assert_eq!(send(&clerk, "/refund", "k", json!({})).await.status(), 200);
    let res = send(&user(&app), "/refund", "k", json!({})).await;
    assert_eq!(res.status(), 403);
    assert!(!replayed(&res));
    let res = send(&app, "/refund", "k", json!({})).await;
    assert_eq!(res.status(), 401);
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn an_error_outcome_is_stored_too() {
    let (probe, app) = start().await;
    for (key, how, status) in [
        ("a", "missing", 404u16),
        ("b", "internal", 500),
        ("c", "panic", 500),
    ] {
        let runs = probe.runs();
        let first = send(&app, "/fail", key, json!({"how": how})).await;
        let again = send(&app, "/fail", key, json!({"how": how})).await;
        assert_eq!(first.status(), status, "{how}");
        assert_eq!(again.status(), status, "{how}");
        assert!(!replayed(&first) && replayed(&again), "{how}");
        assert_eq!(again.bytes(), first.bytes(), "{how}");
        assert_eq!(again.header("x-attempt"), first.header("x-attempt"));
        assert_eq!(probe.runs(), runs + 1, "{how}");
    }

    // An error from a post-processor is the outcome as much as one from `handle`.
    let app = user(&app);
    let first = send(&app, "/pay", "d", json!({"amount": 13})).await;
    let again = send(&app, "/pay", "d", json!({"amount": 13})).await;
    assert_eq!(first.status(), StatusCode::CONFLICT);
    assert_eq!(again.status(), StatusCode::CONFLICT);
    assert_eq!(detail(&again), "unlucky");
    assert!(replayed(&again));
    assert_eq!(again.header("retry-after"), None);
}

#[tokio::test]
async fn a_request_rejected_by_binding_or_validation_leaves_its_key_free() {
    let (probe, app) = start().await;
    let app = user(&app);
    for body in [json!({"amount": "five"}), json!({"amount": 0})] {
        for _ in 0..2 {
            let res = send(&app, "/pay", "k", body.clone()).await;
            assert_eq!(res.status(), 400);
            assert!(!replayed(&res));
        }
    }
    let res = send(&app, "/pay", "k", json!({"amount": 1})).await;
    assert_eq!(res.status(), 201);
    assert!(!replayed(&res));
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn a_request_rejected_by_a_pre_processor_leaves_its_key_free() {
    let (probe, app) = start().await;
    let app = user(&app);
    let refused = app
        .request(Method::POST, "/pay")
        .header("idempotency-key", "k")
        .header("x-refuse", "yes")
        .json(&json!({"amount": 1}))
        .send()
        .await;
    assert_eq!(refused.status(), 403);
    assert_eq!(probe.pre.load(Ordering::SeqCst), 1);
    // The same request: headers are not compared.
    let res = send(&app, "/pay", "k", json!({"amount": 1})).await;
    assert_eq!(res.status(), 201);
    assert!(!replayed(&res));
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn a_key_in_use_answers_409_while_the_first_request_runs() {
    let (probe, app) = start().await;
    let app = user(&app);
    let body = json!({"amount": 1, "wait": true});
    let first = sent_in_the_background(&app, "/pay", "k", body.clone());
    probe.entered.notified().await;

    let second = send(&app, "/pay", "k", body.clone()).await;
    assert_eq!(second.status(), 409);
    assert_eq!(second.header("retry-after"), Some("1"));
    assert_eq!(
        detail(&second),
        "a request with this Idempotency-Key is still running"
    );
    let other = send(&app, "/pay", "k", json!({"amount": 2})).await;
    assert_eq!(other.status(), 422);

    probe.release.notify_one();
    assert_eq!(first.await.unwrap().status(), 201);
    assert!(replayed(&send(&app, "/pay", "k", body).await));
    assert_eq!(probe.runs(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_that_arrive_together_run_once() {
    let (probe, app) = start().await;
    let requests = (0..32).map(|_| {
        let app = user(&app);
        tokio::spawn(async move { send(&app, "/pay", "k", json!({"amount": 1})).await })
    });
    let mut firsts = 0;
    for res in join_all(requests).await {
        let res = res.unwrap();
        match res.status().as_u16() {
            201 if !replayed(&res) => firsts += 1,
            201 | 409 => {}
            other => panic!("{other}"),
        }
    }
    assert_eq!(firsts, 1);
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn a_request_runs_on_when_its_client_goes_away() {
    let (probe, app) = start().await;
    let app = user(&app);
    let body = json!({"amount": 1, "wait": true});
    let first = sent_in_the_background(&app, "/pay", "k", body.clone());
    probe.entered.notified().await;
    first.abort();
    assert!(first.await.is_err());
    assert_eq!(send(&app, "/pay", "k", body.clone()).await.status(), 409);

    probe.release.notify_one();
    let retry = loop {
        let res = send(&app, "/pay", "k", body.clone()).await;
        if res.status() != 409 {
            break res;
        }
        tokio::task::yield_now().await;
    };
    assert_eq!(retry.status(), 201);
    assert!(replayed(&retry));
    assert_eq!(probe.runs(), 1);
}

#[tokio::test(start_paused = true)]
async fn records_are_kept_for_a_day_or_as_long_as_the_endpoint_says() {
    let (probe, app) = start().await;
    let ann = user(&app);
    let day = Duration::from_secs(24 * 60 * 60);
    let minute = Duration::from_secs(60);
    send(&ann, "/pay", "k", json!({"amount": 1})).await;
    tokio::time::advance(day - minute).await;
    assert!(replayed(
        &send(&ann, "/pay", "k", json!({"amount": 1})).await
    ));
    tokio::time::advance(2 * minute).await;
    let res = send(&ann, "/pay", "k", json!({"amount": 1})).await;
    assert!(!replayed(&res));
    assert_eq!(probe.runs(), 2);

    let brief = json!({"amount": 1});
    send(&app, "/brief", "k", brief.clone()).await;
    tokio::time::advance(Duration::from_secs(59)).await;
    assert!(replayed(&send(&app, "/brief", "k", brief.clone()).await));
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(!replayed(&send(&app, "/brief", "k", brief).await));
    assert_eq!(probe.runs(), 4);
}

#[tokio::test(start_paused = true)]
async fn a_request_that_outlasts_the_retention_time_is_still_not_run_twice() {
    let (probe, app) = start().await;
    let body = json!({"amount": 1, "wait": true});
    let first = sent_in_the_background(&app, "/brief", "k", body.clone());
    probe.entered.notified().await;
    tokio::time::advance(Duration::from_secs(600)).await;
    assert_eq!(send(&app, "/brief", "k", body.clone()).await.status(), 409);
    probe.release.notify_one();
    assert_eq!(first.await.unwrap().status(), 200);
    assert!(replayed(&send(&app, "/brief", "k", body).await));
    assert_eq!(probe.runs(), 1);
}

const BOUNDARY_TEXT: &str = "multipart/form-data; boundary=";

fn form(boundary: &str, parts: &[(&str, &str)]) -> String {
    let mut body = String::new();
    for (disposition, content) in parts {
        body.push_str(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; {disposition}\r\n\r\n{content}\r\n"
        ));
    }
    body + &format!("--{boundary}--\r\n")
}

#[tokio::test]
async fn multipart_bodies_are_compared_part_by_part() {
    let (probe, app) = start().await;
    let post = async |boundary: &str, parts: &[(&str, &str)]| {
        app.request(Method::POST, "/open")
            .header("idempotency-key", "k")
            .header("content-type", format!("{BOUNDARY_TEXT}{boundary}"))
            .body(form(boundary, parts))
            .send()
            .await
    };
    let file = r#"name="file"; filename="a.txt""#;
    let parts = [(r#"name="title""#, "hello"), (file, "contents")];
    assert_eq!(post("first", &parts).await.status(), 200);
    let again = post("second-and-longer", &parts).await;
    assert!(replayed(&again));

    let renamed = r#"name="file"; filename="b.txt""#;
    for (what, changed) in [
        ("content", vec![parts[0], (file, "contentz")]),
        ("name", vec![(r#"name="titel""#, "hello"), parts[1]]),
        ("file name", vec![parts[0], (renamed, "contents")]),
        ("order", vec![parts[1], parts[0]]),
        ("a part less", vec![parts[0]]),
        (
            "moved text",
            vec![(r#"name="title""#, "hellocontents"), (file, "")],
        ),
    ] {
        assert_eq!(post("first", &changed).await.status(), 422, "{what}");
    }
    assert_eq!(probe.runs(), 1);
}

// `UploadedFile::content_type` hands it to `handle`.
#[tokio::test]
async fn the_content_type_of_each_part_is_compared() {
    let (probe, app) = start().await;
    let post = async |boundary: &str, kinds: [Option<&str>; 2]| {
        let [first, second] = kinds.map(|kind| {
            let kind = kind.map(|kind| format!("\r\nContent-Type: {kind}"));
            format!(r#"name="file"; filename="a"{}"#, kind.unwrap_or_default())
        });
        app.request(Method::POST, "/open")
            .header("idempotency-key", "k")
            .header("content-type", format!("{BOUNDARY_TEXT}{boundary}"))
            .body(form(boundary, &[(&first, "[]"), (&second, "[]")]))
            .send()
            .await
    };
    let (text, json) = (Some("text/plain"), Some("application/json"));
    assert_eq!(post("first", [text, None]).await.status(), 200);
    assert!(replayed(&post("second", [text, None]).await));
    for changed in [
        [json, None],
        [None, None],
        [Some(""), None],
        [text, text],
        [text, Some("")],
        [None, text],
    ] {
        assert_eq!(post("first", changed).await.status(), 422, "{changed:?}");
    }
    assert_eq!(probe.runs(), 1);
}

// The first delimiter is split, and the rest is not there at once: a parser that was handed
// the body as it arrived would call it incomplete, and only the bytes would be compared.
#[tokio::test]
async fn a_multipart_body_that_arrives_split_in_its_first_delimiter_is_compared_by_part() {
    let (probe, app) = start().await;
    let post = async |boundary: &str| {
        let mut first = form(boundary, &[(r#"name="title""#, "hello")]).into_bytes();
        let rest = first.split_off(4);
        let chunks = futures_util::stream::iter([(false, first), (true, rest)]);
        let chunks = chunks.then(|(late, chunk)| async move {
            if late {
                tokio::task::yield_now().await;
            }
            Ok::<_, std::convert::Infallible>(chunk)
        });
        let request = Request::builder()
            .method(Method::POST)
            .uri("/open")
            .header("idempotency-key", "k")
            .header("content-type", format!("{BOUNDARY_TEXT}{boundary}"))
            .body(Body::from_stream(chunks))
            .unwrap();
        app.router().oneshot(request).await.unwrap()
    };
    assert_eq!(post("first").await.status(), 200);
    let again = post("second").await;
    assert_eq!(again.status(), 200);
    assert!(again.headers().contains_key("idempotent-replayed"));
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn a_body_that_only_claims_to_be_multipart_is_compared_byte_for_byte() {
    let (_, app) = start().await;
    let post = async |body: &str| {
        app.request(Method::POST, "/open")
            .header("idempotency-key", "k")
            .header("content-type", format!("{BOUNDARY_TEXT}x"))
            .body(body)
            .send()
            .await
    };
    assert_eq!(post("not a form").await.status(), 200);
    assert!(replayed(&post("not a form").await));
    assert_eq!(post("not a form either").await.status(), 422);
}

const NOT_KEPT: &str =
    "the request was completed, but its response was not kept and cannot be replayed";

#[tokio::test]
async fn a_response_too_large_to_keep_is_replayed_as_a_500_that_says_so() {
    let (probe, app) = start().await;
    let post = async |path: &str, key: &str| {
        app.request(Method::POST, path)
            .header("idempotency-key", key)
            .send()
            .await
    };
    let fits = 1024 * 1024 - 1000;
    let path = format!("/big?size={fits}");
    post(&path, "a").await;
    assert_eq!(post(&path, "a").await.bytes().len(), fits + 2);

    let path = "/big?size=1048576";
    assert_eq!(post(path, "b").await.bytes().len(), 1048578);
    for _ in 0..2 {
        let again = post(path, "b").await;
        assert_eq!(again.status(), 500);
        assert!(replayed(&again));
        assert_eq!(
            again.header("content-type"),
            Some("application/problem+json")
        );
        assert_eq!(detail(&again), NOT_KEPT);
    }
    // A body of exactly 1 MiB takes more than that once it is sealed.
    let path = "/big?size=1048574";
    assert_eq!(post(path, "c").await.bytes().len(), 1048576);
    assert_eq!(detail(&post(path, "c").await), NOT_KEPT);
    assert_eq!(probe.runs(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_response_that_is_a_stream_is_a_500_stored_like_any_other() {
    let (probe, app) = start().await;
    let post = || send(&app, "/endless", "k", json!({}));
    let first = tokio::time::timeout(Duration::from_secs(60), post())
        .await
        .expect("the stream was read");
    assert_eq!(first.status(), 500);
    assert_eq!(first.problem().detail, None);
    assert!(!replayed(&first));
    assert!(probe.dropped.load(Ordering::SeqCst), "the stream is held");

    let again = post().await;
    assert_eq!(again.status(), 500);
    assert!(replayed(&again));
    assert_eq!(detail(&again), NOT_KEPT);
    assert_eq!(probe.runs(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_body_of_unknown_length_that_ends_is_stored_whole() {
    let (probe, app) = start().await;
    for (how, length) in [
        ("finite", 3),
        ("slow", 3),
        ("long", 10),
        ("full", 1024 * 1024 - 100),
    ] {
        let path = format!("/streamed?how={how}");
        let first = send(&app, &path, how, json!({})).await;
        let again = send(&app, &path, how, json!({})).await;
        for res in [&first, &again] {
            assert_eq!(res.status(), 200, "{how}");
            assert_eq!(res.bytes().len(), length, "{how}");
        }
        assert!(replayed(&again), "{how}");
    }
    assert_eq!(probe.runs(), 4);
}

#[tokio::test(start_paused = true)]
async fn after_a_body_that_takes_too_long_to_read_a_retry_does_not_run_handle() {
    let (probe, app) = start().await;
    for (how, limit) in [("stall", 30), ("drip", 300)] {
        let path = format!("/streamed?how={how}");
        let post = || send(&app, &path, how, json!({}));
        let asked = tokio::time::Instant::now();
        let first = tokio::time::timeout(Duration::from_secs(600), post());
        let first = first.await.expect(how);
        assert_eq!(first.status(), 500, "{how}");
        assert_eq!(first.problem().detail, None, "{how}");
        assert!(!replayed(&first), "{how}");
        let taken = asked.elapsed().as_secs();
        assert!((limit..=limit + 1).contains(&taken), "{how}: {taken}");
        // At once, and long after the claim would have ended.
        for later in [0, 23 * 60 * 60] {
            tokio::time::advance(Duration::from_secs(later)).await;
            let again = post().await;
            assert_eq!(again.status(), 500, "{how}");
            assert!(replayed(&again), "{how}");
            assert_eq!(detail(&again), NOT_KEPT, "{how}");
        }
        let other = send(&app, "/streamed?how=finite", how, json!({})).await;
        assert_eq!(other.status(), 422, "{how}");
    }
    assert_eq!(probe.runs(), 2);
}

#[tokio::test]
async fn a_response_is_kept_up_to_the_byte() {
    let (_, app) = start().await;
    let post = |how: &'static str| {
        let app = app.clone();
        async move {
            let path = format!("/streamed?how={how}");
            send(&app, &path, how, json!({})).await;
            send(&app, &path, how, json!({})).await
        }
    };
    let fits = post("fits").await;
    assert_eq!(fits.status(), 200);
    assert_eq!(fits.bytes().len(), 1024 * 1024 - 34);
    let past = post("past").await;
    assert_eq!(detail(&past), NOT_KEPT);
}

#[tokio::test(start_paused = true)]
async fn a_body_that_cannot_be_read_whole_is_a_500_stored_like_any_other() {
    let (probe, app) = start().await;
    // One that is more than is kept leaves the same record as one that says its size.
    let all = [
        ("over", NOT_KEPT),
        ("error", ""),
        ("panic", ""),
        ("lie", NOT_KEPT),
    ];
    for (how, told) in all {
        let path = format!("/streamed?how={how}");
        let post = || send(&app, &path, how, json!({}));
        let first = tokio::time::timeout(Duration::from_secs(300), post());
        let first = first.await.expect(how);
        assert_eq!(first.status(), 500, "{how}");
        assert_eq!(first.problem().detail, None, "{how}");
        // Neither freed nor left as running.
        let again = post().await;
        assert_eq!(again.status(), 500, "{how}");
        assert!(replayed(&again), "{how}");
        assert_eq!(detail(&again), told, "{how}");
    }
    assert_eq!(probe.runs(), all.len() as u32);
}

#[tokio::test(start_paused = true)]
async fn a_body_that_only_ever_gives_nothing_stalls() {
    let (probe, app) = start().await;
    // Such a body never lets paused time pass by itself.
    let later = async {
        for _ in 0..100 {
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        panic!("the body is still read");
    };
    tokio::select! {
        res = send(&app, "/streamed?how=nothing", "k", json!({})) => assert_eq!(res.status(), 500),
        () = later => {}
    }
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn headers_about_one_message_are_not_stored() {
    let (probe, app) = start().await;
    let post = || send(&app, "/proxy", "k", json!({}));
    let first = post().await;
    assert_eq!(first.status(), 200);
    assert_eq!(first.header("idempotent-replayed"), None, "it is reserved");
    assert_eq!(first.header("x-hop"), Some("1"));

    let again = post().await;
    assert!(replayed(&again));
    assert_eq!(again.text(), "hello");
    assert_eq!(again.header("x-kept"), Some("yes"));
    assert_eq!(again.header("content-length"), Some("5"));
    let named = ["connection", "x-hop", "date"];
    for name in ONE_MESSAGE_ONLY.into_iter().chain(named) {
        assert_eq!(again.header(name), None, "{name}");
    }
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn a_typed_call_sends_the_key_field_as_the_key() {
    let (probe, app) = start().await;
    for replay in [false, true] {
        let key = "mine".to_owned();
        let res = app.call::<Keyed>(KeyedRequest { key }).await;
        assert_eq!(res.body(), "mine 1");
        assert_eq!(res.header("idempotent-replayed").is_some(), replay);
    }
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn the_values_of_header_fields_are_part_of_the_comparison() {
    let (probe, app) = start().await;
    let ann = user(&app);
    let post = async |account: &str, agent: &str| {
        ann.request(Method::POST, "/statement")
            .header("idempotency-key", "k")
            .header("X-Account", account)
            .header("user-agent", agent)
            .send()
            .await
    };
    assert_eq!(post("alpha", "one").await.status(), 200);
    assert_eq!(post("beta", "one").await.status(), 422);
    let again = post("alpha", "two").await;
    assert!(replayed(&again), "a header no field takes is not compared");
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn an_answer_for_one_tenant_is_not_given_to_another() {
    let (probe, app) = start().await;
    let in_tenant = async |tenant: &str| {
        let ann = app.as_user(Principal::new("ann").claim("tenant", tenant));
        send(&ann, "/by-tenant", "k", json!({})).await
    };
    assert_eq!(in_tenant("one").await.json(), "one");
    let other = in_tenant("two").await;
    assert_eq!(other.status(), 422);
    assert!(!replayed(&other));
    let again = in_tenant("one").await;
    assert_eq!(again.json(), "one");
    assert!(replayed(&again));
    assert_eq!(probe.runs(), 1);
}

// `handle` may ask for any of it, whatever the request type takes.
#[tokio::test]
async fn what_a_caller_may_do_and_is_known_by_is_compared() {
    let (probe, app) = start().await;
    let ann = || Principal::new("ann").claim("tenant", "one");
    let ann = || ann().role("clerk").role("buyer").permission("read");
    let post = async |caller: Principal, path: &str| {
        send(&app.as_user(caller), path, "k", json!({})).await
    };
    // One endpoint for signed-in callers, and one for anyone.
    for path in ["/orders/1", "/open"] {
        assert_eq!(post(ann(), path).await.status(), 200, "{path}");
        for (what, caller) in [
            ("a role more", ann().role("admin")),
            ("a permission more", ann().permission("write")),
            ("another tenant", ann().claim("tenant", "two")),
            ("a claim more", ann().claim("region", "north")),
            ("nothing", Principal::new("ann")),
        ] {
            // Refused, and not run: a caller whose role changed may be sending a retry.
            assert_eq!(post(caller, path).await.status(), 422, "{path}: {what}");
        }
        let same = Principal::new("ann").permission("read").role("buyer");
        let same = same.role("clerk").claim("tenant", "one");
        assert!(replayed(&post(same, path).await), "{path}: another order");
    }
    assert_eq!(probe.runs(), 2);
}

#[tokio::test]
async fn a_retry_with_a_new_token_of_the_same_caller_is_replayed() {
    let (probe, app) = start().await;
    let post = async |path: &str, token: u32| {
        let ann = Principal::new("ann").claim("tenant", "one");
        let ann = ann.claim("jti", token.to_string()).claim("nbf", token);
        send(&app.as_user(ann), path, "k", json!({})).await
    };
    assert_eq!(post("/by-tenant", 1).await.json(), "one");
    assert!(replayed(&post("/by-tenant", 2).await));

    // Unless the request takes what changed.
    assert_eq!(post("/by-token", 1).await.json(), "1");
    assert_eq!(post("/by-token", 2).await.status(), 422);
    assert!(replayed(&post("/by-token", 1).await));
    assert_eq!(probe.runs(), 2);
}

#[tokio::test]
async fn neighbouring_texts_are_not_run_together() {
    let (_, app) = start().await;
    let ann = user(&app);
    send(&ann, "/open", "1k", json!({})).await;
    let ann1 = app.as_user(Principal::new("ann1"));
    assert!(!replayed(&send(&ann1, "/open", "k", json!({})).await));

    let first = send(&ann, "/orders/1?2", "p", json!({})).await;
    assert_eq!(first.status(), 200);
    let other = send(&ann, "/orders/12", "p", json!({})).await;
    assert_eq!(other.status(), 422);
}

#[tokio::test]
async fn a_user_whose_id_is_empty_is_still_signed_in() {
    let (probe, app) = start().await;
    send(&app, "/open", "k", json!({})).await;
    let nameless = app.as_user(Principal::new(""));
    let res = send(&nameless, "/open", "k", json!({})).await;
    assert_eq!(res.status(), 422);
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn the_path_compared_is_the_one_the_client_asked_for() {
    capture_logs();
    let probe = Probe::default();
    let inner = app(&probe).into_router().await.unwrap();
    let router = Router::new().nest("/tenants/{tenant}", inner);
    let post = async |tenant: &str| {
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("/tenants/{tenant}/open"))
            .header("idempotency-key", "k")
            .body(Body::empty())
            .unwrap();
        router.clone().oneshot(request).await.unwrap().status()
    };
    assert_eq!(post("a").await, 200);
    assert_eq!(post("b").await, 422);
    assert_eq!(post("a").await, 200);
    assert_eq!(probe.runs(), 1);
}

#[endpoint]
pub struct Fleeting;

impl Endpoint for Fleeting {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/fleeting")
            .allow_anonymous()
            .idempotent_for(Duration::from_millis(999));
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[endpoint]
pub struct Momentary;

impl Endpoint for Momentary {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/momentary")
            .allow_anonymous()
            .idempotent_for(Duration::from_secs(1));
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[tokio::test]
async fn a_retention_time_under_a_second_stops_the_start() {
    let bare = || App::new().without_discovery();
    let problems = |app: App| app.assemble().problems().to_vec();
    let expected = "`Fleeting` keeps its idempotency records for less than a second: give \
                    idempotent_for one second or more";
    assert_eq!(problems(bare().endpoint::<Fleeting>()), [expected]);
    let none = Vec::<String>::new();
    assert_eq!(problems(bare().endpoint::<Momentary>()), none);
}

// Answers as soon as a stage of the request is reached, and leaves the rest to a task.
#[derive(Clone)]
struct Impatient {
    reached: Arc<Notify>,
    left: Arc<Mutex<Option<JoinHandle<Option<Reply>>>>>,
}

impl Around for Impatient {
    async fn around(&self, call: Call, next: Next) -> Reply {
        if call.head.headers.contains_key("x-patient") {
            return next.run().await;
        }
        let tasks = call.services.get::<Tasks>().unwrap();
        let work = tasks.spawn(next.run());
        self.reached.notified().await;
        *self.left.lock().unwrap() = Some(work);
        call.error(ApiError::new(StatusCode::GATEWAY_TIMEOUT, "slow"))
    }
}

async fn impatient(probe: &Probe) -> (Impatient, TestApp) {
    let hook = Impatient {
        reached: probe.entered.clone(),
        left: Arc::default(),
    };
    let app = TestApp::new(app(probe).around(hook.clone())).await;
    (hook, user(&app))
}

impl Impatient {
    // What became of the request that was left behind.
    async fn left(&self) -> Reply {
        let work = self.left.lock().unwrap().take().unwrap();
        work.await.unwrap().unwrap()
    }
}

// Drops the rest of the request as soon as a stage of it is reached.
struct GivesUp(Arc<Notify>);

impl Around for GivesUp {
    async fn around(&self, call: Call, next: Next) -> Reply {
        if call.head.headers.contains_key("x-patient") {
            return next.run().await;
        }
        let slow = ApiError::new(StatusCode::GATEWAY_TIMEOUT, "slow");
        tokio::select! {
            reply = next.run() => reply,
            () = self.0.notified() => call.error(slow),
        }
    }
}

// A request whose pre-processor waits to be released.
async fn pay_slowly(app: &TestApp) -> TestResponse<Value> {
    app.request(Method::POST, "/pay")
        .header("idempotency-key", "k")
        .header("x-slow", "yes")
        .json(&json!({"amount": 1}))
        .send()
        .await
}

async fn pay_patiently(app: &TestApp) -> TestResponse<Value> {
    app.request(Method::POST, "/pay")
        .header("idempotency-key", "k")
        .header("x-patient", "yes")
        .json(&json!({"amount": 1}))
        .send()
        .await
}

#[tokio::test]
async fn a_hook_that_answers_before_handle_starts_frees_the_key_for_good() {
    let probe = Probe::default();
    let (hook, app) = impatient(&probe).await;
    assert_eq!(pay_slowly(&app).await.status(), 504);

    // The request left behind goes on, and must not reach `handle` any more.
    probe.release.notify_one();
    assert_eq!(hook.left().await.status(), 409);
    assert_eq!(probe.runs(), 0);

    let retry = pay_patiently(&app).await;
    assert_eq!(retry.status(), 201);
    assert!(!replayed(&retry));
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn a_hook_that_answers_early_changes_nothing_for_the_retry() {
    let probe = Probe::default();
    let (hook, app) = impatient(&probe).await;
    let body = json!({"amount": 1, "wait": true});
    let pay = || send(&app, "/pay", "k", body.clone());
    assert_eq!(pay().await.status(), 504);
    // The hook is around a duplicate too, so these two tell it to wait.
    let pay = async || {
        app.request(Method::POST, "/pay")
            .header("idempotency-key", "k")
            .header("x-patient", "")
            .json(&body)
            .send()
            .await
    };
    assert_eq!(pay().await.status(), 409);

    probe.release.notify_one();
    hook.left().await;
    let retry = pay().await;
    assert_eq!(retry.status(), 201);
    assert!(replayed(&retry));
    assert_eq!(retry.header("location"), Some("/receipts/1"));
    assert_eq!(retry.json()["note"], "checked");
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn a_hook_that_gives_up_does_not_stop_handle_once_it_has_started() {
    let probe = Probe::default();
    let hooked = app(&probe).around(GivesUp(probe.entered.clone()));
    let app = user(&TestApp::new(hooked).await);
    let body = json!({"amount": 1, "wait": true});
    let pay = || send(&app, "/pay", "k", body.clone());
    assert_eq!(pay().await.status(), 504);
    assert_eq!(pay().await.status(), 409);

    probe.release.notify_one();
    let retry = loop {
        let res = pay().await;
        if res.status() != 409 {
            break res;
        }
        tokio::task::yield_now().await;
    };
    assert_eq!(retry.status(), 201);
    assert!(replayed(&retry));
    assert!(probe.finished.load(Ordering::SeqCst));
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn a_client_that_leaves_before_handle_starts_does_not_stop_the_request() {
    let (probe, app) = start().await;
    let app = user(&app);
    let pay = || {
        app.request(Method::POST, "/pay")
            .header("idempotency-key", "k")
            .json(&json!({"amount": 1}))
    };
    // The client is gone while the pre-processor runs.
    tokio::select! {
        res = pay().header("x-slow", "").send() => panic!("answered {}", res.status()),
        () = probe.entered.notified() => {}
    }
    probe.release.notify_one();
    let retry = loop {
        let res = pay().send().await;
        if res.status() != 409 {
            break res;
        }
        tokio::task::yield_now().await;
    };
    assert_eq!(retry.status(), 201);
    assert!(replayed(&retry));
    assert_eq!(probe.runs(), 1);
}

// Drops the rest of the request, and is slow to answer after that.
struct Lingers(Probe);

impl Around for Lingers {
    async fn around(&self, call: Call, next: Next) -> Reply {
        if call.head.headers.contains_key("x-patient") {
            return next.run().await;
        }
        let slow = ApiError::new(StatusCode::GATEWAY_TIMEOUT, "slow");
        tokio::select! {
            reply = next.run() => return reply,
            () = self.0.entered.notified() => {}
        }
        // The pre-processor is let go while this hook has yet to answer.
        self.0.release.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        call.error(slow)
    }
}

#[tokio::test(start_paused = true)]
async fn what_a_hook_dropped_before_handle_goes_no_further() {
    let probe = Probe::default();
    let hooked = app(&probe).around(Lingers(probe.clone()));
    let app = user(&TestApp::new(hooked).await);
    let pay = |header| {
        app.request(Method::POST, "/pay")
            .header("idempotency-key", "k")
            .header(header, "")
            .json(&json!({"amount": 1}))
            .send()
    };
    assert_eq!(pay("x-slow").await.status(), 504);
    assert_eq!(probe.runs(), 0);
    let retry = pay("x-patient").await;
    assert_eq!(retry.status(), 201);
    assert!(!replayed(&retry));
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn a_hook_that_gives_up_before_handle_ends_the_request() {
    let probe = Probe::default();
    let hooked = app(&probe).around(GivesUp(probe.entered.clone()));
    let app = user(&TestApp::new(hooked).await);
    assert_eq!(pay_slowly(&app).await.status(), 504);

    probe.release.notify_one();
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(!probe.finished.load(Ordering::SeqCst), "it still ran");
    assert_eq!(pay_patiently(&app).await.status(), 201);
    assert_eq!(probe.runs(), 1);
}

// Answers the first request itself.
struct Shortcut(AtomicBool);

impl Around for Shortcut {
    async fn around(&self, call: Call, next: Next) -> Reply {
        if !self.0.swap(true, Ordering::SeqCst) {
            return call.error(ApiError::new(StatusCode::GATEWAY_TIMEOUT, "no"));
        }
        next.run().await
    }
}

#[tokio::test]
async fn a_hook_that_answers_without_running_the_request_frees_the_key() {
    let probe = Probe::default();
    let hooked = app(&probe).around(Shortcut(AtomicBool::new(false)));
    let app = TestApp::new(hooked).await;
    let post = || send(&app, "/open", "k", json!({}));
    assert_eq!(post().await.status(), 504);
    assert_eq!(post().await.status(), 200);
    assert_eq!(probe.runs(), 1);
}

// Panics on the first request, before or after running the rest of it.
struct Panics {
    after: bool,
    done: AtomicBool,
}

impl Around for Panics {
    async fn around(&self, _: Call, next: Next) -> Reply {
        let first = !self.done.swap(true, Ordering::SeqCst);
        assert!(!first || self.after, "the hook broke before handle");
        let reply = next.run().await;
        assert!(!first, "the hook broke after handle");
        reply
    }
}

#[tokio::test]
async fn a_hook_that_panics_does_not_lock_the_key() {
    for after in [false, true] {
        let probe = Probe::default();
        let hook = Panics {
            after,
            done: AtomicBool::new(false),
        };
        let app = TestApp::new(app(&probe).around(hook)).await;
        let post = || send(&app, "/open", "k", json!({}));
        assert_eq!(post().await.status(), 500);
        let retry = post().await;
        assert_eq!(retry.status(), 200);
        assert_eq!(replayed(&retry), after);
        assert_eq!(probe.runs(), 1);
    }
}

#[tokio::test]
async fn the_endpoint_lists_the_409_and_the_422_once() {
    let (_, app) = start().await;
    let meta = app
        .model()
        .endpoints()
        .iter()
        .find(|e| e.name == "Pay")
        .unwrap();
    let statuses: Vec<u16> = meta.responds.iter().map(|(s, _)| s.as_u16()).collect();
    assert_eq!(statuses, [409, 422]);
}

pub struct Ticks;

impl Respond for Ticks {
    type Body = Value;

    fn doc() -> ResponseDoc {
        let mut doc = ResponseDoc::empty(StatusCode::OK);
        doc.storable = false;
        doc
    }

    fn status(&self) -> StatusCode {
        StatusCode::OK
    }

    async fn respond(self, _: &RequestHead) -> Result<Reply> {
        Ok(Reply::new(StatusCode::OK, HeaderMap::new(), ""))
    }
}

#[dto]
pub struct Chunks {}

impl SpecialField for Chunks {
    const KIND: FieldKind = FieldKind::Upload;
}

#[request]
pub struct UploadRequest {
    pub video: Chunks,
}

#[request]
pub struct SentRequest {
    pub video: RawBody,
}

macro_rules! endpoint {
    ($name:ident, $request:ty, $response:ty, $path:literal $(, $idempotent:ident)?) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = $response;

            fn configure(c: &mut Config<Self>) {
                c.post($path).allow_anonymous()$(.$idempotent())?;
            }

            async fn handle(&self, _: $request) -> Result<$response> {
                Err(ApiError::not_found())
            }
        }
    };
}

endpoint!(Ticking, (), Ticks, "/ticking", idempotent);
endpoint!(
    Uploading,
    UploadRequest,
    NoContent,
    "/uploading",
    idempotent
);
endpoint!(Sending, SentRequest, NoContent, "/sending", idempotent);
endpoint!(FreeTicking, (), Ticks, "/free-ticking");
endpoint!(FreeUploading, UploadRequest, NoContent, "/free-uploading");

#[tokio::test]
async fn an_endpoint_whose_response_or_request_cannot_be_kept_stops_the_start() {
    capture_logs();
    let problems_of = |app: App| app.assemble().problems().to_vec();
    let bare = || App::new().without_discovery();

    let problems = problems_of(bare().endpoint::<Ticking>());
    let expected = "`Ticking` is idempotent, but its response `Ticks` cannot be stored and sent \
                    again: remove idempotent() or use another response type";
    assert_eq!(problems, [expected]);

    let problems = problems_of(bare().endpoint::<Uploading>());
    let expected = "`Uploading` is idempotent, but the field `video` of `UploadRequest` streams \
                    its upload, so a repeat cannot be compared: remove idempotent() or take the \
                    file as an `UploadedFile`";
    assert!(problems.iter().any(|p| p == expected), "{problems:?}");

    let problems = problems_of(bare().endpoint::<Sending>());
    let expected = "`Sending` is idempotent, but the field `video` of `SentRequest` streams its \
                    body, so a repeat cannot be compared: remove idempotent() or take the body as \
                    the `UploadedFile` of a form";
    assert!(problems.iter().any(|p| p == expected), "{problems:?}");

    let free = bare().endpoint::<FreeTicking>().endpoint::<FreeUploading>();
    let problems = problems_of(free);
    assert!(
        problems.iter().all(|p| !p.contains("idempotent")),
        "{problems:?}"
    );

    let error = bare()
        .endpoint::<Ticking>()
        .into_router()
        .await
        .unwrap_err();
    assert!(error.problems()[0].contains("`Ticking`"), "{error}");
}

async fn post_over_tcp(address: SocketAddr, path: &str) -> TcpStream {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "POST {path} HTTP/1.1\r\nhost: test\r\nidempotency-key: k\r\ncontent-length: 0\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    stream
}

#[tokio::test]
async fn a_dropped_connection_and_a_shutdown_do_not_stop_an_idempotent_request() {
    capture_logs();
    let probe = Probe::default();
    let app = app(&probe).endpoint::<Plain>().endpoint::<Slow>();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(app.serve_listener(listener, async move {
        let _ = stopped.await;
    }));

    // An ordinary request is dropped with its connection.
    let connection = post_over_tcp(address, "/plain").await;
    probe.entered.notified().await;
    drop(connection);
    while !probe.dropped.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!probe.finished.load(Ordering::SeqCst));

    let connection = post_over_tcp(address, "/slow").await;
    probe.entered.notified().await;
    drop(connection);
    stop.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!server.is_finished(), "the request is still running");
    assert!(!probe.finished.load(Ordering::SeqCst));

    probe.release.notify_one();
    server.await.unwrap().unwrap();
    assert!(probe.finished.load(Ordering::SeqCst));
}

#[endpoint]
pub struct Slow {
    probe: Probe,
}

impl Endpoint for Slow {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/slow").allow_anonymous().idempotent();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        self.probe.gate().await;
        Ok(NoContent)
    }
}

#[tokio::test]
async fn a_request_still_running_after_the_grace_period_is_cut_off() {
    let probe = Probe::default();
    let app = app(&probe)
        .endpoint::<Slow>()
        .shutdown_grace(Duration::from_millis(50));
    let running = app.assemble().start(Default::default()).await.unwrap();
    let request = Request::builder()
        .method(Method::POST)
        .uri("/slow")
        .header("idempotency-key", "k")
        .body(Body::empty())
        .unwrap();
    let response = tokio::spawn(running.router().oneshot(request));
    probe.entered.notified().await;
    running.shutdown().await;
    let response = response.await.unwrap().unwrap();
    assert_eq!(response.status(), 503);
    assert!(!probe.finished.load(Ordering::SeqCst));
}

#[derive(Debug)]
struct Unreachable;

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the far side is unreachable")
    }
}

impl std::error::Error for Unreachable {}

struct Fails;

impl Around for Fails {
    async fn around(&self, call: Call, _: Next) -> Reply {
        call.error(Unreachable.into())
    }
}

// Answers with a reply of its own making.
struct Rebuilds;

impl Around for Rebuilds {
    async fn around(&self, _: Call, next: Next) -> Reply {
        let reply = next.run().await;
        Reply::new(reply.status(), HeaderMap::new(), "rebuilt")
    }
}

#[derive(Clone, Default)]
struct Saw(Arc<Mutex<Vec<bool>>>);

impl Around for Saw {
    async fn around(&self, _: Call, next: Next) -> Reply {
        let reply = next.run().await;
        self.0.lock().unwrap().push(reply.handled());
        reply
    }
}

// Hides what a success says, and keeps what it saw: status, handled, replay.
#[derive(Clone, Default)]
struct Masks(Arc<Mutex<Vec<(u16, bool, bool)>>>);

impl Around for Masks {
    async fn around(&self, _: Call, next: Next) -> Reply {
        let reply = next.run().await;
        let replay = reply.headers().contains_key("idempotent-replayed");
        let seen = (reply.status().as_u16(), reply.handled(), replay);
        self.0.lock().unwrap().push(seen);
        match reply.status().is_success() {
            true => Reply::new(reply.status(), reply.headers().clone(), "****"),
            false => reply,
        }
    }
}

struct Stamps(Arc<AtomicU32>);

impl Finisher for Stamps {
    fn finish(&self, _: &EndpointMeta, _: &RequestHead, headers: &mut HeaderMap) {
        self.0.fetch_add(1, Ordering::SeqCst);
        headers.insert("x-stamped", HeaderValue::from_static("yes"));
    }
}

#[tokio::test]
async fn a_replay_passes_through_every_hook_and_finisher_as_the_original_did() {
    let (probe, saw, stamped) = (Probe::default(), Masks::default(), Arc::default());
    let hooked = app(&probe)
        .around(saw.clone())
        .on_finish(Stamps(Arc::clone(&stamped)));
    let app = user(&TestApp::new(hooked).await);
    let pay = |amount: u32| send(&app, "/pay", "k", json!({ "amount": amount }));
    for _ in 0..2 {
        let res = pay(1).await;
        assert_eq!(res.status(), 201);
        assert_eq!(res.header("x-stamped"), Some("yes"));
        assert_eq!(res.text(), "****");
    }
    assert_eq!(pay(2).await.status(), 422);
    let seen = [(201, true, false), (201, true, true), (422, false, false)];
    assert_eq!(*saw.0.lock().unwrap(), seen);
    assert_eq!(stamped.load(Ordering::SeqCst), 2);
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn an_error_from_a_hook_is_mapped_like_one_from_handle() {
    let failing = TestApp::new(app(&Probe::default()).around(Fails)).await;
    let res = send(&failing, "/open", "k", json!({})).await;
    assert_eq!(res.status(), 500);
    assert_eq!(res.problem().detail, None);
    assert!(!res.text().contains("unreachable"));

    let mapped = app(&Probe::default())
        .map_error(|e: Unreachable| ApiError::new(StatusCode::BAD_GATEWAY, e.to_string()));
    let app = TestApp::new(mapped.around(Fails)).await;
    let res = send(&app, "/open", "k", json!({})).await;
    assert_eq!(res.status(), 502);
    assert_eq!(detail(&res), "the far side is unreachable");
}

#[tokio::test]
async fn a_reply_a_hook_rebuilt_still_counts_as_handled() {
    let (probe, saw) = (Probe::default(), Saw::default());
    let hooked = app(&probe).around(saw.clone()).around(Rebuilds);
    let app = TestApp::new(hooked).await;
    let first = send(&app, "/open", "k", json!({})).await;
    assert_eq!(first.text(), "rebuilt");
    let again = send(&app, "/open", "k", json!({})).await;
    assert_eq!(again.text(), "rebuilt", "a hook is around a replay too");
    assert_eq!(probe.runs(), 1);

    let res = send(&user(&app), "/pay", "k", json!({})).await;
    assert_eq!(res.status(), 400);
    // A replay counts as handled, as the request it answers for did.
    assert_eq!(*saw.0.lock().unwrap(), [true, true, false]);
}

// One subscriber for every thread: a scoped one races with the tests on other threads. A
// test reads what its own thread wrote.
struct Logs;

thread_local! {
    static LINES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

// Every test that serves calls this too: the first to serve would set up logging instead.
fn capture_logs() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| tracing::subscriber::set_global_default(Logs).unwrap());
}

fn logged(text: &str) -> usize {
    LINES.with_borrow(|lines| lines.iter().filter(|line| line.contains(text)).count())
}

impl tracing::Subscriber for Logs {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Line(String);
        impl tracing::field::Visit for Line {
            fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!("{value:?} "));
            }
        }
        let mut line = Line(String::new());
        event.record(&mut line);
        LINES.with_borrow_mut(|lines| lines.push(line.0));
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn the_log_says_the_records_are_in_memory_and_holds_no_key_or_body() {
    const IN_MEMORY: &str = "kept in memory, and will not survive a restart: idempotency records;";
    capture_logs();

    let bare = App::new().without_discovery().endpoint::<Plain>();
    TestApp::new(bare.service(Probe::default())).await;
    assert_eq!(logged(IN_MEMORY), 0, "no endpoint is idempotent");

    let (_, app) = start().await;
    assert_eq!(logged(IN_MEMORY), 1);

    let key = "a-key-that-is-private";
    send(&app, "/fail", key, json!({"how": "internal"})).await;
    send(&app, "/fail", key, json!({"how": "internal"})).await;
    send(&app, "/fail", key, json!({"how": "a-body-that-is-private"})).await;
    let res = app
        .request(Method::POST, "/big?size=2000000")
        .header("idempotency-key", key)
        .send()
        .await;
    assert_eq!(res.status(), 200);
    let res = app
        .request(Method::POST, "/endless")
        .header("idempotency-key", key)
        .send()
        .await;
    assert_eq!(res.status(), 500);
    assert_eq!(logged("the ledger is gone"), 1);
    assert_eq!(logged("a response of Big is 20000"), 1);
    assert_eq!(logged("the response of Endless cannot be stored"), 1);
    assert_eq!(logged("private"), 0);
    assert_eq!(logged(IN_MEMORY), 1);
}

#[tokio::test]
async fn a_form_of_very_many_parts_is_compared_like_any_other() {
    let (probe, app) = start().await;
    let many = vec![(r#"name="n""#, "v"); 20_000];
    let post = async |boundary: &str| {
        app.request(Method::POST, "/open")
            .header("idempotency-key", "k")
            .header("content-type", format!("{BOUNDARY_TEXT}{boundary}"))
            .body(form(boundary, &many))
            .send()
            .await
    };
    assert_eq!(post("a").await.status(), 200);
    assert!(replayed(&post("b").await));
    assert_eq!(probe.runs(), 1);
}
