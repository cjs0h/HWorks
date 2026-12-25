#![forbid(unsafe_code)]

use std::time::Duration;

use hworks::axum::Router;
use hworks::axum::body::Body;
use hworks::axum::extract::Request as Incoming;
use hworks::axum::middleware::{Next, from_fn};
use hworks::axum::response::{IntoResponse, Response};
use hworks::axum::routing::{get, post};
use hworks::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use hworks::prelude::*;
use hworks::serde_json::{Value, json};
use hworks::{
    Authenticator, CacheSettings, Reply, RequestHead, Respond, ResponseDoc, SignInScheme,
    StartOptions, StartupError, TestResponse,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

const SECRET: &str = "a-secret-for-tests-that-is-long-enough";
const KEY: &str = "a-test-cookie-key-of-at-least-32-bytes";
const APP: &str = "https://app.example.com";
const LOCAL: &str = "http://localhost:5173";
const EVIL: &str = "https://evil.example.com";
const MINUTE: Duration = Duration::from_secs(60);
const EXPOSED: &str = "location, retry-after, idempotent-replayed, content-disposition, etag, \
                       accept-ranges, content-range";

#[request]
pub struct Note {
    pub text: String,
}

#[endpoint]
pub struct Publish;

impl Endpoint for Publish {
    type Request = Note;
    type Response = Created<String>;

    fn configure(c: &mut Config<Self>) {
        c.post("/notes").roles(["writer"]).max_body(64).idempotent();
    }

    async fn handle(&self, note: Note) -> Result<Created<String>> {
        Ok(Created::at("/notes/1", note.text))
    }
}

#[endpoint]
pub struct Limited;

impl Endpoint for Limited {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/limited").allow_anonymous().throttle(1, MINUTE);
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[endpoint]
pub struct Broken;

impl Endpoint for Broken {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/broken").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Err(ApiError::internal("broken"))
    }
}

#[endpoint]
pub struct Panics;

impl Endpoint for Panics {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/panics").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        panic!("a test panic")
    }
}

#[endpoint]
pub struct Published;

impl Endpoint for Published {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/published").allow_anonymous().cache_with(
            CacheSettings::new(MINUTE)
                .public()
                .vary_by(["accept-language"]),
        );
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok("news".into())
    }
}

#[request]
pub struct Traced {
    #[header("x-trace-id")]
    pub trace: Option<String>,
}

#[endpoint]
pub struct Search;

impl Endpoint for Search {
    type Request = Traced;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/search")
            .allow_anonymous()
            .throttle_by_header("x-client-id", 5, MINUTE);
    }

    async fn handle(&self, _: Traced) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[endpoint]
pub struct Download;

impl Endpoint for Download {
    type Request = ();
    type Response = FileResponse;

    fn configure(c: &mut Config<Self>) {
        c.get("/download").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<FileResponse> {
        Ok(FileResponse::bytes("data", "text/plain").download_as("data.txt"))
    }
}

#[request]
pub struct Login {
    pub user: String,
}

#[endpoint]
pub struct SignIn {
    cookies: CookieAuth,
}

impl Endpoint for SignIn {
    type Request = Login;
    type Response = SignedIn<String>;

    fn configure(c: &mut Config<Self>) {
        c.post("/sign-in").allow_anonymous();
    }

    async fn handle(&self, login: Login) -> Result<SignedIn<String>> {
        Ok(self
            .cookies
            .sign_in(&Principal::new(&login.user), login.user.clone()))
    }
}

#[endpoint]
pub struct Me {
    user: Principal,
}

impl Endpoint for Me {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/me");
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(self.user.id().to_owned())
    }
}

struct ApiKeys;

impl Authenticator for ApiKeys {
    const HEADER: &'static str = "x-api-key";

    fn scheme(&self) -> SignInScheme {
        SignInScheme::Custom("api-key".into())
    }

