#![forbid(unsafe_code)]

use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;

use hworks::TestResponse;
use hworks::http::Method;
use hworks::prelude::*;
use hworks::serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::advance;
use tracing::field::{Field, Visit};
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

endpoint!(Twice, |c| c
    .get("/twice")
    .allow_anonymous()
    .throttle(2, MINUTE));
endpoint!(AlsoTwice, |c| c
    .get("/also-twice")
    .allow_anonymous()
    .throttle(2, MINUTE));
endpoint!(ByHeader, |c| c
    .get("/by-header")
    .allow_anonymous()
    .throttle_by_header("X-Client-Id", 2, MINUTE));
endpoint!(Guarded, |c| c.get("/guarded").throttle(2, MINUTE));
endpoint!(Free, |c| c.get("/free").allow_anonymous());

#[request]
pub struct Named {
    #[header("x-client-id")]
    pub client: String,
}

#[endpoint]
pub struct OwnClient;

impl Endpoint for OwnClient {
    type Request = Named;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/own-client")
            .allow_anonymous()
            .throttle_by_header("x-client-id", 1, MINUTE);
    }

    async fn handle(&self, req: Named) -> Result<String> {
        Ok(req.client)
    }
}

fn bare() -> App {
    App::new()
        .jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"))
        .without_discovery()
}

fn app() -> App {
    bare()
        .endpoint::<Twice>()
        .endpoint::<AlsoTwice>()
        .endpoint::<ByHeader>()
        .endpoint::<Guarded>()
        .endpoint::<Free>()
        .endpoint::<OwnClient>()
}

async fn from(app: &TestApp, address: &str, path: &str) -> TestResponse<Value> {
    app.request(Method::GET, path)
        .client_address(address.parse().unwrap())
        .send()
        .await
}

async fn with(app: &TestApp, path: &str, headers: &[(&str, &str)]) -> u16 {
    let mut request = app.request(Method::GET, path);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    request.send().await.status().as_u16()
}

#[tokio::test(start_paused = true)]
async fn the_next_request_over_the_limit_waits_for_the_window_to_end() {
    let app = TestApp::new(app()).await;
    let get = || from(&app, "10.0.0.1:1000", "/twice");

    assert_eq!(get().await.status(), 200);
    advance(Duration::from_secs(20)).await;
    assert_eq!(get().await.status(), 200);
    let res = get().await;
    assert_eq!(res.status(), 429);
    assert_eq!(res.header("retry-after"), Some("40"));
    assert_eq!(res.problem().status, 429);

    advance(Duration::from_millis(39_500)).await;
    let res = get().await;
    assert_eq!(res.status(), 429, "refused requests do not move the window");
    assert_eq!(res.header("retry-after"), Some("1"), "rounded up");

    advance(Duration::from_millis(500)).await;
    assert_eq!(get().await.status(), 200);
    assert_eq!(get().await.status(), 200);
    let res = get().await;
    assert_eq!(res.status(), 429);
    assert_eq!(res.header("retry-after"), Some("60"));
}

#[tokio::test]
async fn each_endpoint_and_each_address_has_its_own_count() {
    let app = TestApp::new(app()).await;
    for port in ["1", "2"] {
        let res = from(&app, &format!("10.0.0.1:{port}"), "/twice").await;
        assert_eq!(res.status(), 200);
    }
    assert_eq!(from(&app, "10.0.0.1:3", "/twice").await.status(), 429);
    let mapped = from(&app, "[::ffff:10.0.0.1]:4", "/twice").await;
    assert_eq!(mapped.status(), 429, "the same address written as IPv6");
    assert_eq!(from(&app, "10.0.0.2:1", "/twice").await.status(), 200);
    assert_eq!(from(&app, "[2001:db8::1]:1", "/twice").await.status(), 200);
    assert_eq!(from(&app, "10.0.0.1:5", "/also-twice").await.status(), 200);
    for _ in 0..5 {
        assert_eq!(from(&app, "10.0.0.1:6", "/free").await.status(), 200);
    }
}

#[tokio::test]
async fn the_address_header_is_not_read_without_trust() {
    let app = TestApp::new(app()).await;
    let forged = async |address| with(&app, "/twice", &[("x-forwarded-for", address)]).await;
    assert_eq!(forged("1.1.1.1").await, 200);
    assert_eq!(forged("2.2.2.2").await, 200);
    assert_eq!(forged("3.3.3.3").await, 429);
}

