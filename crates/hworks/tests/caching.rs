#![forbid(unsafe_code)]

use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hworks::axum::response::{IntoResponse, Response};
use hworks::http::{
    HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header, request::Parts,
};
use hworks::prelude::*;
use hworks::{
    Authenticator, CacheSettings, CookieAuth, EndpointMeta, Finisher, RequestHead, SignInScheme,
    SignedIn, TestResponse,
};
use tracing::field::{Field, Visit as Visitor};
use tracing::span;

const MINUTE: Duration = Duration::from_secs(60);

macro_rules! endpoint {
    ($name:ident, |$c:ident| $configure:expr) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = ();
            type Response = String;

            fn configure($c: &mut Config<Self>) {
                $configure;
            }

            async fn handle(&self, _: ()) -> Result<String> {
                Ok("ok".into())
            }
        }
    };
}

endpoint!(Open, |c| c.get("/open").allow_anonymous().cache(MINUTE));
endpoint!(Closed, |c| c.get("/closed").cache(MINUTE));
endpoint!(Published, |c| c
    .get("/published")
    .cache_with(CacheSettings::new(MINUTE).public()));
endpoint!(Held, |c| c
    .get("/held")
    .allow_anonymous()
    .cache_with(CacheSettings::new(Duration::from_secs(5)).private()));
endpoint!(Varied, |c| c.get("/varied").allow_anonymous().cache_with(
    CacheSettings::new(MINUTE).vary_by(["Accept-Language", "x-tenant"])
));
endpoint!(Unstored, |c| c
    .get("/unstored")
    .allow_anonymous()
    .cache_with(CacheSettings::no_store()));
endpoint!(UnstoredVaried, |c| c.get("/unstored-varied").cache_with(
    CacheSettings::no_store()
        .public()
        .vary_by(["authorization"])
));
endpoint!(Plain, |c| c.get("/plain").allow_anonymous());

#[request]
pub struct FailRequest {
    pub code: u16,
}

#[endpoint]
pub struct Fails;

impl Endpoint for Fails {
    type Request = FailRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/fails")
            .roles(["reader"])
            .cache_with(CacheSettings::new(MINUTE).vary_by(["x-tenant"]));
    }

    async fn handle(&self, req: FailRequest) -> Result<String> {
        match req.code {
            404 => Err(ApiError::not_found()),
            _ => Err(ApiError::internal("broken")),
        }
    }
}

#[endpoint]
pub struct OwnHeader;

impl Endpoint for OwnHeader {
    type Request = ();
    type Response = Raw;

    fn configure(c: &mut Config<Self>) {
        c.get("/own").allow_anonymous().cache(MINUTE);
    }

    async fn handle(&self, _: ()) -> Result<Raw> {
        Ok(Raw(
            ([(header::CACHE_CONTROL, "no-cache")], "ok").into_response()
        ))
    }
}

async fn app() -> TestApp {
    TestApp::new(
        App::new()
            .jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"))
            .without_discovery()
            .endpoint::<Open>()
            .endpoint::<Closed>()
            .endpoint::<Published>()
            .endpoint::<Held>()
            .endpoint::<Varied>()
            .endpoint::<Unstored>()
            .endpoint::<UnstoredVaried>()
            .endpoint::<Plain>()
            .endpoint::<Fails>()
            .endpoint::<OwnHeader>(),
    )
    .await
}

async fn get(app: &TestApp, path: &str) -> TestResponse<hworks::serde_json::Value> {
    app.request(Method::GET, path).send().await
}

fn headers(res: &TestResponse<hworks::serde_json::Value>) -> (Vec<&str>, Vec<&str>) {
    let all = |name| {
        res.headers()
            .get_all(name)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect()
    };
    (all(header::CACHE_CONTROL), all(header::VARY))
}

#[tokio::test]
async fn each_setting_gives_its_headers() {
    let app = app().await;
    let user = app.as_user(Principal::new("u"));
    let cases: [(&TestApp, &str, &str, &[&str]); 8] = [
        (&app, "/open", "public, max-age=60", &["authorization"]),
        (&user, "/closed", "private, max-age=60", &["authorization"]),
        (&user, "/published", "public, max-age=60", &[]),
        (&app, "/held", "private, max-age=5", &["authorization"]),
        (
            &app,
            "/varied",
            "public, max-age=60",
            &["Accept-Language, x-tenant", "authorization"],
        ),
        (&app, "/unstored", "no-store", &[]),
        (&user, "/unstored-varied", "no-store", &["authorization"]),
        (&app, "/own", "no-cache", &["authorization"]),
    ];
    for (app, path, cache, vary) in cases {
        let res = get(app, path).await;
        assert_eq!(res.status(), 200, "{path}");
        assert_eq!(headers(&res), (vec![cache], vary.to_vec()), "{path}");
    }
    let res = get(&app, "/plain").await;
    assert_eq!(headers(&res), (vec![], vec![]));
}

