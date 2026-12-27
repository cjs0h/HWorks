#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;

use futures_util::StreamExt;
use hworks::axum::body::{Body, Bytes, to_bytes};
use hworks::axum::extract::Request;
use hworks::http::Method;
use hworks::prelude::*;
use hworks::schemars::SchemaGenerator;
use hworks::serde_json::{self, Value, json};
use hworks::{FieldKind, FieldSource, Problem, TestResponse, ValidationError};
use tower::ServiceExt;

const MB: usize = 1024 * 1024;
const BOUNDARY: &str = "X-TEST";

#[dto]
#[derive(Clone, Debug, PartialEq)]
pub enum Colour {
    Red,
    #[serde(rename = "deep-blue")]
    Blue,
}

#[dto]
#[derive(Clone, Debug, PartialEq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

#[dto]
#[derive(Clone, Debug, PartialEq)]
pub enum Delivery {
    Pickup,
    Post { city: String },
}

#[request(form)]
#[derive(Clone, Debug, PartialEq)]
pub struct OrderRequest {
    pub id: u32,
    #[query]
    pub dry_run: Option<bool>,
    #[header("x-source")]
    pub source: Option<String>,
    #[claim("sub")]
    pub caller: Option<String>,
    pub name: String,
    pub count: i32,
    pub big: Option<u64>,
    pub ratio: Option<f64>,
    pub gift: bool,
    pub initial: Option<char>,
    pub colour: Option<Colour>,
    #[serde(alias = "tag")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub numbers: Vec<u8>,
    #[serde(alias = "dimensions")]
    pub size: Option<Size>,
    #[serde(default)]
    pub sizes: Vec<Size>,
    pub extra: Option<Vec<Size>>,
    pub delivery: Option<Delivery>,
    #[serde(rename = "the-note")]
    pub note: Option<String>,
}

#[endpoint]
pub struct Order;

impl Endpoint for Order {
    type Request = OrderRequest;
    type Response = OrderRequest;

    fn configure(c: &mut Config<Self>) {
        c.post("/orders/{id}").allow_anonymous();
    }

    async fn handle(&self, req: OrderRequest) -> Result<OrderRequest> {
        Ok(req)
    }
}

#[response]
#[derive(Debug, PartialEq)]
pub struct Held {
    pub name: Option<String>,
    pub content_type: Option<String>,
    pub len: usize,
    pub bytes: Vec<u8>,
}

fn held(file: &UploadedFile) -> Held {
    assert_eq!(file.len(), file.bytes().len());
    Held {
        name: file.file_name().map(str::to_owned),
        content_type: file.content_type().map(str::to_owned),
        len: file.len(),
        bytes: file.bytes().to_vec(),
    }
}

#[request(form)]
#[derive(Debug)]
pub struct FilesRequest {
    pub user_id: u64,
    pub caption: Option<String>,
    pub image: UploadedFile,
    pub cover: Option<UploadedFile>,
    #[serde(default)]
    pub extras: Vec<UploadedFile>,
}

#[response]
pub struct FilesReply {
    pub user_id: u64,
    pub caption: Option<String>,
    pub image: Held,
    pub cover: Option<Held>,
    pub extras: Vec<Held>,
}

#[endpoint]
pub struct Files;

impl Endpoint for Files {
    type Request = FilesRequest;
    type Response = FilesReply;

    fn configure(c: &mut Config<Self>) {
        c.post("/users/{user_id}/files").allow_anonymous();
    }

    async fn handle(&self, req: FilesRequest) -> Result<FilesReply> {
        Ok(FilesReply {
            user_id: req.user_id,
            caption: req.caption,
            image: held(&req.image),
            cover: req.cover.as_ref().map(held),
            extras: req.extras.iter().map(held).collect(),
        })
    }
}

#[request(form)]
pub struct PagesRequest {
    pub pages: Vec<UploadedFile>,
}

#[endpoint]
pub struct Pages;

impl Endpoint for Pages {
    type Request = PagesRequest;
    type Response = Vec<Held>;

    fn configure(c: &mut Config<Self>) {
        c.put("/pages").allow_anonymous();
    }

    async fn handle(&self, req: PagesRequest) -> Result<Vec<Held>> {
        Ok(req.pages.iter().map(held).collect())
    }
}

#[request(form)]
pub struct StreamRequest {
    pub folder: String,
    #[header("x-tag")]
    pub tag: Option<String>,
    pub upload: UploadStream,
}

#[response]
#[derive(Debug, PartialEq)]
pub struct Seen {
    pub name: Option<String>,
    pub content_type: Option<String>,
    pub len: usize,
    pub sum: u64,
    pub chunks: usize,
    pub largest: usize,
}

#[response]
pub struct StreamReply {
    pub folder: String,
    pub tag: Option<String>,
    pub parts: Vec<Seen>,
}

async fn read_all(mut req: StreamRequest) -> Result<StreamReply> {
    let mut parts = Vec::new();
    while let Some(mut part) = req.upload.next_part().await? {
        let mut seen = Seen {
            name: part.file_name().map(str::to_owned),
            content_type: part.content_type().map(str::to_owned),
            len: 0,
            sum: 0,
            chunks: 0,
            largest: 0,
        };
        while let Some(chunk) = part.chunk().await? {
            assert!(!chunk.is_empty());
            seen.len += chunk.len();
            seen.sum += sum(&chunk);
            seen.chunks += 1;
            seen.largest = seen.largest.max(chunk.len());
        }
        parts.push(seen);
    }
    assert!(req.upload.next_part().await?.is_none());
    Ok(StreamReply {
        folder: req.folder,
        tag: req.tag,
        parts,
    })
}

fn sum(bytes: &[u8]) -> u64 {
    bytes.iter().map(|b| u64::from(*b)).sum()
}

#[endpoint]
pub struct Stream;

impl Endpoint for Stream {
    type Request = StreamRequest;
    type Response = StreamReply;

    fn configure(c: &mut Config<Self>) {
        c.post("/streams/{folder}").allow_anonymous();
    }

    async fn handle(&self, req: StreamRequest) -> Result<StreamReply> {
        read_all(req).await
    }
}

#[endpoint]
pub struct BigStream;

impl Endpoint for BigStream {
    type Request = StreamRequest;
    type Response = StreamReply;

    fn configure(c: &mut Config<Self>) {
        c.post("/big-streams/{folder}")
            .allow_anonymous()
            .max_body(8 * MB);
    }

    async fn handle(&self, req: StreamRequest) -> Result<StreamReply> {
        read_all(req).await
    }
}

#[request(form)]
pub struct BareStreamRequest {
    pub upload: UploadStream,
}

// Leaves most of every part unread.
#[endpoint]
pub struct Skim;

impl Endpoint for Skim {
    type Request = BareStreamRequest;
    type Response = Vec<String>;

    fn configure(c: &mut Config<Self>) {
        c.post("/skim").allow_anonymous();
    }

    async fn handle(&self, mut req: BareStreamRequest) -> Result<Vec<String>> {
        let mut seen = Vec::new();
        while let Some(mut part) = req.upload.next_part().await? {
            let name = part.file_name().unwrap_or("upload").to_owned();
            if name != "untouched" {
                part.chunk().await?;
            }
            seen.push(name);
        }
        Ok(seen)
    }
}

// Carries on after errors.
#[endpoint]
pub struct Persist;

impl Endpoint for Persist {
    type Request = BareStreamRequest;
    type Response = Vec<u16>;

    fn configure(c: &mut Config<Self>) {
        c.post("/persist").allow_anonymous();
    }

    async fn handle(&self, mut req: BareStreamRequest) -> Result<Vec<u16>> {
        let mut errors = Vec::new();
        for _ in 0..3 {
            match req.upload.next_part().await {
                Ok(Some(mut part)) => {
                    while let Some(_chunk) = part.chunk().await.unwrap_or_else(|error| {
                        errors.push(error.status().as_u16());
                        None
                    }) {}
                }
                Ok(None) => errors.push(0),
                Err(error) => errors.push(error.status().as_u16()),
            }
        }
        Ok(errors)
    }
}

#[derive(Clone, Default)]
pub struct Pulled(Arc<AtomicUsize>);

// Notes how much of the body had been taken from the client at each part's first chunk.
#[endpoint]
pub struct Watch {
    pulled: Pulled,
}

