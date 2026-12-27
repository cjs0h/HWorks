#![forbid(unsafe_code)]

// A field that is the request's body as it was sent.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{StreamExt, stream};
use hworks::axum::Router;
use hworks::axum::body::{Body, Bytes, to_bytes};
use hworks::axum::extract::{ConnectInfo, Request};
use hworks::axum::response::Response;
use hworks::http::Method;
use hworks::prelude::*;
use hworks::serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};
use tower::ServiceExt;

const MIB: usize = 1024 * 1024;

#[request]
pub struct LogoRequest {
    pub shop: String,
    #[query]
    pub draft: Option<bool>,
    #[header("x-name")]
    pub name: Option<String>,
    #[claim("sub")]
    pub caller: String,
    /// The picture itself.
    pub image: RawBody,
}

#[response]
#[derive(Debug, PartialEq)]
pub struct Logo {
    pub shop: String,
    pub draft: Option<bool>,
    pub name: Option<String>,
    pub caller: String,
    pub content_type: String,
    pub text: String,
}

#[endpoint]
pub struct PutLogo;

impl Endpoint for PutLogo {
    type Request = LogoRequest;
    type Response = Logo;

    fn configure(c: &mut Config<Self>) {
        c.put("/shops/{shop}/logo")
            .accepts(["image/png", "Image/JPEG", "image/webp", "image/png"])
            .max_body(100);
    }

    async fn handle(&self, r: LogoRequest) -> Result<Logo> {
        let content_type = r.image.content_type().to_owned();
        let bytes = r.image.bytes().await?;
        Ok(Logo {
            shop: r.shop,
            draft: r.draft,
            name: r.name,
            caller: r.caller,
            content_type,
            text: String::from_utf8_lossy(&bytes).into_owned(),
        })
    }
}

#[request]
pub struct FileRequest {
    pub file: RawBody,
}

// How many bytes the client has been asked for so far.
#[derive(Clone, Default)]
pub struct Pulled(Arc<AtomicUsize>);

#[response]
#[derive(Debug, PartialEq)]
pub struct Read {
    pub bytes: usize,
    // How much had been taken from the client when the first piece was handed over.
    pub pulled_at_first: usize,
}

#[endpoint]
pub struct Store {
    pulled: Pulled,
}

impl Endpoint for Store {
    type Request = FileRequest;
    type Response = Read;

    fn configure(c: &mut Config<Self>) {
        c.post("/files")
            .allow_anonymous()
            .accepts(["*/*"])
            .max_body(8 * MIB);
    }

    async fn handle(&self, mut r: FileRequest) -> Result<Read> {
        let (mut bytes, mut pulled_at_first) = (0, 0);
        while let Some(chunk) = r.file.chunk().await? {
            assert!(!chunk.is_empty());
            if bytes == 0 {
                pulled_at_first = self.pulled.0.load(Ordering::SeqCst);
            }
            bytes += chunk.len();
        }
        assert!(r.file.chunk().await?.is_none());
        Ok(Read {
            bytes,
            pulled_at_first,
        })
    }
}

// Holds the whole of a body that may be large.
#[endpoint]
pub struct Hold;

impl Endpoint for Hold {
    type Request = FileRequest;
    type Response = usize;

    fn configure(c: &mut Config<Self>) {
        c.post("/held")
            .allow_anonymous()
            .accepts(["*/*"])
            .max_body(1 << 40);
    }

    async fn handle(&self, r: FileRequest) -> Result<usize> {
        Ok(r.file.bytes().await?.len())
    }
}

// Goes on reading after an error.
#[endpoint]
pub struct Persist;

impl Endpoint for Persist {
    type Request = FileRequest;
    type Response = Vec<u16>;

    fn configure(c: &mut Config<Self>) {
        c.post("/persist")
            .allow_anonymous()
            .accepts(["text/plain"])
            .max_body(10);
    }

    async fn handle(&self, mut r: FileRequest) -> Result<Vec<u16>> {
        let mut seen = Vec::new();
        for _ in 0..4 {
            seen.push(match r.file.chunk().await {
                Ok(Some(chunk)) => chunk.len() as u16,
                Ok(None) => 0,
                Err(error) => error.status().as_u16(),
            });
        }
        Ok(seen)
    }
}

fn app(pulled: Pulled) -> App {
    App::new()
        .without_discovery()
        .jwt(Jwt::hs256("test-secret-test-secret-test-secret"))
        .openapi("Files", "1")
        .service(pulled)
        .endpoint::<PutLogo>()
        .endpoint::<Store>()
        .endpoint::<Hold>()
        .endpoint::<Persist>()
}

async fn router(limit: impl FnOnce(App) -> App) -> Router {
    limit(app(Pulled::default())).into_router().await.unwrap()
}