#[tokio::test]
async fn a_trusted_forwarded_address_is_the_last_one() {
    let app = TestApp::new(app().trust_forwarded_for()).await;
    let get = async |lines: &[&str]| {
        let headers: Vec<_> = lines.iter().map(|v| ("x-forwarded-for", *v)).collect();
        with(&app, "/twice", &headers).await
    };

    // One address, then the same one behind whatever the client typed.
    assert_eq!(get(&["203.0.113.7"]).await, 200);
    assert_eq!(get(&["1.1.1.1, 2.2.2.2, 203.0.113.7"]).await, 200);
    assert_eq!(get(&["9.9.9.9, 203.0.113.7"]).await, 429);
    assert_eq!(get(&["8.8.8.8", "203.0.113.7"]).await, 429);
    assert_eq!(get(&["not an address, 203.0.113.7"]).await, 429);
    assert_eq!(get(&["203.0.113.7:4711"]).await, 429);
    // A forged leftmost address does not use up its owner's count.
    assert_eq!(get(&["1.1.1.1"]).await, 200);
    assert_eq!(get(&["203.0.113.7, 2001:db8::2"]).await, 200);

    for unidentified in [
        &[][..],
        &[""],
        &["unknown"],
        &["203.0.113.8, "],
        &["203.0.113.8", "garbage"],
    ] {
        assert_eq!(get(unidentified).await, 403, "{unidentified:?}");
    }
}

#[tokio::test]
async fn a_header_can_name_the_client() {
    let app = TestApp::new(app()).await;
    let get = async |id: &str| with(&app, "/by-header", &[("x-client-id", id)]).await;

    assert_eq!(get("a").await, 200);
    assert_eq!(get("a").await, 200);
    assert_eq!(get("a").await, 429);
    let elsewhere = app
        .request(Method::GET, "/by-header")
        .client_address("10.9.9.9:1".parse().unwrap())
        .header("x-client-id", "a");
    assert_eq!(elsewhere.send().await.status(), 429);
    assert_eq!(get("b").await, 200);

    assert_eq!(with(&app, "/by-header", &[]).await, 403, "missing");
    assert_eq!(get("").await, 403, "empty");
}

#[tokio::test]
async fn a_long_header_value_is_counted_like_any_other() {
    let app = TestApp::new(app()).await;
    let get = async |id: &str| with(&app, "/by-header", &[("x-client-id", id)]).await;
    let long = "x".repeat(2000);
    let other = format!("{}y", "x".repeat(1999));

    assert_eq!(get(&long).await, 200);
    assert_eq!(get(&long).await, 200);
    assert_eq!(get(&long).await, 429);
    // The same up to the last byte, and still another client.
    assert_eq!(get(&other).await, 200);
    assert_eq!(get(&other).await, 200);
    assert_eq!(get(&other).await, 429);
}

#[tokio::test]
async fn typed_calls_reach_throttled_endpoints() {
    for app in [app(), app().trust_forwarded_for()] {
        let app = TestApp::new(app).await;
        for _ in 0..2 {
            assert_eq!(app.call::<Twice>(()).await.status(), 200);
            assert_eq!(app.call::<ByHeader>(()).await.status(), 200);
        }
        assert_eq!(app.call::<Twice>(()).await.status(), 429);
        assert_eq!(app.call::<ByHeader>(()).await.status(), 429);

        // A request that has the header as a field speaks for itself.
        let call = async |client: &str| {
            let client = client.to_owned();
            app.call::<OwnClient>(Named { client }).await
        };
        assert_eq!(call("a").await.body(), "a");
        assert_eq!(call("b").await.body(), "b");
        assert_eq!(call("a").await.status(), 429);
    }
}

#[tokio::test]
async fn the_limit_comes_before_sign_in() {
    let app = TestApp::new(app()).await;
    assert_eq!(with(&app, "/guarded", &[]).await, 401);
    let bad = [("authorization", "Bearer nonsense")];
    assert_eq!(with(&app, "/guarded", &bad).await, 401);
    assert_eq!(with(&app, "/guarded", &[]).await, 429);
    let user = app.as_user(Principal::new("u"));
    assert_eq!(user.call::<Guarded>(()).await.status(), 429);
}