    fn applies(&self, head: &RequestHead) -> bool {
        head.headers.contains_key("x-api-key")
    }

    async fn authenticate(&self, _: &RequestHead) -> Result<Option<Principal>> {
        Ok(None)
    }
}

// Answers by itself when asked to, and claims to allow everyone.
async fn gate(request: Incoming, next: Next) -> Response {
    let mut response = if request.headers().contains_key("x-stop") {
        StatusCode::IM_A_TEAPOT.into_response()
    } else {
        next.run(request).await
    };
    let any = HeaderValue::from_static("*");
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, any);
    response
}

fn bare() -> App {
    App::new().without_discovery()
}

fn api() -> App {
    bare()
        .jwt(Jwt::hs256(SECRET))
        .openapi("Notes", "1")
        .layer(from_fn(gate))
        .endpoint::<Publish>()
        .endpoint::<Limited>()
        .endpoint::<Broken>()
        .endpoint::<Panics>()
        .endpoint::<Published>()
}

fn cors() -> Cors {
    Cors::new().allow_origin(APP)
}

fn app_with(cors: Cors) -> App {
    api().cors(cors)
}

fn app() -> App {
    app_with(cors())
}

fn bearer(role: &str) -> String {
    let principal = Principal::new("u").role(role);
    let token = Jwt::hs256(SECRET).issue(&principal, MINUTE).unwrap();
    format!("Bearer {token}")
}

fn all<'a>(headers: &'a HeaderMap, name: &str) -> Vec<&'a str> {
    let values = headers.get_all(name).iter();
    values.map(|value| value.to_str().unwrap()).collect()
}

fn listed(value: &str) -> Vec<&str> {
    let mut names: Vec<&str> = value.split(", ").collect();
    names.sort_unstable();
    names
}

fn varies_by_origin(headers: &HeaderMap) -> bool {
    all(headers, "vary").contains(&"origin")
}

#[track_caller]
fn assert_allowed(headers: &HeaderMap, origin: &str, context: &str) {
    assert_eq!(
        all(headers, "access-control-allow-origin"),
        [origin],
        "{context}"
    );
}

#[track_caller]
fn assert_refused(headers: &HeaderMap, context: &str) {
    for name in [
        "access-control-allow-origin",
        "access-control-allow-credentials",
        "access-control-allow-methods",
        "access-control-allow-headers",
        "access-control-expose-headers",
        "access-control-max-age",
    ] {
        assert!(!headers.contains_key(name), "{context}: {name}");
    }
}

async fn preflight(app: &TestApp, path: &str, origin: &str) -> TestResponse<Value> {
    app.request(Method::OPTIONS, path)
        .header("origin", origin)
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "authorization,x-anything-at-all",
        )
        .send()
        .await
}

async fn allowed_headers(app: App) -> String {
    let app = TestApp::new(app).await;
    let res = preflight(&app, "/", APP).await;
    res.header("access-control-allow-headers")
        .unwrap()
        .to_owned()
}