impl Endpoint for Watch {
    type Request = BareStreamRequest;
    type Response = Vec<(usize, usize)>;

    fn configure(c: &mut Config<Self>) {
        c.post("/watch").allow_anonymous().max_body(8 * MB);
    }

    async fn handle(&self, mut req: BareStreamRequest) -> Result<Vec<(usize, usize)>> {
        let mut seen = Vec::new();
        while let Some(mut part) = req.upload.next_part().await? {
            let mut len = 0;
            let mut pulled = 0;
            while let Some(chunk) = part.chunk().await? {
                if len == 0 {
                    pulled = self.pulled.0.load(Ordering::SeqCst);
                }
                len += chunk.len();
            }
            seen.push((pulled, len));
        }
        Ok(seen)
    }
}

#[request]
pub struct NoteRequest {
    pub text: String,
}

#[request(form)]
pub struct LongRequest {
    pub text: String,
}

#[request(form)]
pub struct BlobRequest {
    pub data: UploadedFile,
}

macro_rules! sized {
    ($name:ident, $request:ty, $path:literal $(, $limit:expr)?) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = NoContent;

            fn configure(c: &mut Config<Self>) {
                c.post($path).allow_anonymous();
                $(c.max_body($limit);)?
            }

            async fn handle(&self, _: $request) -> Result<NoContent> {
                Ok(NoContent)
            }
        }
    };
}

sized!(Note, NoteRequest, "/notes");
sized!(BigNote, NoteRequest, "/big-notes", 3 * MB);
sized!(SmallNote, NoteRequest, "/small-notes", 64);
sized!(Long, LongRequest, "/long");
sized!(BigLong, LongRequest, "/big-long", 3 * MB);
sized!(Blob, BlobRequest, "/blobs");
sized!(BigBlob, BlobRequest, "/big-blobs", 3 * MB);

fn small(file: &UploadedFile) -> std::result::Result<(), ValidationError> {
    if file.len() > 4 {
        return Err(ValidationError::new("big").with_message("is too big".into()));
    }
    Ok(())
}

#[request(form)]
pub struct SignupRequest {
    #[validate(length(min = 2))]
    pub name: String,
    #[validate(range(min = 18))]
    pub age: u32,
    #[validate(length(max = 1))]
    #[serde(default)]
    pub photos: Vec<UploadedFile>,
    #[validate(custom(function = small))]
    pub avatar: Option<UploadedFile>,
}

sized!(Signup, SignupRequest, "/signup");

#[dto]
#[derive(Debug, PartialEq)]
pub struct Paging {
    pub page: u32,
    pub size: Option<u16>,
}

#[request(form)]
#[derive(Debug, PartialEq)]
pub struct SearchRequest {
    #[serde(flatten)]
    pub paging: Paging,
    #[serde(flatten)]
    pub filters: HashMap<String, String>,
}

#[endpoint]
pub struct Search;

impl Endpoint for Search {
    type Request = SearchRequest;
    type Response = SearchRequest;

    fn configure(c: &mut Config<Self>) {
        c.post("/search").allow_anonymous();
    }

    async fn handle(&self, req: SearchRequest) -> Result<SearchRequest> {
        Ok(req)
    }
}

#[request]
#[derive(Clone, Debug, PartialEq)]
pub struct ListedRequest {
    #[header("x-tags")]
    pub tags: Vec<String>,
    #[header("x-ids")]
    pub ids: Option<Vec<u32>>,
    #[header("x-one")]
    pub one: Option<String>,
}

#[endpoint]
pub struct Listed;

impl Endpoint for Listed {
    type Request = ListedRequest;
    type Response = ListedRequest;

    fn configure(c: &mut Config<Self>) {
        c.get("/listed").allow_anonymous();
    }

    async fn handle(&self, req: ListedRequest) -> Result<ListedRequest> {
        Ok(req)
    }
}

fn base() -> App {
    App::new()
        .without_discovery()
        .jwt(Jwt::hs256("test-secret-test-secret-test-secret"))
}

fn application(pulled: Pulled) -> App {
    base()
        .service(pulled)
        .endpoint::<Order>()
        .endpoint::<Files>()
        .endpoint::<Pages>()
        .endpoint::<Stream>()
        .endpoint::<BigStream>()
        .endpoint::<Skim>()
        .endpoint::<Persist>()
        .endpoint::<Watch>()
        .endpoint::<Note>()
        .endpoint::<BigNote>()
        .endpoint::<SmallNote>()
        .endpoint::<Long>()
        .endpoint::<BigLong>()
        .endpoint::<Blob>()
        .endpoint::<BigBlob>()
        .endpoint::<Signup>()
        .endpoint::<Search>()
        .endpoint::<Listed>()
}

async fn app() -> TestApp {
    TestApp::new(application(Pulled::default())).await
}

fn text_part(name: &str, value: &str) -> Vec<u8> {
    part(
        &format!("Content-Disposition: form-data; name=\"{name}\""),
        value.as_bytes(),
    )
}

fn file_part(name: &str, file_name: &str, data: &[u8]) -> Vec<u8> {
    part(
        &format!("Content-Disposition: form-data; name=\"{name}\"; filename=\"{file_name}\""),
        data,
    )
}

fn part(headers: &str, data: &[u8]) -> Vec<u8> {
    let mut out = format!("--{BOUNDARY}\r\n{headers}\r\n\r\n").into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\r\n");
    out
}

fn closed(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut out = parts.concat();
    out.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    out
}

async fn raw(app: &TestApp, path: &str, content_type: &str, body: Vec<u8>) -> TestResponse<Value> {
    let method = if path == "/pages" {
        Method::PUT
    } else {
        Method::POST
    };
    app.request(method, path)
        .header("content-type", content_type)
        .body(body)
        .send()
        .await
}

async fn post_parts(app: &TestApp, path: &str, parts: &[Vec<u8>]) -> TestResponse<Value> {
    let content_type = format!("multipart/form-data; boundary={BOUNDARY}");
    raw(app, path, &content_type, closed(parts)).await
}

fn encoded(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut out = form_urlencoded::Serializer::new(String::new());
    out.extend_pairs(pairs);
    out.finish().into_bytes()
}

async fn post_pairs(app: &TestApp, path: &str, pairs: &[(&str, &str)]) -> TestResponse<Value> {
    raw(
        app,
        path,
        "application/x-www-form-urlencoded",
        encoded(pairs),
    )
    .await
}

// The same fields in both encodings, which must answer alike.
async fn both(app: &TestApp, path: &str, pairs: &[(&str, &str)]) -> TestResponse<Value> {
    let urlencoded = post_pairs(app, path, pairs).await;
    let parts: Vec<Vec<u8>> = pairs.iter().map(|(n, v)| text_part(n, v)).collect();
    let multipart = post_parts(app, path, &parts).await;
    assert_eq!(urlencoded.status(), multipart.status(), "{pairs:?}");
    assert_eq!(urlencoded.json(), multipart.json(), "{pairs:?}");
    urlencoded
}

fn errors(problem: &Problem) -> Vec<(&str, &str)> {
    problem
        .errors
        .iter()
        .flat_map(|(field, messages)| messages.iter().map(|m| (field.as_str(), m.as_str())))
        .collect()
}

#[track_caller]
fn assert_status<T>(res: &TestResponse<T>, status: u16) {
    assert_eq!(res.status(), status, "{}", res.text());
}

#[track_caller]
fn assert_detail(res: &TestResponse<Value>, status: u16, detail: &str) {
    assert_status(res, status);
    assert_eq!(res.problem().detail.as_deref(), Some(detail));
}

const MINIMAL: [(&str, &str); 4] = [
    ("name", "n"),
    ("count", "1"),
    ("gift", "true"),
    ("tags", "t"),
];