#[tokio::test]
async fn what_a_signed_in_caller_gets_is_private_unless_declared_public() {
    let app = app().await;
    let user = app.as_user(Principal::new("u"));
    let res = get(&user, "/open").await;
    assert_eq!(res.header("cache-control"), Some("private, max-age=60"));
    let res = get(&user, "/varied").await;
    assert_eq!(res.header("cache-control"), Some("private, max-age=60"));
    let res = get(&user, "/published").await;
    assert_eq!(res.header("cache-control"), Some("public, max-age=60"));
}

#[tokio::test]
async fn error_responses_get_no_caching_headers() {
    let app = app().await;
    let reader = app.as_user(Principal::new("u").role("reader"));
    let cases = [
        (&app, "/fails?code=404", 401),
        (&app.as_user(Principal::new("u")), "/fails?code=404", 403),
        (&reader, "/fails", 400),
        (&reader, "/fails?code=404", 404),
        (&reader, "/fails?code=500", 500),
        (&app, "/closed", 401),
    ];
    for (app, path, status) in cases {
        let res = get(app, path).await;
        assert_eq!(res.status(), status, "{path}");
        assert_eq!(headers(&res), (vec![], vec![]), "{path} {status}");
    }
}

endpoint!(Posted, |c| c
    .post("/posted")
    .allow_anonymous()
    .cache(MINUTE));
endpoint!(Deleted, |c| c
    .delete("/deleted")
    .allow_anonymous()
    .cache_with(CacheSettings::no_store()));
endpoint!(BadVary, |c| c
    .get("/bad-vary")
    .allow_anonymous()
    .cache_with(CacheSettings::new(MINUTE).vary_by(["x tenant"])));

#[tokio::test]
async fn check_11_only_get_endpoints_are_cached() {
    let app = App::new()
        .without_discovery()
        .endpoint::<Posted>()
        .endpoint::<Deleted>();
    let error = app.into_router().await.unwrap_err();
    assert_eq!(
        error.problems(),
        [
            "`Deleted` is cached, but it is a DELETE endpoint: only GET endpoints can be cached, \
             so remove c.cache or c.cache_with",
            "`Posted` is cached, but it is a POST endpoint: only GET endpoints can be cached, so \
             remove c.cache or c.cache_with",
        ]
    );
}

#[tokio::test]
async fn a_vary_name_that_is_not_a_header_name_stops_startup() {
    let app = App::new().without_discovery().endpoint::<BadVary>();
    assert_eq!(
        app.assemble().problems(),
        [
            "`BadVary` varies by \"x tenant\", which is not a header name: give vary_by names \
             such as \"accept-language\""
        ]
    );
}

endpoint!(OpenPublished, |c| c
    .get("/open-published")
    .allow_anonymous()
    .cache_with(
        CacheSettings::new(MINUTE).public().vary_by(["accept"])
    ));

#[endpoint]
pub struct Greets {
    user: Option<Principal>,
}

impl Endpoint for Greets {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/greets").allow_anonymous().cache(MINUTE);
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(self
            .user
            .as_ref()
            .map_or("guest".into(), |user| user.id().to_owned()))
    }
}

struct Sessions(SignInScheme);

impl Authenticator for Sessions {
    fn scheme(&self) -> SignInScheme {
        self.0.clone()
    }

    fn applies(&self, head: &Parts) -> bool {
        head.headers.contains_key(header::COOKIE)
    }

    async fn authenticate(&self, head: &Parts) -> Result<Option<Principal>> {
        Ok((head.headers[header::COOKIE] == "sid=ann").then(|| Principal::new("ann")))
    }

    fn test_header(&self, _: &Principal) -> Option<(HeaderName, HeaderValue)> {
        None
    }
}