type Sent = (
    Method,
    &'static str,
    Vec<(&'static str, String)>,
    String,
    u16,
);

// One request for each kind of answer: what to send, and the status that comes back.
fn answers() -> Vec<Sent> {
    let note = json!({ "text": "hi" }).to_string();
    let writer = || ("authorization", bearer("writer"));
    let json = || ("content-type", "application/json".to_owned());
    let key = |key: &str| ("idempotency-key", key.to_owned());
    let none = String::new;
    vec![
        (
            Method::POST,
            "/notes",
            vec![writer(), json(), key("a")],
            note.clone(),
            201,
        ),
        // The replay of the one above.
        (
            Method::POST,
            "/notes",
            vec![writer(), json(), key("a")],
            note.clone(),
            201,
        ),
        (Method::POST, "/notes", vec![json()], note.clone(), 401),
        (
            Method::POST,
            "/notes",
            vec![("authorization", bearer("reader")), json()],
            note,
            403,
        ),
        (Method::GET, "/nowhere", vec![], none(), 404),
        (Method::PUT, "/notes", vec![], none(), 405),
        (Method::OPTIONS, "/notes", vec![], none(), 405),
        (
            Method::POST,
            "/notes",
            vec![writer(), json(), key("b")],
            "x".repeat(65),
            413,
        ),
        (Method::GET, "/limited", vec![], none(), 204),
        (Method::GET, "/limited", vec![], none(), 429),
        (Method::GET, "/broken", vec![], none(), 500),
        (Method::GET, "/panics", vec![], none(), 500),
        (
            Method::GET,
            "/broken",
            vec![("x-stop", "1".to_owned())],
            none(),
            418,
        ),
        (Method::GET, "/openapi.json", vec![], none(), 200),
        (Method::GET, "/docs", vec![], none(), 200),
    ]
}

#[tokio::test]
async fn every_answer_of_a_test_app_has_the_headers() {
    for (origin, allowed) in [(Some(APP), true), (Some(EVIL), false), (None, false)] {
        let app = TestApp::new(app()).await;
        for (method, path, headers, body, status) in answers() {
            let context = format!("{method} {path} {status} from {origin:?}");
            let mut request = app.request(method, path).body(body);
            for (name, value) in headers
                .into_iter()
                .chain(origin.map(|o| ("origin", o.into())))
            {
                request = request.header(name, value);
            }
            let res = request.send().await;
            assert_eq!(res.status(), status, "{context}");
            assert!(varies_by_origin(res.headers()), "{context}");
            if allowed {
                assert_allowed(res.headers(), APP, &context);
                let exposed = res.header("access-control-expose-headers");
                assert_eq!(exposed, Some(EXPOSED), "{context}");
                assert_eq!(res.header("access-control-allow-credentials"), None);
            } else {
                assert_refused(res.headers(), &context);
            }
        }
    }
}

#[tokio::test]
async fn a_preflight_is_answered_before_anything_else() {
    let app = TestApp::new(app()).await;
    for path in [
        "/notes", "/limited", "/limited", "/broken", "/nowhere", "/docs",
    ] {
        let res = preflight(&app, path, APP).await;
        assert_eq!(res.status(), 204, "{path}");
        assert_eq!(res.text(), "", "{path}");
        assert_allowed(res.headers(), APP, path);
        assert!(varies_by_origin(res.headers()), "{path}");
        assert_eq!(
            res.header("access-control-allow-methods"),
            Some("GET, POST, PUT, PATCH, DELETE")
        );
        assert_eq!(
            res.header("access-control-allow-headers"),
            Some("content-type, authorization, idempotency-key")
        );
        assert_eq!(res.header("access-control-max-age"), Some("600"));
        assert_eq!(res.header("access-control-allow-credentials"), None);
        assert_eq!(res.header("access-control-expose-headers"), None);
        assert_eq!(res.header("www-authenticate"), None, "{path}");
    }
    // The preflights counted for nothing against the limit of one.
    let res = app.request(Method::GET, "/limited").send().await;
    assert_eq!(res.status(), 204);
}

#[tokio::test]
async fn a_refused_origin_gets_no_permission_from_a_preflight() {
    let app = TestApp::new(app()).await;
    for origin in [
        EVIL,
        "null",
        "http://app.example.com",
        "https://app.example.com.evil.example.com",
        "https://app.example.com:444",
        "https://APP.example.com",
    ] {
        let res = preflight(&app, "/notes", origin).await;
        assert_eq!(res.status(), 204, "{origin}");
        assert_refused(res.headers(), origin);
        assert!(varies_by_origin(res.headers()), "{origin}");
    }
}

#[tokio::test]
async fn options_that_is_no_preflight_is_answered_as_before() {
    let app = TestApp::new(app()).await;
    let plain = app.request(Method::OPTIONS, "/notes").send().await;
    let origin = app.request(Method::OPTIONS, "/notes").header("origin", APP);
    let asking = app
        .request(Method::OPTIONS, "/notes")
        .header("access-control-request-method", "POST");
    for res in [plain, origin.send().await, asking.send().await] {
        assert_eq!(res.status(), 405);
        assert_eq!(res.header("access-control-allow-methods"), None);
    }
}

#[tokio::test]
async fn without_cors_nothing_changes() {
    let app = TestApp::new(api()).await;
    let res = preflight(&app, "/notes", APP).await;
    assert_eq!(res.status(), 405);
    assert!(!res.headers().contains_key("vary"));
    // What the application's own layer says stays.
    assert_eq!(res.header("access-control-allow-origin"), Some("*"));
}

#[tokio::test]
async fn one_setting_may_list_several_origins() {
    let listed = Env("HWORKS_CORS_TEST_UNSET").or(format!("{LOCAL}, https://b.example"));
    let cors = Cors::new().allow_origin(listed).allow_origin(APP);
    let app = TestApp::new(app_with(cors)).await;
    for origin in [LOCAL, "https://b.example", APP] {
        let res = preflight(&app, "/notes", origin).await;
        assert_allowed(res.headers(), origin, origin);
    }
    let res = preflight(&app, "/notes", EVIL).await;
    assert_refused(res.headers(), EVIL);
}

#[tokio::test]
async fn any_origin_is_answered_with_a_star_also_without_an_origin() {
    let app = TestApp::new(app_with(Cors::new().allow_any_origin())).await;
    let res = preflight(&app, "/notes", EVIL).await;
    assert_eq!(res.status(), 204);
    assert_allowed(res.headers(), "*", "preflight");
    for origin in [Some(EVIL), None] {
        let mut request = app.request(Method::GET, "/published");
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        let res = request.send().await;
        assert_allowed(res.headers(), "*", "published");
        assert!(!varies_by_origin(res.headers()));
        assert_eq!(res.header("access-control-allow-credentials"), None);
    }
}

#[tokio::test]
async fn the_allowed_headers_are_the_ones_the_application_reads() {
    assert_eq!(allowed_headers(bare().cors(cors())).await, "content-type");
    let app = bare()
        .jwt(Jwt::hs256(SECRET))
        .authenticator(ApiKeys)
        .endpoint::<Publish>()
        .endpoint::<Search>()
        .endpoint::<Download>()
        .cors(cors().allow_headers(["x-tenant", "Authorization"]));
    let found = allowed_headers(app).await;
    let expected = "content-type, authorization, x-api-key, idempotency-key, x-trace-id, \
                    x-client-id, range, if-range, if-match, if-none-match, if-modified-since, \
                    if-unmodified-since, x-tenant";
    assert_eq!(listed(&found), listed(expected));
}

#[tokio::test]
async fn exposed_headers_and_max_age_can_be_set() {
    let cors = cors()
        .expose_headers(["x-total-count", "Location"])
        .max_age(Duration::from_secs(5));
    let app = TestApp::new(app_with(cors)).await;
    let res = preflight(&app, "/notes", APP).await;
    assert_eq!(res.header("access-control-max-age"), Some("5"));
    let res = app
        .request(Method::GET, "/published")
        .header("origin", APP)
        .send()
        .await;
    assert_eq!(
        res.header("access-control-expose-headers"),
        Some(format!("{EXPOSED}, x-total-count").as_str())
    );
}

#[tokio::test]
async fn a_cached_public_response_keeps_both_vary_values() {
    let app = TestApp::new(app()).await;
    for origin in [Some(APP), Some(EVIL), None] {
        let mut request = app.request(Method::GET, "/published");
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        let res = request.send().await;
        assert_eq!(res.header("cache-control"), Some("public, max-age=60"));
        let vary = all(res.headers(), "vary");
        assert_eq!(vary, ["accept-language", "origin"], "{origin:?}");
    }
}

#[tokio::test]
async fn cookie_sign_in_works_with_credentials() {
    let app = bare()
        .cookie_auth(CookieAuth::new(KEY).valid_for(MINUTE))
        .endpoint::<SignIn>()
        .endpoint::<Me>()
        .cors(cors().allow_credentials());
    let app = TestApp::new(app).await;

    let res = preflight(&app, "/sign-in", APP).await;
    assert_allowed(res.headers(), APP, "preflight");
    assert_eq!(res.header("access-control-allow-credentials"), Some("true"));
    assert_eq!(
        res.header("access-control-allow-headers"),
        Some("content-type")
    );

    let res = app
        .request(Method::POST, "/sign-in")
        .header("origin", APP)
        .json(&json!({ "user": "ann" }))
        .send()
        .await;
    assert_eq!(res.status(), 200);
    assert_allowed(res.headers(), APP, "sign-in");
    assert_eq!(res.header("access-control-allow-credentials"), Some("true"));
    let cookie = res.header("set-cookie").unwrap().split(';').next().unwrap();

    for (origin, allowed) in [(APP, true), (EVIL, false)] {
        let res = app
            .request(Method::GET, "/me")
            .header("origin", origin)
            .header("cookie", cookie)
            .send()
            .await;
        assert_eq!(res.body(), "ann");
        if allowed {
            assert_allowed(res.headers(), origin, origin);
            assert_eq!(res.header("access-control-allow-credentials"), Some("true"));
        } else {
            assert_refused(res.headers(), origin);
        }
    }
}

// Sends one request over a socket and reads until the server closes.
async fn exchange(address: std::net::SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut got = String::new();
    stream.read_to_string(&mut got).await.unwrap();
    got
}

#[tokio::test]
async fn a_served_app_answers_a_preflight_and_then_the_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(app().serve_listener(listener, std::future::pending()));
    let start = format!("host: t\r\nconnection: close\r\norigin: {APP}\r\n");
    let allow = format!("\r\naccess-control-allow-origin: {APP}\r\n");

    let got = exchange(
        address,
        &format!("OPTIONS /notes HTTP/1.1\r\n{start}access-control-request-method: POST\r\n\r\n"),
    )
    .await;
    assert!(got.starts_with("HTTP/1.1 204 "), "{got}");
    assert!(got.contains(&allow), "{got}");

    let note = r#"{"text":"hi"}"#;
    let got = exchange(
        address,
        &format!(
            "POST /notes HTTP/1.1\r\n{start}authorization: {}\r\n\
             content-type: application/json\r\nidempotency-key: s\r\n\
             content-length: {}\r\n\r\n{note}",
            bearer("writer"),
            note.len()
        ),
    )
    .await;
    assert!(got.starts_with("HTTP/1.1 201 "), "{got}");
    assert!(got.contains(&allow), "{got}");
    assert!(got.contains("\r\nlocation: /notes/1\r\n"), "{got}");

    let got = exchange(address, &format!("GET /nowhere HTTP/1.1\r\n{start}\r\n")).await;
    assert!(got.starts_with("HTTP/1.1 404 "), "{got}");
    assert!(got.contains(&allow), "{got}");
    server.abort();
}