fn post(path: &str, content_type: Option<&str>, body: Body) -> Request {
    let address: SocketAddr = "192.0.2.1:1".parse().unwrap();
    let mut request = Request::post(path).extension(ConnectInfo(address));
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    request.body(body).unwrap()
}

fn pieces(pieces: Vec<Bytes>) -> Body {
    Body::from_stream(stream::iter(
        pieces.into_iter().map(Ok::<_, std::io::Error>),
    ))
}

async fn json_of(response: Response) -> Value {
    let bytes = to_bytes(response.into_body(), MIB).await.unwrap();
    hworks::serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn the_body_is_handed_over_beside_the_other_fields() {
    let app = TestApp::new(app(Pulled::default())).await;
    let request = LogoRequest {
        shop: "a b".into(),
        draft: Some(true),
        name: Some("new".into()),
        caller: String::new(),
        image: RawBody::new("Image/PNG; level=9", "{not json"),
    };

    let response = app
        .as_user(Principal::new("u1"))
        .call::<PutLogo>(request)
        .await;

    assert_eq!(response.status(), 200);
    let expected = Logo {
        shop: "a b".into(),
        draft: Some(true),
        name: Some("new".into()),
        caller: "u1".into(),
        content_type: "image/png".into(),
        text: "{not json".into(),
    };
    assert_eq!(response.body(), expected);
}

#[tokio::test]
async fn only_the_accepted_content_types_are_taken_and_only_from_who_may_send_them() {
    let app = TestApp::new(app(Pulled::default())).await;
    let put = |content_type: Option<&str>| {
        let request = app.request(Method::PUT, "/shops/1/logo").body("x");
        match content_type {
            Some(content_type) => request.header("content-type", content_type),
            None => request,
        }
    };
    assert_eq!(put(Some("text/html")).send().await.status(), 401);

    let signed = app.as_user(Principal::new("u1"));
    let put = |content_type: Option<&str>| {
        let request = signed.request(Method::PUT, "/shops/1/logo").body("x");
        match content_type {
            Some(content_type) => request.header("content-type", content_type),
            None => request,
        }
    };
    for taken in ["image/png", "image/jpeg", "IMAGE/WebP ; a=\"b;c\""] {
        assert_eq!(put(Some(taken)).send().await.status(), 200, "{taken}");
    }
    for refused in [
        None,
        Some("image/gif"),
        Some("image/*"),
        Some("png"),
        Some(""),
    ] {
        let response = put(refused).send().await;
        assert_eq!(response.status(), 415, "{refused:?}");
        assert_eq!(
            response.problem().detail.as_deref(),
            Some("send the body as image/png, image/jpeg or image/webp")
        );
    }
}

#[tokio::test]
async fn any_content_type_is_still_one() {
    let router = router(|app| app).await;
    let sent = |content_type| post("/files", content_type, Body::from("abc"));
    let taken = router.clone().oneshot(sent(Some("a/b"))).await.unwrap();
    assert_eq!(json_of(taken).await["bytes"], 3);
    let refused = router.oneshot(sent(None)).await.unwrap();
    assert_eq!(refused.status(), 415);
    let detail = "say what the body is in Content-Type, such as application/octet-stream";
    assert_eq!(json_of(refused).await["detail"], detail);
}

#[tokio::test]
async fn an_empty_body_is_an_empty_file() {
    let router = router(|app| app).await;
    for path in ["/files", "/held"] {
        let request = post(path, Some("a/b"), Body::empty());
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), 200, "{path}");
    }
}

#[tokio::test]
async fn the_first_piece_is_handed_over_before_the_rest_is_asked_for() {
    let pulled = Pulled::default();
    let router = app(pulled.clone()).into_router().await.unwrap();
    let piece = Bytes::from(vec![1; 64 * 1024]);
    let body = stream::iter((0..100).map(move |_| {
        pulled.0.fetch_add(piece.len(), Ordering::SeqCst);
        Ok::<_, std::io::Error>(piece.clone())
    }));

    let request = post("/files", Some("video/mp4"), Body::from_stream(body));
    let read = json_of(router.oneshot(request).await.unwrap()).await;

    assert_eq!(read["bytes"], 100 * 64 * 1024);
    assert!(read["pulled_at_first"].as_u64().unwrap() <= 2 * 64 * 1024);
}

#[tokio::test]
async fn a_body_over_the_limit_is_refused_whether_or_not_it_says_so() {
    let router = router(|app| app).await;
    let piece = Bytes::from(vec![1; MIB]);
    let announced = Body::from(vec![1; 8 * MIB + 1]);
    let hidden = pieces(vec![piece.clone(); 9]);
    for body in [announced, hidden] {
        let request = post("/files", Some("a/b"), body);
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), 413);
        assert_eq!(response.headers()["connection"], "close");
    }
    // What is announced is refused without waiting for any of it.
    let mut request = post("/files", Some("a/b"), Body::from_stream(silence()));
    let length = (8 * MIB + 1).into();
    request.headers_mut().insert("content-length", length);
    let response = timeout(Duration::from_secs(5), router.clone().oneshot(request));
    assert_eq!(response.await.expect("waited for").unwrap().status(), 413);

    let whole = post("/files", Some("a/b"), pieces(vec![piece; 8]));
    assert_eq!(router.oneshot(whole).await.unwrap().status(), 200);
}

