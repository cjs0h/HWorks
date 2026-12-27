use std::any::TypeId;
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::http::header::{FORWARDED, InvalidHeaderName, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use tokio::time::Instant;

use crate::app::{App, Model};
use crate::auth::Principal;
use crate::binding::FieldSource;
use crate::endpoint::{Config, Endpoint, EndpointMeta};
use crate::errors::ApiError;
use crate::log;
use crate::pipeline::{BeforeAuth, BeforeRequest};
use crate::testing::{TestApp, TestRequest};

const MAX_CLIENTS: usize = 100_000;
// The places for what is left of clients that made room for others: 4 MiB for an endpoint that has
// had to forget one.
const TRACES: usize = 1 << 17;
const FORWARDED_FOR: &str = "x-forwarded-for";
const SWEEP_EVERY: Duration = Duration::from_secs(60);
const PROXY_AGAIN: Duration = Duration::from_secs(60);

struct Throttle {
    hits: u32,
    window: Duration,
    by: By,
    // The other one, when two of `throttle`, `throttle_by_header` and `throttle_by_claim` were
    // called.
    besides: Option<&'static str>,
}

// What tells one client from another.
enum By {
    Address,
    Header(Result<HeaderName, InvalidHeaderName>),
    Claim(String),
}

impl By {
    fn call(&self) -> &'static str {
        match self {
            Self::Address => "c.throttle",
            Self::Header(_) => "c.throttle_by_header",
            Self::Claim(_) => "c.throttle_by_claim",
        }
    }
}

// What the hook, the sweeper and `trust_forwarded_for` share.
#[derive(Clone, Default)]
pub(crate) struct Limits {
    trust_forwarded_for: Arc<AtomicBool>,
    // Seeded at random, so that nobody can make two values share a counter.
    value_hasher: RandomState,
    endpoints: Arc<Mutex<HashMap<TypeId, Counters>>>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Client {
    Address(IpAddr),
    // The hash of a header or claim: every client takes the same memory, however long its value.
    Value(u64),
}

#[derive(Clone, Copy)]
struct Window {
    start: Instant,
    count: u32,
}

// The window of a client that made room for another, under the hash of the client.
struct Trace {
    client: u64,
    window: Window,
}

// The clients of one endpoint. `order` holds the same clients, oldest window first, which is
// also the order in which the windows end, but for those of clients that came back.
struct Counters {
    length: Duration,
    windows: HashMap<Client, Window>,
    order: VecDeque<Client>,
    // Empty until a client has to make room. Anyone can invent a hundred thousand clients, and
    // would otherwise start anew after that.
    traces: Vec<Option<Trace>>,
    eviction_logged: Option<Instant>,
}

impl Counters {
    fn new(length: Duration) -> Self {
        Self {
            length,
            windows: HashMap::new(),
            order: VecDeque::new(),
            traces: Vec::new(),
            eviction_logged: None,
        }
    }

    // The window lasts from its start until just before its length has passed.
    fn lasts(&self, window: &Window, now: Instant) -> bool {
        now.duration_since(window.start) < self.length
    }

    fn trace(&self, client: &Client) -> (u64, usize) {
        // Seeded at random, so that nobody can tell which clients share a place.
        let hash = self.windows.hasher().hash_one(client);
        (hash, hash as usize % TRACES)
    }

    // Of two clients that share a place, the one nearer to its limit keeps it.
    fn leave_trace(&mut self, client: &Client, window: Window, now: Instant) {
        if self.traces.is_empty() {
            self.traces.resize_with(TRACES, || None);
        }
        let (client, place) = self.trace(client);
        let taken = self.traces[place].as_ref().is_some_and(|other| {
            let more = other.window.count >= window.count;
            other.client != client && more && self.lasts(&other.window, now)
        });
        if !taken {
            self.traces[place] = Some(Trace { client, window });
        }
    }