// A route that is no endpoint leaves its stalled body to be answered outside every layer.
#[tokio::test(start_paused = true)]
async fn the_answer_to_a_stalled_body_has_the_headers() {
    let app = app().route(Method::POST, "/raw", |_| {
        post(|body: String| async move { body })
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(app.serve_listener(listener, std::future::pending()));
    let got = exchange(
        address,
        &format!("POST /raw HTTP/1.1\r\nhost: t\r\norigin: {APP}\r\ncontent-length: 20\r\n\r\na"),
    )
    .await;
    assert!(got.starts_with("HTTP/1.1 408 "), "{got}");
    let allow = format!("\r\naccess-control-allow-origin: {APP}\r\n");
    assert!(got.contains(&allow), "{got}");
    server.abort();
}

#[tokio::test]
async fn a_router_that_is_handed_out_answers_for_its_routes() {
    let own = Router::new().route("/health", get(|| async { "ok" }));
    let router = own.merge(app().into_router().await.unwrap());
    let send = async |method: Method, path: &str, asked: bool| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("origin", APP);
        if asked {
            request = request.header("access-control-request-method", "GET");
        }
        let request = request.body(Body::empty()).unwrap();
        router.clone().oneshot(request).await.unwrap()
    };

    let res = send(Method::OPTIONS, "/published", true).await;
    assert_eq!(res.status(), 204);
    assert_allowed(res.headers(), APP, "preflight");

    for (method, path, status) in [
        (Method::GET, "/published", 200),
        (Method::PUT, "/published", 405),
        (Method::POST, "/notes", 401),
    ] {
        let res = send(method, path, false).await;
        assert_eq!(res.status(), status, "{path}");
        assert_allowed(res.headers(), APP, path);
        assert!(varies_by_origin(res.headers()), "{path}");
    }

    // The application's own route is its own matter.
    let res = send(Method::GET, "/health", false).await;
    assert_refused(res.headers(), "health");
}

const NOT_AN_ORIGIN: &str = " is not an origin as a browser sends it: give scheme://host[:port] \
                             with http or https, in lower case, without a path, a trailing slash \
                             or the default port, such as https://app.example.com";

#[track_caller]
fn assert_problem(cors: Cors, expected: &str) {
    let problems = bare().cors(cors).assemble().problems().to_vec();
    assert_eq!(problems, [expected]);
}

async fn start_error(cors: Cors) -> StartupError {
    let options = StartOptions::default();
    match bare().cors(cors).assemble().start(options).await {
        Ok(_) => panic!("it started"),
        Err(error) => error,
    }
}

#[test]
fn no_origin_is_refused() {
    assert_problem(
        Cors::new(),
        "App::cors: `Cors` allows no origin: add .allow_origin(\"https://app.example.com\") or \
         .allow_any_origin()",
    );
}

#[test]
fn any_origin_with_credentials_is_refused() {
    assert_problem(
        Cors::new().allow_any_origin().allow_credentials(),
        "App::cors: credentials cannot be allowed for any origin: name the origins with \
         .allow_origin(..) instead of .allow_any_origin(), or remove .allow_credentials()",
    );
}

#[test]
fn any_origin_with_named_origins_is_refused() {
    assert_problem(
        cors().allow_any_origin(),
        "App::cors: `Cors` calls both .allow_any_origin() and .allow_origin(..): keep one of them",
    );
}

#[test]
fn what_is_not_an_origin_is_refused() {
    for origin in [
        "",
        "null",
        "*",
        "app.example.com",
        "//app.example.com",
        "ftp://app.example.com",
        "file:///tmp",
        "https://*.example.com",
        "https://app.example.com/",
        "https://app.example.com/path",
        "https://app.example.com?q=1",
        "https://app.example.com#top",
        "https://user@app.example.com",
        "https://user:word@app.example.com",
        "https://app.example.com:443",
        "http://app.example.com:80",
        "https://App.example.com",
        "HTTPS://app.example.com",
        "http://127.1",
        "https://bücher.example",
    ] {
        assert_problem(
            Cors::new().allow_origin(origin),
            &format!("App::cors: {origin:?}{NOT_AN_ORIGIN}"),
        );
    }
}

#[test]
fn what_a_browser_sends_as_an_origin_is_taken() {
    let origins = "http://localhost, https://app.example.com:8443, http://127.0.0.1:3000, \
                   http://[::1]:3000, https://xn--bcher-kva.example";
    assert!(
        bare()
            .cors(Cors::new().allow_origin(origins))
            .assemble()
            .problems()
            .is_empty()
    );
}

#[test]
fn an_empty_item_in_a_list_is_refused() {
    for listed in [format!("{APP},"), format!("{APP},,{LOCAL}")] {
        assert_problem(
            Cors::new().allow_origin(listed),
            &format!("App::cors: \"\"{NOT_AN_ORIGIN}"),
        );
    }
}

#[test]
fn what_is_not_a_header_name_is_refused() {
    for name in ["*", "x tenant", ""] {
        for (cors, call) in [
            (cors().allow_headers([name]), "allow_headers"),
            (cors().expose_headers([name]), "expose_headers"),
        ] {
            assert_problem(
                cors,
                &format!(
                    "App::cors: .{call} names {name:?}, which is not a header name: list each \
                     one, such as \"x-tenant\""
                ),
            );
        }
    }
}

#[tokio::test]
async fn a_refused_value_from_the_environment_is_not_shown() {
    let from_variable = start_error(Cors::new().allow_origin(Env("CARGO_PKG_VERSION"))).await;
    assert_eq!(
        from_variable.problems(),
        [format!(
            "App::cors: item 1 of the \
             environment variable `CARGO_PKG_VERSION`{NOT_AN_ORIGIN}"
        )]
    );
    assert!(
        !from_variable
            .to_string()
            .contains(env!("CARGO_PKG_VERSION"))
    );

    let fallback = Env("HWORKS_CORS_TEST_UNSET").or(format!("{APP},{APP}/private"));
    let from_fallback = start_error(Cors::new().allow_origin(fallback)).await;
    assert_eq!(
        from_fallback.problems(),
        [format!(
            "App::cors: item 2 of the fallback \
             of Env(\"HWORKS_CORS_TEST_UNSET\"){NOT_AN_ORIGIN}"
        )]
    );
}

#[tokio::test]
async fn an_unset_variable_is_refused() {
    let error = start_error(Cors::new().allow_origin(Env("HWORKS_CORS_TEST_UNSET"))).await;
    assert_eq!(
        error.problems(),
        ["App::cors: the environment variable \
          `HWORKS_CORS_TEST_UNSET` is not set: set it, or give a fallback with \
          Env(\"HWORKS_CORS_TEST_UNSET\").or(\"..\")"]
    );
}

#[tokio::test]
async fn calling_cors_again_replaces_the_settings() {
    let app = TestApp::new(api().cors(Cors::new().allow_origin(LOCAL)).cors(cors())).await;
    let res = preflight(&app, "/notes", APP).await;
    assert_allowed(res.headers(), APP, "the later one");
    let res = preflight(&app, "/notes", LOCAL).await;
    assert_refused(res.headers(), "the earlier one");
}

struct Keys;

impl Authenticator for Keys {
    fn scheme(&self) -> SignInScheme {
        SignInScheme::Custom("keys".into())
    }

    fn applies(&self, _: &RequestHead) -> bool {
        false
    }

    async fn authenticate(&self, _: &RequestHead) -> Result<Option<Principal>> {
        Ok(None)
    }
}

#[tokio::test]
async fn a_sign_in_scheme_that_names_no_header_allows_authorization() {
    let app = bare().authenticator(Keys).cors(cors());
    assert_eq!(allowed_headers(app).await, "content-type, authorization");
}

#[tokio::test]
async fn a_replaced_call_requires_no_variable() {
    let unset = Env("HWORKS_CORS_TEST_UNSET");
    let app = api().cors(Cors::new().allow_origin(unset)).cors(cors());
    let app = TestApp::new(app).await;
    let res = preflight(&app, "/notes", APP).await;
    assert_allowed(res.headers(), APP, "the later one");
}

#[test]
fn an_empty_label_or_port_zero_is_refused() {
    for origin in [
        "https://.example.com",
        "https://example..com",
        "https://example.com..",
        "https://.",
        "https://app.example.com:0",
    ] {
        assert_problem(
            Cors::new().allow_origin(origin),
            &format!("App::cors: {origin:?}{NOT_AN_ORIGIN}"),
        );
    }
    let full = Cors::new().allow_origin("https://app.example.com.");
    assert!(bare().cors(full).assemble().problems().is_empty());
}

#[endpoint]
pub struct Ticks;

impl Endpoint for Ticks {
    type Request = ();
    type Response = EventStream<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/ticks").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<EventStream<u32>> {
        Ok(EventStream::new("tick", |_| async { Ok(()) }))
    }
}