fn silence() -> impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send {
    stream::pending()
}

#[tokio::test]
async fn a_body_that_failed_never_looks_like_one_that_ended() {
    let router = router(|app| app).await;
    let long = pieces(vec!["12345678".into(), "12345678".into()]);
    let request = post("/persist", Some("text/plain"), long);
    let seen = json_of(router.clone().oneshot(request).await.unwrap()).await;
    // Never a byte past the limit.
    assert_eq!(seen, json!([8, 2, 413, 413]));

    let broken = stream::iter([Ok(Bytes::from("123")), Err(std::io::Error::other("gone"))]);
    let request = post("/persist", Some("text/plain"), Body::from_stream(broken));
    let seen = json_of(router.oneshot(request).await.unwrap()).await;
    assert_eq!(seen, json!([3, 400, 400, 400]));
}

#[tokio::test(start_paused = true)]
async fn a_silent_client_is_let_go() {
    let router = router(|app| app).await;
    let sent = stream::iter([Ok::<_, std::io::Error>(Bytes::from("abc"))]);
    let body = Body::from_stream(sent.chain(stream::pending()));
    let started = Instant::now();
    let answer = router.oneshot(post("/files", Some("a/b"), body));
    let answer = timeout(Duration::from_secs(1000), answer).await;
    let response = answer.expect("still waited for").unwrap();
    assert_eq!(response.status(), 408);
    assert_eq!(response.headers()["connection"], "close");
    assert_eq!(started.elapsed().as_secs(), 30);
}

#[tokio::test(start_paused = true)]
async fn a_body_that_is_held_counts_against_the_memory_of_bodies() {
    let router = router(|app| app.max_body_memory(20 * MIB)).await;
    let slow = |length: usize| {
        let sent = stream::iter([Ok::<_, std::io::Error>(Bytes::from(vec![1; length]))]);
        let body = Body::from_stream(sent.chain(stream::pending()));
        let answer = router.clone().oneshot(post("/held", Some("a/b"), body));
        tokio::spawn(async move { answer.await.unwrap() })
    };
    // One address may take a tenth, or one whole body of the endpoints that are read at once.
    let first = slow(3 * MIB / 2);
    sleep(Duration::from_secs(1)).await;
    let second = slow(3 * MIB / 2);
    sleep(Duration::from_secs(1)).await;
    assert!(!first.is_finished());
    let refused = second.await.unwrap();
    assert_eq!(refused.status(), 503);
    assert_eq!(refused.headers()["retry-after"], "1");

    // What is handed on in pieces takes none.
    let piece = Bytes::from(vec![1; MIB]);
    let streamed = post("/files", Some("a/b"), pieces(vec![piece; 7]));
    let streamed = router.clone().oneshot(streamed).await.unwrap();
    assert_eq!(streamed.status(), 200);

    // It is given back when the body has arrived, or its client is given up.
    first.await.unwrap();
    let whole = post("/held", Some("a/b"), Body::from(vec![1; 3 * MIB / 2]));
    let response = router.oneshot(whole).await.unwrap();
    assert_eq!(json_of(response).await, 3 * MIB / 2);
}

#[tokio::test]
async fn the_document_lists_the_content_types_and_names_the_field() {
    let app = app(Pulled::default()).assemble();
    assert_eq!(app.problems(), [""; 0]);
    let document = app.model().openapi_document(None).unwrap();
    let logo = &document["paths"]["/shops/{shop}/logo"]["put"];
    let file = json!({ "schema": { "type": "string", "format": "binary" } });
    assert_eq!(
        logo["requestBody"],
        json!({
            "required": true,
            "description": "The picture itself.",
            "content": { "image/png": file, "image/jpeg": file, "image/webp": file },
            "x-hworks-name": "image",
        })
    );
    let named = |place: &str| -> Vec<&str> {
        let all = logo["parameters"].as_array().unwrap().iter();
        all.filter(|p| p["in"] == place)
            .map(|p| p["name"].as_str().unwrap())
            .collect()
    };
    assert_eq!(named("path"), ["shop"]);
    assert_eq!(named("query"), ["draft"]);
    assert_eq!(named("header"), ["x-name"]);
    for status in ["413", "415"] {
        assert!(logo["responses"][status].is_object(), "{status}");
    }
}

