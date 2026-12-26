#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::future::join_all;
use hworks::axum::body::{Body, Bytes, HttpBody};
use hworks::axum::response::{IntoResponse, Response};
use hworks::http::{Method, StatusCode, header};
use hworks::prelude::*;
use hworks::{Around, CacheStore, Call, Next, Reply, TestResponse, ValidationError};
use hyper::body::{Frame, SizeHint};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tracing::field::{Field, Visit};
use tracing::span;

const MINUTE: Duration = Duration::from_secs(60);
const SECRET: &str = "a-secret-for-tests-that-is-long-enough";

// What the handlers and processors count, and what holds them up.
#[derive(Clone)]
struct Probe(Arc<State>);

struct State {
    runs: AtomicU32,
    arrived: AtomicU32,
    pre: AtomicU32,
    post: AtomicU32,
    // While set, a handler stops at `hold` until released.
    held: AtomicBool,
    entered: Semaphore,
    released: Semaphore,
    data: Mutex<String>,
    seen: Mutex<Vec<u16>>,
    closed: AtomicBool,
    // What `Reply::handled` said for each answer.
    handled: Mutex<Vec<bool>>,
}

impl Default for Probe {
    fn default() -> Self {
        Self(Arc::new(State {
            runs: AtomicU32::new(0),
            arrived: AtomicU32::new(0),
            pre: AtomicU32::new(0),
            post: AtomicU32::new(0),
            held: AtomicBool::new(false),
            entered: Semaphore::new(0),
            released: Semaphore::new(0),
            data: Mutex::new("v1".to_owned()),
            seen: Mutex::default(),
            closed: AtomicBool::new(false),
            handled: Mutex::default(),
        }))
    }
}

impl Probe {
    fn run(&self) -> u32 {
        self.0.runs.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn runs(&self) -> u32 {
        self.0.runs.load(Ordering::SeqCst)
    }

    fn data(&self) -> String {
        self.0.data.lock().unwrap().clone()
    }

    fn set_data(&self, data: &str) {
        *self.0.data.lock().unwrap() = data.to_owned();
    }

    fn holding(&self, held: bool) {
        self.0.held.store(held, Ordering::SeqCst);
    }

    async fn hold(&self) {
        if self.0.held.load(Ordering::SeqCst) {
            self.0.entered.add_permits(1);
            self.0.released.acquire().await.unwrap().forget();
        }
    }

    // Until `count` more handlers stand at `hold`.
    async fn entered(&self, count: u32) {
        let entered = self.0.entered.acquire_many(count);
        let entered = tokio::time::timeout(Duration::from_secs(5), entered).await;
        entered
            .expect("the handlers did not start")
            .unwrap()
            .forget();
    }

    fn release(&self, count: usize) {
        self.0.released.add_permits(count);
    }

    // Until `count` requests are past the pre-processors, and have had time to reach whatever
    // they wait on.
    async fn arrived(&self, count: u32) {
        while self.0.arrived.load(Ordering::SeqCst) < count {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

struct Seen(Probe);

impl Around for Seen {
    async fn around(&self, _: Call, next: Next) -> Reply {
        let reply = next.run().await;
        self.0.0.handled.lock().unwrap().push(reply.handled());
        reply
    }
}

#[processor]
struct Arrivals {
    probe: Probe,
}

impl GlobalPreProcessor for Arrivals {
    async fn run(&self, _: &mut GlobalPreContext<'_>) -> Result<()> {
        self.probe.0.arrived.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[processor]
struct Watch {
    probe: Probe,
}

impl GlobalPostProcessor for Watch {
    async fn run(&self, ctx: &mut GlobalPostContext<'_>) -> Result<()> {
        // Asking who calls here must not keep an answer from being shared.
        let _ = ctx.principal();
        if ctx.route() == "/pipelined" {
            self.probe
                .0
                .seen
                .lock()
                .unwrap()
                .push(ctx.status().as_u16());
        }
        if ctx.header("x-refuse").is_some() {
            ctx.fail(ApiError::new(StatusCode::CONFLICT, "refused afterwards"));
        }
        Ok(())
    }
}

#[processor]
struct Before {
    probe: Probe,
}

impl<E: Endpoint> PreProcessor<E> for Before {
    async fn run(&self, _: &mut PreContext<'_, E>) -> Result<()> {
        self.probe.0.pre.fetch_add(1, Ordering::SeqCst);
        match self.probe.0.closed.load(Ordering::SeqCst) {
            true => Err(ApiError::new(StatusCode::FORBIDDEN, "closed")),
            false => Ok(()),
        }
    }
}

#[processor]
struct After {
    probe: Probe,
}

impl<E: Endpoint> PostProcessor<E> for After {
    async fn run(&self, _: &mut PostContext<'_, E>) -> Result<()> {
        self.probe.0.post.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[request]
struct OpenRequest {
    q: Option<String>,
    #[header("x-tenant")]
    tenant: Option<String>,
}

#[endpoint]
struct Open {
    probe: Probe,
}

impl Endpoint for Open {
    type Request = OpenRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/open").allow_anonymous().output_cache(MINUTE);
    }

    async fn handle(&self, req: OpenRequest) -> Result<String> {
        let (q, tenant) = (req.q.unwrap_or_default(), req.tenant.unwrap_or_default());
        Ok(format!("run {} {q} {tenant}", self.probe.run()))
    }
}

macro_rules! counted {
    ($name:ident, |$c:ident| $configure:expr) => {
        #[endpoint]
        struct $name {
            probe: Probe,
        }

        impl Endpoint for $name {
            type Request = ();
            type Response = String;

            fn configure($c: &mut Config<Self>) {
                $configure;
            }

            async fn handle(&self, _: ()) -> Result<String> {
                Ok(format!("run {}", self.probe.run()))
            }
        }
    };
}

#[request]
struct OrgRequest {
    org: Option<String>,
}

#[endpoint]
struct Org {
    probe: Probe,
}

impl Endpoint for Org {
    type Request = OrgRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/org").allow_anonymous().output_cache(MINUTE);
    }

    async fn handle(&self, req: OrgRequest) -> Result<String> {
        let org = req.org.unwrap_or_default();
        Ok(format!("run {} {org}", self.probe.run()))
    }
}

// As a layer in front of an application may put what a header says into the query.
async fn org_in_query(
    mut request: hworks::axum::extract::Request,
    next: hworks::axum::middleware::Next,
) -> Response {
    let org = request
        .headers()
        .get("x-org")
        .and_then(|org| org.to_str().ok());
    if let Some(org) = org {
        let uri = format!("{}?org={org}", request.uri().path());
        *request.uri_mut() = uri.parse().unwrap();
    }
    next.run(request).await
}

// A body that says how long it is and never gives any of it.
struct Stalled;

impl HttpBody for Stalled {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Bytes>, Infallible>>> {
        Poll::Pending
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(8)
    }
}

#[request]
struct GreetingRequest {
    name: Option<String>,
}

// Asks who calls by hand, which nothing that is built for it shows.
#[processor]
struct Named;

impl PreProcessor<Greeting> for Named {
    async fn run(&self, ctx: &mut PreContext<'_, Greeting>) -> Result<()> {
        if ctx.header("x-unnamed").is_none() {
            let caller = ctx.principal().map(|caller| caller.id().to_owned());
            ctx.request.name = caller;
        }
        Ok(())
    }
}

#[endpoint]
struct Greeting {
    probe: Probe,
}

impl Endpoint for Greeting {
    type Request = GreetingRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/greeting")
            .pre_processor::<Named>()
            .output_cache_with(OutputCache::new(MINUTE).shared());
    }

    async fn handle(&self, req: GreetingRequest) -> Result<String> {
        let run = self.probe.run();
        self.probe.hold().await;
        Ok(format!("run {run} {}", req.name.unwrap_or_default()))
    }
}

#[processor]
struct Signed;

impl PostProcessor<Signature> for Signed {
    async fn run(&self, ctx: &mut PostContext<'_, Signature>) -> Result<()> {
        let caller = ctx.principal();
        if let (Some(caller), Ok(response)) = (caller, &mut ctx.result) {
            response.push_str(caller.id());
        }
        Ok(())
    }
}

#[endpoint]
struct Signature {
    probe: Probe,
}

impl Endpoint for Signature {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/signed")
            .post_processor::<Signed>()
            .output_cache_with(OutputCache::new(MINUTE).shared());
    }

    async fn handle(&self, _: ()) -> Result<String> {
        let run = self.probe.run();
        self.probe.hold().await;
        Ok(format!("run {run} "))
    }
}

#[derive(Default)]
struct Note(String);

#[processor]
struct Noting {
    note: RequestState<Note>,
}

impl GlobalPostProcessor for Noting {
    async fn run(&self, ctx: &mut GlobalPostContext<'_>) -> Result<()> {
        let caller = ctx.principal().map(|caller| caller.id().to_owned());
        self.note.lock().0 = caller.unwrap_or_default();
        Ok(())
    }
}

#[processor]
struct Writes {
    note: RequestState<Note>,
}

impl PostProcessor<Noted> for Writes {
    async fn run(&self, ctx: &mut PostContext<'_, Noted>) -> Result<()> {
        if let Ok(response) = &mut ctx.result {
            response.push_str(&self.note.lock().0);
        }
        Ok(())
    }
}

#[endpoint]
struct Noted {
    probe: Probe,
}

impl Endpoint for Noted {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/noted")
            .post_processor::<Writes>()
            .output_cache_with(OutputCache::new(MINUTE).shared());
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(format!("run {} ", self.probe.run()))
    }
}

counted!(Me, |c| c.get("/me").output_cache(MINUTE));
counted!(Everyone, |c| c
    .get("/everyone")
    .output_cache_with(OutputCache::new(MINUTE).shared()));
counted!(Varied, |c| c
    .get("/varied")
    .allow_anonymous()
    .output_cache_with(
        OutputCache::new(MINUTE).vary_by_header("accept-language")
    ));
counted!(Both, |c| c
    .get("/both")
    .allow_anonymous()
    .cache(MINUTE)
    .output_cache_with(
        OutputCache::new(MINUTE).vary_by_header("accept-language")
    ));
counted!(Short, |c| c
    .get("/short")
    .allow_anonymous()
    .output_cache(Duration::from_secs(1)));
counted!(Throttled, |c| c
    .get("/throttled")
    .allow_anonymous()
    .throttle(2, MINUTE)
    .output_cache(MINUTE));

#[request]
struct TokenedRequest {
    #[claim("jti")]
    jti: Option<String>,
}

#[endpoint]
struct Tokened {
    probe: Probe,
}

impl Endpoint for Tokened {
    type Request = TokenedRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/tokened").output_cache(MINUTE);
    }

    async fn handle(&self, req: TokenedRequest) -> Result<String> {
        let jti = req.jti.unwrap_or_default();
        Ok(format!("run {} {jti}", self.probe.run()))
    }
}

#[endpoint]
struct Personal {
    probe: Probe,
    caller: Principal,
}

impl Endpoint for Personal {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/personal").output_cache(MINUTE);
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(format!("run {} {}", self.probe.run(), self.caller.id()))
    }
}

static SHUT: AtomicBool = AtomicBool::new(false);

fn still_open(_: &str) -> Result<(), ValidationError> {
    match SHUT.load(Ordering::SeqCst) {
        true => Err(ValidationError::new("shut")),
        false => Ok(()),
    }
}

#[request]
struct PipelinedRequest {
    #[validate(custom(function = still_open))]
    q: Option<String>,
}

#[endpoint]
struct Pipelined {
    probe: Probe,
}

impl Endpoint for Pipelined {
    type Request = PipelinedRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/pipelined")
            .roles(["reader"])
            .pre_processor::<Before>()
            .post_processor::<After>()
            .output_cache(MINUTE);
    }