fn open_app() -> App {
    App::new()
        .without_discovery()
        .endpoint::<Greets>()
        .endpoint::<Varied>()
        .endpoint::<Held>()
        .endpoint::<Unstored>()
        .endpoint::<OpenPublished>()
}

#[tokio::test]
async fn a_request_with_credentials_is_not_public() {
    let app = TestApp::new(open_app()).await;
    let basic = async |path| {
        app.request(Method::GET, path)
            .header("authorization", "Basic YW5uOnB3")
            .send()
            .await
    };
    let res = basic("/greets").await;
    assert_eq!(headers(&res), (vec!["private, max-age=60"], vec![]));
    let res = basic("/open-published").await;
    assert_eq!(res.header("cache-control"), Some("public, max-age=60"));
}

#[tokio::test]
async fn a_guest_copy_varies_by_the_header_of_each_sign_in_method() {
    let cookies = Sessions(SignInScheme::Cookie("sid".into()));
    let app = TestApp::new(
        open_app()
            .jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"))
            .authenticator(cookies),
    )
    .await;

    let guest = get(&app, "/greets").await;
    assert_eq!(guest.text(), "\"guest\"");
    assert_eq!(
        headers(&guest),
        (vec!["public, max-age=60"], vec!["authorization", "cookie"])
    );
    let ann = app
        .request(Method::GET, "/greets")
        .header("cookie", "sid=ann")
        .send()
        .await;
    assert_eq!(ann.text(), "\"ann\"");
    assert_eq!(
        headers(&ann),
        (vec!["private, max-age=60"], vec!["authorization", "cookie"])
    );

    // Derived from the endpoint, so it counts for `cache_with` too.
    let res = get(&app, "/varied").await;
    assert_eq!(
        headers(&res).1,
        ["Accept-Language, x-tenant", "authorization", "cookie"]
    );
    // Declared by the developer: their own list, as given.
    let res = get(&app, "/open-published").await;
    assert_eq!(headers(&res), (vec!["public, max-age=60"], vec!["accept"]));
    let res = get(&app, "/held").await;
    assert_eq!(
        headers(&res),
        (vec!["private, max-age=5"], vec!["authorization", "cookie"])
    );
    let res = get(&app, "/unstored").await;
    assert_eq!(headers(&res), (vec!["no-store"], vec![]));
}

#[tokio::test]
async fn without_sign_in_there_is_nothing_to_vary_by() {
    let app = TestApp::new(open_app()).await;
    let res = get(&app, "/greets").await;
    assert_eq!(headers(&res), (vec!["public, max-age=60"], vec![]));
}

#[tokio::test]
async fn a_sign_in_method_with_an_unknown_header_keeps_guest_copies_private() {
    let custom = Sessions(SignInScheme::Custom("api-key".into()));
    let app = TestApp::new(open_app().authenticator(custom)).await;
    let res = get(&app, "/greets").await;
    assert_eq!(headers(&res), (vec!["private, max-age=60"], vec!["*"]));
    let res = get(&app, "/open-published").await;
    assert_eq!(res.header("cache-control"), Some("public, max-age=60"));
}

endpoint!(Instant, |c| c
    .get("/instant")
    .allow_anonymous()
    .cache(Duration::ZERO));
endpoint!(AlmostASecond, |c| c
    .get("/almost")
    .allow_anonymous()
    .cache_with(CacheSettings::new(Duration::from_millis(999))));

#[test]
fn a_duration_that_is_sent_as_zero_stops_startup() {
    let app = App::new()
        .without_discovery()
        .endpoint::<Instant>()
        .endpoint::<AlmostASecond>();
    assert_eq!(
        app.assemble().problems(),
        [
            "`AlmostASecond` is cached for 999ms, which is sent as max-age=0: give at least one \
             second, or use c.cache_with(CacheSettings::no_store())",
            "`Instant` is cached for 0ns, which is sent as max-age=0: give at least one second, \
             or use c.cache_with(CacheSettings::no_store())",
        ]
    );
}

#[request]
pub struct Keyed {
    #[header("X-Api-Key")]
    pub key: Option<String>,
    #[header("cookie")]
    pub cookie: Option<String>,
}

macro_rules! account {
    ($name:ident, |$c:ident| $configure:expr) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = Keyed;
            type Response = String;

            fn configure($c: &mut Config<Self>) {
                $configure;
            }

            async fn handle(&self, req: Keyed) -> Result<String> {
                Ok(format!("account of {:?} {:?}", req.key, req.cookie))
            }
        }
    };
}