#[tokio::test]
async fn an_event_stream_allows_last_event_id() {
    let app = bare().endpoint::<Ticks>().cors(cors());
    assert_eq!(allowed_headers(app).await, "content-type, last-event-id");
}

pub struct Counted;

impl Respond for Counted {
    type Body = ();

    fn doc() -> ResponseDoc {
        let mut doc = ResponseDoc::empty(StatusCode::NO_CONTENT);
        doc.headers.push(("X-Total-Count", "How many there are"));
        doc.headers.push(("Set-Cookie", "A cookie"));
        doc
    }

    fn status(&self) -> StatusCode {
        StatusCode::NO_CONTENT
    }

    async fn respond(self, _: &RequestHead) -> Result<Reply> {
        Ok(Reply::empty(StatusCode::NO_CONTENT))
    }
}

#[endpoint]
pub struct Count;

impl Endpoint for Count {
    type Request = ();
    type Response = Counted;

    fn configure(c: &mut Config<Self>) {
        c.get("/count").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<Counted> {
        Ok(Counted)
    }
}

#[tokio::test]
async fn the_response_headers_an_endpoint_documents_are_exposed() {
    let app = TestApp::new(bare().endpoint::<Count>().cors(cors())).await;
    let res = app
        .request(Method::GET, "/count")
        .header("origin", APP)
        .send()
        .await;
    assert_eq!(
        res.header("access-control-expose-headers"),
        Some(format!("{EXPOSED}, x-total-count").as_str())
    );
}

async fn exposes_its_own(request: Incoming, next: Next) -> Response {
    let mut response = next.run(request).await;
    let own = HeaderValue::from_static("x-inner, Location, *");
    let headers = response.headers_mut();
    headers.append(header::ACCESS_CONTROL_EXPOSE_HEADERS, own);
    let more = HeaderValue::from_static("x-second");
    headers.append(header::ACCESS_CONTROL_EXPOSE_HEADERS, more);
    response
}

#[tokio::test]
async fn headers_exposed_further_in_join_the_list() {
    let app = bare().layer(from_fn(exposes_its_own)).cors(cors());
    let app = TestApp::new(app).await;
    for (origin, expected) in [
        (APP, Some(format!("{EXPOSED}, x-inner, x-second"))),
        (EVIL, None),
    ] {
        let res = app
            .request(Method::GET, "/nowhere")
            .header("origin", origin)
            .send()
            .await;
        let exposed = all(res.headers(), "access-control-expose-headers");
        assert_eq!(exposed, Vec::from_iter(expected.as_deref()), "{origin}");
    }
}

#[tokio::test]
async fn two_origin_lines_are_a_refused_origin() {
    let app = TestApp::new(app()).await;
    for (first, second) in [(APP, EVIL), (EVIL, APP), (APP, APP)] {
        let context = format!("{first} then {second}");
        let twice = |method| {
            app.request(method, "/published")
                .header("origin", first)
                .header("origin", second)
        };
        let res = twice(Method::GET).send().await;
        assert_eq!(res.status(), 200, "{context}");
        assert_refused(res.headers(), &context);
        let res = twice(Method::OPTIONS)
            .header("access-control-request-method", "GET")
            .send()
            .await;
        assert_eq!(res.status(), 204, "{context}");
        assert_refused(res.headers(), &context);
    }
}