    fn traced(&self, client: &Client, now: Instant) -> Option<Window> {
        let (client, place) = self.trace(client);
        let trace = self.traces.get(place)?.as_ref()?;
        (trace.client == client && self.lasts(&trace.window, now)).then_some(trace.window)
    }

    fn drop_finished(&mut self, now: Instant) {
        while let Some(oldest) = self.order.front() {
            if self.lasts(&self.windows[oldest], now) {
                break;
            }
            self.windows.remove(oldest);
            self.order.pop_front();
        }
    }

    // `Err` holds how long the client has to wait. `Ok(true)` means that another client was
    // forgotten to make room.
    fn hit(&mut self, client: Client, hits: u32) -> Result<bool, Duration> {
        let now = Instant::now();
        self.drop_finished(now);
        let known = self.windows.get(&client).copied();
        let held = known.is_some();
        // One that came back may have ended behind others that have not.
        let window = known
            .filter(|window| self.lasts(window, now))
            .or_else(|| self.traced(&client, now));
        let mut window = window.unwrap_or(Window {
            start: now,
            count: 0,
        });
        if window.count >= hits {
            return Err(self.length.saturating_sub(now.duration_since(window.start)));
        }
        window.count = window.count.saturating_add(1);
        if held {
            self.windows.insert(client, window);
            return Ok(false);
        }
        // A new client is never turned away: the window that ends soonest makes room.
        let full = self.windows.len() >= MAX_CLIENTS;
        if full
            && let Some(oldest) = self.order.pop_front()
            && let Some(window) = self.windows.remove(&oldest)
        {
            self.leave_trace(&oldest, window, now);
        }
        self.windows.insert(client.clone(), window);
        self.order.push_back(client);
        Ok(full)
    }
}

impl Limits {
    // Whom a request from `peer` comes from, as far as that is known.
    pub(crate) fn client_address(
        &self,
        headers: &HeaderMap,
        peer: Option<SocketAddr>,
    ) -> Option<IpAddr> {
        let address = if self.trust_forwarded_for.load(Ordering::Relaxed) {
            forwarded_for(headers)?
        } else {
            peer?.ip()
        };
        Some(network(address))
    }

    fn of_value(&self, value: &[u8]) -> Client {
        Client::Value(self.value_hasher.hash_one(value))
    }