account!(Account, |c| c
    .get("/account")
    .allow_anonymous()
    .cache(MINUTE));
account!(SharedAccount, |c| c
    .get("/shared-account")
    .allow_anonymous()
    .cache_with(CacheSettings::new(MINUTE).public()));
account!(OwnAccount, |c| c
    .get("/own-account")
    .allow_anonymous()
    .cache_with(CacheSettings::new(MINUTE).private()));

#[tokio::test]
async fn a_public_response_varies_by_every_header_the_endpoint_reads() {
    let app = || {
        App::new()
            .without_discovery()
            .endpoint::<Account>()
            .endpoint::<SharedAccount>()
            .endpoint::<OwnAccount>()
    };
    let plain = TestApp::new(app()).await;
    let res = plain
        .request(Method::GET, "/account")
        .header("x-api-key", "anns-key")
        .send()
        .await;
    assert_eq!(
        headers(&res),
        (vec!["public, max-age=60"], vec!["x-api-key", "cookie"])
    );
    // Also when `public` is declared: the header still changes what is answered.
    let res = get(&plain, "/shared-account").await;
    assert_eq!(headers(&res).1, ["x-api-key", "cookie"]);
    let res = get(&plain, "/own-account").await;
    assert_eq!(headers(&res), (vec!["private, max-age=60"], vec![]));

    let tokens = app().jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"));
    let res = get(&TestApp::new(tokens).await, "/account").await;
    assert_eq!(headers(&res).1, ["authorization", "x-api-key", "cookie"]);
}

// Gives every caller without a cookie a session of their own.
struct GuestSession;

impl Finisher for GuestSession {
    fn finish(&self, _: &EndpointMeta, _: &RequestHead, headers: &mut HeaderMap) {
        headers.append(header::SET_COOKIE, HeaderValue::from_static("guest=1"));
    }
}

// Each response carries the number of its visit, so that two of them can be told apart.
static VISITS: AtomicU32 = AtomicU32::new(0);

fn next_visit() -> HeaderValue {
    let visit = VISITS.fetch_add(1, Ordering::SeqCst);
    HeaderValue::try_from(format!("visit={visit}")).unwrap()
}

macro_rules! raw {
    ($name:ident, |$c:ident| $configure:expr, $response:expr) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = ();
            type Response = Raw;

            fn configure($c: &mut Config<Self>) {
                $configure;
            }

            async fn handle(&self, _: ()) -> Result<Raw> {
                Ok(Raw($response))
            }
        }
    };
}

fn with_cookie(status: u16, cache: Option<&'static str>) -> Response {
    let mut response = "ok".into_response();
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    let headers = response.headers_mut();
    headers.append(header::SET_COOKIE, next_visit());
    if let Some(cache) = cache {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    }
    response
}

raw!(
    Visit,
    |c| c
        .get("/visit")
        .allow_anonymous()
        .cache_with(CacheSettings::new(MINUTE).public()),
    with_cookie(200, None)
);
raw!(
    GuestVisit,
    |c| c.get("/guest-visit").allow_anonymous().cache(MINUTE),
    with_cookie(200, None)
);
raw!(
    UserVisit,
    |c| c.get("/user-visit").cache(MINUTE),
    with_cookie(200, None)
);
raw!(
    OwnPublic,
    |c| c.get("/own-public").allow_anonymous(),
    with_cookie(200, Some("public, max-age=5"))
);
raw!(
    Moved,
    |c| c.get("/moved").allow_anonymous().cache(MINUTE),
    with_cookie(302, Some("public, max-age=5"))
);
raw!(
    Uncached,
    |c| c.get("/uncached").allow_anonymous(),
    with_cookie(200, None)
);

#[processor]
struct Stamp;

impl PostProcessor<Stamped> for Stamp {
    async fn run(&self, ctx: &mut PostContext<'_, Stamped>) -> Result<()> {
        if let Ok(Raw(response)) = &mut ctx.result {
            let headers = response.headers_mut();
            headers.append(header::SET_COOKIE, next_visit());
        }
        Ok(())
    }
}