    async fn handle(&self, _: PipelinedRequest) -> Result<String> {
        Ok(format!("run {}", self.probe.run()))
    }
}

#[endpoint]
struct Products {
    probe: Probe,
}

impl Endpoint for Products {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/products")
            .allow_anonymous()
            .output_cache_with(OutputCache::new(MINUTE).tag("products"));
    }

    async fn handle(&self, _: ()) -> Result<String> {
        let (run, data) = (self.probe.run(), self.probe.data());
        self.probe.hold().await;
        Ok(format!("run {run} {data}"))
    }
}

#[request]
struct OddRequest {
    what: String,
}

#[endpoint]
struct Odd {
    probe: Probe,
}

impl Endpoint for Odd {
    type Request = OddRequest;
    type Response = Raw;

    fn configure(c: &mut Config<Self>) {
        c.get("/odd").allow_anonymous().output_cache(MINUTE);
    }

    async fn handle(&self, req: OddRequest) -> Result<Raw> {
        let body = format!("run {}", self.probe.run());
        self.probe.hold().await;
        let with = |name, value: &'static str, body: String| -> Response {
            ([(name, value)], body).into_response()
        };
        let response = match req.what.as_str() {
            "no-store" => with(header::CACHE_CONTROL, "max-age=5, No-Store", body),
            "private" => with(header::CACHE_CONTROL, "private=\"x-a\"", body),
            "no-cache" => with(header::CACHE_CONTROL, "no-cache, max-age=0", body),
            "cookie" => with(header::SET_COOKIE, "a=b", body),
            "vary" => with(header::VARY, "x-other", body),
            "vary-any" => with(header::VARY, "*", body),
            "vary-host" => with(header::VARY, "Host", body),
            "missing" => return Err(ApiError::not_found()),
            "broken" => return Err(ApiError::internal("broken")),
            "accepted" => (StatusCode::ACCEPTED, body).into_response(),
            "stream" => {
                let chunks = [Ok::<_, std::io::Error>(Bytes::from(body))];
                Body::from_stream(futures_util::stream::iter(chunks)).into_response()
            }
            "large" => format!("{body} {}", "x".repeat(1_100_000)).into_response(),
            "medium" => format!("{body} {}", "x".repeat(600)).into_response(),
            "aged" => with(header::AGE, "5", body),
            "stalled" if body == "run 1" => Body::new(Stalled).into_response(),
            _ => body.into_response(),
        };
        Ok(Raw(response))
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Rate {
    code: String,
    value: u32,
}

#[endpoint]
struct Rates {
    cache: Cache,
    probe: Probe,
}

impl Endpoint for Rates {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/rates").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        let load = || async { Ok(format!("run {}", self.probe.run())) };
        self.cache.get_or_set("rates", MINUTE, load).await
    }
}

fn app(probe: &Probe) -> App {
    App::new()
        .jwt(Jwt::hs256(SECRET))
        .without_discovery()
        .service(probe.clone())
        .endpoint::<Open>()
        .endpoint::<Me>()
        .endpoint::<Everyone>()
        .endpoint::<Varied>()
        .endpoint::<Both>()
        .endpoint::<Short>()
        .endpoint::<Throttled>()
        .endpoint::<Tokened>()
        .endpoint::<Personal>()
        .endpoint::<Pipelined>()
        .endpoint::<Products>()
        .endpoint::<Odd>()
        .endpoint::<Rates>()
        .endpoint::<Org>()
        .endpoint::<Greeting>()
        .endpoint::<Signature>()
        .global_pre_processor::<Arrivals>(Order::Before)
        .global_post_processor::<Watch>(Order::After)
        .around(Seen(probe.clone()))
}

async fn start() -> (Probe, TestApp) {
    let probe = Probe::default();
    let app = TestApp::new(app(&probe)).await;
    (probe, app)
}

fn cache(app: &TestApp) -> Cache {
    app.services().get::<Cache>().unwrap()
}

async fn get(app: &TestApp, path: &str) -> TestResponse<Value> {
    app.request(Method::GET, path).send().await
}

async fn get_with(app: &TestApp, path: &str, name: &str, value: &str) -> TestResponse<Value> {
    app.request(Method::GET, path)
        .header(name, value)
        .send()
        .await
}

// The number of the run of `handle` that made the answer.
fn run_in(res: &TestResponse<Value>) -> u32 {
    let text = res.text();
    assert_eq!(res.status(), 200, "{text}");
    let number = text.split("run ").nth(1).expect("no run in the answer");
    let digits = number.split(|c: char| !c.is_ascii_digit()).next();
    digits.unwrap().parse().unwrap()
}

async fn run_of(app: &TestApp, path: &str) -> u32 {
    run_in(&get(app, path).await)
}

fn sent(app: &TestApp, path: &'static str) -> JoinHandle<TestResponse<Value>> {
    let app = app.clone();
    tokio::spawn(async move { get(&app, path).await })
}

async fn answers(sent: Vec<JoinHandle<TestResponse<Value>>>) -> Vec<TestResponse<Value>> {
    let answers = tokio::time::timeout(Duration::from_secs(5), join_all(sent)).await;
    let answers = answers.expect("a request is still waiting");
    answers.into_iter().map(|answer| answer.unwrap()).collect()
}

#[tokio::test]
async fn an_answer_is_kept_for_the_next_request() {
    let (probe, app) = start().await;
    let first = get(&app, "/open?q=a").await;
    let second = get(&app, "/open?q=a").await;
    assert_eq!((run_in(&first), run_in(&second)), (1, 1));
    assert_eq!(first.text(), second.text());
    // `handle` ran for the first only.
    assert_eq!(*probe.0.handled.lock().unwrap(), [true, false]);
    assert_eq!(first.header("age"), None);
    assert_eq!(second.header("age"), Some("0"));
    let types = [&first, &second].map(|res| res.header("content-type"));
    assert_eq!(types[0], types[1]);
    assert_eq!(probe.runs(), 1);
    // Another `TestApp` has a store of its own.
    let (_, other) = start().await;
    assert_eq!(get(&other, "/open?q=a").await.header("age"), None);
}