macro_rules! endpoint {
    ($name:ident, $request:ty, |$c:ident| $configure:expr) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = NoContent;

            fn configure($c: &mut Config<Self>) {
                $configure;
            }

            async fn handle(&self, _: $request) -> Result<NoContent> {
                Ok(NoContent)
            }
        }
    };
}

fn problems<E: Endpoint>() -> Vec<String> {
    let app = App::new().without_discovery().endpoint::<E>();
    app.assemble().problems().to_vec()
}

#[request(form)]
pub struct FormRaw {
    pub file: RawBody,
}

#[request]
pub struct MaybeRaw {
    pub file: Option<RawBody>,
}

#[request]
pub struct Crowded {
    pub title: String,
    pub file: RawBody,
}

#[request]
pub struct Placed {
    #[query]
    pub file: RawBody,
}

#[dto]
pub struct Nested {
    pub file: RawBody,
}

#[request]
pub struct Nesting {
    pub inner: Nested,
}

endpoint!(Untyped, FileRequest, |c| c.post("/x").allow_anonymous());
endpoint!(NoTypes, FileRequest, |c| c
    .post("/x")
    .allow_anonymous()
    .accepts([""; 0]));
endpoint!(BadTypes, FileRequest, |c| c
    .post("/x")
    .allow_anonymous()
    .accepts(["png", "image/*", "text/plain; charset=utf-8"]));
endpoint!(Pointless, (), |c| c
    .get("/x")
    .allow_anonymous()
    .accepts(["image/png"]));
endpoint!(PostForm, FormRaw, |c| c
    .post("/x")
    .allow_anonymous()
    .accepts(["*/*"]));
endpoint!(PostMaybe, MaybeRaw, |c| c
    .post("/x")
    .allow_anonymous()
    .accepts(["*/*"]));
endpoint!(PostCrowded, Crowded, |c| c
    .post("/x")
    .allow_anonymous()
    .accepts(["*/*"]));
endpoint!(PostPlaced, Placed, |c| c
    .post("/x")
    .allow_anonymous()
    .accepts(["*/*"]));
endpoint!(DeleteFile, FileRequest, |c| c
    .delete("/x")
    .allow_anonymous()
    .accepts(["*/*"]));
endpoint!(PostNesting, Nesting, |c| c.post("/x").allow_anonymous());

#[test]
fn a_raw_body_that_cannot_work_is_refused_at_start() {
    let any = "c.accepts([\"image/png\", \"image/jpeg\"]), or c.accepts([\"*/*\"]) for any";
    assert_eq!(
        problems::<Untyped>(),
        [format!(
            "`Untyped` takes a `RawBody` and does not say of which content types: add {any}"
        )]
    );
    assert_eq!(
        problems::<NoTypes>(),
        [format!(
            "`NoTypes` calls accepts with no content type, so it would refuse every body: use {any}"
        )]
    );
    let bad = |text: &str| {
        format!(
            "`BadTypes` accepts {text:?}, which is not a content type: write \"type/subtype\" \
             without parameters, \"type/*\" or \"*/*\""
        )
    };
    assert_eq!(
        problems::<BadTypes>(),
        [bad("png"), bad("text/plain; charset=utf-8")]
    );
    assert_eq!(
        problems::<Pointless>(),
        [
            "`Pointless` calls accepts, which is for a `RawBody`, and its request has none: \
             remove c.accepts, or take the body as a `RawBody`"
        ]
    );
    assert_eq!(
        problems::<PostForm>(),
        [
            "`PostForm`: the field `file` of `FormRaw` is a `RawBody`, which is the body as it was \
             sent and not a form: put #[request] on `FormRaw`, without `form`"
        ]
    );
    assert_eq!(
        problems::<PostMaybe>(),
        [
            "`PostMaybe`: the field `file` of `MaybeRaw` must be a plain `RawBody`, not an \
             `Option` or a `Vec` of one"
        ]
    );
    assert_eq!(
        problems::<PostCrowded>(),
        [
            "`PostCrowded`: `Crowded` has the `RawBody` field `file`, which takes the whole body, \
             and also reads `title` from the body: send other values in the route, the query \
             string (#[query]) or headers"
        ]
    );
    assert_eq!(
        problems::<PostPlaced>(),
        [
            "`PostPlaced`: the field `file` of `Placed` is a `RawBody`, which is read from the \
             body only: keep its name out of the route and remove its source attribute"
        ]
    );
    assert_eq!(
        problems::<DeleteFile>(),
        [
            "`DeleteFile`: the field `file` of `FileRequest` is a `RawBody`, and a DELETE request \
             has no body: use post, put or patch"
        ]
    );
    assert_eq!(
        problems::<PostNesting>(),
        [
            "`PostNesting`: the field `inner` of `Nesting` holds a file or a raw body inside \
             another type: make it a field of the request itself, which for a file is a \
             #[request(form)]"
        ]
    );
}
