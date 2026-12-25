#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use hworks::axum::body::{Body, Bytes};
use hworks::http::{HeaderMap, HeaderValue, Method, header};
use hworks::prelude::*;
use hworks::serde_json::{Value, json};
use hworks::{
    Around, BeforeAuth, BeforeRequest, Call, EndpointMeta, Finisher, Next, Reply, RequestHead,
    Respond, ResponseDoc, StatusCode, Tasks,
};
use tokio::sync::Notify;

#[derive(Clone, Copy)]
pub struct Limit(u32);

#[derive(Clone, Copy)]
pub struct Idempotent;

#[derive(Clone, Copy)]
pub struct MaxAge(u32);

#[derive(Clone, Default)]
pub struct Probe {
    runs: Arc<AtomicU32>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[request]
pub struct PayRequest {
    pub amount: u32,
    #[serde(default)]
    pub wait: bool,
}

#[response]
pub struct Receipt {
    pub number: u32,
    pub amount: u32,
}

#[endpoint]
pub struct Pay {
    probe: Probe,
}

impl Endpoint for Pay {
    type Request = PayRequest;
    type Response = Created<Receipt>;

    fn configure(c: &mut Config<Self>) {
        c.post("/pay").allow_anonymous();
        c.extensions_mut().insert(Idempotent);
    }

    async fn handle(&self, req: PayRequest) -> Result<Created<Receipt>> {
        if req.wait {
            self.probe.entered.notify_one();
            self.probe.release.notified().await;
        }
        let number = self.probe.runs.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(Created::at(
            format!("/receipts/{number}"),
            Receipt {
                number,
                amount: req.amount,
            },
        ))
    }
}

#[request]
pub struct ReadRequest {
    pub fail: Option<bool>,
}

#[endpoint]
pub struct Read;

impl Endpoint for Read {
    type Request = ReadRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/read");
        c.extensions_mut().insert(Limit(2));
        c.extensions_mut().insert(MaxAge(60));
    }

    async fn handle(&self, req: ReadRequest) -> Result<String> {
        match req.fail {
            Some(true) => Err(ApiError::not_found()),
            _ => Ok("read".into()),
        }
    }
}

pub struct Ticks;

impl Respond for Ticks {
    type Body = Value;

    fn doc() -> ResponseDoc {
        let mut doc = ResponseDoc::empty(StatusCode::OK);
        doc.content_type = Some("text/event-stream");
        doc.storable = false;
        doc
    }

    fn status(&self) -> StatusCode {
        StatusCode::OK
    }

    async fn respond(self, _: &RequestHead) -> Result<Reply> {
        let pieces = futures_util::stream::iter([1, 2, 3])
            .map(|n| Ok::<_, std::io::Error>(Bytes::from(format!("data: {n}\n\n"))));
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        Ok(Reply::stream(
            StatusCode::OK,
            headers,
            Body::from_stream(pieces),
        ))
    }
}

#[endpoint]
pub struct Stream;

impl Endpoint for Stream {
    type Request = ();
    type Response = Ticks;

    fn configure(c: &mut Config<Self>) {
        c.get("/stream").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<Ticks> {
        Ok(Ticks)
    }
}

#[derive(Default)]
struct RateLimit(Mutex<HashMap<(String, std::net::IpAddr), u32>>);

impl BeforeAuth for RateLimit {
    fn applies(&self, endpoint: &EndpointMeta) -> bool {
        endpoint.extensions.get::<Limit>().is_some()
    }

    async fn check(&self, request: BeforeRequest<'_>) -> Result<()> {
        let Some(Limit(limit)) = request.endpoint.extensions.get::<Limit>() else {
            return Ok(());
        };
        let Some(client) = request.client else {
            return Err(ApiError::forbidden());
        };
        let mut counts = self.0.lock().unwrap();
        let count = counts
            .entry((request.endpoint.path.clone(), client.ip()))
            .or_default();
        *count += 1;
        if *count > *limit {
            return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "slow down")
                .with_header(header::RETRY_AFTER, HeaderValue::from_static("60")));
        }
        Ok(())
    }
}

type Stored = (StatusCode, HeaderMap, Bytes);

#[derive(Default, Clone)]
struct Replay(Arc<Mutex<HashMap<(String, Bytes), Stored>>>);

impl Around for Replay {
    fn applies(&self, endpoint: &EndpointMeta) -> bool {
        endpoint.extensions.get::<Idempotent>().is_some()
    }

    async fn around(&self, call: Call, next: Next) -> Reply {
        let Some(key) = call.head.headers.get("idempotency-key") else {
            return next.run().await;
        };
        let key = (
            format!("{} {}", call.endpoint.path, key.to_str().unwrap_or("")),
            call.body.clone().unwrap_or_default(),
        );
        let found = self.0.lock().unwrap().get(&key).cloned();
        if let Some((status, headers, body)) = found {
            return Reply::new(status, headers, body);
        }
        let tasks = call
            .services
            .get::<Tasks>()
            .expect("tasks are always there");
        let store = self.0.clone();
        let run = tasks.spawn(async move {
            let reply = next.run().await;
            if reply.handled() {
                let stored = (
                    reply.status(),
                    reply.headers().clone(),
                    reply.body().cloned().unwrap_or_default(),
                );
                store.lock().unwrap().insert(key, stored);
            }
            reply
        });
        match run.await {
            Ok(Some(reply)) => reply,
            _ => Reply::empty(StatusCode::INTERNAL_SERVER_ERROR),
        }
    }
}