type OnEvent = Arc<OnceLock<Box<dyn Fn() + Send + Sync>>>;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>, OnEvent);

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
        impl Visit for Message {
            fn record_debug(&mut self, _: &Field, value: &dyn fmt::Debug) {
                self.0 = format!("{value:?}");
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        self.0.lock().unwrap().push(message.0);
        if let Some(on_event) = self.1.get() {
            on_event();
        }
    }

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

async fn send(address: SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nhost: test\r\nconnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

#[tokio::test]
async fn without_connection_information_the_client_is_unknown() {
    let log = Log::default();
    let _guard = tracing::subscriber::set_default(log.clone());
    let router = app().into_router().await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(hworks::axum::serve(listener, router).into_future());

    for _ in 0..3 {
        let response = send(address, "/twice").await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    }
    // Only the address is missing, so other limits still work.
    let response = send(address, "/free").await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    server.abort();

    let lines = log.0.lock().unwrap();
    let fixes: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("address is not available"))
        .collect();
    assert_eq!(fixes.len(), 1, "logged once: {lines:?}");
    for part in [
        "`Twice`",
        "into_make_service_with_connect_info::<SocketAddr>()",
        "App::trust_forwarded_for()",
    ] {
        assert!(fixes[0].contains(part), "{}", fixes[0]);
    }
}

#[tokio::test]
async fn the_limit_shows_in_the_responses_of_the_endpoint() {
    let app = TestApp::new(app()).await;
    let responds = |name: &str| {
        let endpoints = app.model().endpoints();
        let meta = endpoints.iter().find(|m| m.name == name).unwrap();
        meta.responds
            .iter()
            .map(|(status, _)| status.as_u16())
            .collect::<Vec<_>>()
    };
    assert_eq!(responds("Twice"), [429]);
    assert_eq!(responds("ByHeader"), [429]);
    assert!(responds("Free").is_empty());
}

endpoint!(NoHits, |c| c
    .get("/no-hits")
    .allow_anonymous()
    .throttle(0, MINUTE));
endpoint!(NoWindow, |c| c
    .get("/no-window")
    .allow_anonymous()
    .throttle(1, Duration::ZERO));
endpoint!(BadName, |c| c
    .get("/bad-name")
    .allow_anonymous()
    .throttle_by_header("client id", 1, MINUTE));

#[test]
fn a_limit_that_cannot_work_stops_startup() {
    let app = bare()
        .endpoint::<NoHits>()
        .endpoint::<NoWindow>()
        .endpoint::<BadName>();
    assert_eq!(
        app.assemble().problems(),
        [
            "`BadName` calls c.throttle_by_header with a name that is not a header name: use one \
             such as \"x-client-id\"",
            "`NoHits` has a rate limit of 0 requests in 60s: allow at least one request in a \
             window longer than zero",
            "`NoWindow` has a rate limit of 1 requests in 0ns: allow at least one request in a \
             window longer than zero",
        ]
    );
}

// Sends a request from another thread while this one waits, as a log writer would see it.
fn answers_meanwhile(app: TestApp) -> bool {
    let (answered, answer) = mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let status = runtime.block_on(async { app.call::<AlsoTwice>(()).await.status() });
        let _ = answered.send(status);
    });
    answer.recv_timeout(Duration::from_secs(5)).is_ok()
}

#[tokio::test(start_paused = true)]
async fn a_full_table_turns_nobody_away_and_still_counts_who_made_room() {
    let log = Log::default();
    let _guard = tracing::subscriber::set_default(log.clone());
    let app = TestApp::new(app()).await;
    let free: Arc<Mutex<Vec<bool>>> = Arc::default();
    let (seen, other) = (free.clone(), app.clone());
    let get = async |id: &str| with(&app, "/by-header", &[("x-client-id", id)]).await;

    for id in ["first", "first", "second", "second"] {
        assert_eq!(get(id).await, 200);
        advance(Duration::from_millis(1)).await;
    }
    for n in 2..100_000 {
        assert_eq!(get(&n.to_string()).await, 200);
    }
    assert_eq!(get("first").await, 429, "the table is just full");
    assert!(
        log.1
            .set(Box::new(move || {
                seen.lock().unwrap().push(answers_meanwhile(other.clone()))
            }))
            .is_ok()
    );

    assert_eq!(get("late").await, 200, "a new client is never turned away");
    assert_eq!(get("second").await, 429, "still counted");
    assert_eq!(get("first").await, 429, "still counted when it made room");
    assert_eq!(get("later").await, 200);

    let warnings = log.0.lock().unwrap();
    let warnings: Vec<_> = warnings
        .iter()
        .filter(|line| line.contains("tracking 100000 clients"))
        .collect();
    assert_eq!(warnings.len(), 1, "once a window: {warnings:?}");
    assert!(warnings[0].contains("`ByHeader`"), "{}", warnings[0]);
    assert_eq!(
        *free.lock().unwrap(),
        [true],
        "nothing is held while logging"
    );
}