#[tokio::test]
async fn no_one_gets_an_answer_made_for_someone_else() {
    let (_, app) = start().await;
    let ann = app.as_user(Principal::new("ann"));
    let bob = app.as_user(Principal::new("bob"));
    for (caller, run) in [(&ann, 1), (&bob, 2), (&ann, 1), (&bob, 2)] {
        assert_eq!(run_of(caller, "/me").await, run);
    }
    // On an anonymous endpoint too, a guest and each caller are apart.
    for (caller, run) in [(&app, 3), (&ann, 4), (&bob, 5), (&app, 3), (&ann, 4)] {
        assert_eq!(run_of(caller, "/open").await, run);
    }
    assert_eq!(run_of(&ann, "/personal").await, 6);
    let theirs = get(&bob, "/personal").await;
    assert_eq!(theirs.body().as_str(), Some("run 7 bob"));
    // Credentials that sign no one in may still be read by a processor.
    let with = |value| get_with(&app, "/open", "authorization", value);
    assert_eq!(run_in(&with("Token a").await), 8);
    assert_eq!(run_in(&with("Token b").await), 9);
    assert_eq!(run_in(&with("Token a").await), 8);
    assert_eq!(run_of(&app, "/open").await, 3);
}

#[tokio::test]
async fn a_caller_whose_rights_changed_gets_a_new_answer() {
    let (_, app) = start().await;
    let ann = || Principal::new("ann").role("reader");
    let of = |principal| {
        let app = app.clone();
        async move { run_of(&app.as_user(principal), "/me").await }
    };
    assert_eq!(of(ann()).await, 1);
    assert_eq!(of(ann().role("admin")).await, 2);
    assert_eq!(of(ann().permission("edit")).await, 3);
    assert_eq!(of(ann().claim("tenant", "one")).await, 4);
    assert_eq!(of(ann().claim("tenant", "two")).await, 5);
    assert_eq!(of(ann()).await, 1);
    // The order of the roles says nothing.
    assert_eq!(of(ann().role("admin")).await, 2);
    assert_eq!(
        of(Principal::new("ann").role("admin").role("reader")).await,
        2
    );
    // What only tells one token from another is left out.
    assert_eq!(of(ann().claim("jti", "first").claim("nbf", 1)).await, 1);
    assert_eq!(of(ann().claim("jti", "second")).await, 1);
    // Unless the request reads it.
    let tokened = |jti| app.as_user(ann().claim("jti", jti));
    assert_eq!(run_of(&tokened("first"), "/tokened").await, 6);
    assert_eq!(run_of(&tokened("second"), "/tokened").await, 7);
    assert_eq!(run_of(&tokened("first"), "/tokened").await, 6);
}

#[tokio::test]
async fn the_request_decides_which_answer_it_gets() {
    let (_, app) = start().await;
    assert_eq!(run_of(&app, "/open?q=a").await, 1);
    assert_eq!(run_of(&app, "/open?q=b").await, 2);
    assert_eq!(run_of(&app, "/open").await, 3);
    assert_eq!(run_of(&app, "/open?q=a").await, 1);
    let tenant = |name| get_with(&app, "/open?q=a", "x-tenant", name);
    assert_eq!(run_in(&tenant("one").await), 4);
    assert_eq!(run_in(&tenant("two").await), 5);
    assert_eq!(run_in(&tenant("one").await), 4);
    let other = get_with(&app, "/open?q=a", "x-other", "anything").await;
    assert_eq!(run_in(&other), 1);
    let host = get_with(&app, "/open?q=a", "host", "other.example").await;
    assert_eq!(run_in(&host), 6);

    let language = |name| get_with(&app, "/varied", "accept-language", name);
    assert_eq!(run_in(&language("en").await), 7);
    assert_eq!(run_in(&language("fr").await), 8);
    assert_eq!(run_in(&language("en").await), 7);
    let other = get_with(&app, "/varied", "x-other", "anything").await;
    assert_eq!(run_in(&other), 9);
    assert_eq!(run_of(&app, "/varied").await, 9);
}

#[tokio::test]
async fn head_and_get_are_answered_apart() {
    let (probe, app) = start().await;
    let head = |path| app.request(Method::HEAD, path).send();
    assert_eq!(run_of(&app, "/open?q=a").await, 1);
    let res = head("/open?q=a").await;
    assert_eq!((res.status(), res.text().as_str()), (StatusCode::OK, ""));
    assert_eq!(probe.runs(), 2);
    assert_eq!(run_of(&app, "/open?q=a").await, 1);
    // What a HEAD left is not what a GET is given.
    assert_eq!(head("/open?q=b").await.status(), 200);
    assert_eq!(run_of(&app, "/open?q=b").await, 4);
}