struct CacheHeaders;

impl Finisher for CacheHeaders {
    fn applies(&self, endpoint: &EndpointMeta) -> bool {
        endpoint.extensions.get::<MaxAge>().is_some()
    }

    fn finish(&self, endpoint: &EndpointMeta, _: &RequestHead, headers: &mut HeaderMap) {
        let Some(MaxAge(seconds)) = endpoint.extensions.get::<MaxAge>() else {
            return;
        };
        let scope = if endpoint.access.is_anonymous() {
            "public"
        } else {
            "private"
        };
        let value = format!("{scope}, max-age={seconds}");
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.insert(header::CACHE_CONTROL, value);
        }
    }
}

struct Buffer;

impl Around for Buffer {
    fn applies(&self, endpoint: &EndpointMeta) -> bool {
        endpoint.path == "/stream"
    }

    async fn around(&self, _: Call, next: Next) -> Reply {
        let reply = next.run().await;
        assert!(reply.body().is_none(), "a stream is not held in memory");
        let reply = reply.buffered(1024).await.expect("the stream is small");
        assert!(reply.body().is_some_and(|b| b.starts_with(b"data: 1")));
        reply
    }
}

fn app(probe: &Probe) -> App {
    App::new()
        .jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"))
        .service(probe.clone())
        .before_auth(RateLimit::default())
        .around(Replay::default())
        .around(Buffer)
        .on_finish(CacheHeaders)
}

#[tokio::test]
async fn a_hook_before_sign_in_can_turn_requests_away() {
    let app = TestApp::new(app(&Probe::default())).await;
    let read = async |address: &str| {
        app.request(Method::GET, "/read")
            .client_address(address.parse().unwrap())
            .send()
            .await
    };
    assert_eq!(read("10.0.0.1:1").await.status(), 401);
    assert_eq!(read("10.0.0.1:2").await.status(), 401);
    let res = read("10.0.0.1:3").await;
    assert_eq!(res.status(), 429, "limited before sign-in is looked at");
    assert_eq!(res.header("retry-after"), Some("60"));
    assert_eq!(res.problem().detail.as_deref(), Some("slow down"));
    assert_eq!(read("10.0.0.2:1").await.status(), 401);
}

#[tokio::test]
async fn a_hook_around_the_pipeline_can_replay_a_response() {
    let probe = Probe::default();
    let app = TestApp::new(app(&probe)).await;
    let pay = async |key: &str, amount: u32| {
        app.request(Method::POST, "/pay")
            .header("idempotency-key", key)
            .json(&json!({"amount": amount}))
            .send()
            .await
    };
    let first = pay("a", 5).await;
    assert_eq!(first.status(), 201);
    let again = pay("a", 5).await;
    assert_eq!(again.status(), 201);
    assert_eq!(again.json(), first.json());
    assert_eq!(again.header("location"), Some("/receipts/1"));
    assert_eq!(probe.runs.load(Ordering::SeqCst), 1);

    assert_eq!(pay("b", 5).await.json()["number"], 2);
    assert_eq!(pay("a", 6).await.json()["number"], 3);

    let invalid = app
        .request(Method::POST, "/pay")
        .header("idempotency-key", "c")
        .json(&json!({}))
        .send()
        .await;
    assert_eq!(invalid.status(), 400);
    assert_eq!(pay("c", 1).await.status(), 201);
}

#[tokio::test]
async fn the_rest_of_the_pipeline_can_outlive_the_client() {
    let probe = Probe::default();
    let app = TestApp::new(app(&probe)).await;
    let client = app.clone();
    let request = tokio::spawn(async move {
        client
            .request(Method::POST, "/pay")
            .header("idempotency-key", "gone")
            .json(&json!({"amount": 1, "wait": true}))
            .send()
            .await
            .status()
    });
    probe.entered.notified().await;
    request.abort();
    assert!(request.await.is_err());

    probe.release.notify_one();
    while probe.runs.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    let replayed = app
        .request(Method::POST, "/pay")
        .header("idempotency-key", "gone")
        .json(&json!({"amount": 1, "wait": true}))
        .send()
        .await;
    assert_eq!(replayed.json()["number"], 1);
}

#[tokio::test]
async fn a_finisher_adds_headers_to_successful_responses_only() {
    let app = TestApp::new(app(&Probe::default())).await;
    let user = app.as_user(Principal::new("u"));
    let res = user.request(Method::GET, "/read").send().await;
    assert_eq!(res.header("cache-control"), Some("private, max-age=60"));
    let res = user.request(Method::GET, "/read?fail=true").send().await;
    assert_eq!(res.status(), 404);
    assert_eq!(res.header("cache-control"), None);
    let res = app
        .call::<Pay>(PayRequest {
            amount: 1,
            wait: false,
        })
        .await;
    assert_eq!(res.header("cache-control"), None);
}

#[tokio::test]
async fn a_streamed_reply_passes_through_the_hooks() {
    let app = TestApp::new(app(&Probe::default())).await;
    let res = app.call::<Stream>(()).await;
    assert_eq!(res.header("content-type"), Some("text/event-stream"));
    assert_eq!(res.text(), "data: 1\n\ndata: 2\n\ndata: 3\n\n");
}