#[tokio::test]
async fn an_ipv6_client_is_its_64_bit_prefix() {
    let app = TestApp::new(app()).await;
    let get = async |address: &str| from(&app, address, "/twice").await.status().as_u16();
    assert_eq!(get("[2001:db8:1:2::1]:1").await, 200);
    assert_eq!(get("[2001:db8:1:2:ffff:ffff:ffff:ffff]:1").await, 200);
    assert_eq!(get("[2001:db8:1:2:aaaa::9]:1").await, 429);
    assert_eq!(get("[2001:db8:1:3::1]:1").await, 200);
    // IPv4 written as IPv6 stays one address each.
    assert_eq!(get("[::ffff:10.0.0.1]:1").await, 200);
    assert_eq!(get("[::ffff:10.0.0.1]:1").await, 200);
    assert_eq!(get("[::ffff:10.0.0.2]:1").await, 200);
}

#[tokio::test]
async fn a_forwarded_ipv6_address_may_be_bracketed_without_a_port() {
    let app = TestApp::new(app().trust_forwarded_for()).await;
    let get = async |address: &str| with(&app, "/twice", &[("x-forwarded-for", address)]).await;
    assert_eq!(get("[2001:db8::1]").await, 200);
    assert_eq!(get("[2001:db8::1]:80").await, 200);
    assert_eq!(get("2001:db8::1").await, 429);
    assert_eq!(get("[1.2.3.4]").await, 403);
    assert_eq!(get("[2001:db8::1").await, 403);
}

endpoint!(Forever, |c| c
    .get("/forever")
    .allow_anonymous()
    .throttle(1, Duration::MAX));

#[tokio::test]
async fn the_longest_window_does_not_overflow() {
    let app = TestApp::new(bare().endpoint::<Forever>()).await;
    assert_eq!(app.call::<Forever>(()).await.status(), 200);
    let res = app.call::<Forever>(()).await;
    assert_eq!(res.status(), 429);
    let seconds: u64 = res.header("retry-after").unwrap().parse().unwrap();
    assert!(seconds > u64::MAX / 2, "{seconds}");
}

endpoint!(ByAuthorization, |c| c
    .get("/by-authorization")
    .throttle_by_header("authorization", 2, MINUTE));

#[tokio::test]
async fn a_typed_call_keeps_the_credentials_of_the_user() {
    let app = TestApp::new(bare().endpoint::<ByAuthorization>()).await;
    let ann = app.as_user(Principal::new("ann"));
    assert_eq!(ann.call::<ByAuthorization>(()).await.status(), 200);
    assert_eq!(ann.call::<ByAuthorization>(()).await.status(), 200);
    assert_eq!(ann.call::<ByAuthorization>(()).await.status(), 429);
    let bob = app.as_user(Principal::new("bob"));
    assert_eq!(bob.call::<ByAuthorization>(()).await.status(), 200);
    // Without a user there is no token to keep.
    assert_eq!(app.call::<ByAuthorization>(()).await.status(), 401);
}

#[request]
pub struct Shown {
    #[header("authorization")]
    pub authorization: Option<String>,
    #[header("cookie")]
    pub cookie: Option<String>,
}

#[endpoint]
pub struct Presented;

impl Endpoint for Presented {
    type Request = Shown;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/presented");
    }

    async fn handle(&self, shown: Shown) -> Result<String> {
        Ok(shown.authorization.or(shown.cookie).unwrap_or_default())
    }
}

async fn presented(user: &TestApp) -> String {
    let res = user.request(Method::GET, "/presented").send().await;
    assert_eq!(res.status(), 200);
    res.text()
}