raw!(
    Stamped,
    |c| c
        .get("/stamped")
        .allow_anonymous()
        .cache_with(CacheSettings::new(MINUTE).public())
        .post_processor::<Stamp>(),
    "ok".into_response()
);

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for Log {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "hworks"
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Message(String);
        impl Visitor for Message {
            fn record_debug(&mut self, _: &Field, value: &dyn fmt::Debug) {
                self.0 = format!("{value:?}");
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        self.0.lock().unwrap().push(message.0);
    }

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

impl Log {
    fn cookie_warnings(&self) -> Vec<String> {
        let lines = self.0.lock().unwrap();
        lines
            .iter()
            .filter(|line| line.contains("sends a cookie"))
            .cloned()
            .collect()
    }
}

async fn cookie_app() -> TestApp {
    TestApp::new(
        App::new()
            .jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"))
            .without_discovery()
            .endpoint::<Visit>()
            .endpoint::<GuestVisit>()
            .endpoint::<UserVisit>()
            .endpoint::<OwnPublic>()
            .endpoint::<Moved>()
            .endpoint::<Uncached>()
            .endpoint::<Stamped>(),
    )
    .await
}

// Two clients ask one after the other: neither answer may be kept, and each is its own.
async fn assert_never_stored(path: &str, name: &str) {
    let log = Log::default();
    let _guard = tracing::subscriber::set_default(log.clone());
    let app = cookie_app().await;

    let first = get(&app, path).await;
    let second = get(&app, path).await;
    for res in [&first, &second] {
        assert_eq!(headers(res).0, ["no-store"], "{path}");
    }
    let cookies = [first.header("set-cookie"), second.header("set-cookie")];
    assert!(cookies.iter().all(Option::is_some), "{cookies:?}");
    assert_ne!(cookies[0], cookies[1]);

    let warnings = log.cookie_warnings();
    assert_eq!(warnings.len(), 1, "once: {warnings:?}");
    assert!(warnings[0].contains(name), "{}", warnings[0]);
}

#[tokio::test]
async fn a_cookie_is_never_public_even_when_public_is_declared() {
    assert_never_stored("/visit", "`Visit`").await;
}

#[tokio::test]
async fn a_cookie_from_a_post_processor_is_never_public() {
    assert_never_stored("/stamped", "`Stamped`").await;
}

#[tokio::test]
async fn a_cookie_is_not_stored_whatever_the_endpoint_asked_for() {
    assert_never_stored("/guest-visit", "`GuestVisit`").await;
    assert_never_stored("/own-public", "`OwnPublic`").await;
    // Not only successful responses.
    assert_never_stored("/moved", "`Moved`").await;

    let app = cookie_app().await;
    let user = app.as_user(Principal::new("u"));
    let res = get(&user, "/user-visit").await;
    assert_eq!(headers(&res).0, ["no-store"]);
    // An endpoint that asks for no caching is left alone.
    let res = get(&app, "/uncached").await;
    assert_eq!(headers(&res), (vec![], vec![]));
}

#[tokio::test]
async fn a_cookie_set_by_a_finisher_is_never_public() {
    let log = Log::default();
    let _guard = tracing::subscriber::set_default(log.clone());
    let app = TestApp::new(
        open_app()
            .jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"))
            .on_finish(GuestSession),
    )
    .await;

    for path in ["/greets", "/open-published", "/greets"] {
        let res = get(&app, path).await;
        assert_eq!(res.header("set-cookie"), Some("guest=1"));
        assert_eq!(headers(&res).0, ["no-store"], "{path}");
    }
    assert_eq!(log.cookie_warnings().len(), 2, "once for each endpoint");
}

#[endpoint]
pub struct Mine {
    user: Principal,
}

impl Endpoint for Mine {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/mine")
            .cache_with(CacheSettings::new(MINUTE).vary_by(["accept"]));
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(self.user.id().to_owned())
    }
}

#[request]
pub struct LogInRequest {
    pub user: String,
}

#[response]
pub struct Welcome {}

#[endpoint]
pub struct LogIn {
    cookies: CookieAuth,
}

impl Endpoint for LogIn {
    type Request = LogInRequest;
    type Response = SignedIn<Welcome>;

    fn configure(c: &mut Config<Self>) {
        c.post("/log-in").allow_anonymous();
    }

    async fn handle(&self, req: LogInRequest) -> Result<SignedIn<Welcome>> {
        Ok(self.cookies.sign_in(&Principal::new(req.user), Welcome {}))
    }
}

// The key is the user's name. `NAMED` says whether the authenticator tells its header.
struct ApiKeys<const NAMED: bool>;

impl<const NAMED: bool> Authenticator for ApiKeys<NAMED> {
    const HEADER: &'static str = if NAMED { "x-api-key" } else { "" };

    fn scheme(&self) -> SignInScheme {
        SignInScheme::Custom("api-key".into())
    }

    fn applies(&self, head: &Parts) -> bool {
        head.headers.contains_key("x-api-key")
    }

    async fn authenticate(&self, head: &Parts) -> Result<Option<Principal>> {
        let key = head.headers["x-api-key"].to_str().ok();
        Ok(key.map(Principal::new))
    }
}

type Sent<'a> = [(&'a str, &'a str)];

// A cache that honours `Vary` gives what it stored for one request to another only when every
// header the answer varies by is the same in both, and never for `*`.
fn reused(answer: &TestResponse<hworks::serde_json::Value>, first: &Sent, second: &Sent) -> bool {
    let sent = |request: &Sent, name: &str| {
        let found = request.iter().find(|h| h.0.eq_ignore_ascii_case(name));
        found.map(|h| h.1.to_owned())
    };
    headers(answer)
        .1
        .iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .all(|name| name != "*" && sent(first, name) == sent(second, name))
}

// Ann asks, signs out, and Bob asks the same within the minute, in the same browser.
async fn assert_not_reused(app: &TestApp, ann: &Sent<'_>, bob: &Sent<'_>, vary: &[&str]) {
    let ask = async |sent: &Sent<'_>| {
        let mut request = app.request(Method::GET, "/mine");
        for (name, value) in sent {
            request = request.header(name, value);
        }
        request.send().await
    };
    let first = ask(ann).await;
    let second = ask(bob).await;
    assert_eq!(
        (first.text(), second.text()),
        ("\"ann\"".into(), "\"bob\"".into())
    );
    assert_eq!(
        headers(&first),
        (vec!["private, max-age=60"], vary.to_vec())
    );
    assert!(!reused(&first, ann, bob), "Bob would get Ann's answer");
}