#[tokio::test]
async fn form_values_are_converted_in_both_encodings() {
    let app = app().await;
    let res = both(
        &app,
        "/orders/5",
        &[
            ("name", "Ann Lee & co=1"),
            ("count", "-3"),
            ("big", "18446744073709551615"),
            ("ratio", "0.5"),
            ("gift", "false"),
            ("initial", "é"),
            ("colour", "deep-blue"),
            ("tags", "a"),
            ("tags", "b"),
            ("numbers", "1"),
            ("numbers", "255"),
            ("size", r#"{"width":1,"height":2}"#),
            ("sizes", r#"{"width":3,"height":4}"#),
            ("sizes", r#"{"width":5,"height":6}"#),
            ("extra", r#"{"width":7,"height":8}"#),
            ("delivery", r#"{"Post":{"city":"Basra"}}"#),
            ("the-note", ""),
            ("unknown", "ignored"),
        ],
    )
    .await;
    assert_status(&res, 200);
    assert_eq!(
        res.json(),
        json!({
            "id": 5, "dry_run": null, "source": null, "caller": null,
            "name": "Ann Lee & co=1", "count": -3, "big": u64::MAX, "ratio": 0.5,
            "gift": false, "initial": "é", "colour": "deep-blue", "tags": ["a", "b"],
            "numbers": [1, 255], "size": {"width": 1, "height": 2},
            "sizes": [{"width": 3, "height": 4}, {"width": 5, "height": 6}],
            "extra": [{"width": 7, "height": 8}],
            "delivery": {"Post": {"city": "Basra"}}, "the-note": ""
        })
    );

    let res = both(&app, "/orders/5", &MINIMAL).await;
    assert_status(&res, 200);
    let body = res.json();
    for absent in ["big", "size", "extra", "delivery", "colour", "the-note"] {
        assert_eq!(body[absent], Value::Null, "{absent}");
    }
    assert_eq!(body["numbers"], json!([]));
    assert_eq!(body["sizes"], json!([]));

    let mut pairs = MINIMAL.to_vec();
    pairs.push(("dimensions", r#"{"width":9,"height":9}"#));
    let res = both(&app, "/orders/5", &pairs).await;
    assert_eq!(res.json()["size"], json!({"width": 9, "height": 9}));

    // A variant without data may be sent by name or as JSON text.
    for sent in ["Pickup", "\"Pickup\""] {
        let mut pairs = MINIMAL.to_vec();
        pairs.push(("delivery", sent));
        let res = both(&app, "/orders/5", &pairs).await;
        assert_eq!(res.json()["delivery"], "Pickup", "{sent}");
    }
}

// The pairs to send, and the field and message of the refusal.
type Case<'a> = (&'a [(&'a str, &'a str)], &'a str, &'a str);

#[tokio::test]
async fn a_value_that_cannot_be_converted_is_refused_under_its_name() {
    let app = app().await;
    let cases: &[Case<'_>] = &[
        (&[("count", "abc")], "count", "must be a whole number"),
        (&[("count", "1.5")], "count", "must be a whole number"),
        (&[("count", "99999999999")], "count", "is out of range"),
        (&[("big", "-1")], "big", "is out of range"),
        (&[("big", "")], "big", "must be a whole number"),
        (&[("ratio", "x")], "ratio", "must be a number"),
        (&[("ratio", "inf")], "ratio", "must be a number"),
        (&[("gift", "yes")], "gift", "must be true or false"),
        (
            &[("initial", "ab")],
            "initial",
            "must be a single character",
        ),
        (
            &[("colour", "green")],
            "colour",
            "must be one of `Red`, `deep-blue`",
        ),
        (
            &[("numbers", "1"), ("numbers", "300")],
            "numbers[1]",
            "is out of range",
        ),
        (&[("size", "{bad")], "size", "is not valid JSON"),
        (&[("size", "wide")], "size", "must be an object"),
        (&[("size", "[1]")], "size", "must be an object"),
        (
            &[("size", r#"{"width":"x","height":1}"#)],
            "size.width",
            "must be a whole number",
        ),
        (&[("size", r#"{"width":1}"#)], "size.height", "is required"),
        (
            &[("sizes", r#"{"width":1,"height":2}"#), ("sizes", "3")],
            "sizes[1]",
            "must be an object",
        ),
        (
            &[("delivery", r#"{"Post":{}}"#)],
            "delivery.Post.city",
            "is required",
        ),
        (
            &[("size", "{}"), ("size", "{}")],
            "size",
            "must be given only once",
        ),
        (
            &[("the-note", "a"), ("the-note", "b")],
            "the-note",
            "must be given only once",
        ),
    ];
    for (bad, field, message) in cases {
        let mut pairs: Vec<(&str, &str)> = MINIMAL
            .into_iter()
            .filter(|(name, _)| bad.iter().all(|(other, _)| other != name))
            .collect();
        pairs.extend_from_slice(bad);
        let res = both(&app, "/orders/5", &pairs).await;
        assert_status(&res, 400);
        assert_eq!(errors(&res.problem()), [(*field, *message)], "{bad:?}");
    }

    for missing in ["name", "count", "gift", "tags"] {
        let pairs: Vec<_> = MINIMAL.into_iter().filter(|p| p.0 != missing).collect();
        let res = both(&app, "/orders/5", &pairs).await;
        assert_status(&res, 400);
        assert_eq!(errors(&res.problem()), [(missing, "is required")]);
    }

    // No body at all is an empty form.
    let res = app.request(Method::POST, "/orders/5").send().await;
    assert_status(&res, 400);
    assert_eq!(errors(&res.problem())[0].1, "is required");
}

#[tokio::test]
async fn route_query_header_and_claim_fields_are_not_read_from_the_form() {
    let app = app().await;
    let mut pairs = MINIMAL.to_vec();
    pairs.extend([
        ("id", "99"),
        ("dry_run", "true"),
        ("source", "forged"),
        ("caller", "forged"),
    ]);
    let body = both(&app, "/orders/5", &pairs).await.json();
    assert_eq!(body["id"], 5);
    for field in ["dry_run", "source", "caller"] {
        assert_eq!(body[field], Value::Null, "{field}");
    }

    let res = app
        .as_user(Principal::new("u7"))
        .request(Method::POST, "/orders/5?dry_run=true")
        .header("x-source", "web")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(encoded(&pairs))
        .send()
        .await;
    let body = res.json();
    assert_eq!(body["dry_run"], true);
    assert_eq!(body["source"], "web");
    assert_eq!(body["caller"], "u7");
}

#[tokio::test]
async fn flattened_fields_of_a_form_are_converted() {
    let app = app().await;
    let res = both(&app, "/search", &[("page", "2"), ("colour", "red")]).await;
    assert_status(&res, 200);
    assert_eq!(
        res.json(),
        json!({"page": 2, "size": null, "colour": "red"})
    );
    let res = both(&app, "/search", &[("page", "two")]).await;
    assert_eq!(errors(&res.problem()), [("page", "must be a whole number")]);
    // A file under a name no field has is ignored.
    let res = post_parts(
        &app,
        "/search",
        &[text_part("page", "1"), file_part("junk", "j", b"x")],
    )
    .await;
    assert_status(&res, 200);
    assert_eq!(res.json(), json!({"page": 1, "size": null}));
}

#[tokio::test]
async fn one_file_several_files_and_an_optional_file() {
    let app = app().await;
    let binary: Vec<u8> = (0..=255).chain(*b"\r\n--X-TES\r\n\r\n--").collect();
    let image = part(
        "Content-Disposition: form-data; name=\"image\"; filename=\"a.png\"\r\n\
         Content-Type: image/PNG; Charset=odd",
        &binary,
    );
    let res = post_parts(&app, "/users/4/files", std::slice::from_ref(&image)).await;
    assert_status(&res, 200);
    let reply = res.json();
    assert_eq!(reply["user_id"], 4);
    assert_eq!(reply["caption"], Value::Null);
    assert_eq!(reply["cover"], Value::Null);
    assert_eq!(reply["extras"], json!([]));
    assert_eq!(reply["image"]["name"], "a.png");
    assert_eq!(reply["image"]["content_type"], "image/PNG; Charset=odd");
    assert_eq!(reply["image"]["len"], binary.len());
    assert_eq!(reply["image"]["bytes"], json!(binary));

    let res = post_parts(
        &app,
        "/users/4/files",
        &[
            text_part("caption", "hi"),
            file_part("extras", "1.txt", b"one"),
            image,
            file_part("cover", "c.txt", b""),
            file_part("extras", "2.txt", b"two"),
            file_part("unknown", "u", b"ignored"),
        ],
    )
    .await;
    assert_status(&res, 200);
    let reply = res.json();
    assert_eq!(reply["caption"], "hi");
    assert_eq!(reply["cover"]["name"], "c.txt");
    assert_eq!(reply["cover"]["len"], 0);
    assert_eq!(reply["cover"]["content_type"], Value::Null);
    assert_eq!(reply["extras"][0]["name"], "1.txt");
    assert_eq!(reply["extras"][1]["bytes"], json!(b"two"));
}

#[tokio::test]
async fn missing_and_misplaced_files_are_refused() {
    let app = app().await;
    let image = || file_part("image", "a", b"x");
    let cases: [(Vec<Vec<u8>>, &str, &str); 7] = [
        (vec![], "image", "is required"),
        // What a browser sends for a file input that was left empty.
        (vec![file_part("image", "", b"")], "image", "is required"),
        (vec![text_part("image", "a.png")], "image", "must be a file"),
        (
            vec![image(), text_part("extras", "x")],
            "extras[0]",
            "must be a file",
        ),
        (
            vec![image(), file_part("caption", "c", b"x")],
            "caption",
            "must not be a file",
        ),
        (vec![image(), image()], "image", "must be given only once"),
        (
            vec![text_part("image", "x"), image()],
            "image",
            "mixes text and files",
        ),
    ];
    for (parts, field, message) in cases {
        let res = post_parts(&app, "/users/4/files", &parts).await;
        assert_status(&res, 400);
        assert_eq!(errors(&res.problem()), [(field, message)]);
    }

    let res = post_parts(
        &app,
        "/users/4/files",
        &[
            image(),
            file_part("cover", "", b""),
            file_part("extras", "", b""),
        ],
    )
    .await;
    assert_eq!(res.json()["cover"], Value::Null);
    assert_eq!(res.json()["extras"], json!([]));

    let content_type = format!("multipart/form-data; boundary={BOUNDARY}");
    let res = raw(&app, "/pages", &content_type, closed(&[])).await;
    assert_status(&res, 400);
    assert_eq!(errors(&res.problem()), [("pages", "is required")]);
}

#[tokio::test]
async fn a_file_name_cannot_leave_a_directory() {
    let app = app().await;
    let cases = [
        ("../../etc/passwd", Some("passwd")),
        ("/etc/shadow", Some("shadow")),
        (r"..\..\windows\system32\a.dll", Some("a.dll")),
        (r"C:\temp\x.txt", Some("x.txt")),
        ("C:evil.exe", Some("evil.exe")),
        ("c:d:..", None),
        ("..", None),
        (".", None),
        ("...", None),
        (".. ", None),
        ("a/..", None),
        ("dir/", None),
        (".\t.", None),
        ("a\tb\u{85}c\u{9f}.txt", Some("abc.txt")),
        (".env", Some(".env")),
        ("résumé 1.pdf", Some("résumé 1.pdf")),
        ("..%2F..%2Fx", Some("..%2F..%2Fx")),
    ];
    for (sent, expected) in cases {
        let res = post_parts(&app, "/users/1/files", &[file_part("image", sent, b"x")]).await;
        assert_status(&res, 200);
        assert_eq!(res.json()["image"]["name"].as_str(), expected, "{sent:?}");
        if let Some(name) = expected {
            assert_eq!(Path::new("dir").join(name).parent(), Some(Path::new("dir")));
        }
        assert_eq!(
            UploadedFile::new(sent, "a/b", "x").file_name(),
            expected,
            "{sent:?}"
        );

        let res = post_parts(&app, "/skim", &[file_part("f", sent, b"x")]).await;
        assert_eq!(
            res.json(),
            json!([expected.unwrap_or("upload")]),
            "{sent:?}"
        );
    }

    let res = post_parts(&app, "/users/1/files", &[file_part("image", "a\0b", b"x")]).await;
    assert_status(&res, 400);
}

#[tokio::test]
async fn a_stream_is_read_part_by_part_beyond_the_default_limit() {
    let app = app().await;
    let big: Vec<u8> = (0..3 * MB).map(|n| (n % 251) as u8).collect();
    let other = vec![7u8; 2 * MB];
    let parts = [
        part(
            "Content-Disposition: form-data; name=\"upload\"; filename=\"big.bin\"\r\n\
             Content-Type: application/x-thing",
            &big,
        ),
        text_part("upload", "not a file"),
        file_part("anything", "empty", b""),
        file_part("upload", "other.bin", &other),
    ];
    let res = app
        .request(Method::POST, "/big-streams/reports")
        .header("x-tag", "q3")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(closed(&parts))
        .send()
        .await;
    assert_status(&res, 200);
    let reply = res.json();
    assert_eq!(reply["folder"], "reports");
    assert_eq!(reply["tag"], "q3");
    let seen = |n: usize| &reply["parts"][n];
    assert_eq!(seen(0)["name"], "big.bin");
    assert_eq!(seen(0)["content_type"], "application/x-thing");
    assert_eq!(seen(0)["len"], big.len());
    assert_eq!(seen(0)["sum"], sum(&big));
    assert_eq!(seen(1)["name"], Value::Null);
    assert_eq!(seen(1)["len"], 10);
    assert_eq!(seen(2)["len"], 0);
    assert_eq!(seen(2)["chunks"], 0);
    assert_eq!(seen(3)["len"], other.len());
    assert_eq!(seen(3)["sum"], sum(&other));
    for n in [0, 3] {
        assert!(seen(n)["chunks"].as_u64().unwrap() > 100);
        assert!(seen(n)["largest"].as_u64().unwrap() <= 9 * 1024);
    }

    let res = post_parts(&app, "/streams/none", &[]).await;
    assert_eq!(res.json()["parts"], json!([]));
}

#[tokio::test]
async fn parts_left_unread_are_skipped() {
    let app = app().await;
    let parts = [
        file_part("f", "first", &vec![1; 100_000]),
        file_part("f", "untouched", &vec![2; 100_000]),
        file_part("f", "last", b"3"),
    ];
    let res = post_parts(&app, "/skim", &parts).await;
    assert_eq!(res.json(), json!(["first", "untouched", "last"]));
}

fn streamed<S>(path: &str, source: S) -> Request
where
    S: futures_util::Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send + 'static,
{
    Request::post(path)
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from_stream(source))
        .unwrap()
}

async fn reply<T: hworks::serde::de::DeserializeOwned>(
    app: &TestApp,
    request: Request,
) -> (u16, T) {
    let response = app.router().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), MB).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn nothing_of_a_stream_is_read_ahead() {
    let pulled = Pulled::default();
    let app = TestApp::new(application(pulled.clone())).await;

    let mut items: Vec<Vec<u8>> = (0..20)
        .map(|_| file_part("f", "tiny", &[1; 3000]))
        .collect();
    items.push(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"f\"; filename=\"big\"\r\n\r\n"
        )
        .into_bytes(),
    );
    items.extend((0..500).map(|_| vec![0; 4096]));
    items.push(format!("\r\n--{BOUNDARY}--\r\n").into_bytes());
    // The bytes a handler has to have been given by the first chunk of each of these parts.
    let needed: Vec<usize> = (1..=20).map(|n| n * items[0].len()).collect();

    // Always ready, so anything that takes what is ready would take all of it.
    let count = pulled.0.clone();
    let source = futures_util::stream::iter(items).map(move |item| {
        count.fetch_add(item.len(), Ordering::SeqCst);
        Ok(Bytes::from(item))
    });
    let (status, seen): (u16, Vec<(usize, usize)>) = reply(&app, streamed("/watch", source)).await;
    assert_eq!(status, 200);

    assert_eq!(seen.len(), 21);
    let ahead = 24 * 1024;
    for ((pulled, len), needed) in seen.iter().zip(&needed) {
        assert_eq!(*len, 3000);
        assert!(*pulled <= needed + ahead, "{pulled} taken for {needed}");
    }
    let (at_first_chunk, len) = seen[20];
    assert_eq!(len, 500 * 4096);
    assert!(at_first_chunk <= needed[19] + ahead, "{at_first_chunk}");
}

// Not ready before each frame, as a client that is still sending is.
fn trickle(
    frames: Vec<std::io::Result<Bytes>>,
) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send + 'static {
    let mut frames = frames.into_iter();
    let mut ready = false;
    futures_util::stream::poll_fn(move |cx| {
        ready = !ready;
        if ready {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(frames.next())
    })
}

#[tokio::test]
async fn a_body_may_arrive_in_the_smallest_pieces() {
    let app = app().await;
    let data: Vec<u8> = b"a\r\n--X-TES-not\r\n-".repeat(50);
    let body = closed(&[
        file_part("upload", "one", &data),
        file_part("upload", "two", b""),
    ]);
    let bytes = || {
        let body = body.clone();
        body.into_iter().map(|byte| Ok(Bytes::from(vec![byte])))
    };
    let expected = |reply: &Value| {
        assert_eq!(reply["parts"][0]["len"], data.len());
        assert_eq!(reply["parts"][0]["sum"], sum(&data));
        assert_eq!(reply["parts"][1]["name"], "two");
    };

    let request = streamed("/streams/a", trickle(bytes().collect()));
    let (status, ready_later): (u16, Value) = reply(&app, request).await;
    assert_eq!(status, 200, "{ready_later}");
    expected(&ready_later);

    let request = streamed("/streams/a", futures_util::stream::iter(bytes()));
    let (status, all_ready): (u16, Value) = reply(&app, request).await;
    assert_eq!(status, 200, "{all_ready}");
    expected(&all_ready);

    // Every place the body can be cut in two.
    for cut in 1..body.len() {
        let halves = [&body[..cut], &body[cut..]].map(|half| Ok(Bytes::from(half.to_vec())));
        let request = streamed("/streams/a", trickle(halves.into()));
        let (status, cut_reply): (u16, Value) = reply(&app, request).await;
        assert_eq!(status, 200, "cut at {cut}: {cut_reply}");
        expected(&cut_reply);
    }

    // The client goes away in the middle of a part.
    let mut frames: Vec<std::io::Result<Bytes>> = vec![Ok(Bytes::from(body[..200].to_vec()))];
    frames.push(Err(std::io::Error::other("gone")));
    let request = streamed("/streams/a", trickle(frames));
    let (status, problem): (u16, Value) = reply(&app, request).await;
    assert_eq!(status, 400);
    assert_eq!(problem["detail"], "the request body could not be read");
}

// The rest of a body that is too large is not read, so the connection ends with the answer.
#[track_caller]
fn assert_limited(res: &TestResponse<Value>, status: u16, what: &str) {
    assert_eq!(res.status(), status, "{what}");
    let ends = (status == 413).then_some("close");
    assert_eq!(res.header("connection"), ends, "{what}");
}

#[tokio::test]
async fn the_body_limit_applies_to_json() {
    let app = app().await;
    let note = |size: usize| json!({"text": "n".repeat(size)});
    for (path, size, status) in [
        ("/notes", MB, 204),
        ("/notes", 2 * MB, 413),
        ("/big-notes", 5 * MB / 2, 204),
        ("/big-notes", 3 * MB, 413),
        ("/small-notes", 20, 204),
        ("/small-notes", 100, 413),
    ] {
        let res = app
            .request(Method::POST, path)
            .json(&note(size))
            .send()
            .await;
        assert_limited(&res, status, &format!("{path} {size}"));
    }
}

#[tokio::test]
async fn the_body_limit_applies_to_forms() {
    let app = app().await;
    for (path, size, status) in [
        ("/long", MB, 204),
        ("/long", 2 * MB, 413),
        ("/big-long", 5 * MB / 2, 204),
        ("/big-long", 3 * MB, 413),
    ] {
        let text = "n".repeat(size);
        let res = post_pairs(&app, path, &[("text", &text)]).await;
        assert_limited(&res, status, &format!("{path} {size}"));
        let res = post_parts(&app, path, &[text_part("text", &text)]).await;
        assert_limited(&res, status, &format!("{path} {size}"));
    }
    for (path, size, status) in [
        ("/blobs", MB, 204),
        ("/blobs", 2 * MB, 413),
        ("/big-blobs", 5 * MB / 2, 204),
        ("/big-blobs", 3 * MB, 413),
    ] {
        let data = vec![1; size];
        let res = post_parts(&app, path, &[file_part("data", "d", &data)]).await;
        assert_limited(&res, status, &format!("{path} {size}"));
    }
}

#[tokio::test]
async fn the_body_limit_applies_while_a_stream_is_read() {
    let app = app().await;
    let file = |size: usize| [file_part("upload", "f", &vec![1; size])];
    for (path, size, status) in [
        ("/streams/a", MB, 200),
        ("/streams/a", 2 * MB, 413),
        ("/big-streams/a", 5 * MB, 200),
        ("/big-streams/a", 8 * MB, 413),
    ] {
        let res = post_parts(&app, path, &file(size)).await;
        assert_limited(&res, status, &format!("{path} {size}"));
    }
    let res = post_parts(&app, "/streams/a", &file(2 * MB)).await;
    assert_detail(&res, 413, "the request body is larger than 2097152 bytes");

    // A body that says it is too large is refused before it is read.
    let res = app
        .request(Method::POST, "/streams/a")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header("content-length", "3000000")
        .body(closed(&file(1)))
        .send()
        .await;
    assert_limited(&res, 413, "declared");

    // A stream that failed stays failed, so a cut-off upload never looks complete.
    let res = post_parts(&app, "/persist", &file(2 * MB)).await;
    assert_eq!(res.json(), json!([413, 413, 413]));
    let content_type = format!("multipart/form-data; boundary={BOUNDARY}");
    let res = raw(&app, "/persist", &content_type, file(10).concat()).await;
    assert_eq!(res.json(), json!([400, 400, 400]));
}

#[tokio::test]
async fn a_form_with_another_content_type_is_refused() {
    let app = app().await;
    let either = "send the body as application/x-www-form-urlencoded or multipart/form-data";
    let multipart = "send the body as multipart/form-data";
    for content_type in ["application/json", "text/plain", "multipart/mixed"] {
        let res = raw(&app, "/orders/1", content_type, b"{}".to_vec()).await;
        assert_detail(&res, 415, either);
        let res = raw(&app, "/users/1/files", content_type, b"{}".to_vec()).await;
        assert_detail(&res, 415, multipart);
        let res = raw(&app, "/streams/a", content_type, b"{}".to_vec()).await;
        assert_detail(&res, 415, multipart);
    }
    let res = app
        .request(Method::POST, "/orders/1")
        .body("name=n")
        .send()
        .await;
    assert_detail(&res, 415, either);
    let res = post_pairs(&app, "/users/1/files", &[("image", "x")]).await;
    assert_detail(&res, 415, multipart);
    let res = post_pairs(&app, "/streams/a", &[("upload", "x")]).await;
    assert_detail(&res, 415, multipart);
    let res = app.request(Method::POST, "/streams/a").send().await;
    assert_detail(&res, 415, multipart);

    let res = post_pairs(&app, "/notes", &[("text", "x")]).await;
    assert_detail(&res, 415, "send the body as application/json");

    // Parameters and capitals do not matter.
    let res = raw(
        &app,
        "/long",
        "Application/X-WWW-Form-Urlencoded; charset=UTF-8",
        b"text=x".to_vec(),
    )
    .await;
    assert_status(&res, 204);
    let res = raw(
        &app,
        "/long",
        &format!("Multipart/Form-Data; charset=utf-8; boundary=\"{BOUNDARY}\""),
        closed(&[text_part("text", "x")]),
    )
    .await;
    assert_status(&res, 204);
}

#[tokio::test]
async fn a_multipart_body_is_bounded_and_checked() {
    let app = app().await;
    let invalid = "the multipart body is not valid";
    let boundary = "the content type has no valid multipart boundary";
    let long = format!("multipart/form-data; boundary={}", "b".repeat(71));
    for content_type in ["multipart/form-data", long.as_str()] {
        let res = raw(&app, "/long", content_type, b"x".to_vec()).await;
        assert_detail(&res, 400, boundary);
        let res = raw(&app, "/streams/a", content_type, b"x".to_vec()).await;
        assert_detail(&res, 400, boundary);
    }

    let content_type = format!("multipart/form-data; boundary={BOUNDARY}");
    let unclosed = text_part("text", "x");
    for body in [unclosed.clone(), b"nonsense".to_vec()] {
        for path in ["/long", "/streams/a"] {
            let res = raw(&app, path, &content_type, body.clone()).await;
            assert_detail(&res, 400, invalid);
        }
    }

    let many = |count: usize| {
        let mut parts = vec![text_part("text", "x")];
        parts.extend((1..count).map(|n| text_part(&format!("f{n}"), "")));
        parts
    };
    let too_many = "the form has more than 1000 fields";
    assert_status(&post_parts(&app, "/long", &many(1000)).await, 204);
    assert_detail(&post_parts(&app, "/long", &many(1001)).await, 400, too_many);
    assert_status(&post_parts(&app, "/streams/a", &many(1000)).await, 200);
    let res = post_parts(&app, "/streams/a", &many(1001)).await;
    assert_detail(&res, 400, too_many);
    let pairs = format!("text=x{}", "&a=".repeat(1000));
    let res = raw(
        &app,
        "/long",
        "application/x-www-form-urlencoded",
        pairs.into_bytes(),
    )
    .await;
    assert_detail(&res, 400, too_many);

    let long_name = "a field name of the form is longer than 256 bytes";
    for (length, status) in [(256, 204), (257, 400)] {
        let name = "n".repeat(length);
        let res = both(&app, "/long", &[("text", "x"), (&name, "x")]).await;
        assert_status(&res, status);
        if status == 400 {
            assert_detail(&res, 400, long_name);
        }
    }

    let headers = |size: usize| {
        part(
            &format!(
                "Content-Disposition: form-data; name=\"text\"\r\nx-pad: {}",
                "p".repeat(size)
            ),
            b"x",
        )
    };
    let large = "the headers of a part of the form are larger than 8192 bytes";
    assert_status(&post_parts(&app, "/long", &[headers(7000)]).await, 204);
    for size in [8192, 100_000, MB] {
        let res = post_parts(&app, "/long", &[headers(size)]).await;
        assert_detail(&res, 400, large);
        let res = post_parts(&app, "/streams/a", &[headers(size)]).await;
        assert_detail(&res, 400, large);
    }
    // Text before the first part is held too, so it is bounded as headers are.
    let mut preamble = vec![b'p'; 100_000];
    preamble.extend(closed(&[text_part("text", "x")]));
    let res = raw(&app, "/long", &content_type, preamble).await;
    assert_detail(&res, 400, large);

    let nameless = part("Content-Disposition: form-data", b"x");
    let res = post_parts(&app, "/long", &[nameless]).await;
    assert_detail(&res, 400, "a part of the form has no name");

    let latin = part("Content-Disposition: form-data; name=\"text\"", &[0xE9]);
    let res = post_parts(&app, "/long", &[latin]).await;
    assert_eq!(errors(&res.problem()), [("text", "must be text")]);
}

#[tokio::test]
async fn validation_rules_apply_to_a_form() {
    let app = app().await;
    let good = [
        text_part("name", "Ann"),
        text_part("age", "30"),
        file_part("photos", "p", b"1"),
        file_part("avatar", "a", b"1234"),
    ];
    assert_status(&post_parts(&app, "/signup", &good).await, 204);

    let res = post_parts(
        &app,
        "/signup",
        &[
            text_part("name", "A"),
            text_part("age", "7"),
            file_part("photos", "p", b"1"),
            file_part("photos", "q", b"2"),
            file_part("avatar", "a", b"12345"),
        ],
    )
    .await;
    assert_status(&res, 400);
    assert_eq!(
        errors(&res.problem()),
        [
            ("age", "must be at least 18"),
            ("avatar", "is too big"),
            ("name", "must be at least 2 characters long"),
            ("photos", "must have at most 1 item"),
        ]
    );
}

fn order() -> OrderRequest {
    OrderRequest {
        id: 12,
        dry_run: Some(true),
        source: Some("test".into()),
        caller: None,
        name: "Ann & = Lee\r\né".into(),
        count: -7,
        big: Some(u64::MAX),
        ratio: Some(1.5),
        gift: true,
        initial: Some('x'),
        colour: Some(Colour::Blue),
        tags: vec![String::new(), "b".into()],
        numbers: vec![3, 4],
        size: Some(Size {
            width: 1,
            height: 2,
        }),
        sizes: vec![Size {
            width: 3,
            height: 4,
        }],
        extra: None,
        delivery: Some(Delivery::Post {
            city: "Erbil".into(),
        }),
        note: Some("12".into()),
    }
}

#[tokio::test]
async fn a_typed_form_request_arrives_as_it_was_built() {
    let app = app().await;
    let res = app.call::<Order>(order()).await;
    assert_status(&res, 200);
    // A type with marked fields is read by binding alone, so the answer is read as JSON.
    let sent = |order: OrderRequest| hworks::serde_json::to_value(order).unwrap();
    assert_eq!(res.json(), sent(order()));

    let mut other = order();
    other.delivery = Some(Delivery::Pickup);
    other.note = None;
    other.sizes.clear();
    let res = app.call::<Order>(other.clone()).await;
    assert_eq!(res.json(), sent(other));

    let res = app
        .as_user(Principal::new("u9"))
        .call::<Order>(order())
        .await;
    assert_eq!(res.json()["caller"], json!("u9"));

    let search = SearchRequest {
        paging: Paging {
            page: 3,
            size: Some(4),
        },
        filters: HashMap::from([("colour".into(), "red".into())]),
    };
    let res = app.call::<Search>(search).await;
    assert_eq!(res.body().paging.size, Some(4));
    assert_eq!(res.body().filters["colour"], "red");
}

#[tokio::test]
async fn a_typed_request_with_files_is_sent_as_multipart() {
    let app = app().await;
    let file = |name: &str, data: &str| UploadedFile::new(name, "text/plain", data.to_owned());
    // Contents that look like the test helper's own boundary.
    let request = FilesRequest {
        user_id: 8,
        caption: Some("c".into()),
        image: file("i \"q\".txt", "--hworks-test-0\r\n--hworks-test-1"),
        cover: Some(file("cover.txt", "")),
        extras: vec![file("1", "one"), file("2", "two")],
    };
    let image = held(&request.image);
    let res = app.call::<Files>(request).await;
    assert_status(&res, 200);
    let reply = res.body();
    assert_eq!(reply.user_id, 8);
    assert_eq!(reply.caption.as_deref(), Some("c"));
    assert_eq!(reply.image.bytes, image.bytes);
    // As a browser writes a quote.
    assert_eq!(reply.image.name.as_deref(), Some("i %22q%22.txt"));
    assert_eq!(reply.image.content_type.as_deref(), Some("text/plain"));
    assert_eq!(reply.cover.unwrap().len, 0);
    assert_eq!(reply.extras.len(), 2);
    assert_eq!(reply.extras[1].bytes, b"two");

    let request = FilesRequest {
        user_id: 1,
        caption: None,
        image: file("a", "x"),
        cover: None,
        extras: Vec::new(),
    };
    let reply = app.call::<Files>(request).await.body();
    assert!(reply.cover.is_none() && reply.extras.is_empty() && reply.caption.is_none());

    let pages = PagesRequest {
        pages: vec![file("p1", "1"), file("p2", "2")],
    };
    let res = app.call::<Pages>(pages).await;
    assert_eq!(res.body().len(), 2);
}

#[tokio::test]
async fn a_typed_upload_stream_is_sent_part_by_part() {
    let app = app().await;
    let big = vec![5u8; MB];
    let request = StreamRequest {
        folder: "f".into(),
        tag: Some("t".into()),
        upload: UploadStream::from_files([
            UploadedFile::new("big", "a/b", big.clone()),
            UploadedFile::new("small", "c/d", "x"),
        ]),
    };
    let res = app.call::<Stream>(request).await;
    assert_status(&res, 200);
    let reply = res.body();
    assert_eq!(
        (reply.folder.as_str(), reply.tag.as_deref()),
        ("f", Some("t"))
    );
    assert_eq!(reply.parts.len(), 2);
    assert_eq!(reply.parts[0].name.as_deref(), Some("big"));
    assert_eq!(reply.parts[0].len, big.len());
    assert_eq!(reply.parts[1].content_type.as_deref(), Some("c/d"));
}

#[tokio::test]
async fn uploads_can_be_built_and_read_without_a_request() {
    let file = UploadedFile::new("a.txt", "text/plain", "secret");
    assert_eq!(file.len(), 6);
    assert!(!file.is_empty());
    assert!(!format!("{file:?}").contains("secret"));
    assert_eq!(
        serde_json::to_value(&file).unwrap(),
        json!({"file_name": "a.txt", "content_type": "text/plain", "len": 6})
    );

    let mut stream = UploadStream::from_files([file, UploadedFile::new("b", "a/b", "")]);
    let mut part = stream.next_part().await.unwrap().unwrap();
    assert_eq!(part.file_name(), Some("a.txt"));
    assert_eq!(part.chunk().await.unwrap().unwrap(), "secret");
    assert!(part.chunk().await.unwrap().is_none());
    let mut part = stream.next_part().await.unwrap().unwrap();
    assert!(part.chunk().await.unwrap().is_none());
    assert!(stream.next_part().await.unwrap().is_none());
}

#[tokio::test]
async fn request_metadata_marks_files_and_uploads() {
    let app = app().await;
    let binary = json!({"type": "string", "format": "binary"});
    let list = json!({"type": "array", "items": binary});
    let check = |endpoint: &str, field: &str, kind: FieldKind, schema: &Value| {
        let meta = app
            .model()
            .endpoints()
            .iter()
            .find(|m| m.name == endpoint)
            .unwrap();
        assert!(meta.request.form);
        let info = meta
            .request
            .fields
            .iter()
            .find(|f| f.name == field)
            .unwrap();
        assert_eq!(
            (info.kind, info.source),
            (kind, FieldSource::Body),
            "{field}"
        );
        let mut generator = SchemaGenerator::default();
        let own = meta.request.field_schema(info, &mut generator).unwrap();
        assert_eq!(own.as_value(), schema, "{field}");
        let whole = meta.request.schema(&mut generator);
        assert_eq!(whole.as_value()["properties"][field], *schema, "{field}");
    };
    check("Files", "image", FieldKind::File, &binary);
    check("Files", "cover", FieldKind::File, &binary);
    check("Files", "extras", FieldKind::File, &list);
    check("Stream", "upload", FieldKind::Upload, &binary);

    let meta = app.model().endpoints().iter().find(|m| m.name == "Files");
    let fields: Vec<_> = meta
        .unwrap()
        .request
        .fields
        .iter()
        .map(|f| (f.name.as_str(), f.kind, f.optional, f.repeated))
        .collect();
    assert_eq!(
        fields,
        [
            ("user_id", FieldKind::Value, false, false),
            ("caption", FieldKind::Value, true, false),
            ("image", FieldKind::File, false, false),
            ("cover", FieldKind::File, true, false),
            ("extras", FieldKind::File, true, true),
        ]
    );
}

#[dto]
pub struct Wrapped {
    pub file: UploadedFile,
}

#[request]
pub struct JsonFile {
    pub file: UploadedFile,
}

#[request]
pub struct JsonOptional {
    pub file: Option<UploadedFile>,
}

#[request]
pub struct JsonMany {
    pub files: Vec<UploadedFile>,
}

#[request]
pub struct JsonStream {
    pub upload: UploadStream,
}

#[request(form)]
pub struct FormFile {
    pub file: UploadedFile,
}

#[request(form)]
pub struct QueryFile {
    #[query]
    pub file: UploadedFile,
}

#[request]
pub struct JsonNested {
    pub doc: Wrapped,
}

#[request(form)]
pub struct FormNested {
    pub docs: Option<Vec<Wrapped>>,
}

#[request(form)]
pub struct FormFlattened {
    #[serde(flatten)]
    pub inner: Wrapped,
}

#[endpoint]
pub struct PostFormFlattened;

impl Endpoint for PostFormFlattened {
    type Request = FormFlattened;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/x").allow_anonymous();
    }

    async fn handle(&self, req: FormFlattened) -> Result<String> {
        Ok(format!("{:?}", req.inner.file.file_name()))
    }
}

#[request(form)]
pub struct StreamAndFields {
    pub upload: UploadStream,
    pub title: String,
    pub file: Option<UploadedFile>,
}

#[request(form)]
pub struct TwoStreams {
    pub first: UploadStream,
    pub second: UploadStream,
}

#[request(form)]
pub struct StreamAndMap {
    pub upload: UploadStream,
    #[serde(flatten)]
    pub rest: HashMap<String, String>,
}

#[request(form)]
pub struct MaybeStream {
    pub upload: Option<UploadStream>,
}

macro_rules! refused {
    ($name:ident, $request:ty, $method:ident $path:literal) => {
        sized_by!($name, $request, |c| c.$method($path));
    };
}

macro_rules! sized_by {
    ($name:ident, $request:ty, |$c:ident| $route:expr) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = NoContent;

            fn configure($c: &mut Config<Self>) {
                $route.allow_anonymous();
            }

            async fn handle(&self, _: $request) -> Result<NoContent> {
                Ok(NoContent)
            }
        }
    };
}

refused!(PostJsonFile, JsonFile, post "/x");
refused!(PostJsonOptional, JsonOptional, post "/x");
refused!(PostJsonMany, JsonMany, post "/x");
refused!(PostJsonStream, JsonStream, post "/x");
refused!(GetFile, FormFile, get "/x");
refused!(DeleteFile, FormFile, delete "/x");
refused!(GetStream, BareStreamRequest, get "/x");
refused!(DeleteStream, BareStreamRequest, delete "/x");
refused!(GetJsonFile, JsonFile, get "/x");
refused!(RouteFile, FormFile, post "/x/{file}");
refused!(QueryFileEndpoint, QueryFile, post "/x");
refused!(PostJsonNested, JsonNested, post "/x");
refused!(PostFormNested, FormNested, post "/x");
refused!(PostStreamAndFields, StreamAndFields, post "/x");
refused!(PostTwoStreams, TwoStreams, post "/x");
refused!(PostStreamAndMap, StreamAndMap, post "/x");
refused!(PostMaybeStream, MaybeStream, post "/x");

#[track_caller]
fn problems<E: Endpoint>(expected: &[&str]) {
    let app = base().endpoint::<E>().assemble();
    assert_eq!(app.problems(), expected);
}

#[test]
fn check_13_files_need_a_form_request() {
    let form = |endpoint: &str, field: &str, what: &str, request: &str| {
        format!(
            "`{endpoint}`: the field `{field}` of `{request}` is {what}, which is read from a \
             form: put #[request(form)] on `{request}`"
        )
    };
    let file = "an `UploadedFile`";
    problems::<PostJsonFile>(&[&form("PostJsonFile", "file", file, "JsonFile")]);
    problems::<PostJsonOptional>(&[&form("PostJsonOptional", "file", file, "JsonOptional")]);
    problems::<PostJsonMany>(&[&form("PostJsonMany", "files", file, "JsonMany")]);
    problems::<PostJsonStream>(&[&form(
        "PostJsonStream",
        "upload",
        "an `UploadStream`",
        "JsonStream",
    )]);
}

#[test]
fn check_13_files_need_a_method_with_a_body() {
    let bodiless = |endpoint: &str, field: &str, what: &str, request: &str, method: &str| {
        format!(
            "`{endpoint}`: the field `{field}` of `{request}` is {what}, and a {method} request \
             has no body: use post, put or patch"
        )
    };
    let file = "an `UploadedFile`";
    let stream = "an `UploadStream`";
    problems::<GetFile>(&[&bodiless("GetFile", "file", file, "FormFile", "GET")]);
    problems::<DeleteFile>(&[&bodiless("DeleteFile", "file", file, "FormFile", "DELETE")]);
    problems::<GetStream>(&[&bodiless(
        "GetStream",
        "upload",
        stream,
        "BareStreamRequest",
        "GET",
    )]);
    problems::<DeleteStream>(&[&bodiless(
        "DeleteStream",
        "upload",
        stream,
        "BareStreamRequest",
        "DELETE",
    )]);
    problems::<GetJsonFile>(&[
        "`GetJsonFile`: the field `file` of `JsonFile` is an `UploadedFile`, which is read from \
         a form: put #[request(form)] on `JsonFile`",
        &bodiless("GetJsonFile", "file", file, "JsonFile", "GET"),
    ]);
}

#[test]
fn a_file_is_a_body_field_of_the_request_itself() {
    let elsewhere = |endpoint: &str, request: &str| {
        format!(
            "`{endpoint}`: the field `file` of `{request}` is an `UploadedFile`, which is read \
             from the form body only: keep its name out of the route and remove its source \
             attribute"
        )
    };
    problems::<RouteFile>(&[&elsewhere("RouteFile", "FormFile")]);
    problems::<QueryFileEndpoint>(&[&elsewhere("QueryFileEndpoint", "QueryFile")]);

    let nested = |endpoint: &str, field: &str, request: &str| {
        format!(
            "`{endpoint}`: the field `{field}` of `{request}` holds a file or a raw body inside \
             another type: make it a field of the request itself, which for a file is a \
             #[request(form)]"
        )
    };
    problems::<PostJsonNested>(&[&nested("PostJsonNested", "doc", "JsonNested")]);
    problems::<PostFormNested>(&[&nested("PostFormNested", "docs", "FormNested")]);
}

#[tokio::test]
async fn a_file_of_a_flattened_struct_is_a_field_of_the_request() {
    let app = TestApp::new(base().endpoint::<PostFormFlattened>()).await;
    let response = post_parts(&app, "/x", &[file_part("file", "a.txt", b"hello")]).await;
    assert_status(&response, 200);
    assert_eq!(response.json(), json!("Some(\"a.txt\")"));
}

#[test]
fn an_upload_stream_takes_the_whole_body() {
    let whole = |endpoint: &str, request: &str, field: &str, others: &str| {
        format!(
            "`{endpoint}`: `{request}` has the `UploadStream` field `{field}`, which takes the \
             whole body, and also reads {others} from the body: send other values in the route, \
             the query string (#[query]) or headers"
        )
    };
    problems::<PostStreamAndFields>(&[&whole(
        "PostStreamAndFields",
        "StreamAndFields",
        "upload",
        "`title`, `file`",
    )]);
    problems::<PostTwoStreams>(&[&whole("PostTwoStreams", "TwoStreams", "first", "`second`")]);
    problems::<PostStreamAndMap>(&[&whole(
        "PostStreamAndMap",
        "StreamAndMap",
        "upload",
        "a flattened map",
    )]);
    problems::<PostMaybeStream>(&[
        "`PostMaybeStream`: the field `upload` of `MaybeStream` must be a plain `UploadStream`, \
         not an `Option` or a `Vec` of one",
    ]);
}

#[tokio::test]
async fn a_list_header_is_read_from_several_lines_or_from_commas() {
    let app = app().await;
    let get = |headers: &[(&str, &str)]| {
        let mut request = app.request(Method::GET, "/listed");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        request.send()
    };
    let cases: [(&[&str], Value); 6] = [
        (&["a"], json!(["a"])),
        (&["a", "b"], json!(["a", "b"])),
        (&["a,b,c"], json!(["a", "b", "c"])),
        (&["a, b \t,  c d"], json!(["a", "b", "c d"])),
        (&["a, b", "c"], json!(["a", "b", "c"])),
        (&[",a,, b,"], json!(["a", "b"])),
    ];
    for (lines, expected) in cases {
        let headers: Vec<(&str, &str)> = lines.iter().map(|line| ("x-tags", *line)).collect();
        let res = get(&headers).await;
        assert_status(&res, 200);
        assert_eq!(res.json()["tags"], expected, "{lines:?}");
    }

    let res = get(&[("x-tags", "a"), ("x-ids", "1, 2"), ("x-ids", "3")]).await;
    assert_eq!(res.json()["ids"], json!([1, 2, 3]));
    let res = get(&[("x-tags", "a"), ("x-ids", "1, two")]).await;
    assert_eq!(
        errors(&res.problem()),
        [("x-ids[1]", "must be a whole number")]
    );

    // A header that is not a list keeps its value as it is.
    let res = get(&[("x-tags", "a"), ("x-one", "Doe, Jane")]).await;
    assert_eq!(res.json()["one"], "Doe, Jane");

    let res = get(&[("x-tags", "")]).await;
    assert_eq!(errors(&res.problem()), [("x-tags", "is required")]);

    let request = ListedRequest {
        tags: vec!["a".into(), "b".into()],
        ids: Some(vec![4]),
        one: Some("x, y".into()),
    };
    let res = app.call::<Listed>(request.clone()).await;
    assert_eq!(res.json(), hworks::serde_json::to_value(request).unwrap());
}

// How a part says what it is.

#[request(form)]
#[serde(deny_unknown_fields)]
pub struct StrictForm {
    #[serde(alias = "photo")]
    pub image: Option<UploadedFile>,
    pub note: Option<String>,
    #[header("x-source")]
    pub source: Option<String>,
}

#[endpoint]
pub struct Strict;

impl Endpoint for Strict {
    type Request = StrictForm;
    type Response = (Option<String>, Option<String>);

    fn configure(c: &mut Config<Self>) {
        c.post("/strict").allow_anonymous();
    }

    async fn handle(&self, r: StrictForm) -> Result<Self::Response> {
        let file = r.image.as_ref().and_then(|f| f.file_name());
        Ok((file.map(str::to_owned), r.note))
    }
}

async fn strict() -> TestApp {
    TestApp::new(base().endpoint::<Strict>()).await
}

fn disposition(parameters: &[u8]) -> Vec<u8> {
    let start = format!("--{BOUNDARY}\r\nContent-Disposition: form-data; ");
    [start.as_bytes(), parameters, b"\r\n\r\nx\r\n"].concat()
}

#[tokio::test]
async fn a_file_is_taken_under_an_alias_and_an_unknown_one_is_refused() {
    let app = strict().await;
    for name in ["image", "photo"] {
        let res = post_parts(&app, "/strict", &[file_part(name, "a.png", b"x")]).await;
        assert_eq!(res.json(), json!(["a.png", null]), "{name}");
    }
    let both = [file_part("image", "a", b"x"), file_part("photo", "b", b"x")];
    let res = post_parts(&app, "/strict", &both).await;
    assert_status(&res, 400);
    assert_eq!(
        errors(&res.problem()),
        [("image", "must be given only once")]
    );

    for part in [file_part("ghost", "a", b"x"), text_part("ghost", "x")] {
        let res = post_parts(&app, "/strict", &[part]).await;
        assert_status(&res, 400);
        assert_eq!(errors(&res.problem()), [("ghost", "is not expected")]);
    }
    // Another source fills it, so it is ignored as a text value under it is.
    for part in [file_part("source", "a", b"x"), text_part("source", "x")] {
        let res = post_parts(&app, "/strict", &[part]).await;
        assert_status(&res, 200);
    }
}

#[tokio::test]
async fn of_two_content_dispositions_of_a_part_the_last_is_used() {
    let app = strict().await;
    let part = disposition(
        b"name=\"ghost\"\r\nContent-Disposition: form-data; name=\"image\"; filename=\"b\"",
    );
    let res = post_parts(&app, "/strict", &[part]).await;
    assert_status(&res, 200);
    assert_eq!(res.json(), json!(["b", null]));
}

#[tokio::test]
async fn a_part_is_named_by_its_parameters_and_not_by_what_they_quote() {
    let app = strict().await;
    let sent: [(&[u8], &str); 6] = [
        (
            br#"filename="x; name=note; y"; name="image""#,
            "x; name=note; y",
        ),
        (
            br#"name="image"; filename="say \"hi\".txt""#,
            "say \"hi\".txt",
        ),
        (br#"name=image; filename=plain.txt"#, "plain.txt"),
        (b"name=\"image\"; filename=\"a\xff.txt\"", "a\u{fffd}.txt"),
        (
            br#"name="image"; filename*=UTF-8''%e2%82%ac.txt"#,
            "\u{20ac}.txt",
        ),
        (br#"NAME="image"; FileName="up.txt""#, "up.txt"),
    ];
    for (parameters, file_name) in sent {
        let res = post_parts(&app, "/strict", &[disposition(parameters)]).await;
        assert_status(&res, 200);
        assert_eq!(res.json(), json!([file_name, null]));
    }

    // A file never becomes a text value.
    for parameters in [
        &br#"name="note"; filename*=UTF-8''a.txt"#[..],
        b"name=\"note\"; filename=\"\xff\"",
    ] {
        let res = post_parts(&app, "/strict", &[disposition(parameters)]).await;
        assert_status(&res, 400);
        assert_eq!(errors(&res.problem()), [("note", "must not be a file")]);
    }

    for parameters in [
        &br#"name="image"; filename="open"#[..],
        br#"name="image"; name="note""#,
        br#"name="image"; filename="a"; filename="b""#,
        br#"name="image" junk; filename="a""#,
    ] {
        let res = post_parts(&app, "/strict", &[disposition(parameters)]).await;
        assert_detail(
            &res,
            400,
            "a part of the form has an invalid Content-Disposition",
        );
    }
}