#[tokio::test]
async fn a_user_presents_one_credential_on_every_call() {
    let cookies = CookieAuth::new("a-key-for-tests-that-is-long-enough").valid_for(MINUTE);
    let cookies = App::new().without_discovery().cookie_auth(cookies);
    let by_token = TestApp::new(bare().endpoint::<Presented>()).await;
    let by_cookie = TestApp::new(cookies.endpoint::<Presented>()).await;
    let ann = || Principal::new("ann");
    let users = [by_token.as_user(ann()), by_cookie.as_user(ann())];
    let first = [presented(&users[0]).await, presented(&users[1]).await];
    // A token says when it was made in whole seconds.
    std::thread::sleep(Duration::from_millis(1100));
    for (user, first) in users.iter().zip(&first) {
        assert_eq!(&presented(user).await, first);
        let elsewhere = user.from_address([192, 0, 2, 1].into());
        assert_eq!(&presented(&elsewhere).await, first);
    }
    assert_ne!(presented(&by_token.as_user(ann())).await, first[0]);
    assert_ne!(presented(&by_cookie.as_user(ann())).await, first[1]);
}

endpoint!(AddressThenHeader, |c| c
    .get("/address-then-header")
    .allow_anonymous()
    .throttle(1, MINUTE)
    .throttle_by_header("x-client-id", 1, MINUTE));
endpoint!(HeaderThenAddress, |c| c
    .get("/header-then-address")
    .allow_anonymous()
    .throttle_by_header("x-client-id", 1, MINUTE)
    .throttle(1, MINUTE)
    .throttle(2, MINUTE));
endpoint!(TwiceTheSame, |c| c
    .get("/twice-the-same")
    .allow_anonymous()
    .throttle(1, MINUTE)
    .throttle(2, MINUTE));

#[test]
fn an_endpoint_has_one_limit() {
    let app = bare()
        .endpoint::<AddressThenHeader>()
        .endpoint::<HeaderThenAddress>()
        .endpoint::<TwiceTheSame>();
    assert_eq!(
        app.assemble().problems(),
        [
            "`AddressThenHeader` calls both c.throttle and c.throttle_by_header, and an endpoint \
             has one limit: keep one of them",
            "`HeaderThenAddress` calls both c.throttle and c.throttle_by_header, and an endpoint \
             has one limit: keep one of them",
        ]
    );
}

#[tokio::test]
async fn a_nat64_client_is_the_ipv4_address_inside() {
    let app = TestApp::new(app()).await;
    let get = async |address: &str| from(&app, address, "/twice").await.status().as_u16();
    assert_eq!(get("[64:ff9b::10.0.0.1]:1").await, 200);
    assert_eq!(get("10.0.0.1:1").await, 200);
    assert_eq!(get("[64:ff9b::10.0.0.1]:1").await, 429, "one client");
    assert_eq!(get("[64:ff9b::198.51.100.7]:1").await, 200);
}

#[tokio::test]
async fn link_local_addresses_are_counted_one_by_one() {
    let app = TestApp::new(app()).await;
    let get = async |address: &str| from(&app, address, "/twice").await.status().as_u16();
    assert_eq!(get("[fe80::1]:1").await, 200);
    assert_eq!(get("[fe80::1]:1").await, 200);
    assert_eq!(get("[fe80::1]:1").await, 429);
    assert_eq!(get("[fe80::2]:1").await, 200);
}

#[endpoint]
pub struct OneStream;

impl Endpoint for OneStream {
    type Request = ();
    type Response = EventStream<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/one-stream").allow_anonymous().throttle(1, MINUTE);
    }

    async fn handle(&self, _: ()) -> Result<EventStream<u32>> {
        let items = futures_util::stream::iter([1]);
        Ok(EventStream::from_stream("number", items))
    }
}