    fn count(
        &self,
        endpoint: &EndpointMeta,
        throttle: &Throttle,
        client: Client,
    ) -> Result<(), ApiError> {
        match self.hit(endpoint.type_id, client, throttle.hits, throttle.window) {
            Ok(false) => Ok(()),
            Ok(true) => {
                log::warn(&format!(
                    "the rate limit of `{}` is tracking {MAX_CLIENTS} clients: the oldest \
                     windows are dropped early to make room",
                    endpoint.name
                ));
                Ok(())
            }
            Err(wait) => {
                let part = u64::from(wait.subsec_nanos() > 0);
                let seconds = wait.as_secs().saturating_add(part).max(1);
                Err(
                    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too many requests")
                        .with_header(RETRY_AFTER, HeaderValue::from(seconds)),
                )
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<TypeId, Counters>> {
        self.endpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    // `Ok(true)` asks the caller to log that clients are being forgotten, at most once a
    // window. The lock is released by then.
    fn hit(
        &self,
        endpoint: TypeId,
        client: Client,
        hits: u32,
        length: Duration,
    ) -> Result<bool, Duration> {
        let mut endpoints = self.lock();
        let counters = endpoints
            .entry(endpoint)
            .or_insert_with(|| Counters::new(length));
        let evicted = counters.hit(client, hits)?;
        let report = evicted
            && counters
                .eviction_logged
                .is_none_or(|at| at.elapsed() >= length);
        if report {
            counters.eviction_logged = Some(Instant::now());
        }
        Ok(report)
    }

    // Frees what finished windows hold, also for endpoints that get no more requests.
    fn sweep(&self) {
        let now = Instant::now();
        self.lock().retain(|_, counters| {
            counters.drop_finished(now);
            if counters.windows.len() < counters.windows.capacity() / 4 {
                counters.windows.shrink_to_fit();
                counters.order.shrink_to_fit();
            }
            !counters.windows.is_empty()
        });
    }
}

struct RateLimit {
    limits: Limits,
    address_logged: AtomicBool,
    proxy_logged: Mutex<Option<Instant>>,
}

impl RateLimit {
    fn client(&self, throttle: &Throttle, request: &BeforeRequest<'_>) -> Option<Client> {
        let headers = &request.head.headers;
        if let By::Header(name) = &throttle.by {
            let value = headers.get(name.as_ref().ok()?)?.as_bytes();
            return (!value.is_empty()).then(|| self.limits.of_value(value));
        }
        let address = self.limits.client_address(headers, request.client);
        let forwarded = self.limits.trust_forwarded_for.load(Ordering::Relaxed);
        if request.client.is_none() && !forwarded {
            self.log_missing_address(&request.endpoint.name);
        }
        if let Some(peer) = request.client
            && !forwarded
        {
            self.log_untrusted_proxy(headers, peer.ip().to_canonical());
        }
        address.map(Client::Address)
    }

    // A proxy that HWorks was not told of makes one client of all of its own. Anyone can send
    // the header, so this changes nothing but the log.
    fn log_untrusted_proxy(&self, headers: &HeaderMap, peer: IpAddr) {
        if !headers.contains_key(FORWARDED) && !headers.contains_key(FORWARDED_FOR) {
            return;
        }
        let mut logged = self
            .proxy_logged
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if logged.is_some_and(|at| at.elapsed() < PROXY_AGAIN) {
            return;
        }
        *logged = Some(Instant::now());
        drop(logged);
        log::warn(&format!(
            "{peer} sent a forwarding header but is not a trusted proxy: rate limits count all \
             its clients as one. If every request comes through it and it appends to \
             X-Forwarded-For, call App::trust_forwarded_for()"
        ));
    }

    // Once, so that requests cannot fill the log.
    fn log_missing_address(&self, endpoint: &str) {
        if !self.address_logged.swap(true, Ordering::Relaxed) {
            log::error(&format!(
                "`{endpoint}` limits requests by client address, but the address is not \
                 available, so they get 403: serve with App::serve, or with \
                 into_make_service_with_connect_info::<SocketAddr>(), or call \
                 App::trust_forwarded_for() behind a proxy"
            ));
        }
    }
}

// One IPv6 host usually has a whole /64 to take addresses from, so that is one client.
pub(crate) fn network(address: IpAddr) -> IpAddr {
    // `64:ff9b::/96`: an IPv4 client behind a NAT64 gateway, in the last 32 bits.
    const NAT64: u128 = 0x0064_ff9b << 96;
    let IpAddr::V6(v6) = address.to_canonical() else {
        return address.to_canonical();
    };
    let bits = v6.to_bits();
    if bits >> 32 == NAT64 >> 32 {
        Ipv4Addr::from_bits(bits as u32).into()
    } else if v6.is_unicast_link_local() {
        // Every host on a link shares `fe80::/64`.
        v6.into()
    } else {
        Ipv6Addr::from_bits(bits & (u128::MAX << 64)).into()
    }
}

// The site a client's network is of: whoever has one has up to 65,536 networks to call from. An
// Internet provider may have as many customers in it, so this is only for what a site must not
// fill, and not for how often one of them may call.
pub(crate) fn site(network: IpAddr) -> IpAddr {
    match network {
        IpAddr::V6(v6) if !v6.is_unicast_link_local() => {
            Ipv6Addr::from_bits(v6.to_bits() & (u128::MAX << 80)).into()
        }
        network => network,
    }
}

// The last address is the one the nearest proxy added. The client can write any before it.
fn forwarded_for(headers: &HeaderMap) -> Option<IpAddr> {
    let line = headers.get_all(FORWARDED_FOR).iter().next_back()?;
    let last = line.as_bytes().rsplit(|b| *b == b',').next()?;
    let text = std::str::from_utf8(last).ok()?.trim();
    let bracketed = || text.strip_prefix('[')?.strip_suffix(']');
    text.parse()
        .ok()
        .or_else(|| text.parse::<SocketAddr>().ok().map(|a| a.ip()))
        .or_else(|| bracketed()?.parse::<Ipv6Addr>().ok().map(IpAddr::V6))
}

impl BeforeAuth for RateLimit {
    // Claims are known only after sign-in: `check_claim` counts by them.
    fn applies(&self, endpoint: &EndpointMeta) -> bool {
        let throttle = endpoint.extensions.get::<Throttle>();
        throttle.is_some_and(|throttle| !matches!(throttle.by, By::Claim(_)))
    }

    async fn check(&self, request: BeforeRequest<'_>) -> Result<(), ApiError> {
        let endpoint = request.endpoint;
        let Some(throttle) = endpoint.extensions.get::<Throttle>() else {
            return Ok(());
        };
        let Some(client) = self.client(throttle, &request) else {
            return Err(ApiError::forbidden());
        };
        self.limits.count(endpoint, throttle, client)
    }
}

// The limit of `throttle_by_claim`, for a caller whom the access rules have let through.
pub(crate) fn check_claim(
    limits: &Limits,
    endpoint: &EndpointMeta,
    caller: Option<&Principal>,
) -> Result<(), ApiError> {
    let Some(throttle) = endpoint.extensions.get::<Throttle>() else {
        return Ok(());
    };
    let By::Claim(name) = &throttle.by else {
        return Ok(());
    };
    let value = caller.and_then(|caller| caller.claim_value(name));
    let value = value
        .filter(|value| !value.is_null())
        .ok_or_else(ApiError::forbidden)?;
    let client = limits.of_value(value.to_string().as_bytes());
    limits.count(endpoint, throttle, client)
}

impl<E: Endpoint> Config<E> {
    /// At most `hits` calls in each `window` from one client address, then 429. It counts per
    /// address, not per account, in the memory of each instance. Behind a reverse proxy every
    /// caller has the proxy's address unless `App::trust_forwarded_for` is called.
    pub fn throttle(&mut self, hits: u32, window: Duration) -> &mut Self {
        self.limit(hits, window, By::Address)
    }

    pub fn throttle_by_header(
        &mut self,
        name: impl AsRef<str>,
        hits: u32,
        window: Duration,
    ) -> &mut Self {
        let name = HeaderName::try_from(name.as_ref());
        self.limit(hits, window, By::Header(name))
    }

    /// As `throttle`, for the callers who share the value of this claim, such as those of one
    /// organisation; `sub` counts each caller for themselves. It counts after sign-in, so a
    /// caller who is refused by then is not counted, and one without the claim gets 403.
    pub fn throttle_by_claim(
        &mut self,
        name: impl Into<String>,
        hits: u32,
        window: Duration,
    ) -> &mut Self {
        self.limit(hits, window, By::Claim(name.into()))
    }

    fn limit(&mut self, hits: u32, window: Duration, by: By) -> &mut Self {
        let earlier = self.extensions().get::<Throttle>();
        let first = earlier.is_none();
        let besides = earlier.and_then(|old| {
            let other = old.by.call();
            (other != by.call()).then_some(other).or(old.besides)
        });
        self.extensions_mut().insert(Throttle {
            hits,
            window,
            by,
            besides,
        });
        if first {
            self.responds(429, "Too many requests");
        }
        self
    }
}

pub(crate) fn throttled(endpoint: &EndpointMeta) -> bool {
    endpoint.extensions.get::<Throttle>().is_some()
}

// The request header that an endpoint's limit tells clients apart by.
pub(crate) fn throttle_header(endpoint: &EndpointMeta) -> Option<&HeaderName> {
    match &endpoint.extensions.get::<Throttle>()?.by {
        By::Header(name) => name.as_ref().ok(),
        By::Address | By::Claim(_) => None,
    }
}

fn check(model: &Model, problems: &mut Vec<String>) {
    for endpoint in model.endpoints() {
        let Some(throttle) = endpoint.extensions.get::<Throttle>() else {
            continue;
        };
        if throttle.hits == 0 || throttle.window.is_zero() {
            problems.push(format!(
                "`{}` has a rate limit of {} requests in {:?}: allow at least one request in a \
                 window longer than zero",
                endpoint.name, throttle.hits, throttle.window
            ));
        }
        if let Some(other) = throttle.besides {
            let mut calls = [other, throttle.by.call()];
            calls.sort_unstable();
            problems.push(format!(
                "`{}` calls both {} and {}, and an endpoint has one limit: keep one of them",
                endpoint.name, calls[0], calls[1]
            ));
        }
        if matches!(throttle.by, By::Claim(_)) && endpoint.access.is_anonymous() {
            problems.push(format!(
                "`{}` calls c.throttle_by_claim and allows anonymous callers, who have no \
                 claims: use c.throttle, or remove allow_anonymous()",
                endpoint.name
            ));
        }
        if matches!(throttle.by, By::Header(Err(_))) {
            problems.push(format!(
                "`{}` calls c.throttle_by_header with a name that is not a header name: use one \
                 such as \"x-client-id\"",
                endpoint.name
            ));
        }
    }
}

// Gives a typed test call what the limit needs to know its client.
pub(crate) fn identify(app: &TestApp, meta: &EndpointMeta, request: TestRequest) -> TestRequest {
    let Some(throttle) = meta.extensions.get::<Throttle>() else {
        return request;
    };
    // A chosen address is reported when the request is sent.
    let trusts = app.client.is_none() && trusts_forwarded_for(app.model());
    let (name, value) = match &throttle.by {
        By::Header(Ok(name)) => (name.as_str(), "test-client".to_owned()),
        By::Address if trusts => (FORWARDED_FOR, Ipv4Addr::LOCALHOST.to_string()),
        _ => return request,
    };
    // A request with its own field for the header speaks for itself.
    let declared = meta.request.fields.iter().any(|field| {
        field.source == FieldSource::Header && field.wire_name.eq_ignore_ascii_case(name)
    });
    // `as_user` puts its credentials in when the request is sent, unless the header is taken.
    let credentials = matches!(&app.signed_in, Some(Some((taken, _))) if taken == name);
    if declared || credentials {
        request
    } else {
        request.header(name, value)
    }
}

pub(crate) fn trusts_forwarded_for(model: &Model) -> bool {
    let limits = model.extensions().get::<Limits>();
    limits.is_some_and(|limits| limits.trust_forwarded_for.load(Ordering::Relaxed))
}

// A test call from a chosen address also carries what a trusted proxy would say about it.
pub(crate) fn report_address(app: &TestApp, client: SocketAddr, headers: &mut HeaderMap) {
    if app.client.is_some() && trusts_forwarded_for(app.model()) {
        let address = HeaderValue::from_str(&client.ip().to_string());
        let address = address.expect("an address is a header value");
        headers.entry(FORWARDED_FOR).or_insert(address);
    }
}

impl App {
    // Behind a proxy that appends the caller's address to `X-Forwarded-For`.
    pub fn trust_forwarded_for(mut self) -> Self {
        let limits = self.extensions_mut().get_or_default::<Limits>();
        limits.trust_forwarded_for.store(true, Ordering::Relaxed);
        self
    }
}

pub(crate) fn install(mut app: App) -> App {
    // The same state whether `trust_forwarded_for` is called before this or after.
    let limits = app.extensions_mut().get_or_default::<Limits>().clone();
    let swept = limits.clone();
    app.before_auth(RateLimit {
        limits,
        address_logged: AtomicBool::new(false),
        proxy_logged: Mutex::new(None),
    })
    .check(check)
    .background(|startup| async move {
        let stopping = || startup.tasks().stopping();
        while tokio::time::timeout(SWEEP_EVERY, stopping()).await.is_err() {
            swept.sweep();
        }
    })
}

// What no request can show: the memory behind the counters, and a lock left poisoned.
#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use axum::http::Method;

    use super::*;
    use crate::StartOptions;
    use crate::log::captured;
    use crate::services::inject::{Dependency, Inject, Kind, Scope};

    const LENGTH: Duration = Duration::from_secs(10);

    fn client(n: u32) -> Client {
        Client::Address(Ipv4Addr::from_bits(n).into())
    }

    // Built by hand: `#[endpoint]` would register it for every test of the crate.
    struct Limited<const BY_HEADER: bool>;

    impl<const BY_HEADER: bool> Inject for Limited<BY_HEADER> {
        const KIND: Kind = Kind::Endpoint;

        fn dependencies() -> Vec<Dependency> {
            Vec::new()
        }

        fn inject(_: &Scope) -> Result<Self, ApiError> {
            Ok(Self)
        }
    }

    impl<const BY_HEADER: bool> Endpoint for Limited<BY_HEADER> {
        type Request = ();
        type Response = String;

        fn configure(c: &mut Config<Self>) {
            if BY_HEADER {
                c.get("/by-header").allow_anonymous();
                c.throttle_by_header("x-client-id", 100, LENGTH);
            } else {
                c.get("/by-address").allow_anonymous().throttle(1, LENGTH);
            }
        }

        async fn handle(&self, _: ()) -> crate::Result<String> {
            Ok("done".into())
        }
    }

    fn limited() -> App {
        let app = App::new().without_discovery();
        app.endpoint::<Limited<false>>().endpoint::<Limited<true>>()
    }

    async fn get(app: &TestApp, path: &str, peer: &str, header: Option<(&str, &str)>) -> u16 {
        let peer = peer.parse().unwrap();
        let mut request = app.request(Method::GET, path).client_address(peer);
        request = request.header("x-client-id", "one");
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        request.send().await.status().as_u16()
    }

    fn proxy_warnings() -> Vec<String> {
        let lines = captured::lines().into_iter();
        let warnings = lines.filter(|(level, _)| *level == tracing::Level::WARN);
        warnings.map(|(_, line)| line).collect()
    }

    fn warning(peer: &str) -> String {
        format!(
            "{peer} sent a forwarding header but is not a trusted proxy: rate limits count all \
             its clients as one. If every request comes through it and it appends to \
             X-Forwarded-For, call App::trust_forwarded_for()"
        )
    }

    #[tokio::test(start_paused = true)]
    async fn an_untrusted_proxy_is_reported_once_a_minute_and_still_not_believed() {
        captured::start();
        let app = TestApp::new(limited()).await;
        let (by, proxy) = ("/by-address", "203.0.113.7:4000");
        let forwarded = |value| Some(("x-forwarded-for", value));

        assert_eq!(get(&app, by, "192.0.2.1:1", None).await, 200);
        assert_eq!(proxy_warnings(), [""; 0], "a direct client");

        assert_eq!(get(&app, by, proxy, forwarded("198.51.100.1")).await, 200);
        assert_eq!(get(&app, by, proxy, forwarded("198.51.100.2")).await, 429);
        let standard = Some(("forwarded", "for=198.51.100.3"));
        assert_eq!(get(&app, by, "203.0.113.8:1", standard).await, 200);
        assert_eq!(proxy_warnings(), [warning("203.0.113.7")]);

        tokio::time::advance(PROXY_AGAIN - Duration::from_millis(1)).await;
        assert_eq!(get(&app, by, "203.0.113.8:1", standard).await, 200);
        assert_eq!(proxy_warnings().len(), 1, "within the minute");
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(get(&app, by, "203.0.113.8:1", standard).await, 429);
        assert_eq!(
            proxy_warnings(),
            [warning("203.0.113.7"), warning("203.0.113.8")]
        );
    }

    #[tokio::test]
    async fn a_trusted_proxy_and_a_limit_by_header_are_not_reported() {
        captured::start();
        let forwarded = Some(("x-forwarded-for", "198.51.100.1"));
        let trusting = TestApp::new(limited().trust_forwarded_for()).await;
        let proxy = "203.0.113.7:4000";
        assert_eq!(get(&trusting, "/by-address", proxy, forwarded).await, 200);

        let app = TestApp::new(limited()).await;
        assert_eq!(get(&app, "/by-header", proxy, forwarded).await, 200);
        assert_eq!(proxy_warnings(), [""; 0]);
    }

    #[tokio::test(start_paused = true)]
    async fn finished_windows_are_freed_without_another_request() {
        let app = App::new().without_discovery();
        let running = app.assemble().start(StartOptions::default()).await.unwrap();
        let limits = running
            .model()
            .extensions()
            .get::<Limits>()
            .unwrap()
            .clone();
        for n in 0..1000 {
            limits
                .hit(TypeId::of::<u8>(), client(n), 1, LENGTH)
                .unwrap();
        }
        let long = SWEEP_EVERY * 10;
        limits.hit(TypeId::of::<u16>(), client(0), 1, long).unwrap();

        tokio::time::sleep(SWEEP_EVERY + Duration::from_secs(1)).await;
        {
            let endpoints = limits.lock();
            assert!(!endpoints.contains_key(&TypeId::of::<u8>()));
            assert_eq!(endpoints[&TypeId::of::<u16>()].windows.len(), 1);
        }

        let before = Instant::now();
        running.shutdown().await;
        assert!(
            before.elapsed() < Duration::from_secs(1),
            "the sweeper stops"
        );
    }

    // Whoever has used up a limit cannot have that forgotten by making up clients.
    #[tokio::test(start_paused = true)]
    async fn a_client_that_made_room_for_others_is_still_counted() {
        let mut counters = Counters::new(LENGTH);
        let invented = Cell::new(1000);
        let crowd = |counters: &mut Counters| {
            for _ in 0..MAX_CLIENTS + 1 {
                invented.set(invented.get() + 1);
                assert!(counters.hit(client(invented.get()), 3).is_ok());
            }
        };
        for (n, hits) in [(1, 3), (2, 2)] {
            for _ in 0..hits {
                assert!(counters.hit(client(n), 3).is_ok());
            }
        }
        tokio::time::advance(Duration::from_secs(4)).await;
        for _ in 0..3 {
            crowd(&mut counters);
            assert!(!counters.windows.contains_key(&client(1)));
            assert_eq!(counters.hit(client(1), 3), Err(Duration::from_secs(6)));
        }
        // The other has one call left.
        assert!(counters.hit(client(2), 3).is_ok());
        assert_eq!(counters.hit(client(2), 3), Err(Duration::from_secs(6)));
        assert_eq!(counters.windows.len(), MAX_CLIENTS);
        assert_eq!(counters.traces.len(), TRACES);
        assert!(size_of::<Option<Trace>>() <= 32);

        // Both windows end when they would have, though one is behind younger ones by now.
        tokio::time::advance(Duration::from_secs(6)).await;
        for n in [1, 2] {
            for _ in 0..3 {
                assert!(counters.hit(client(n), 3).is_ok(), "{n}");
            }
            assert_eq!(counters.hit(client(n), 3), Err(LENGTH), "{n}");
        }
    }

    #[test]
    fn a_poisoned_lock_still_counts() {
        let limits = Limits::default();
        let poisoner = limits.clone();
        let panicked = std::thread::spawn(move || {
            let _held = poisoner.lock();
            panic!("poisons the lock");
        });
        assert!(panicked.join().is_err());
        assert!(limits.endpoints.is_poisoned());

        let hit = || limits.hit(TypeId::of::<u8>(), client(1), 1, LENGTH);
        assert!(hit().is_ok());
        assert!(hit().is_err());
        limits.sweep();
    }
}