fn mine() -> App {
    App::new().without_discovery().endpoint::<Mine>()
}

#[tokio::test]
async fn a_private_answer_is_not_reused_for_another_token() {
    let app = TestApp::new(mine().jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"))).await;
    let jwt = app.services().get::<Jwt>().unwrap();
    let bearer = |user: &str| {
        let token = jwt.issue(&Principal::new(user), MINUTE).unwrap();
        format!("Bearer {token}")
    };
    let (ann, bob) = (bearer("ann"), bearer("bob"));
    let vary = ["accept", "authorization"];
    assert_not_reused(
        &app,
        &[("authorization", &ann)],
        &[("authorization", &bob)],
        &vary,
    )
    .await;
}

#[tokio::test]
async fn a_private_answer_is_not_reused_for_another_cookie() {
    let cookies = CookieAuth::new("a-key-for-tests-that-is-long-enough-to-pass")
        .valid_for(Duration::from_secs(600));
    let app = TestApp::new(mine().endpoint::<LogIn>().cookie_auth(cookies)).await;
    let cookie = async |user: &str| {
        let user = user.to_owned();
        let res = app.call::<LogIn>(LogInRequest { user }).await;
        let set = res.header("set-cookie").unwrap();
        set.split(';').next().unwrap().to_owned()
    };
    let (ann, bob) = (cookie("ann").await, cookie("bob").await);
    // The endpoint's own values stay, and cookie sign-in adds its header.
    let vary = ["accept", "cookie"];
    assert_not_reused(&app, &[("cookie", &ann)], &[("cookie", &bob)], &vary).await;
}

#[tokio::test]
async fn a_private_answer_is_not_reused_for_another_api_key() {
    let app = TestApp::new(mine().authenticator(ApiKeys::<true>)).await;
    let vary = ["accept", "x-api-key"];
    assert_not_reused(
        &app,
        &[("x-api-key", "ann")],
        &[("x-api-key", "bob")],
        &vary,
    )
    .await;
}

#[tokio::test]
async fn a_scheme_that_names_no_header_has_its_answers_never_reused() {
    let app = TestApp::new(mine().authenticator(ApiKeys::<false>)).await;
    let vary = ["accept", "*"];
    assert_not_reused(
        &app,
        &[("x-api-key", "ann")],
        &[("x-api-key", "bob")],
        &vary,
    )
    .await;
}