#[tokio::test]
async fn a_test_chooses_the_address_its_calls_come_from() {
    for app in [app(), app().trust_forwarded_for()] {
        let app = TestApp::new(app.endpoint::<OneStream>()).await;
        let from = |address: &str| app.from_address(address.parse().unwrap());
        let (first, second) = (from("192.0.2.1"), from("2001:db8::2"));

        // Typed calls.
        for _ in 0..2 {
            assert_eq!(first.call::<Twice>(()).await.status(), 200);
        }
        assert_eq!(first.call::<Twice>(()).await.status(), 429);
        assert_eq!(second.call::<Twice>(()).await.status(), 200);

        // Raw requests count with the typed calls of the same address.
        assert_eq!(with(&first, "/twice", &[]).await, 429);
        assert_eq!(with(&second, "/twice", &[]).await, 200);
        assert_eq!(with(&second, "/twice", &[]).await, 429);

        // So do streams.
        assert_eq!(first.stream::<OneStream>(()).await.next().await, Some(1));
        assert_eq!(second.stream::<OneStream>(()).await.next().await, Some(1));
        assert_eq!(with(&first, "/one-stream", &[]).await, 429);
        assert_eq!(with(&from("192.0.2.3"), "/one-stream", &[]).await, 200);

        // And it goes with `as_user`, whichever comes first.
        let user = from("192.0.2.4").as_user(Principal::new("u"));
        assert_eq!(user.call::<Guarded>(()).await.status(), 200);
    }
}

endpoint!(ByOrg, |c| c
    .get("/by-org")
    .roles(["member"])
    .throttle_by_claim("org", 2, MINUTE));
endpoint!(ByCaller, |c| c
    .get("/by-caller")
    .throttle_by_claim("sub", 1, MINUTE));

#[tokio::test(start_paused = true)]
async fn a_limit_by_claim_is_shared_by_the_callers_with_its_value() {
    let app = bare().endpoint::<ByOrg>().endpoint::<ByCaller>();
    let app = TestApp::new(app).await;
    let member = |id: &str, org| app.as_user(Principal::new(id).role("member").claim("org", org));
    let by_org = async |user: &TestApp| user.call::<ByOrg>(()).await;

    // Whoever is refused by the access rules takes nothing from the others.
    let outsider = app.as_user(Principal::new("eve").claim("org", 1));
    for _ in 0..3 {
        assert_eq!(by_org(&outsider).await.status(), 403);
    }

    let (ann, bob) = (member("ann", 1), member("bob", 1));
    assert_eq!(by_org(&ann).await.status(), 200);
    // From wherever they call.
    let elsewhere = bob.from_address([192, 0, 2, 9].into());
    assert_eq!(by_org(&elsewhere).await.status(), 200);
    for user in [&ann, &bob] {
        let refused = by_org(user).await;
        assert_eq!(refused.status(), 429);
        assert_eq!(refused.header("retry-after"), Some("60"));
    }
    assert_eq!(by_org(&member("cid", 2)).await.status(), 200);

    tokio::time::advance(MINUTE).await;
    assert_eq!(by_org(&ann).await.status(), 200);

    let ids = ["ann", "bob"].map(|id| app.as_user(Principal::new(id)));
    for user in &ids {
        assert_eq!(user.call::<ByCaller>(()).await.status(), 200);
        assert_eq!(user.call::<ByCaller>(()).await.status(), 429);
    }
}

#[tokio::test]
async fn a_caller_without_the_claim_is_refused_and_not_counted_with_others_like_them() {
    let app = TestApp::new(bare().endpoint::<ByOrg>()).await;
    let without = Principal::new("ann").role("member");
    let empty = without.clone().claim("org", None::<i32>);
    for principal in [without, empty] {
        let answer = app.as_user(principal).call::<ByOrg>(()).await;
        assert_eq!(answer.status(), 403);
    }
}

endpoint!(ClaimOfNobody, |c| c
    .get("/claim-of-nobody")
    .allow_anonymous()
    .throttle_by_claim("org", 1, MINUTE));
endpoint!(ClaimThenHeader, |c| c
    .get("/claim-then-header")
    .throttle_by_claim("org", 1, MINUTE)
    .throttle_by_header("x-client-id", 1, MINUTE));

#[test]
fn a_limit_by_claim_needs_a_caller_and_stands_alone() {
    let app = bare()
        .endpoint::<ClaimOfNobody>()
        .endpoint::<ClaimThenHeader>();
    assert_eq!(
        app.assemble().problems(),
        [
            "`ClaimOfNobody` calls c.throttle_by_claim and allows anonymous callers, who have no \
             claims: use c.throttle, or remove allow_anonymous()",
            "`ClaimThenHeader` calls both c.throttle_by_claim and c.throttle_by_header, and an \
             endpoint has one limit: keep one of them",
        ]
    );
}