#[tokio::test]
async fn a_shared_answer_is_for_everyone_who_passes_the_access_check() {
    let (probe, app) = start().await;
    assert_eq!(get(&app, "/everyone").await.status(), 401);
    let ann = app.as_user(Principal::new("ann"));
    let bob = app.as_user(Principal::new("bob").role("admin"));
    assert_eq!(run_of(&ann, "/everyone").await, 1);
    assert_eq!(run_of(&bob, "/everyone").await, 1);
    assert_eq!(get(&app, "/everyone").await.status(), 401);
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn everything_before_handle_runs_on_a_hit() {
    let (probe, app) = start().await;
    let reader = app.as_user(Principal::new("ann").role("reader"));
    let counted = || {
        let state = &probe.0;
        let pre = state.pre.load(Ordering::SeqCst);
        (probe.runs(), pre, state.post.load(Ordering::SeqCst))
    };
    assert_eq!(run_of(&reader, "/pipelined?q=x").await, 1);
    assert_eq!(run_of(&reader, "/pipelined?q=x").await, 1);
    // `handle` and the endpoint's post-processor ran once, its pre-processor twice.
    assert_eq!(counted(), (1, 2, 1));

    // Sign-in and the access check.
    assert_eq!(get(&app, "/pipelined?q=x").await.status(), 401);
    let other = app.as_user(Principal::new("ann"));
    assert_eq!(get(&other, "/pipelined?q=x").await.status(), 403);

    // Validation.
    SHUT.store(true, Ordering::SeqCst);
    assert_eq!(get(&reader, "/pipelined?q=x").await.status(), 400);
    SHUT.store(false, Ordering::SeqCst);

    // A pre-processor.
    probe.0.closed.store(true, Ordering::SeqCst);
    assert_eq!(get(&reader, "/pipelined?q=x").await.status(), 403);
    probe.0.closed.store(false, Ordering::SeqCst);

    // A global post-processor sees the stored status, and may still refuse.
    probe.0.seen.lock().unwrap().clear();
    let refused = get_with(&reader, "/pipelined?q=x", "x-refuse", "yes").await;
    assert_eq!(refused.status(), 409);
    assert_eq!(*probe.0.seen.lock().unwrap(), [200]);
    assert_eq!(run_of(&reader, "/pipelined?q=x").await, 1);
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn a_hit_counts_against_the_rate_limit() {
    let (probe, app) = start().await;
    assert_eq!(run_of(&app, "/throttled").await, 1);
    assert_eq!(run_of(&app, "/throttled").await, 1);
    assert_eq!(get(&app, "/throttled").await.status(), 429);
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn a_client_cannot_get_past_a_stored_answer() {
    let (probe, app) = start().await;
    assert_eq!(run_of(&app, "/open").await, 1);
    for (name, value) in [
        ("cache-control", "no-cache"),
        ("cache-control", "no-store, max-age=0"),
        ("pragma", "no-cache"),
    ] {
        assert_eq!(run_in(&get_with(&app, "/open", name, value).await), 1);
    }
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn an_answer_that_is_not_for_keeping_is_made_again() {
    let (_, app) = start().await;
    for what in [
        "no-store", "private", "cookie", "vary", "vary-any", "stream", "large",
    ] {
        let path = format!("/odd?what={what}");
        let (first, second) = (get(&app, &path).await, get(&app, &path).await);
        assert_ne!(run_in(&first), run_in(&second), "{what}");
    }
    for (what, status) in [("missing", 404), ("broken", 500), ("accepted", 202)] {
        let path = format!("/odd?what={what}");
        let (first, second) = (get(&app, &path).await, get(&app, &path).await);
        assert_eq!(first.status(), status);
        assert_eq!(second.status(), status);
        assert_eq!(second.header("age"), None, "{what}");
    }
    for what in ["plain", "no-cache", "vary-host", "medium"] {
        let path = format!("/odd?what={what}");
        let (first, second) = (get(&app, &path).await, get(&app, &path).await);
        assert_eq!(run_in(&first), run_in(&second), "{what}");
        assert_eq!(first.text(), second.text(), "{what}");
    }
}

#[tokio::test]
async fn the_entry_limit_can_be_set() {
    let probe = Probe::default();
    let storage = CacheStorage::memory().max_entry_size(500);
    let app = TestApp::new(app(&probe).cache_storage(storage)).await;
    let path = "/odd?what=medium";
    assert_ne!(run_of(&app, path).await, run_of(&app, path).await);
    let path = "/odd?what=plain";
    assert_eq!(run_of(&app, path).await, run_of(&app, path).await);

    let cache = cache(&app);
    cache.set("k", "small", MINUTE).await.unwrap();
    assert_eq!(cache.get::<String>("k").await.unwrap().unwrap(), "small");
    // What is too large takes what was there with it.
    cache.set("k", &"x".repeat(600), MINUTE).await.unwrap();
    assert_eq!(cache.get::<String>("k").await.unwrap(), None);
    // The key counts too.
    let long = "k".repeat(600);
    cache.set(&long, "small", MINUTE).await.unwrap();
    assert_eq!(cache.get::<String>(&long).await.unwrap(), None);
}

#[tokio::test]
async fn many_different_queries_cannot_fill_the_memory() {
    let probe = Probe::default();
    let storage = CacheStorage::memory().max_size(40_000);
    let app = TestApp::new(app(&probe).cache_storage(storage)).await;
    let filler = "x".repeat(900);
    for _ in 0..2 {
        for i in 0..300 {
            run_of(&app, &format!("/open?q={filler}{i}")).await;
        }
    }
    // Some thirty answers fit, and what waits to be counted is a little more: without a bound
    // the second round would run nothing.
    assert!(probe.runs() > 450, "{}", probe.runs());
}

#[tokio::test]
async fn c_cache_and_output_cache_work_together() {
    let (probe, app) = start().await;
    let first = get(&app, "/both").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let second = get(&app, "/both").await;
    assert_eq!((run_in(&first), run_in(&second)), (1, 1));
    for res in [&first, &second] {
        assert_eq!(res.header("cache-control"), Some("public, max-age=60"));
        let headers = res.headers();
        assert_eq!(headers.get_all("cache-control").iter().count(), 1);
        let vary: Vec<_> = headers.get_all("vary").iter().collect();
        assert_eq!(vary, ["authorization", "accept-language"]);
    }
    // So that a client does not count the minute from now.
    assert_eq!(first.header("age"), None);
    assert_eq!(second.header("age"), Some("1"));
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn an_answer_is_made_again_once_its_lifetime_has_passed() {
    let (_, app) = start().await;
    assert_eq!(run_of(&app, "/short").await, 1);
    assert_eq!(run_of(&app, "/short").await, 1);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(run_of(&app, "/short").await, 2);
}

#[tokio::test]
async fn evicting_a_tag_makes_the_answer_again() {
    let (probe, app) = start().await;
    let body = |res: TestResponse<Value>| res.body().as_str().unwrap().to_owned();
    assert_eq!(body(get(&app, "/products").await), "run 1 v1");
    probe.set_data("v2");
    assert_eq!(body(get(&app, "/products").await), "run 1 v1");
    cache(&app).evict_tag("others").await.unwrap();
    assert_eq!(body(get(&app, "/products").await), "run 1 v1");
    cache(&app).evict_tag("products").await.unwrap();
    assert_eq!(body(get(&app, "/products").await), "run 2 v2");
    assert_eq!(body(get(&app, "/products").await), "run 2 v2");
}

#[tokio::test]
async fn an_answer_made_before_an_eviction_is_not_served_after_it() {
    let (probe, app) = start().await;
    probe.holding(true);
    let first = sent(&app, "/products");
    probe.entered(1).await;
    probe.set_data("v2");
    cache(&app).evict_tag("products").await.unwrap();
    probe.holding(false);
    probe.release(1);
    let first = answers(vec![first]).await;
    assert_eq!(first[0].body().as_str(), Some("run 1 v1"));
    let next = get(&app, "/products").await;
    assert_eq!(next.body().as_str(), Some("run 2 v2"));
}

#[tokio::test]
async fn a_request_after_an_eviction_does_not_wait_for_an_older_one() {
    let (probe, app) = start().await;
    probe.holding(true);
    let first = sent(&app, "/products");
    probe.entered(1).await;
    probe.set_data("v2");
    cache(&app).evict_tag("products").await.unwrap();
    let second = sent(&app, "/products");
    probe.entered(1).await;
    probe.release(2);
    let both = answers(vec![first, second]).await;
    assert_eq!(both[0].body().as_str(), Some("run 1 v1"));
    assert_eq!(both[1].body().as_str(), Some("run 2 v2"));
    let next = get(&app, "/products").await;
    assert_eq!(next.body().as_str(), Some("run 2 v2"));
}

#[tokio::test]
async fn requests_for_a_missing_answer_run_handle_once() {
    let (probe, app) = start().await;
    probe.holding(true);
    let first = sent(&app, "/products");
    probe.entered(1).await;
    let others: Vec<_> = (0..9).map(|_| sent(&app, "/products")).collect();
    probe.arrived(10).await;
    assert_eq!(probe.runs(), 1);
    probe.release(1);
    let all = answers([first].into_iter().chain(others).collect()).await;
    for res in &all {
        assert_eq!(run_in(res), 1);
    }
    assert_eq!(all[9].header("age"), Some("0"));
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn waiting_requests_go_on_together_when_the_first_client_leaves() {
    let (probe, app) = start().await;
    probe.holding(true);
    let first = sent(&app, "/products");
    probe.entered(1).await;
    let others: Vec<_> = (0..5).map(|_| sent(&app, "/products")).collect();
    probe.arrived(6).await;
    assert_eq!(probe.runs(), 1);
    first.abort();
    assert!(first.await.is_err());
    // All five are in `handle` at once: none waits for another.
    probe.entered(5).await;
    probe.release(5);
    let all = answers(others).await;
    let mut runs: Vec<u32> = all.iter().map(run_in).collect();
    runs.sort_unstable();
    assert_eq!(runs, [2, 3, 4, 5, 6]);
    probe.holding(false);
    assert!(runs.contains(&run_of(&app, "/products").await));
}

#[tokio::test]
async fn waiting_requests_go_on_together_when_the_first_answer_cannot_be_kept() {
    for (what, status) in [("no-store", 200), ("broken", 500), ("cookie", 200)] {
        let (probe, app) = start().await;
        let path = format!("/odd?what={what}").leak();
        probe.holding(true);
        let first = sent(&app, path);
        probe.entered(1).await;
        let others: Vec<_> = (0..5).map(|_| sent(&app, path)).collect();
        probe.arrived(6).await;
        assert_eq!(probe.runs(), 1, "{what}");
        probe.release(1);
        assert_eq!(answers(vec![first]).await[0].status(), status);
        probe.entered(5).await;
        probe.release(5);
        for res in answers(others).await {
            assert_eq!(res.status(), status, "{what}");
        }
        assert_eq!(probe.runs(), 6, "{what}");
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Trouble {
    #[default]
    None,
    Fail,
    // Reads answer, writes and removals fail.
    FailWrites,
    Panic,
    Hang,
}

// A store of the application's own, in a map. It ignores lifetimes.
#[derive(Clone, Default)]
struct Shelf(Arc<Shelves>);

#[derive(Default)]
struct Shelves {
    entries: Mutex<HashMap<String, Bytes>>,
    lifetimes: Mutex<HashMap<String, Duration>>,
    gets: AtomicU32,
    holds: Mutex<HashMap<&'static str, Hold>>,
    trouble: Mutex<Trouble>,
}

// What the next call of one kind waits for.
#[derive(Clone)]
struct Hold {
    entered: Arc<Semaphore>,
    released: Arc<Semaphore>,
}

impl Hold {
    async fn entered(&self) {
        let entered = tokio::time::timeout(Duration::from_secs(5), self.entered.acquire()).await;
        entered.expect("the store was not called").unwrap().forget();
    }

    fn release(&self) {
        self.released.add_permits(1);
    }
}

impl Shelf {
    fn trouble(&self, trouble: Trouble) {
        *self.0.trouble.lock().unwrap() = trouble;
    }

    fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.0.entries.lock().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    }

    fn lose(&self, prefix: &str) {
        let mut entries = self.0.entries.lock().unwrap();
        entries.retain(|key, _| !key.starts_with(prefix));
    }

    fn lifetime(&self, key: &str) -> Duration {
        self.0.lifetimes.lock().unwrap()[key]
    }

    fn gets(&self) -> u32 {
        self.0.gets.load(Ordering::SeqCst)
    }

    // Holds the next call of `call`: a "get" after it has read, a "set" or a "remove" before it
    // does anything.
    fn hold(&self, call: &'static str) -> Hold {
        let hold = Hold {
            entered: Arc::new(Semaphore::new(0)),
            released: Arc::new(Semaphore::new(0)),
        };
        self.0.holds.lock().unwrap().insert(call, hold.clone());
        hold
    }

    async fn stop(&self, call: &'static str) {
        let hold = self.0.holds.lock().unwrap().remove(call);
        if let Some(hold) = hold {
            hold.entered.add_permits(1);
            hold.released.acquire().await.unwrap().forget();
        }
    }

    async fn answer(&self, writing: bool) -> Result<()> {
        let trouble = *self.0.trouble.lock().unwrap();
        match trouble {
            Trouble::None => Ok(()),
            Trouble::FailWrites if !writing => Ok(()),
            Trouble::Fail | Trouble::FailWrites => Err(ApiError::internal("the shelf is broken")),
            Trouble::Panic => panic!("the shelf fell"),
            Trouble::Hang => std::future::pending().await,
        }
    }
}

impl CacheStore for Shelf {
    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        self.0.gets.fetch_add(1, Ordering::SeqCst);
        self.answer(false).await?;
        let value = self.0.entries.lock().unwrap().get(key).cloned();
        self.stop("get").await;
        Ok(value)
    }

    async fn set(&self, key: &str, value: Bytes, ttl: Duration) -> Result<()> {
        self.answer(true).await?;
        self.stop("set").await;
        let mut lifetimes = self.0.lifetimes.lock().unwrap();
        lifetimes.insert(key.to_owned(), ttl);
        let mut entries = self.0.entries.lock().unwrap();
        entries.insert(key.to_owned(), value);
        Ok(())
    }

    async fn remove(&self, key: &str) -> Result<()> {
        self.answer(true).await?;
        self.stop("remove").await;
        self.0.entries.lock().unwrap().remove(key);
        Ok(())
    }
}

async fn shelved() -> (Probe, Shelf, TestApp) {
    let (probe, shelf) = (Probe::default(), Shelf::default());
    let storage = CacheStorage::custom(shelf.clone());
    let app = TestApp::new(app(&probe).cache_storage(storage)).await;
    (probe, shelf, app)
}

#[tokio::test]
async fn an_application_can_bring_its_own_store() {
    let (probe, shelf, app) = shelved().await;
    assert_eq!(run_of(&app, "/products").await, 1);
    assert_eq!(run_of(&app, "/products").await, 1);
    cache(&app).set("products", &1, MINUTE).await.unwrap();
    let keys = shelf.keys();
    assert_eq!(keys.len(), 3, "{keys:?}");
    assert!(keys[0].starts_with("response:"), "{keys:?}");
    assert_eq!(keys[1..], ["tag:products", "value:products"]);
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn a_key_of_the_service_reaches_no_response_and_no_tag() {
    let (probe, shelf, app) = shelved().await;
    assert_eq!(run_of(&app, "/products").await, 1);
    let response = shelf.keys().remove(0);
    let cache = cache(&app);
    for key in [response.as_str(), "tag:products"] {
        cache.set(key, "forged", MINUTE).await.unwrap();
        assert_eq!(run_of(&app, "/products").await, 1, "{key}");
        cache.remove(key).await.unwrap();
        assert_eq!(run_of(&app, "/products").await, 1, "{key}");
        assert_eq!(cache.get::<String>(key).await.unwrap(), None);
    }
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn a_lost_tag_version_can_only_cause_a_miss() {
    let (_, shelf, app) = shelved().await;
    let cache = cache(&app);
    let tagged = cache.tagged(["rates"]);
    tagged.set("k", &1, MINUTE).await.unwrap();
    assert_eq!(run_of(&app, "/products").await, 1);
    shelf.lose("tag:");
    assert_eq!(cache.get::<u32>("k").await.unwrap(), None);
    assert_eq!(run_of(&app, "/products").await, 2);
    assert_eq!(run_of(&app, "/products").await, 2);
}

thread_local! {
    static LINES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

// What this thread logs from now on.
fn logged() -> impl Fn() -> Vec<String> {
    static SET: Once = Once::new();
    SET.call_once(|| tracing::subscriber::set_global_default(Log).unwrap());
    LINES.with_borrow_mut(Vec::clear);
    || LINES.with_borrow(Clone::clone)
}

// Keeps the lines each thread logs apart. It is set for the whole process: with a subscriber of
// one thread only, a test without one can switch a line off for all.
struct Log;

impl tracing::Subscriber for Log {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Message(String);
        impl Visit for Message {
            fn record_debug(&mut self, _: &Field, value: &dyn fmt::Debug) {
                self.0.push_str(&format!("{value:?}"));
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        LINES.with_borrow_mut(|lines| lines.push(message.0));
    }

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

#[tokio::test]
async fn a_failing_store_is_a_miss_and_never_fails_a_request() {
    let logged = logged();
    let (probe, shelf, app) = shelved().await;
    let cache = cache(&app);
    assert_eq!(run_of(&app, "/products").await, 1);
    shelf.trouble(Trouble::Fail);
    assert_eq!(run_of(&app, "/products").await, 2);
    assert_eq!(run_of(&app.as_user(Principal::new("u")), "/me").await, 3);
    assert_eq!(cache.get::<String>("secret-key").await.unwrap(), None);
    let unstored = cache.set("secret-key", "secret-value", MINUTE).await;
    assert_eq!(unstored.unwrap_err().status(), 500);
    let loaded = cache.get_or_set("secret-key", MINUTE, || async { Ok(7) });
    assert_eq!(loaded.await.unwrap(), 7);
    let tagged = cache.tagged(["secret-tag"]);
    let loaded = tagged.get_or_set("secret-key", MINUTE, || async { Ok(8) });
    assert_eq!(loaded.await.unwrap(), 8);
    assert_eq!(probe.runs(), 3);

    // What drops something says when it did not.
    let removed = cache.remove("secret-key").await.unwrap_err();
    let evicted = cache.evict_tag("products").await.unwrap_err();
    for error in [removed, evicted] {
        assert_eq!(error.status(), 500);
    }

    let lines = logged();
    let failures: Vec<_> = lines.iter().filter(|line| line.contains("cache")).collect();
    assert_eq!(failures.len(), 1, "once: {failures:?}");
    assert!(failures[0].contains("the shelf is broken"), "{failures:?}");
    for line in &lines {
        for content in ["secret-", "response:", "value:", "run "] {
            assert!(!line.contains(content), "{line}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_store_that_hangs_or_panics_is_a_miss() {
    let (probe, shelf, app) = shelved().await;
    for (trouble, run) in [(Trouble::Hang, 1), (Trouble::Panic, 2)] {
        shelf.trouble(trouble);
        assert_eq!(run_of(&app, "/products").await, run);
        assert_eq!(cache(&app).get::<u32>("k").await.unwrap(), None);
        assert!(cache(&app).remove("k").await.is_err());
    }
    assert_eq!(probe.runs(), 2);
}

#[tokio::test]
async fn values_are_kept_until_removed_or_expired() {
    let (_, app) = start().await;
    let cache = cache(&app);
    let rate = Rate {
        code: "eur".into(),
        value: 3,
    };
    assert_eq!(cache.get::<Rate>("rate").await.unwrap(), None);
    cache.set("rate", &rate, MINUTE).await.unwrap();
    assert_eq!(cache.get::<Rate>("rate").await.unwrap(), Some(rate));
    // Kept as another type, it is not there.
    assert_eq!(cache.get::<u32>("rate").await.unwrap(), None);
    cache.set("rate", &1u32, MINUTE).await.unwrap();
    assert_eq!(cache.get::<u32>("rate").await.unwrap(), Some(1));
    cache.remove("rate").await.unwrap();
    assert_eq!(cache.get::<u32>("rate").await.unwrap(), None);

    let brief = Duration::from_millis(200);
    cache.set("brief", &1, brief).await.unwrap();
    cache.set("kept", &1, brief).await.unwrap();
    // A value written over another has the newer lifetime.
    cache.set("kept", &2, MINUTE).await.unwrap();
    cache.set("never", &1, MINUTE).await.unwrap();
    cache.set("never", &1, Duration::ZERO).await.unwrap();
    assert_eq!(cache.get::<u32>("never").await.unwrap(), None);
    assert_eq!(cache.get::<u32>("brief").await.unwrap(), Some(1));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(cache.get::<u32>("brief").await.unwrap(), None);
    assert_eq!(cache.get::<u32>("kept").await.unwrap(), Some(2));
}

#[tokio::test]
async fn the_service_is_injected() {
    let (probe, app) = start().await;
    assert_eq!(run_of(&app, "/rates").await, 1);
    assert_eq!(run_of(&app, "/rates").await, 1);
    let kept = cache(&app).get::<String>("rates").await.unwrap();
    assert_eq!(kept.as_deref(), Some("run 1"));
    assert_eq!(probe.runs(), 1);
}

// Starts `get_or_set` of "key" with a `load` that stops at `hold`.
fn loading(cache: &Cache, probe: &Probe, value: u32) -> JoinHandle<Result<u32>> {
    let (cache, probe) = (cache.clone(), probe.clone());
    tokio::spawn(async move {
        let load = || async {
            probe.run();
            probe.hold().await;
            Ok(value)
        };
        cache.get_or_set("key", MINUTE, load).await
    })
}

async fn loaded(loading: Vec<JoinHandle<Result<u32>>>) -> Vec<u32> {
    let all = tokio::time::timeout(Duration::from_secs(5), join_all(loading)).await;
    let all = all.expect("a caller is still waiting");
    all.into_iter().map(|one| one.unwrap().unwrap()).collect()
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn a_missing_value_is_computed_by_one_caller() {
    let (probe, app) = start().await;
    let cache = cache(&app);
    probe.holding(true);
    let first = loading(&cache, &probe, 1);
    probe.entered(1).await;
    let others: Vec<_> = (2..10).map(|v| loading(&cache, &probe, v)).collect();
    settle().await;
    probe.release(1);
    let all = loaded([first].into_iter().chain(others).collect()).await;
    assert_eq!(all, [1; 9]);
    assert_eq!(probe.runs(), 1);
}

#[tokio::test]
async fn waiting_callers_go_on_together_when_the_first_one_leaves() {
    let (probe, app) = start().await;
    let cache = cache(&app);
    probe.holding(true);
    let first = loading(&cache, &probe, 1);
    probe.entered(1).await;
    let others: Vec<_> = (2..6).map(|v| loading(&cache, &probe, v)).collect();
    settle().await;
    first.abort();
    probe.entered(4).await;
    probe.release(4);
    assert_eq!(loaded(others).await, [2, 3, 4, 5]);
}

#[tokio::test]
async fn an_error_is_returned_and_never_stored() {
    let (probe, app) = start().await;
    let cache = cache(&app);
    for _ in 0..2 {
        let load = || async {
            probe.run();
            Err::<u32, _>(ApiError::not_found())
        };
        let error = cache.get_or_set("key", MINUTE, load).await.unwrap_err();
        assert_eq!(error.status(), 404);
    }
    assert_eq!(probe.runs(), 2);
    assert_eq!(cache.get::<u32>("key").await.unwrap(), None);
}

#[tokio::test]
async fn a_remove_while_a_value_is_computed_wins() {
    let (probe, app) = start().await;
    let cache = cache(&app);
    probe.holding(true);
    let first = loading(&cache, &probe, 1);
    probe.entered(1).await;
    cache.remove("key").await.unwrap();
    // Nor does a caller that comes after it wait for the older value.
    let second = loading(&cache, &probe, 2);
    probe.entered(1).await;
    cache.remove("key").await.unwrap();
    probe.release(2);
    assert_eq!(loaded(vec![first, second]).await, [1, 2]);
    assert_eq!(cache.get::<u32>("key").await.unwrap(), None);
}

#[tokio::test]
async fn a_set_while_a_value_is_computed_wins() {
    let (probe, app) = start().await;
    let cache = cache(&app);
    probe.holding(true);
    let first = loading(&cache, &probe, 1);
    probe.entered(1).await;
    cache.set("key", &7, MINUTE).await.unwrap();
    probe.release(1);
    assert_eq!(loaded(vec![first]).await, [1]);
    assert_eq!(cache.get::<u32>("key").await.unwrap(), Some(7));
}

#[tokio::test]
async fn evicting_a_tag_drops_the_values_tagged_with_it() {
    let (probe, app) = start().await;
    let cache = cache(&app);
    let products = cache.tagged(["products"]);
    let both = products.tagged(["prices"]);
    products.set("one", &1, MINUTE).await.unwrap();
    both.set("two", &2, MINUTE).await.unwrap();
    cache.set("three", &3, MINUTE).await.unwrap();
    let kept = async || {
        let mut kept = Vec::new();
        for key in ["one", "two", "three"] {
            kept.push(cache.get::<u32>(key).await.unwrap());
        }
        kept
    };
    assert_eq!(kept().await, [Some(1), Some(2), Some(3)]);
    cache.evict_tag("prices").await.unwrap();
    assert_eq!(kept().await, [Some(1), None, Some(3)]);
    cache.evict_tag("products").await.unwrap();
    assert_eq!(kept().await, [None, None, Some(3)]);

    // Evicted while `load` runs, what it gives is not found afterwards.
    probe.holding(true);
    let tagged = products.clone();
    let inner = probe.clone();
    let first = tokio::spawn(async move {
        let load = || async {
            inner.hold().await;
            Ok(4)
        };
        tagged.get_or_set("four", MINUTE, load).await
    });
    probe.entered(1).await;
    cache.evict_tag("products").await.unwrap();
    probe.release(1);
    assert_eq!(loaded(vec![first]).await, [4]);
    assert_eq!(cache.get::<u32>("four").await.unwrap(), None);
}

#[dto]
struct Line {
    text: String,
}

#[endpoint]
struct Posted;

impl Endpoint for Posted {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/posted").allow_anonymous().output_cache(MINUTE);
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok("ok".into())
    }
}

#[endpoint]
struct Streamed;

impl Endpoint for Streamed {
    type Request = ();
    type Response = EventStream<Line>;

    fn configure(c: &mut Config<Self>) {
        c.get("/streamed").allow_anonymous().output_cache(MINUTE);
    }

    async fn handle(&self, _: ()) -> Result<EventStream<Line>> {
        Ok(EventStream::new("line", |_| async { Ok(()) }))
    }
}

counted!(Twice, |c| c.get("/twice").idempotent().output_cache(MINUTE));
counted!(Brief, |c| c
    .get("/brief")
    .output_cache(Duration::from_millis(500)));
counted!(Misnamed, |c| c.get("/misnamed").output_cache_with(
    OutputCache::new(MINUTE).vary_by_header("two words")
));

fn problems(app: App) -> Vec<String> {
    app.assemble().problems().to_vec()
}

fn bare() -> App {
    App::new()
        .jwt(Jwt::hs256(SECRET))
        .without_discovery()
        .service(Probe::default())
}

#[test]
fn a_cache_that_cannot_work_stops_the_start() {
    let app = bare()
        .endpoint::<Posted>()
        .endpoint::<Streamed>()
        .endpoint::<Twice>()
        .endpoint::<Brief>()
        .endpoint::<Misnamed>();
    assert_eq!(
        problems(app),
        [
            "`Brief` caches its output for less than a second: give c.output_cache one second or \
             more",
            "`Misnamed` varies its cached output by \"two words\", which is not a header name: \
             give vary_by_header names such as \"accept-language\"",
            "`Posted` caches its output, but it is a POST endpoint: only GET endpoints can be \
             cached, so remove c.output_cache or c.output_cache_with",
            "`Streamed` caches its output, but its response `EventStream<Line>` cannot be stored \
             and sent again: remove c.output_cache or use another response type",
            "`Twice` is idempotent and caches its output: remove idempotent() or c.output_cache",
        ]
    );

    let none = CacheStorage::memory().max_size(0).max_entry_size(0);
    assert_eq!(
        problems(bare().cache_storage(none)),
        [
            "App::cache_storage: max_size(0) would keep nothing: give it a size in bytes",
            "App::cache_storage: max_entry_size(0) would keep nothing: give it a size in bytes",
        ]
    );
    let bounded = CacheStorage::custom(Shelf::default()).max_size(1024);
    assert_eq!(
        problems(bare().cache_storage(bounded)),
        [
            "App::cache_storage: max_size bounds the memory store, and a custom store has its own \
             bound: remove max_size"
        ]
    );
}

#[request]
struct TeamRequest {
    #[claim("team")]
    team: Option<String>,
}

#[endpoint]
struct ByClaim;

impl Endpoint for ByClaim {
    type Request = TeamRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/by-claim")
            .output_cache_with(OutputCache::new(MINUTE).shared());
    }

    async fn handle(&self, req: TeamRequest) -> Result<String> {
        Ok(req.team.unwrap_or_default())
    }
}

#[endpoint]
struct ByPrincipal {
    caller: Option<Principal>,
}

impl Endpoint for ByPrincipal {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/by-principal")
            .allow_anonymous()
            .output_cache_with(OutputCache::new(MINUTE).shared());
    }

    async fn handle(&self, _: ()) -> Result<String> {
        let id = self.caller.as_ref().map(|caller| caller.id());
        Ok(id.unwrap_or_default().to_owned())
    }
}

#[processor]
struct Greets {
    user: Principal,
}

impl<E: Endpoint> PreProcessor<E> for Greets {
    async fn run(&self, _: &mut PreContext<'_, E>) -> Result<()> {
        let _ = &self.user;
        Ok(())
    }
}

impl<E: Endpoint> PostProcessor<E> for Greets {
    async fn run(&self, _: &mut PostContext<'_, E>) -> Result<()> {
        Ok(())
    }
}

impl GlobalPreProcessor for Greets {
    async fn run(&self, _: &mut GlobalPreContext<'_>) -> Result<()> {
        Ok(())
    }
}

impl GlobalPostProcessor for Greets {
    async fn run(&self, _: &mut GlobalPostContext<'_>) -> Result<()> {
        Ok(())
    }
}

counted!(ByPre, |c| c
    .get("/by-pre")
    .pre_processor::<Greets>()
    .output_cache_with(OutputCache::new(MINUTE).shared()));
counted!(ByPost, |c| c
    .get("/by-post")
    .post_processor::<Greets>()
    .output_cache_with(OutputCache::new(MINUTE).shared()));
counted!(OwnToEach, |c| c
    .get("/own-to-each")
    .pre_processor::<Greets>()
    .output_cache(MINUTE));

#[test]
fn an_answer_that_may_depend_on_the_caller_cannot_be_shared() {
    let app = bare()
        .endpoint::<ByClaim>()
        .endpoint::<ByPrincipal>()
        .endpoint::<ByPre>()
        .endpoint::<ByPost>()
        .endpoint::<OwnToEach>()
        .endpoint::<Personal>();
    let shares = "shares its cached output between callers, but";
    assert_eq!(
        problems(app),
        [
            format!(
                "`ByClaim` {shares} the field `team` of `TeamRequest` is a claim of the caller: \
                 remove shared()"
            ),
            format!(
                "`ByPost` {shares} `Greets` takes the signed-in caller into `user`: remove \
                 shared()"
            ),
            format!(
                "`ByPre` {shares} `Greets` takes the signed-in caller into `user`: remove \
                 shared()"
            ),
            format!(
                "`ByPrincipal` {shares} `ByPrincipal` takes the signed-in caller into `caller`: \
                 remove shared()"
            ),
        ]
    );

    let app = bare()
        .endpoint::<Everyone>()
        .global_pre_processor::<Greets>(Order::Before);
    assert_eq!(
        problems(app),
        [format!(
            "`Everyone` {shares} every request runs `Greets`, which takes the signed-in caller \
             into `user`: remove shared()"
        )]
    );

    // One that runs before an endpoint's own post-processors can hand them the caller.
    let app = bare()
        .endpoint::<Signature>()
        .endpoint::<Everyone>()
        .global_post_processor::<Greets>(Order::Before);
    assert_eq!(
        problems(app),
        [format!(
            "`Signature` {shares} `Greets`, which every request runs before the endpoint's \
             post-processors, takes the signed-in caller into `user`: remove shared()"
        )]
    );
    let app = bare()
        .endpoint::<Signature>()
        .global_post_processor::<Greets>(Order::After);
    assert_eq!(problems(app), Vec::<String>::new());
}

#[tokio::test]
async fn a_uri_rewritten_in_front_of_the_endpoint_is_told_apart() {
    let probe = Probe::default();
    let layer = hworks::axum::middleware::from_fn(org_in_query);
    let app = TestApp::new(app(&probe).layer(layer)).await;
    let org = |name| get_with(&app, "/org", "x-org", name);
    assert_eq!(org("one").await.body().as_str(), Some("run 1 one"));
    assert_eq!(org("two").await.body().as_str(), Some("run 2 two"));
    assert_eq!(org("one").await.body().as_str(), Some("run 1 one"));
}

// C starts to compute while the older value is being removed, and reads it. D comes once
// `remove` has returned.
#[tokio::test]
async fn a_caller_after_a_removal_does_not_get_what_was_removed() {
    for by_set in [false, true] {
        let (_, shelf, app) = shelved().await;
        let cache = cache(&app);
        let loading = |value: &'static str| {
            let cache = cache.clone();
            tokio::spawn(async move {
                let load = || async move { Ok(value.to_owned()) };
                cache.get_or_set("key", MINUTE, load).await
            })
        };
        let first_read = shelf.hold("get");
        let during = loading("computed");
        first_read.entered().await;
        cache.set("key", "old", MINUTE).await.unwrap();
        let removal = shelf.hold("remove");
        let removing = {
            let cache = cache.clone();
            tokio::spawn(async move {
                match by_set {
                    // A value that is not kept takes the older one with it.
                    true => cache.set("key", "new", Duration::ZERO).await,
                    false => cache.remove("key").await,
                }
            })
        };
        removal.entered().await;
        let second_read = shelf.hold("get");
        first_read.release();
        second_read.entered().await;
        removal.release();
        removing.await.unwrap().unwrap();
        let after = loading("new");
        settle().await;
        second_read.release();
        assert_eq!(after.await.unwrap().unwrap(), "new", "{by_set}");
        assert_eq!(during.await.unwrap().unwrap(), "old");
    }
}

#[tokio::test]
async fn a_value_that_can_be_neither_stored_nor_removed_is_an_error() {
    let (_, shelf, app) = shelved().await;
    let cache = cache(&app);
    cache.set("k", "old", MINUTE).await.unwrap();
    shelf.trouble(Trouble::FailWrites);
    let error = cache.set("k", "new", MINUTE).await.unwrap_err();
    assert_eq!(error.status(), 500);
    // `get_or_set` gives what it computed all the same.
    let loaded = cache.get_or_set("other", MINUTE, || async { Ok(7) });
    assert_eq!(loaded.await.unwrap(), 7);
}

// The key holds no body, because nothing of a GET is ever read from one.
#[tokio::test]
async fn a_body_sent_with_a_get_changes_no_answer() {
    let (probe, app) = start().await;
    let sent = async |path: &str, org: &str| {
        let json = app.request(Method::GET, path);
        let json = json.json(&serde_json::json!({ "org": org }));
        let form = app.request(Method::GET, path).body(format!("org={org}"));
        let form = form.header("content-type", "application/x-www-form-urlencoded");
        [json.send().await.json(), form.send().await.json()]
    };
    assert_eq!(sent("/org", "one").await, ["run 1 "; 2]);
    assert_eq!(sent("/org", "two").await, ["run 1 "; 2]);
    // Nor when it runs for the request that has the body.
    assert_eq!(sent("/org?org=url", "one").await, ["run 2 url"; 2]);
    assert_eq!(probe.runs(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_body_that_stalls_holds_no_one_for_ever() {
    let (probe, app) = start().await;
    probe.holding(true);
    let first = sent(&app, "/odd?what=stalled");
    probe.entered(1).await;
    let others: Vec<_> = (0..3).map(|_| sent(&app, "/odd?what=stalled")).collect();
    probe.arrived(4).await;
    probe.holding(false);
    probe.release(1);
    let all = join_all([first].into_iter().chain(others));
    let all = tokio::time::timeout(Duration::from_secs(600), all).await;
    let all = all.expect("a request is still waiting");
    let all: Vec<_> = all.into_iter().map(|one| one.unwrap()).collect();
    assert_eq!(all[0].status(), 500, "{}", all[0].text());
    let mut runs: Vec<u32> = all[1..].iter().map(run_in).collect();
    runs.sort_unstable();
    assert_eq!(runs, [2, 3, 4]);
}

#[tokio::test]
async fn a_tag_version_is_not_kept_without_end() {
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    let (_, shelf, app) = shelved().await;
    let cache = cache(&app);
    cache.tagged(["short"]).set("a", &1, MINUTE).await.unwrap();
    cache.tagged(["long"]).set("b", &1, DAY * 3).await.unwrap();
    cache.evict_tag("evicted").await.unwrap();
    run_of(&app, "/products").await;
    assert_eq!(shelf.lifetime("tag:short"), DAY);
    assert_eq!(shelf.lifetime("tag:long"), DAY * 3);
    assert_eq!(shelf.lifetime("tag:evicted"), DAY);
    assert_eq!(shelf.lifetime("tag:products"), DAY);
}

#[tokio::test]
async fn the_age_the_handler_gave_is_counted_on() {
    let (_, app) = start().await;
    let path = "/odd?what=aged";
    let (first, second) = (get(&app, path).await, get(&app, path).await);
    assert_eq!(run_in(&first), run_in(&second));
    assert_eq!(first.header("age"), Some("5"));
    let age: u64 = second.header("age").unwrap().parse().unwrap();
    assert!((5..=6).contains(&age), "{age}");
}

#[tokio::test(start_paused = true)]
async fn a_store_that_does_not_answer_is_waited_for_once() {
    let (_, shelf, app) = shelved().await;
    shelf.trouble(Trouble::Hang);
    let tagged = cache(&app).tagged(["t"]);
    let loaded = tagged.get_or_set("k", MINUTE, || async { Ok(7) });
    assert_eq!(loaded.await.unwrap(), 7);
    assert_eq!(shelf.gets(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_load_that_needs_its_own_key_is_an_error() {
    let (_, app) = start().await;
    let cache = cache(&app);
    let inner = cache.clone();
    let direct = cache.get_or_set("secret-a", MINUTE, || async move {
        let load = || async { Ok(1) };
        inner.get_or_set("secret-a", MINUTE, load).await
    });
    let direct = tokio::time::timeout(Duration::from_secs(5), direct).await;
    let error = direct.expect("it waits for itself").unwrap_err();
    assert_eq!(error.status(), 500);
    let why = error.cause().unwrap().to_string();
    assert!(why.contains("load") && !why.contains("secret"), "{why}");

    // Over other keys too.
    let (first, second) = (cache.clone(), cache.clone());
    let cycle = cache.get_or_set("a", MINUTE, || async move {
        let load = || async move {
            let load = || async { Ok(1) };
            first.get_or_set("a", MINUTE, load).await
        };
        second.get_or_set("b", MINUTE, load).await
    });
    let cycle = tokio::time::timeout(Duration::from_secs(5), cycle).await;
    assert!(cycle.expect("it waits for itself").is_err());
    // Nothing is left of it.
    let again = cache.get_or_set("a", MINUTE, || async { Ok(2) });
    assert_eq!(again.await.unwrap(), 2);
}

#[tokio::test(start_paused = true)]
async fn another_callers_computation_is_waited_for_half_a_minute() {
    let (probe, app) = start().await;
    let cache = cache(&app);
    probe.holding(true);
    let stuck = loading(&cache, &probe, 1);
    probe.entered(1).await;
    probe.holding(false);
    let began = tokio::time::Instant::now();
    let others: Vec<_> = (2..5).map(|value| loading(&cache, &probe, value)).collect();
    let all = tokio::time::timeout(Duration::from_secs(600), join_all(others)).await;
    let all = all.expect("a caller is still waiting");
    let mut values: Vec<u32> = all.into_iter().map(|one| one.unwrap().unwrap()).collect();
    values.sort_unstable();
    // All together, each with its own.
    assert_eq!(values, [2, 3, 4]);
    assert!((30..31).contains(&began.elapsed().as_secs()), "{began:?}");
    stuck.abort();
}

#[tokio::test]
async fn an_answer_made_after_asking_who_calls_is_not_shared() {
    let logged = logged();
    let (_, app) = start().await;
    let ann = app.as_user(Principal::new("ann"));
    let bob = app.as_user(Principal::new("bob"));
    let text = |res: TestResponse<Value>| res.body().as_str().unwrap().to_owned();
    for (path, first) in [("/greeting", 1), ("/signed", 4)] {
        assert_eq!(text(get(&ann, path).await), format!("run {first} ann"));
        let second = first + 1;
        assert_eq!(text(get(&bob, path).await), format!("run {second} bob"));
        let third = first + 2;
        assert_eq!(text(get(&ann, path).await), format!("run {third} ann"));
    }
    let lines = logged();
    let warned: Vec<_> = lines.iter().filter(|l| l.contains("principal()")).collect();
    assert_eq!(warned.len(), 2, "once for each endpoint: {warned:?}");
}

#[tokio::test]
async fn a_request_that_asks_who_calls_is_not_answered_from_the_store() {
    let (_, app) = start().await;
    let ann = app.as_user(Principal::new("ann"));
    let unnamed = || get_with(&ann, "/greeting", "x-unnamed", "yes");
    // No one asks, so this one is kept.
    for _ in 0..2 {
        assert_eq!(unnamed().await.body().as_str(), Some("run 1 "));
    }
    let named = get(&ann, "/greeting").await;
    assert_eq!(named.body().as_str(), Some("run 2 ann"));
}

#[tokio::test]
async fn an_answer_made_after_asking_who_calls_is_not_handed_to_those_who_wait() {
    for path in ["/greeting", "/signed"] {
        let (probe, app) = start().await;
        probe.holding(true);
        let send = |name: &str| {
            let app = app.as_user(Principal::new(name));
            sent(&app, path)
        };
        let first = send("ann");
        probe.entered(1).await;
        let other = send("bob");
        probe.arrived(2).await;
        probe.release(1);
        let first = answers(vec![first]).await;
        probe.entered(1).await;
        probe.release(1);
        let other = answers(vec![other]).await;
        assert_eq!(first[0].body().as_str(), Some("run 1 ann"), "{path}");
        assert_eq!(other[0].body().as_str(), Some("run 2 bob"), "{path}");
    }
}

#[tokio::test]
async fn what_computes_during_a_write_does_not_store_over_it() {
    let (_, shelf, app) = shelved().await;
    let cache = cache(&app);
    let write = shelf.hold("set");
    let setting = {
        let cache = cache.clone();
        tokio::spawn(async move { cache.set("key", "new", MINUTE).await })
    };
    write.entered().await;
    let computing = {
        let cache = cache.clone();
        tokio::spawn(async move {
            let load = || async { Ok("old".to_owned()) };
            cache.get_or_set("key", MINUTE, load).await
        })
    };
    settle().await;
    write.release();
    setting.await.unwrap().unwrap();
    assert_eq!(computing.await.unwrap().unwrap(), "old");
    let kept = cache.get::<String>("key").await.unwrap();
    assert_eq!(kept.as_deref(), Some("new"));
}

#[tokio::test]
async fn an_earlier_global_post_processor_cannot_hand_the_caller_to_a_shared_answer() {
    let probe = Probe::default();
    let noted = app(&probe)
        .endpoint::<Noted>()
        .global_post_processor::<Noting>(Order::Before);
    let app = TestApp::new(noted).await;
    let ann = app.as_user(Principal::new("ann"));
    let bob = app.as_user(Principal::new("bob"));
    let text = |res: TestResponse<Value>| res.body().as_str().unwrap().to_owned();
    assert_eq!(text(get(&ann, "/noted").await), "run 1 ann");
    assert_eq!(text(get(&bob, "/noted").await), "run 2 bob");
    // Without post-processors of its own an endpoint keeps its answer as before.
    assert_eq!(run_of(&ann, "/everyone").await, 3);
    assert_eq!(run_of(&bob, "/everyone").await, 3);
}

#[tokio::test(start_paused = true)]
async fn a_write_that_does_not_end_is_waited_for_half_a_minute() {
    let (probe, shelf, app) = shelved().await;
    let cache = cache(&app);
    // Left in the store's write and not polled again, so that no time limit of its own ends it.
    let write = shelf.hold("set");
    let mut stuck = Box::pin(cache.get_or_set("key", MINUTE, || async { Ok(1u32) }));
    tokio::select! {
        _ = &mut stuck => panic!("the write was not held"),
        () = write.entered() => {}
    }
    let began = tokio::time::Instant::now();
    let meanwhile = async {
        let set = cache.set("key", &2, MINUTE).await;
        assert_eq!(set.unwrap_err().status(), 500);
        let computed = cache.get_or_set("key", MINUTE, || async { Ok(3u32) });
        assert_eq!(computed.await.unwrap(), 3);
        assert_eq!(cache.get::<u32>("key").await.unwrap(), None);
    };
    let meanwhile = tokio::time::timeout(Duration::from_secs(600), meanwhile).await;
    meanwhile.expect("a caller is still waiting");

    // What computes while a removal waits does not store, though the removal gives up.
    let removing = {
        let cache = cache.clone();
        tokio::spawn(async move { cache.remove("key").await })
    };
    settle().await;
    probe.holding(true);
    let during = loading(&cache, &probe, 4);
    probe.entered(1).await;
    let removed = tokio::time::timeout(Duration::from_secs(600), removing).await;
    assert!(
        removed
            .expect("`remove` is still waiting")
            .unwrap()
            .is_err()
    );
    assert!((90..91).contains(&began.elapsed().as_secs()), "{began:?}");

    write.release();
    assert_eq!(stuck.await.unwrap(), 1);
    probe.release(1);
    assert_eq!(during.await.unwrap().unwrap(), 4);
    assert_eq!(cache.get::<u32>("key").await.unwrap(), Some(1));
}

#[tokio::test]
async fn other_caches_are_told_of_vary_by_header_without_c_cache() {
    let (_, app) = start().await;
    for _ in 0..2 {
        let res = get(&app, "/varied").await;
        assert_eq!(res.header("vary"), Some("accept-language"));
    }
}
