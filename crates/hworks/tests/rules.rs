#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::marker::PhantomData;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use hworks::axum::body::{Body, to_bytes};
use hworks::axum::extract::{Query, Request};
use hworks::axum::routing::{get, post};
use hworks::axum::{Form, Json, Router};
use hworks::http::Method;
use hworks::prelude::*;
use hworks::serde_json::{Value, json};
use hworks::{Problem, TestResponse};
use serde::{Deserialize, Deserializer};
use tower::ServiceExt;

const BOUNDARY: &str = "X-TEST";

fn base() -> App {
    App::new()
        .without_discovery()
        .jwt(Jwt::hs256("test-secret-test-secret-test-secret"))
}

macro_rules! endpoint {
    ($name:ident, $request:ty, $method:ident $path:literal $(, |$r:ident| $body:expr)?) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = String;

            fn configure(c: &mut Config<Self>) {
                c.$method($path).allow_anonymous();
            }

            #[allow(unused_variables)]
            async fn handle(&self, request: $request) -> Result<String> {
                $(let $r = request; return Ok($body);)?
                #[allow(unreachable_code)]
                Ok(String::new())
            }
        }
    };
}

#[track_caller]
fn problems<E: Endpoint>(expected: &[&str]) {
    let app = base().endpoint::<E>().assemble();
    assert_eq!(app.problems(), expected);
}

fn errors(problem: &Problem) -> Vec<(&str, &str)> {
    problem
        .errors
        .iter()
        .flat_map(|(field, messages)| messages.iter().map(|m| (field.as_str(), m.as_str())))
        .collect()
}

#[track_caller]
fn refused(response: &TestResponse<Value>, expected: &[(&str, &str)]) {
    assert_eq!(response.status(), 400, "{}", response.text());
    assert_eq!(errors(&response.problem()), expected, "{}", response.text());
}

// A flattened enum.

#[dto]
pub enum Kind {
    Card { number: u32 },
    Cash { amount: u32 },
}

#[dto]
#[serde(tag = "type")]
pub enum Tagged {
    Card { number: u32 },
    Cash { amount: u32 },
}

#[request]
pub struct Buy {
    pub id: Option<u32>,
    #[serde(flatten)]
    pub kind: Kind,
}

#[request]
pub struct BuyTagged {
    #[serde(flatten)]
    pub kind: Tagged,
}

#[request]
pub struct BuyQueried {
    #[query]
    #[serde(flatten)]
    pub kind: Kind,
}

#[request(form)]
pub struct BuyForm {
    #[serde(flatten)]
    pub kind: Tagged,
}

#[request(form)]
pub struct BuyFormQueried {
    #[query]
    #[serde(flatten)]
    pub kind: Kind,
}

#[dto]
pub struct Basket {
    #[serde(flatten)]
    pub kind: Kind,
}

#[request]
pub struct BuyNested {
    #[serde(flatten)]
    pub basket: Basket,
}

endpoint!(GetBuy, Buy, get "/x");
endpoint!(DeleteBuy, Buy, delete "/x");
endpoint!(PostBuyQueried, BuyQueried, post "/x");
endpoint!(PostBuyForm, BuyForm, post "/x");
endpoint!(PostBuyFormQueried, BuyFormQueried, post "/x");
endpoint!(GetBuyNested, BuyNested, get "/x");
endpoint!(PostBuy, Buy, post "/buy", |r| match r.kind {
    Kind::Card { number } => format!("card {number} {:?}", r.id),
    Kind::Cash { amount } => format!("cash {amount} {:?}", r.id),
});
endpoint!(PostBuyTagged, BuyTagged, post "/tagged", |r| match r.kind {
    Tagged::Card { number } => format!("card {number}"),
    Tagged::Cash { amount } => format!("cash {amount}"),
});

#[test]
fn a_flattened_enum_cannot_be_read_from_text() {
    let problem = |endpoint: &str, request: &str, field: &str, place: &str| {
        format!(
            "`{endpoint}`: the field `{field}` of `{request}` is a flattened enum, which cannot \
             be read from {place}: use ordinary fields, or send the request as JSON"
        )
    };
    let query = "the query string";
    problems::<GetBuy>(&[&problem("GetBuy", "Buy", "kind", query)]);
    problems::<DeleteBuy>(&[&problem("DeleteBuy", "Buy", "kind", query)]);
    problems::<PostBuyQueried>(&[&problem("PostBuyQueried", "BuyQueried", "kind", query)]);
    problems::<PostBuyForm>(&[&problem("PostBuyForm", "BuyForm", "kind", "a form")]);
    problems::<PostBuyFormQueried>(&[&problem(
        "PostBuyFormQueried",
        "BuyFormQueried",
        "kind",
        query,
    )]);
    problems::<GetBuyNested>(&[&problem("GetBuyNested", "BuyNested", "kind", query)]);
}

#[tokio::test]
async fn a_flattened_enum_is_read_from_a_json_body() {
    let app = base().endpoint::<PostBuy>().endpoint::<PostBuyTagged>();
    let app = TestApp::new(app).await;
    for (path, body, answer) in [
        (
            "/buy",
            json!({"Card": {"number": 4}, "id": 1}),
            "card 4 Some(1)",
        ),
        (
            "/buy",
            json!({"other": 1, "Cash": {"amount": 2}}),
            "cash 2 None",
        ),
        ("/tagged", json!({"type": "Cash", "amount": 3}), "cash 3"),
    ] {
        let response = app.request(Method::POST, path).json(&body).send().await;
        assert_eq!(response.json(), json!(answer), "{}", response.text());
    }
}

// A flattened map, or value.

#[request]
pub struct Filtered {
    #[serde(flatten)]
    pub filters: HashMap<String, String>,
}

#[request]
pub struct Anything {
    #[serde(flatten)]
    pub more: Value,
}

#[request]
pub struct FilteredQueried {
    #[query]
    #[serde(flatten)]
    pub filters: HashMap<String, String>,
}

#[request]
pub struct AnythingQueried {
    #[query]
    #[serde(flatten)]
    pub more: Value,
}

#[request(form)]
pub struct FilteredForm {
    #[query]
    #[serde(flatten)]
    pub filters: HashMap<String, String>,
}

#[dto]
pub struct Filters {
    #[serde(flatten)]
    pub filters: HashMap<String, String>,
}

#[request]
pub struct FilteredNested {
    #[serde(flatten)]
    pub basket: Filters,
}

endpoint!(GetFiltered, Filtered, get "/x");
endpoint!(DeleteFiltered, Filtered, delete "/x");
endpoint!(GetAnything, Anything, get "/x");
endpoint!(PostFilteredQueried, FilteredQueried, post "/x");
endpoint!(PostAnythingQueried, AnythingQueried, post "/x");
endpoint!(PostFilteredForm, FilteredForm, post "/x");
endpoint!(GetFilteredNested, FilteredNested, get "/x");
endpoint!(PostFiltered, Filtered, post "/filtered", |r| format!("{:?}", r.filters.get("a")));
endpoint!(PostAnything, Anything, post "/anything", |r| r.more.to_string());

#[test]
fn a_flattened_map_is_not_read_from_the_query_string() {
    let problem = |endpoint: &str, request: &str, field: &str| {
        format!(
            "`{endpoint}`: the field `{field}` of `{request}` is a flattened map, which cannot be \
             read from the query string: use ordinary fields, or send the request as JSON"
        )
    };
    problems::<GetFiltered>(&[&problem("GetFiltered", "Filtered", "filters")]);
    problems::<DeleteFiltered>(&[&problem("DeleteFiltered", "Filtered", "filters")]);
    problems::<GetAnything>(&[&problem("GetAnything", "Anything", "more")]);
    problems::<PostFilteredQueried>(&[&problem(
        "PostFilteredQueried",
        "FilteredQueried",
        "filters",
    )]);
    problems::<PostAnythingQueried>(&[&problem("PostAnythingQueried", "AnythingQueried", "more")]);
    problems::<PostFilteredForm>(&[&problem("PostFilteredForm", "FilteredForm", "filters")]);
    problems::<GetFilteredNested>(&[&problem("GetFilteredNested", "FilteredNested", "filters")]);
}

#[tokio::test]
async fn a_flattened_map_or_value_is_read_from_a_json_body() {
    let app = base().endpoint::<PostFiltered>().endpoint::<PostAnything>();
    let app = TestApp::new(app).await;
    for (path, answer) in [("/filtered", "Some(\"b\")"), ("/anything", "{\"a\":\"b\"}")] {
        let response = app
            .request(Method::POST, path)
            .json(&json!({"a": "b"}))
            .send()
            .await;
        assert_eq!(response.json(), json!(answer), "{}", response.text());
    }
}

// What cannot be flattened, and what a field must not hold.

#[derive(serde::Deserialize, serde::Serialize, hworks::schemars::JsonSchema)]
pub struct Plain {
    pub a: u32,
}

impl hworks::Validate for Plain {}

#[dto]
pub struct Wraps {
    #[serde(flatten)]
    pub plain: Plain,
}

#[request]
pub struct FlattensOpaque {
    #[serde(flatten)]
    pub wraps: Wraps,
}

endpoint!(PostOpaque, FlattensOpaque, post "/x");

#[test]
fn what_binding_cannot_follow_is_not_flattened() {
    problems::<PostOpaque>(&[
        "`PostOpaque`: the field `plain` of `FlattensOpaque` cannot be flattened, because its \
         type is not a map or a #[request] or #[dto] type: flatten a map, or a type made with \
         #[dto] or #[request]",
    ]);
}

#[request]
pub struct Signed {
    #[claim("sub")]
    pub user_id: Option<String>,
}

#[dto]
pub struct Wrapper {
    pub signed: Signed,
}

macro_rules! holds {
    ($(($request:ident, $endpoint:ident, $type:ty)),*) => {$(
        #[request]
        pub struct $request {
            pub held: $type,
        }
        endpoint!($endpoint, $request, post "/x");
    )*};
}

holds!(
    (Direct, PostDirect, Signed),
    (Maybe, PostMaybe, Option<Signed>),
    (Many, PostMany, Vec<Signed>),
    (Keyed, PostKeyed, HashMap<String, Signed>),
    (Wrapped, PostWrapped, Wrapper)
);

#[request]
pub struct MapOfSigned {
    #[serde(flatten)]
    pub held: HashMap<String, Signed>,
}

endpoint!(PostMapOfSigned, MapOfSigned, post "/x");

#[test]
fn a_type_with_marked_fields_is_not_a_value_inside_another() {
    let problem = |endpoint: &str, request: &str| {
        format!(
            "`{endpoint}`: the field `held` of `{request}` holds a type with #[header], #[claim] \
             or #[query] fields, which only the request itself can fill: flatten that type into \
             the request, or move those fields into it"
        )
    };
    problems::<PostDirect>(&[&problem("PostDirect", "Direct")]);
    problems::<PostMaybe>(&[&problem("PostMaybe", "Maybe")]);
    problems::<PostMany>(&[&problem("PostMany", "Many")]);
    problems::<PostKeyed>(&[&problem("PostKeyed", "Keyed")]);
    problems::<PostWrapped>(&[&problem("PostWrapped", "Wrapped")]);
    problems::<PostMapOfSigned>(&[&problem("PostMapOfSigned", "MapOfSigned")]);
}

#[dto]
pub struct MaybeFile {
    pub file: Option<UploadedFile>,
}

#[dto]
pub struct BoxedFile {
    pub file: Option<Box<UploadedFile>>,
}

macro_rules! holds_file {
    ($(($request:ident, $endpoint:ident, $form:meta, $method:ident, $type:ty)),*) => {$(
        #[$form]
        pub struct $request {
            pub doc: $type,
        }
        endpoint!($endpoint, $request, $method "/x");
    )*};
}

holds_file!(
    (JsonMaybe, PostJsonMaybe, request, post, MaybeFile),
    (JsonBoxed, PostJsonBoxed, request, post, BoxedFile),
    (FormMaybe, PostFormMaybe, request(form), post, MaybeFile),
    (
        FormBoxed,
        PostFormBoxed,
        request(form),
        post,
        Option<BoxedFile>
    ),
    (GetMaybe, GetMaybeFile, request, get, MaybeFile)
);

#[request]
pub struct FlatMaybe {
    #[serde(flatten)]
    pub doc: HashMap<String, MaybeFile>,
}

endpoint!(PostFlatMaybe, FlatMaybe, post "/x");

#[test]
fn an_optional_file_inside_another_type_is_refused() {
    fn found<E: Endpoint>() -> bool {
        let app = base().endpoint::<E>().assemble();
        app.problems()
            .iter()
            .any(|p| p.contains("holds a file or a raw body inside another type"))
    }
    assert!(found::<PostJsonMaybe>());
    assert!(found::<PostJsonBoxed>());
    assert!(found::<PostFormMaybe>());
    assert!(found::<PostFormBoxed>());
    assert!(found::<GetMaybeFile>());
    assert!(found::<PostFlatMaybe>());
}

// An upload stream beside what does not read the body.

#[dto]
pub struct Page {
    pub page: Option<u32>,
}

#[request]
pub struct Route {
    pub id: u32,
}

#[request(form)]
pub struct StreamAndQuery {
    pub upload: UploadStream,
    #[query]
    #[serde(flatten)]
    pub page: Page,
}

#[request(form)]
pub struct StreamAndRoute {
    pub upload: UploadStream,
    #[serde(flatten)]
    pub route: Route,
}

async fn count(mut upload: UploadStream) -> Result<usize> {
    let mut parts = 0;
    while upload.next_part().await?.is_some() {
        parts += 1;
    }
    Ok(parts)
}

#[endpoint]
pub struct PostStreamAndQuery;

impl Endpoint for PostStreamAndQuery {
    type Request = StreamAndQuery;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/query").allow_anonymous();
    }

    async fn handle(&self, r: StreamAndQuery) -> Result<String> {
        let page = r.page.page;
        Ok(format!("{} {page:?}", count(r.upload).await?))
    }
}

#[endpoint]
pub struct PostStreamAndRoute;

impl Endpoint for PostStreamAndRoute {
    type Request = StreamAndRoute;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/route/{id}").allow_anonymous();
    }

    async fn handle(&self, r: StreamAndRoute) -> Result<String> {
        let id = r.route.id;
        Ok(format!("{} {id}", count(r.upload).await?))
    }
}

fn one_part() -> String {
    format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"f\"; filename=\"a\"\r\n\r\n\
         x\r\n--{BOUNDARY}--\r\n"
    )
}

fn multipart_type() -> String {
    format!("multipart/form-data; boundary={BOUNDARY}")
}

#[tokio::test]
async fn an_upload_stream_goes_with_what_leaves_the_body_alone() {
    let app = base()
        .endpoint::<PostStreamAndQuery>()
        .endpoint::<PostStreamAndRoute>();
    let app = TestApp::new(app).await;
    for (path, answer) in [("/query?page=2", "1 Some(2)"), ("/route/5", "1 5")] {
        let response = app
            .request(Method::POST, path)
            .header("content-type", multipart_type())
            .body(one_part())
            .send()
            .await;
        assert_eq!(response.json(), json!(answer), "{}", response.text());
    }
}

// The body is left alone until the caller is known.

#[request]
pub struct Text {
    pub text: String,
}

#[endpoint]
pub struct Private;

impl Endpoint for Private {
    type Request = Text;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/private");
    }

    async fn handle(&self, r: Text) -> Result<String> {
        Ok(r.text)
    }
}

#[tokio::test]
async fn the_body_is_not_read_before_sign_in() {
    let app = TestApp::new(base().endpoint::<Private>()).await;
    let read = Arc::new(AtomicBool::new(false));
    let polled = read.clone();
    let body = futures_util::stream::poll_fn(move |_| {
        polled.store(true, Ordering::SeqCst);
        std::task::Poll::Ready(None::<std::result::Result<String, std::io::Error>>)
    });
    let request = Request::post("/private")
        .header("content-type", "application/json")
        .body(Body::from_stream(body))
        .unwrap();
    let response = app.router().oneshot(request).await.unwrap();
    assert_eq!(response.status(), 401);
    assert!(!read.load(Ordering::SeqCst), "the body was read");
}

#[request]
pub struct Me {
    #[claim("sub")]
    #[serde(alias = "me")]
    pub user: Option<String>,
}

#[request(form)]
pub struct MeForm {
    #[claim("sub")]
    #[serde(alias = "me")]
    pub user: Option<String>,
    pub text: Option<String>,
}

endpoint!(PostMe, Me, post "/me", |r| format!("{:?}", r.user));
endpoint!(PostMeForm, MeForm, post "/me-form", |r| format!("{:?}", r.user));

#[tokio::test]
async fn an_alias_of_a_claim_is_no_way_in() {
    let app = base().endpoint::<PostMe>().endpoint::<PostMeForm>();
    let app = TestApp::new(app).await;
    let user = app.as_user(Principal::new("u1"));
    for (app, answer) in [(&app, "None"), (&user, "Some(\"u1\")")] {
        let json = app
            .request(Method::POST, "/me")
            .json(&json!({"me": "forged", "user": "forged"}))
            .send()
            .await;
        let form = app
            .request(Method::POST, "/me-form")
            .header("content-type", "application/x-www-form-urlencoded")
            .body("me=forged&user=forged")
            .send()
            .await;
        for response in [json, form] {
            assert_eq!(response.json(), json!(answer), "{}", response.text());
        }
    }
}

// Headers that hold lists.

#[request]
pub struct Tags {
    #[header("x-tag")]
    pub tags: Vec<String>,
}

endpoint!(GetTags, Tags, get "/tags", |r| format!("{:?}", r.tags));

#[tokio::test]
async fn a_comma_in_a_quoted_string_is_part_of_the_item() {
    let app = TestApp::new(base().endpoint::<GetTags>()).await;
    let response = app
        .request(Method::GET, "/tags")
        .header("x-tag", r#""a,b",c, "d \"e\", f" , g"h,i""#)
        .send()
        .await;
    let expected = ["a,b", "c", "d \"e\", f", "g\"h,i\""];
    assert_eq!(response.json(), json!(format!("{expected:?}")));

    // An unclosed quote would take what a proxy appends into the item before it.
    for line in [r#""x, 10.0.0.1"#, r#"a, b", c"#, r#""a\""#] {
        let response = app
            .request(Method::GET, "/tags")
            .header("x-tag", line)
            .header("x-tag", "10.0.0.2")
            .send()
            .await;
        refused(&response, &[("x-tag", "has an unclosed quote")]);
    }

    let tags: Vec<String> = ["Doe, Jane", "say \"hi\"", " padded ", "", "back\\slash,"]
        .map(str::to_owned)
        .into();
    let response = app.call::<GetTags>(Tags { tags: tags.clone() }).await;
    assert_eq!(response.json(), json!(format!("{tags:?}")));
}

// Files.

#[request(form)]
pub struct Upload {
    pub file: UploadedFile,
    pub note: Option<String>,
}

endpoint!(PostUpload, Upload, post "/upload", |r| format!(
    "{:?} {:?}",
    r.file.file_name(),
    r.file.content_type()
));

#[tokio::test]
async fn a_typed_call_keeps_the_quotes_of_a_content_type() {
    let app = TestApp::new(base().endpoint::<PostUpload>()).await;
    let content_type = "text/plain; charset=\"utf-8\"";
    let file = UploadedFile::new("a.txt", content_type, "x");
    let response = app.call::<PostUpload>(Upload { file, note: None }).await;
    let expected = format!("{:?} {:?}", Some("a.txt"), Some(content_type));
    assert_eq!(response.json(), json!(expected), "{}", response.text());
}

#[test]
fn a_file_name_is_safe_to_use_on_any_system() {
    let name = |sent: &str| {
        let file = UploadedFile::new(sent, "text/plain", "x");
        file.file_name().map(str::to_owned)
    };
    for (sent, kept) in [
        ("notes.txt:hidden", "notes.txt"),
        ("report:1", "report"),
        ("a/bb:c", "bb"),
        ("CON", "_CON"),
        ("nul.txt", "_nul.txt"),
        ("Com1.tar.gz", "_Com1.tar.gz"),
        ("LPT9 .log", "_LPT9 .log"),
        ("com¹", "_com¹"),
        ("conin$", "_conin$"),
        ("aux:stream", "_aux"),
        ("console.log", "console.log"),
        ("com10", "com10"),
        ("lpt.txt", "lpt.txt"),
    ] {
        assert_eq!(name(sent).as_deref(), Some(kept), "{sent}");
    }
    assert_eq!(name(":stream"), None);
}

#[tokio::test]
async fn text_that_is_not_utf_8_is_refused_in_both_encodings() {
    let app = TestApp::new(base().endpoint::<PostUpload>().endpoint::<PostNote>()).await;
    let response = app
        .request(Method::POST, "/note")
        .header("content-type", "application/x-www-form-urlencoded")
        .body("text=%ff")
        .send()
        .await;
    refused(&response, &[("text", "must be text")]);
    let response = app
        .request(Method::POST, "/note")
        .header("content-type", "application/x-www-form-urlencoded")
        .body("%ff=1&text=a")
        .send()
        .await;
    assert_eq!(response.status(), 400, "{}", response.text());
    let mut body = format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"text\"\r\n\r\n")
        .into_bytes();
    body.push(0xff);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    let response = app
        .request(Method::POST, "/note")
        .header("content-type", multipart_type())
        .body(body)
        .send()
        .await;
    refused(&response, &[("text", "must be text")]);
}

#[request(form)]
pub struct Note {
    pub text: String,
}

endpoint!(PostNote, Note, post "/note", |r| r.text);

// The keys of errors.

#[dto]
pub struct Card {
    pub number: u32,
}

#[dto]
pub enum Payment {
    ByCard(Card),
    Split(Vec<u32>),
    Named { card: Card },
    Free,
}

#[dto]
#[serde(deny_unknown_fields)]
pub struct Closed {
    pub x: Option<u32>,
}

#[request]
pub struct Paid {
    pub ext: Option<Vec<Payment>>,
    pub closed: Option<Closed>,
}

#[request]
#[serde(deny_unknown_fields)]
pub struct Strict {
    pub x: Option<u32>,
}

endpoint!(PostPaid, Paid, post "/paid");
endpoint!(PostStrict, Strict, post "/strict");
endpoint!(GetStrict, Strict, get "/strict");

#[tokio::test]
async fn an_error_key_is_the_path_in_the_body() {
    let app = base()
        .endpoint::<PostPaid>()
        .endpoint::<PostStrict>()
        .endpoint::<GetStrict>();
    let app = TestApp::new(app).await;
    let post =
        async |path: &str, body: Value| app.request(Method::POST, path).json(&body).send().await;
    for (body, key, message) in [
        (
            json!({"ext": [{"ByCard": {"number": "a"}}]}),
            "ext[0].ByCard.number",
            "must be a whole number",
        ),
        (
            json!({"ext": [{"Split": [1, true]}]}),
            "ext[0].Split[1]",
            "must be a whole number",
        ),
        (
            json!({"ext": [{"Named": {}}]}),
            "ext[0].Named.card",
            "is required",
        ),
        (
            json!({"ext": [{"Named": {"card": {"number": -1}}}]}),
            "ext[0].Named.card.number",
            "is out of range",
        ),
        (json!({"ext": [{"Free": 1}]}), "ext[0].Free", "is invalid"),
        (json!({"closed": {"y": 1}}), "closed.y", "is not expected"),
    ] {
        refused(&post("/paid", body).await, &[(key, message)]);
    }
    let response = post("/strict", json!({"y": 1})).await;
    refused(&response, &[("y", "is not expected")]);
    let response = app.request(Method::GET, "/strict?y=1").send().await;
    refused(&response, &[("y", "is not expected")]);
    let response = post("/strict", json!({"x": 1})).await;
    assert_eq!(response.status(), 200, "{}", response.text());
}

#[tokio::test]
async fn a_body_that_is_not_an_object_or_not_json_is_refused() {
    let app = TestApp::new(base().endpoint::<PostStrict>()).await;
    for (body, detail) in [
        ("[1]", "the request body must be a JSON object"),
        ("\"x\"", "the request body must be a JSON object"),
        ("{\"x\":1} {}", "the request body is not valid JSON"),
        ("{\"x\":", "the request body is not valid JSON"),
        ("nope", "the request body is not valid JSON"),
    ] {
        let response = app
            .request(Method::POST, "/strict")
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await;
        assert_eq!(response.status(), 400, "{body}");
        assert_eq!(response.problem().detail.as_deref(), Some(detail), "{body}");
    }
    let response = app
        .request(Method::POST, "/strict")
        .header("content-type", "application/json")
        .body("{\"x\":1,\"x\":2}")
        .send()
        .await;
    refused(&response, &[("x", "must be given only once")]);
}

// What the typed values of a request may cost.

macro_rules! wide {
    ($($field:ident)*) => {
        #[dto]
        pub struct Wide {
            $(pub $field: Option<String>,)*
        }
    };
}

wide!(a0 a1 a2 a3 a4 a5 a6 a7 a8 a9 b0 b1 b2 b3 b4 b5);

#[dto]
pub enum Listed {
    Many(Vec<Wide>),
    One(Box<Wide>),
}

fn own<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Vec<Wide>, D::Error> {
    Vec::deserialize(deserializer)
}

#[request]
pub struct Costly {
    pub list: Option<Vec<Wide>>,
    pub boxed: Option<Vec<Box<Wide>>>,
    pub map: Option<HashMap<String, Wide>>,
    pub listed: Option<Listed>,
    #[serde(default, deserialize_with = "own")]
    pub own: Vec<Wide>,
    pub values: Option<Value>,
}

#[request]
pub struct Spread {
    #[serde(flatten)]
    pub map: HashMap<String, Wide>,
}

#[request(form)]
pub struct Formed {
    pub items: Vec<Wide>,
}

#[request]
pub struct Queried {
    #[serde(rename = "t")]
    pub tags: Vec<String>,
}

macro_rules! limited {
    ($name:ident, $request:ty, $method:ident $path:literal, $limit:expr) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = NoContent;

            fn configure(c: &mut Config<Self>) {
                c.$method($path).allow_anonymous();
                c.max_body($limit);
            }

            async fn handle(&self, _: $request) -> Result<NoContent> {
                Ok(NoContent)
            }
        }
    };
}

limited!(PostCostly, Costly, post "/costly", 32 * 1024);
limited!(PostSpread, Spread, post "/spread", 32 * 1024);
limited!(PostFormed, Formed, post "/formed", 32 * 1024);
limited!(GetQueried, Queried, get "/queried", 100);
limited!(PostTiny, Costly, post "/tiny", 256);
limited!(PostAmple, Costly, post "/ample", 2 * 1024 * 1024);

const TOO_MUCH: &str = "the body expands to too much memory";

#[track_caller]
fn too_much(response: &TestResponse<Value>, expected: bool) {
    let status = if expected { 413 } else { 204 };
    assert_eq!(response.status(), status, "{}", response.text());
    if expected {
        assert_eq!(response.problem().detail.as_deref(), Some(TOO_MUCH));
    }
}

fn repeated(count: usize, item: &str) -> String {
    vec![item; count].join(",")
}

#[tokio::test]
async fn the_items_of_lists_and_the_entries_of_maps_have_a_budget() {
    let app = base()
        .endpoint::<PostCostly>()
        .endpoint::<PostSpread>()
        .endpoint::<PostFormed>()
        .endpoint::<GetQueried>()
        .endpoint::<PostTiny>();
    let app = TestApp::new(app).await;
    let post = async |path: &str, body: String| {
        app.request(Method::POST, path)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
    };
    // The budget is never less than 256 KiB, whatever the limit.
    let few = r#"{"map":{"a":{}}}"#.to_owned();
    too_much(&post("/tiny", few).await, false);
    // Room for 256 KiB: 300 of `Wide` fit however they are held, and 1000 do not.
    for (count, over) in [(300, false), (1000, true)] {
        let list = repeated(count, "{}");
        let entries = repeated(count, "\"\":{}");
        for body in [
            format!("{{\"list\":[{list}]}}"),
            format!("{{\"boxed\":[{list}]}}"),
            format!("{{\"map\":{{{entries}}}}}"),
            format!("{{\"listed\":{{\"Many\":[{list}]}}}}"),
            format!("{{\"own\":[{list}]}}"),
        ] {
            too_much(&post("/costly", body).await, over);
        }
        too_much(&post("/spread", format!("{{{entries}}}")).await, over);
    }
    // Untyped values cost what a value takes.
    let values = format!("{{\"values\":[{}]}}", repeated(10_000, "1"));
    too_much(&post("/costly", values).await, true);

    // A form field that holds JSON, and a list from the query string.
    for (count, over) in [(300, false), (1000, true)] {
        let response = app
            .request(Method::POST, "/formed")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(vec!["items={}"; count].join("&"))
            .send()
            .await;
        too_much(&response, over);
    }
    for (count, over) in [(8_000, false), (11_500, true)] {
        let path = format!("/queried?{}", vec!["t="; count].join("&"));
        too_much(&app.request(Method::GET, path).send().await, over);
    }
}

#[tokio::test]
async fn a_value_read_twice_is_paid_for_once() {
    let app = TestApp::new(base().endpoint::<PostAmple>()).await;
    // What serde_json refuses is read again to say where. Both readings together would not fit.
    let body = format!("{{\"list\":[{},{{\"a0\":1}}]}}", repeated(30_000, "{}"));
    let response = app
        .request(Method::POST, "/ample")
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await;
    refused(&response, &[("list[30000].a0", "must be text")]);
}

// Names are compared as they are published, after renames, in flattened types too.

#[dto]
pub struct Renamed {
    #[serde(rename = "other")]
    pub up: String,
}

#[request(form)]
pub struct StreamBesideRenamed {
    pub up: UploadStream,
    #[serde(flatten)]
    pub meta: Renamed,
}

#[dto]
pub struct ItemId {
    #[serde(rename = "itemId")]
    pub id: u32,
}

#[request]
pub struct ByItem {
    #[serde(flatten)]
    pub item: ItemId,
}

#[dto]
pub struct PlainId {
    pub id: u32,
}

#[request]
pub struct TwoIds {
    #[serde(rename = "other")]
    pub id: u32,
    #[serde(flatten)]
    pub item: PlainId,
}

endpoint!(GetTwoIds, TwoIds, get "/items/{id}");
endpoint!(PostStreamBesideRenamed, StreamBesideRenamed, post "/x");
endpoint!(GetById, ByItem, get "/items/{id}");
endpoint!(GetByItemId, ByItem, get "/items/{itemId}", |r| r.item.id.to_string());

#[test]
fn startup_checks_compare_published_names() {
    problems::<PostStreamBesideRenamed>(&[
        "`PostStreamBesideRenamed`: `StreamBesideRenamed` has the `UploadStream` field `up`, \
         which takes the whole body, and also reads `other` from the body: send other values in \
         the route, the query string (#[query]) or headers",
    ]);
    problems::<GetById>(&[
        "`GetById`: the route has `{id}`, but the field `id` of `ByItem` is published as \
         `itemId`: write `{itemId}` in the route",
    ]);
    problems::<GetTwoIds>(&[
        "`GetTwoIds`: `{id}` is the Rust name of one field of `TwoIds` and the published name of \
         another: rename one of them",
    ]);
}

#[tokio::test]
async fn a_route_parameter_is_matched_by_the_published_name() {
    let app = TestApp::new(base().endpoint::<GetByItemId>()).await;
    let response = app
        .request(Method::GET, "/items/7?itemId=8&id=9")
        .send()
        .await;
    assert_eq!(response.json(), json!("7"), "{}", response.text());
    let sent = ByItem {
        item: ItemId { id: 5 },
    };
    assert_eq!(app.call::<GetByItemId>(sent).await.json(), json!("5"));
}

// A flattened map takes only what no field is read from.

#[request]
pub struct Mixed {
    pub id: u32,
    #[query]
    pub page: Option<u32>,
    #[header("x-tenant")]
    pub tenant: Option<String>,
    #[claim("sub")]
    pub caller: Option<String>,
    #[serde(alias = "nick")]
    pub name: String,
    #[serde(flatten)]
    pub extras: BTreeMap<String, Value>,
}

#[request(form)]
pub struct MixedForm {
    pub id: u32,
    #[query]
    pub page: Option<u32>,
    #[header("x-tenant")]
    pub tenant: Option<String>,
    #[serde(alias = "nick")]
    pub name: String,
    #[serde(flatten)]
    pub extras: BTreeMap<String, String>,
}

#[request]
pub struct Named {
    #[serde(alias = "nick")]
    pub name: String,
}

endpoint!(PostMixed, Mixed, post "/mixed/{id}", |r| format!(
    "{} {:?} {:?} {:?} {} {:?}",
    r.id,
    r.page,
    r.tenant,
    r.caller,
    r.name,
    r.extras.keys().collect::<Vec<_>>()
));
endpoint!(PostMixedForm, MixedForm, post "/form/{id}", |r| format!(
    "{} {:?} {:?} {} {:?}",
    r.id,
    r.page,
    r.tenant,
    r.name,
    r.extras.keys().collect::<Vec<_>>()
));
endpoint!(GetNamed, Named, get "/named", |r| r.name);

#[tokio::test]
async fn what_another_source_fills_does_not_reach_a_flattened_map() {
    let app = base().endpoint::<PostMixed>().endpoint::<PostMixedForm>();
    let app = TestApp::new(app).await;
    let body = json!({
        "id": 9, "page": 9, "tenant": "body", "x-tenant": "body", "caller": "body",
        "sub": "body", "nick": "n", "more": 1,
    });
    let response = app
        .request(Method::POST, "/mixed/1")
        .json(&body)
        .send()
        .await;
    // The keys `x-tenant` and `sub` name no field: the header and the claim are read elsewhere.
    let answer = r#"1 None None None n ["more", "sub", "x-tenant"]"#;
    assert_eq!(response.json(), json!(answer), "{}", response.text());

    let response = app
        .request(Method::POST, "/form/1")
        .header("content-type", "application/x-www-form-urlencoded")
        .body("id=9&page=9&tenant=body&nick=n&more=1")
        .send()
        .await;
    let answer = r#"1 None None n ["more"]"#;
    assert_eq!(response.json(), json!(answer), "{}", response.text());
}

#[tokio::test]
async fn a_name_and_its_alias_together_are_refused_under_the_name() {
    let app = base()
        .endpoint::<PostMixed>()
        .endpoint::<PostMixedForm>()
        .endpoint::<GetNamed>();
    let app = TestApp::new(app).await;
    let twice = [("name", "must be given only once")];
    for body in [
        r#"{"name":"a","nick":"b"}"#,
        r#"{"nick":"a","name":"b"}"#,
        r#"{"nick":"a","nick":"b"}"#,
    ] {
        let response = app
            .request(Method::POST, "/mixed/1")
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await;
        refused(&response, &twice);
    }
    let response = app
        .request(Method::POST, "/form/1")
        .header("content-type", "application/x-www-form-urlencoded")
        .body("name=a&nick=b")
        .send()
        .await;
    refused(&response, &twice);
    let response = app
        .request(Method::GET, "/named?name=a&nick=b")
        .send()
        .await;
    refused(&response, &twice);
    let response = app.request(Method::GET, "/named?nick=b").send().await;
    assert_eq!(response.json(), json!("b"));
}

// What a client chooses is cut before an answer repeats it.

#[request]
pub struct Counts {
    #[serde(flatten)]
    pub counts: BTreeMap<String, u32>,
}

#[request]
#[serde(deny_unknown_fields)]
pub struct Only {
    pub note: Option<String>,
}

#[request(form)]
pub struct Noted {
    pub note: Option<String>,
}

endpoint!(PostCounts, Counts, post "/counts");
endpoint!(PostOnly, Only, post "/only");
endpoint!(GetOnly, Only, get "/only");
endpoint!(PostNoted, Noted, post "/noted");

#[tokio::test]
async fn an_answer_repeats_only_the_start_of_a_name_the_client_chose() {
    let app = base()
        .endpoint::<PostCounts>()
        .endpoint::<PostOnly>()
        .endpoint::<GetOnly>()
        .endpoint::<PostNoted>();
    let app = TestApp::new(app).await;
    let long = "k".repeat(1024 * 1024);
    let cut = format!("{}...", "k".repeat(64));

    let response = app
        .request(Method::POST, "/counts")
        .json(&json!({ long.clone(): "x" }))
        .send()
        .await;
    refused(&response, &[(&cut, "must be a whole number")]);
    let response = app
        .request(Method::POST, "/only")
        .json(&json!({ long.clone(): 1 }))
        .send()
        .await;
    refused(&response, &[(&cut, "is not expected")]);
    let response = app
        .request(Method::GET, format!("/only?{}=1", &long[..4096]))
        .send()
        .await;
    refused(&response, &[(&cut, "is not expected")]);

    // Form names are at most 256 bytes, and a value that is not text is reported under them.
    let name = &long[..200];
    let response = app
        .request(Method::POST, "/noted")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("{name}=%ff"))
        .send()
        .await;
    refused(&response, &[(&cut, "must be text")]);
    let part = format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n");
    let body = [
        part.as_bytes(),
        b"\xff\r\n",
        format!("--{BOUNDARY}--\r\n").as_bytes(),
    ]
    .concat();
    let response = app
        .request(Method::POST, "/noted")
        .header("content-type", multipart_type())
        .body(body)
        .send()
        .await;
    refused(&response, &[(&cut, "must be text")]);
    // Nothing that would be written six bytes long.
    let response = app
        .request(Method::POST, "/noted")
        .header("content-type", "application/x-www-form-urlencoded")
        .body("a%01b=%ff")
        .send()
        .await;
    refused(&response, &[("a?b", "must be text")]);
}

// Binding and validation say the same of the same place: the names a client knows, never an
// alias that was sent, the variant's name, and a map key as it is written.

#[dto]
pub struct Small {
    #[validate(range(max = 1))]
    #[serde(alias = "old_size")]
    pub size: u32,
}

#[dto]
pub enum Shape {
    Circle(Small),
    #[serde(rename = "Sq", alias = "Square")]
    Square(Small),
    Boxed {
        #[serde(rename = "Inner", alias = "old_inner")]
        inner: Small,
    },
}

#[dto]
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tint {
    #[serde(alias = "crimson")]
    Red,
    #[serde(rename(serialize = "SEA", deserialize = "sea"))]
    Sea,
}

#[request]
pub struct Drawing {
    pub shape: Option<Shape>,
    #[serde(alias = "old_small")]
    pub small: Option<Small>,
    #[serde(default)]
    pub list: Vec<Small>,
    pub tints: Option<BTreeMap<Tint, Small>>,
    pub numbered: Option<BTreeMap<u32, Small>>,
}

#[request]
pub struct FlatDrawing {
    #[serde(flatten)]
    pub shape: Shape,
}

endpoint!(PostDrawing, Drawing, post "/drawing");
endpoint!(PostFlatDrawing, FlatDrawing, post "/flat");

#[tokio::test]
async fn binding_and_validation_name_the_same_place_alike() {
    let app = base()
        .endpoint::<PostDrawing>()
        .endpoint::<PostFlatDrawing>();
    let app = TestApp::new(app).await;
    // The body around the number, and the key of the error either of them answers.
    let inside = |path: &str, key: &str| (path.to_owned(), key.to_owned());
    let cases = [
        // A field inside a variant.
        (r#"{"shape":{"Circle":{"size":@}}}"#, "shape.Circle.size"),
        (r#"{"shape":{"Sq":{"size":@}}}"#, "shape.Sq.size"),
        (r#"{"shape":{"Square":{"size":@}}}"#, "shape.Sq.size"),
        (
            r#"{"shape":{"Boxed":{"Inner":{"size":@}}}}"#,
            "shape.Boxed.Inner.size",
        ),
        // A field sent under an alias.
        (r#"{"small":{"old_size":@}}"#, "small.size"),
        (r#"{"old_small":{"size":@}}"#, "small.size"),
        (r#"{"list":[{"old_size":@}]}"#, "list[0].size"),
        (
            r#"{"shape":{"Boxed":{"old_inner":{"old_size":@}}}}"#,
            "shape.Boxed.Inner.size",
        ),
        // A map key.
        (r#"{"tints":{"Red":{"size":@}}}"#, "tints.Red.size"),
        (r#"{"tints":{"crimson":{"size":@}}}"#, "tints.Red.size"),
        (r#"{"tints":{"sea":{"size":@}}}"#, "tints.SEA.size"),
        (r#"{"numbered":{"7":{"size":@}}}"#, "numbered.7.size"),
    ]
    .map(|(body, key)| (inside("/drawing", key), body));
    // Sent under an alias to a flattened enum.
    let flat = [(inside("/flat", "Sq.size"), r#"{"Square":{"size":@}}"#)];
    for ((path, key), body) in cases.into_iter().chain(flat) {
        // Text is refused by binding, and 2 by the rule.
        for (value, message) in [
            ("\"x\"", "must be a whole number"),
            ("2", "must be at most 1"),
        ] {
            let response = app
                .request(Method::POST, &path)
                .header("content-type", "application/json")
                .body(body.replace('@', value))
                .send()
                .await;
            refused(&response, &[(&key, message)]);
        }
    }
}

// A schema lists the values of a map with keys other than text elsewhere than under
// `additionalProperties`.

#[request]
pub struct Numbered {
    #[serde(flatten)]
    pub by_number: HashMap<u32, String>,
}

#[request]
pub struct Tinted {
    #[serde(flatten)]
    pub by_tint: BTreeMap<Tint, u32>,
}

#[request(form)]
pub struct NumberedFiles {
    #[serde(flatten)]
    pub files: BTreeMap<u32, UploadedFile>,
}

#[request]
pub struct Session {
    #[claim("sid")]
    pub session: Option<String>,
}

#[request]
pub struct NumberedSessions {
    #[serde(flatten)]
    pub sessions: BTreeMap<u32, Session>,
}

#[request(form)]
pub struct NumberedSmalls {
    #[serde(flatten)]
    pub smalls: BTreeMap<u32, Small>,
}

// A newtype is the map it wraps.
#[dto]
pub struct Numbers(pub HashMap<u32, String>);

#[request]
pub struct WrappedNumbers {
    #[serde(flatten)]
    pub numbers: Numbers,
}

endpoint!(GetWrappedNumbers, WrappedNumbers, get "/x");
endpoint!(GetNumbered, Numbered, get "/x");
endpoint!(DeleteTinted, Tinted, delete "/x");
endpoint!(PostNumberedFiles, NumberedFiles, post "/x");
endpoint!(PostNumberedSessions, NumberedSessions, post "/x");
endpoint!(PostNumberedSmalls, NumberedSmalls, post "/smalls", |r| format!(
    "{:?}",
    r.smalls.iter().map(|(n, s)| (*n, s.size)).collect::<Vec<_>>()
));

#[test]
fn a_flattened_map_with_any_key_is_not_read_from_the_query_string() {
    let problem = |endpoint: &str, request: &str, field: &str| {
        format!(
            "`{endpoint}`: the field `{field}` of `{request}` is a flattened map, which cannot be \
             read from the query string: use ordinary fields, or send the request as JSON"
        )
    };
    problems::<GetNumbered>(&[&problem("GetNumbered", "Numbered", "by_number")]);
    problems::<DeleteTinted>(&[&problem("DeleteTinted", "Tinted", "by_tint")]);
    let (endpoint, request) = ("GetWrappedNumbers", "WrappedNumbers");
    problems::<GetWrappedNumbers>(&[&problem(endpoint, request, "numbers")]);
}

#[test]
fn what_a_map_with_any_key_holds_is_checked() {
    problems::<PostNumberedFiles>(&[
        "`PostNumberedFiles`: the field `files` of `NumberedFiles` holds a file or a raw \
         body inside another type: make it a field of the request itself, which for a file is a \
         #[request(form)]",
    ]);
    problems::<PostNumberedSessions>(&[
        "`PostNumberedSessions`: the field `sessions` of `NumberedSessions` holds a type with \
         #[header], #[claim] or #[query] fields, which only the request itself can fill: flatten \
         that type into the request, or move those fields into it",
    ]);
}

#[tokio::test]
async fn a_form_reads_the_values_of_a_map_with_number_keys() {
    let app = TestApp::new(base().endpoint::<PostNumberedSmalls>()).await;
    let response = app
        .request(Method::POST, "/smalls")
        .header("content-type", "application/x-www-form-urlencoded")
        .body("7=%7B%22size%22%3A1%7D")
        .send()
        .await;
    assert_eq!(response.json(), json!("[(7, 1)]"), "{}", response.text());
}

// Nothing but binding reads a type with marked fields: a client would fill them.

#[request]
pub struct Stamped {
    #[header("x-tenant")]
    pub tenant: Option<String>,
    #[claim("sub")]
    pub user: Option<String>,
    #[query]
    pub page: Option<u32>,
    pub note: Option<String>,
}

#[tokio::test]
async fn only_hworks_reads_a_type_with_marked_fields() {
    const BOUND: &str = "bound by hworks";
    for document in [r#"{"user":"forged","tenant":"forged","page":1}"#, "{}"] {
        let error = hworks::serde_json::from_str::<Stamped>(document);
        let error = error.err().expect("read from a document").to_string();
        assert!(error.contains(BOUND), "{error}");
    }

    let routes = Router::new()
        .route("/json", post(|_: Json<Stamped>| async { "read" }))
        .route("/form", post(|_: Form<Stamped>| async { "read" }))
        .route("/query", get(|_: Query<Stamped>| async { "read" }));
    let text = "user=forged&tenant=forged&page=1";
    for (method, path, content_type, body) in [
        (
            Method::POST,
            "/json".to_owned(),
            "application/json",
            r#"{"user":"forged","tenant":"forged","page":1}"#,
        ),
        (
            Method::POST,
            "/form".to_owned(),
            "application/x-www-form-urlencoded",
            text,
        ),
        (Method::GET, format!("/query?{text}"), "text/plain", ""),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(&path)
            .header("content-type", content_type)
            .body(Body::from(body))
            .unwrap();
        let response = routes.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(status.is_client_error(), "{path}: {status} {body}");
        assert!(body.contains(BOUND), "{path}: {body}");
    }
}

// The schema does not show what these read, so startup lets them be. Reading still refuses.

fn signed_user<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<String, D::Error> {
    Signed::deserialize(deserializer).map(|signed| signed.user_id.unwrap_or_default())
}

#[request]
pub struct ReadWith {
    #[serde(deserialize_with = "signed_user")]
    pub held: String,
}

#[dto]
pub struct Borrows {
    #[serde(deserialize_with = "signed_user")]
    pub held: String,
}

#[request]
pub struct NestedRead {
    pub inner: Borrows,
}

#[request]
pub struct FlattenedRead {
    #[serde(flatten)]
    pub inner: Borrows,
}

#[dto]
#[serde(untagged)]
pub enum Buffered {
    Signed {
        #[serde(deserialize_with = "signed_user")]
        held: String,
    },
    Other {
        other: u32,
    },
}

#[request]
pub struct VariantRead {
    pub choice: Buffered,
}

pub struct OwnReader(pub String);

impl<'de> Deserialize<'de> for OwnReader {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        signed_user(deserializer).map(Self)
    }
}

impl hworks::schemars::JsonSchema for OwnReader {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "OwnReader".into()
    }

    fn json_schema(generator: &mut hworks::schemars::SchemaGenerator) -> hworks::schemars::Schema {
        String::json_schema(generator)
    }
}

impl hworks::serde::Serialize for OwnReader {
    fn serialize<S: hworks::serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl hworks::Validate for OwnReader {}

#[request]
pub struct HandRead {
    pub held: OwnReader,
}

#[request]
pub struct Disguised {
    #[schemars(with = "String")]
    pub held: Signed,
}

endpoint!(PostDisguised, Disguised, post "/disguised", |r| r.held.user_id.unwrap_or_default());
endpoint!(PostReadWith, ReadWith, post "/with", |r| r.held);
endpoint!(PostNestedRead, NestedRead, post "/nested", |r| r.inner.held);
endpoint!(PostFlattenedRead, FlattenedRead, post "/flattened", |r| r.inner.held);
endpoint!(PostVariantRead, VariantRead, post "/variant", |r| match r.choice {
    Buffered::Signed { held } => held,
    Buffered::Other { .. } => String::new(),
});
endpoint!(PostHandRead, HandRead, post "/own", |r| r.held.0);

#[tokio::test]
async fn a_marked_type_read_from_inside_binding_is_not_filled() {
    let app = base()
        .endpoint::<PostDisguised>()
        .endpoint::<PostReadWith>()
        .endpoint::<PostNestedRead>()
        .endpoint::<PostFlattenedRead>()
        .endpoint::<PostVariantRead>()
        .endpoint::<PostHandRead>();
    let app = TestApp::new(app).await;
    let forged = r#"{"user_id":"forged"}"#;
    for (path, body) in [
        ("/disguised", format!(r#"{{"held":{forged}}}"#)),
        ("/with", format!(r#"{{"held":{forged}}}"#)),
        ("/nested", format!(r#"{{"inner":{{"held":{forged}}}}}"#)),
        ("/flattened", format!(r#"{{"held":{forged}}}"#)),
        ("/variant", format!(r#"{{"choice":{{"held":{forged}}}}}"#)),
        ("/own", format!(r#"{{"held":{forged}}}"#)),
    ] {
        let response = app
            .request(Method::POST, path)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await;
        assert_eq!(response.status(), 400, "{path}: {}", response.text());
        assert!(!response.text().contains("forged"), "{path}");
    }
}

// The second read accepts what serde_json accepts and nothing more.

#[request]
pub struct NumberKeys {
    pub small: Option<BTreeMap<u32, u32>>,
    pub signed: Option<BTreeMap<i64, u32>>,
    pub huge: Option<BTreeMap<i128, u32>>,
    pub flags: Option<BTreeMap<bool, u32>>,
    pub nothing: Option<()>,
}

#[request]
pub struct LooseNumbers {
    #[serde(flatten)]
    pub counts: BTreeMap<u32, u32>,
}

endpoint!(PostKeys, NumberKeys, post "/numbered");
endpoint!(PostLooseKeys, LooseNumbers, post "/loose");

#[tokio::test]
async fn a_key_is_a_number_exactly_when_serde_json_says_so() {
    let app = base().endpoint::<PostKeys>().endpoint::<PostLooseKeys>();
    let app = TestApp::new(app).await;
    let status = async |path: &str, body: String| {
        app.request(Method::POST, path)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .status()
            .as_u16()
    };
    let keys = [
        "0",
        "1",
        "+1",
        " 1",
        "1 ",
        "01",
        "007",
        "-0",
        "-1",
        "1e2",
        "1.0",
        "",
        r"\u0031",
        "4294967295",
        "4294967296",
        "170141183460469231731687303715884105727",
        "true",
        "false",
        "True",
        r"tr\u0075e",
    ];
    for key in keys {
        let object = format!(r#"{{"{key}":1}}"#);
        macro_rules! check {
            ($field:literal, $type:ty) => {
                let expected = hworks::serde_json::from_str::<BTreeMap<$type, u32>>(&object);
                let expected = if expected.is_ok() { 200 } else { 400 };
                let body = format!(r#"{{"{}":{object}}}"#, $field);
                assert_eq!(
                    status("/numbered", body).await,
                    expected,
                    "{} {key:?}",
                    $field
                );
            };
        }
        check!("small", u32);
        check!("signed", i64);
        check!("huge", i128);
        check!("flags", bool);
        let expected = hworks::serde_json::from_str::<BTreeMap<u32, u32>>(&object);
        let expected = if expected.is_ok() { 200 } else { 400 };
        assert_eq!(
            status("/loose", object.clone()).await,
            expected,
            "loose {key:?}"
        );
    }
    let both = r#"{"small":{"1":1,"+1":2}}"#.to_owned();
    assert_eq!(status("/numbered", both).await, 400);
    for (value, expected) in [("null", 200), ("5", 400), ("{}", 400), (r#""x""#, 400)] {
        let body = format!(r#"{{"nothing":{value}}}"#);
        assert_eq!(status("/numbered", body).await, expected, "{value}");
    }
}

// A type that can hold itself through an untagged enum or a flattened field.

#[dto]
#[serde(untagged)]
pub enum Freeform {
    Leaf(u32),
    List(Vec<Freeform>),
    Map(HashMap<String, Freeform>),
}

#[dto]
pub struct Spreading {
    #[serde(flatten)]
    pub more: HashMap<String, Spreading>,
}

// Two variants that hold the same: serde tries the one and then the other at every level.
#[dto]
#[serde(untagged)]
pub enum Fork {
    Left(Limb),
    Right(Box<Limb>),
}

#[dto]
pub struct Limb {
    pub next: Option<Box<Fork>>,
}

#[dto]
#[serde(tag = "kind")]
pub enum Figure {
    Group { items: Vec<Figure> },
    Dot,
}

#[dto]
#[serde(untagged)]
pub enum Drawn {
    Figure(Figure),
    Name(String),
}

#[dto]
#[serde(tag = "kind")]
pub enum PartlyTagged {
    Group {
        items: Vec<PartlyTagged>,
    },
    #[serde(untagged)]
    Other {
        number: u32,
    },
}

// Through a generic type.
#[dto]
pub struct Held<T> {
    pub label: T,
    pub more: Vec<Stack>,
}

#[dto]
#[serde(untagged)]
pub enum Stack {
    More(Held<String>),
    Leaf(u32),
}

// Through what a type is read `from`: a list, a wrapper, and a type with a parameter of its own.
#[dto]
#[serde(from = "Vec<Tale>")]
pub struct Retold(u32);

impl From<Vec<Tale>> for Retold {
    fn from(all: Vec<Tale>) -> Self {
        Self(all.len() as u32)
    }
}

#[dto]
#[serde(untagged)]
pub enum Tale {
    More(Retold),
    Leaf(u32),
}

#[dto]
#[serde(from = "Option<Box<Link>>")]
pub struct Linked(u32);

impl From<Option<Box<Link>>> for Linked {
    fn from(next: Option<Box<Link>>) -> Self {
        Self(next.is_some().into())
    }
}

#[dto]
#[serde(untagged)]
pub enum Link {
    More(Linked),
    Leaf(u32),
}

#[dto]
pub struct Sourced<T> {
    pub tag: T,
    pub more: Vec<Echo>,
}

// No field of this one holds its parameter.
#[dto]
#[serde(from = "Sourced<T>")]
pub struct Unsourced<T: serde::de::DeserializeOwned + hworks::schemars::JsonSchema> {
    pub tag: PhantomData<T>,
}

impl<T> From<Sourced<T>> for Unsourced<T>
where
    T: serde::de::DeserializeOwned + hworks::schemars::JsonSchema,
{
    fn from(_: Sourced<T>) -> Self {
        Self { tag: PhantomData }
    }
}

#[dto]
#[serde(untagged)]
pub enum Echo {
    More(Unsourced<u32>),
    Leaf(u32),
}

// Through another name for a boxed slice.
pub type Slices = Box<[Sliced]>;

#[dto]
#[serde(untagged)]
pub enum Sliced {
    More(Slices),
    Leaf(u32),
}

#[request]
pub struct HoldsCopies {
    pub freeform: Option<Freeform>,
    pub spreading: Option<Spreading>,
    pub fork: Option<Fork>,
    pub drawn: Option<Drawn>,
    pub partly: Option<PartlyTagged>,
    pub stack: Option<Stack>,
    pub tale: Option<Tale>,
    pub link: Option<Link>,
    pub echo: Option<Echo>,
    pub sliced: Option<Sliced>,
}

endpoint!(PostCopies, HoldsCopies, post "/copies");

#[tokio::test]
async fn a_type_serde_copies_at_every_level_starts_and_is_bounded_as_it_is_read() {
    problems::<PostCopies>(&[]);
    let app = TestApp::new(base().endpoint::<PostCopies>()).await;
    let post = async |body: String| {
        app.request(Method::POST, "/copies")
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
    };
    for body in [
        r#"{"freeform":{"a":[1,{"b":2}]}}"#,
        r#"{"spreading":{"a":{"b":{}}}}"#,
        r#"{"fork":{"next":{"next":null}}}"#,
        r#"{"drawn":{"kind":"Group","items":[{"kind":"Dot"}]}}"#,
        r#"{"partly":{"kind":"Group","items":[{"number":1}]}}"#,
        r#"{"stack":{"label":"x","more":[1,{"label":"y","more":[]}]}}"#,
        r#"{"tale":[1,[2]],"sliced":[1,[2,3]]}"#,
        r#"{"echo":{"tag":1,"more":[2,{"tag":3,"more":[]}]}}"#,
    ] {
        let res = post(body.to_owned()).await;
        assert_eq!(res.status(), 200, "{body}: {}", res.text());
    }
    // This one reads itself again without reading anything of the body: untagged enums go only so
    // deep inside each other, however long the body is.
    too_much(&post(r#"{"link":1}"#.to_owned()).await, true);
    let padded = format!(r#"{{"link":1{}}}"#, " ".repeat(1024 * 1024));
    too_much(&post(padded).await, true);
}

// A field that is an `Option` under another name, left out of a value that serde reads from its
// buffer, is `None`, as `serde_json` alone has it. A parameter needs no default for that.

pub type Perhaps = Option<u32>;

#[dto]
#[derive(Debug)]
#[serde(transparent)]
pub struct Clearly(Option<u32>);

#[dto]
#[derive(Debug)]
#[serde(from = "Option<u32>")]
pub struct Tallied(u32);

impl From<Option<u32>> for Tallied {
    fn from(count: Option<u32>) -> Self {
        Self(count.unwrap_or(7))
    }
}

macro_rules! sparse {
    ($name:ident, $($tagging:tt)*) => {
        #[dto]
        #[derive(Debug)]
        #[serde($($tagging)*)]
        pub enum $name<T> {
            Left {
                boxed: Box<Option<u32>>,
                clear: Clearly,
                tallied: Tallied,
                aliased: Perhaps,
                open: Option<T>,
            },
        }
    };
}

sparse!(SparseWithin, tag = "kind");
sparse!(SparseBeside, tag = "t", content = "c");
sparse!(SparseBare, untagged);

#[request]
pub struct LeftOut {
    pub within: SparseWithin<NonZeroU32>,
    pub beside: SparseBeside<NonZeroU32>,
    pub bare: SparseBare<NonZeroU32>,
}

endpoint!(PostLeftOut, LeftOut, post "/left-out", |r| {
    format!("{:?} {:?} {:?}", r.within, r.beside, r.bare)
});

#[tokio::test]
async fn an_option_by_another_name_may_be_left_out() {
    let app = TestApp::new(base().endpoint::<PostLeftOut>()).await;
    let body = r#"{"within":{"kind":"Left"},"beside":{"t":"Left","c":{}},"bare":{}}"#;
    let res = app
        .request(Method::POST, "/left-out")
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await;
    assert_eq!(res.status(), 200, "{}", res.text());
    let one = "Left { boxed: None, clear: Clearly(None), tallied: Tallied(7), aliased: None, \
               open: None }";
    assert_eq!(res.json(), json!([one; 3].join(" ")));
}

// What can hold itself without serde copying it.
#[dto]
pub struct Straight {
    pub more: Vec<Straight>,
}

#[dto]
#[serde(untagged)]
pub enum Choice {
    Straight(Straight),
    Again(Straight),
    Free(Value),
}

#[dto]
pub enum Outside {
    More(Vec<Outside>),
    Leaf,
}

#[dto]
#[serde(tag = "t", content = "c")]
pub enum Beside {
    More(Vec<Beside>),
    Leaf,
}

#[request]
pub struct HoldsItself {
    pub straight: Option<Straight>,
    pub choice: Option<Choice>,
    pub figure: Option<Figure>,
    pub outside: Option<Outside>,
    pub beside: Option<Beside>,
    #[serde(flatten)]
    pub rest: HashMap<String, Value>,
}

endpoint!(PostItself, HoldsItself, post "/itself");

#[test]
fn a_type_serde_moves_may_hold_itself() {
    problems::<PostItself>(&[]);
}

// Two types of one name, with the same fields and variants and other aliases.

macro_rules! namesakes {
    ($module:ident, $code:literal, $name:literal, $card:literal, $cash:literal) => {
        mod $module {
            use hworks::prelude::*;

            #[dto]
            pub struct Card<T> {
                #[serde(alias = $code)]
                pub code: T,
                #[serde(alias = $name)]
                pub name: u32,
            }

            #[dto]
            pub enum Payment {
                #[serde(alias = $card)]
                Card {
                    #[serde(alias = $code)]
                    number: u32,
                },
                #[serde(alias = $cash)]
                Cash { amount: u32 },
            }

            // Serde reads this one as a map.
            #[dto]
            pub struct Open {
                #[serde(alias = $code)]
                pub code: u32,
                #[serde(flatten)]
                pub rest: std::collections::HashMap<String, u32>,
            }
        }
    };
}

namesakes!(eastern, "a", "b", "c", "d");
namesakes!(western, "b", "a", "d", "c");

#[request]
pub struct Namesakes {
    pub east: Option<eastern::Card<u32>>,
    pub west: Option<western::Card<u32>>,
    pub paid: Option<eastern::Payment>,
    pub owed: Option<western::Payment>,
    pub open: Option<western::Open>,
    pub also: Option<eastern::Open>,
}

endpoint!(PostNamesakes, Namesakes, post "/namesakes");

#[tokio::test]
async fn types_of_one_name_each_answer_by_their_own_aliases() {
    let app = TestApp::new(base().endpoint::<PostNamesakes>()).await;
    let post = async |body: Value| {
        app.request(Method::POST, "/namesakes")
            .json(&body)
            .send()
            .await
    };
    let read = json!({
        "east": {"a": 1, "b": 2}, "west": {"b": 1, "a": 2},
        "paid": {"c": {"a": 1}}, "owed": {"d": {"b": 1}},
    });
    assert_eq!(post(read).await.status(), 200);

    for (body, key) in [
        (json!({"east": {"a": "x", "name": 2}}), "east.code"),
        (json!({"west": {"a": "x", "code": 2}}), "west.name"),
        (json!({"east": {"b": "x", "code": 2}}), "east.name"),
        (json!({"west": {"b": "x", "name": 2}}), "west.code"),
        (json!({"paid": {"c": {"a": "x"}}}), "paid.Card.number"),
        (json!({"owed": {"d": {"b": "x"}}}), "owed.Card.number"),
        (json!({"paid": {"d": {"amount": "x"}}}), "paid.Cash.amount"),
        (json!({"owed": {"c": {"amount": "x"}}}), "owed.Cash.amount"),
        (json!({"open": {"b": "x"}}), "open.code"),
        (json!({"also": {"a": "x"}}), "also.code"),
    ] {
        refused(&post(body).await, &[(key, "must be a whole number")]);
    }
}

// A name a field is read under goes to no flattened map.

#[request]
pub struct Renaming {
    #[serde(alias = "old")]
    pub title: String,
    #[serde(flatten)]
    pub rest: HashMap<String, Value>,
}

endpoint!(PostRenaming, Renaming, post "/renaming", |r| {
    let rest: Vec<&String> = r.rest.keys().collect();
    format!("{} {rest:?}", r.title)
});

#[request(form)]
pub struct RenamedForm {
    #[serde(alias = "old")]
    pub title: String,
    #[serde(flatten)]
    pub rest: HashMap<String, String>,
}

endpoint!(PostRenamedForm, RenamedForm, post "/renamed-form", |r| {
    let rest: Vec<&String> = r.rest.keys().collect();
    format!("{} {rest:?}", r.title)
});

#[tokio::test]
async fn an_alias_is_not_left_for_a_flattened_map() {
    let app = base()
        .endpoint::<PostRenaming>()
        .endpoint::<PostRenamedForm>();
    let app = TestApp::new(app).await;
    for (path, content_type, body) in [
        ("/renaming", "application/json", r#"{"old":"a","more":"b"}"#),
        (
            "/renamed-form",
            "application/x-www-form-urlencoded",
            "old=a&more=b",
        ),
    ] {
        let res = app
            .request(Method::POST, path)
            .header("content-type", content_type)
            .body(body)
            .send()
            .await;
        assert_eq!(res.json(), json!(r#"a ["more"]"#), "{path}");
    }
}

// What serde builds out of its own buffer is charged when it is built, however the field is read.

mod text_number {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &u32, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[dto]
#[serde(tag = "t", content = "c")]
pub enum Adjacent {
    Many(Vec<Wide>),
    One(u32),
}

#[dto]
#[serde(untagged)]
pub enum OwnRead {
    Many(#[serde(deserialize_with = "own")] Vec<Wide>),
    One(u8),
}

#[dto]
#[serde(tag = "t")]
pub enum OwnAdjacent {
    A {
        #[serde(with = "text_number")]
        #[schemars(with = "String")]
        code: u32,
        size: Option<u32>,
    },
}

#[dto]
#[serde(untagged)]
pub enum Unmarked {
    A { size: Option<u32>, code: u32 },
}

#[dto]
#[serde(tag = "t", content = "c")]
pub enum Sided {
    A { size: Option<u32>, code: u32 },
    B(Option<u32>),
}

#[dto]
#[serde(untagged)]
pub enum Nested {
    More(Vec<Nested>),
    Text(String),
}

#[dto]
#[serde(untagged)]
pub enum Block {
    Numbers([u32; 5]),
    Number(u32),
}

#[dto]
#[serde(tag = "t")]
pub enum Grid {
    Of { cells: Vec<Block> },
}

#[dto]
#[serde(tag = "t")]
pub enum Point {
    D { x: u32 },
}

#[dto]
#[serde(tag = "t")]
pub enum Nulls {
    Of { items: Vec<Option<Wide>> },
}

#[request]
pub struct Hidden {
    pub adjacent: Option<Adjacent>,
    pub own: Option<OwnRead>,
    pub nested: Option<Nested>,
    pub grid: Option<Grid>,
    pub points: Option<Vec<Point>>,
    pub nulls: Option<Vec<Option<Wide>>>,
    pub buffered_nulls: Option<Nulls>,
}

limited!(PostHidden, Hidden, post "/hidden", 32 * 1024);

async fn hidden() -> impl AsyncFn(String) -> TestResponse<Value> {
    let app = TestApp::new(base().endpoint::<PostHidden>()).await;
    async move |body: String| {
        app.request(Method::POST, "/hidden")
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
    }
}

#[tokio::test]
async fn a_field_serde_reads_out_of_its_buffer_is_charged_as_it_is_built() {
    let post = hidden().await;
    for (count, over) in [(300, false), (1000, true)] {
        let list = repeated(count, "{}");
        for body in [
            // The content before the tag is buffered, and after it is not.
            format!(r#"{{"adjacent":{{"c":[{list}],"t":"Many"}}}}"#),
            format!(r#"{{"adjacent":{{"t":"Many","c":[{list}]}}}}"#),
            // A function of the developer's is handed what counts.
            format!(r#"{{"own":[{list}]}}"#),
        ] {
            too_much(&post(body).await, over);
        }
        let nulls = repeated(count, "null");
        too_much(&post(format!(r#"{{"nulls":[{nulls}]}}"#)).await, over);
        let body = format!(r#"{{"buffered_nulls":{{"t":"Of","items":[{nulls}]}}}}"#);
        too_much(&post(body).await, over);
    }
}

#[tokio::test]
async fn a_buffer_is_paid_for_as_long_as_it_is_kept() {
    let post = hidden().await;
    // The buffer of the numbers and the cells built from them fit one at a time, not together.
    for (count, over) in [(4_000, false), (8_000, true)] {
        let cells = repeated(count, "1");
        let body = format!(r#"{{"grid":{{"t":"Of","cells":[{cells}]}}}}"#);
        too_much(&post(body).await, over);
    }
    // And what has been built no longer has its buffer, or these would not fit.
    let points = repeated(2_000, r#"{"t":"D","x":1}"#);
    too_much(&post(format!(r#"{{"points":[{points}]}}"#)).await, false);
    // A text that serde copied is kept with its buffer, at every level that copies it again.
    for (levels, over) in [(3, false), (14, true)] {
        let text = format!("\"\\n{}\"", "a".repeat(30_000));
        let (open, close) = ("[".repeat(levels), "]".repeat(levels));
        let body = format!(r#"{{"nested":{open}{text}{close}}}"#);
        too_much(&post(body).await, over);
    }
}

// A text that several flattened parts read is built by each.

#[request]
pub struct Shared {
    #[serde(flatten)]
    pub a: HashMap<String, String>,
    #[serde(flatten)]
    pub b: HashMap<String, String>,
    #[serde(flatten)]
    pub c: HashMap<String, String>,
    #[serde(flatten)]
    pub d: HashMap<String, String>,
    #[serde(flatten)]
    pub e: HashMap<String, String>,
    #[serde(flatten)]
    pub f: HashMap<String, String>,
    #[serde(flatten)]
    pub g: HashMap<String, String>,
    #[serde(flatten)]
    pub h: HashMap<String, String>,
    #[serde(flatten)]
    pub i: HashMap<String, String>,
    #[serde(flatten)]
    pub j: HashMap<String, String>,
}

limited!(PostShared, Shared, post "/shared", 32 * 1024);

#[tokio::test]
async fn a_text_is_charged_each_time_it_is_built() {
    let app = TestApp::new(base().endpoint::<PostShared>()).await;
    for (length, over) in [(5_000, false), (30_000, true)] {
        let response = app
            .request(Method::POST, "/shared")
            .header("content-type", "application/json")
            .body(format!(r#"{{"long":"{}"}}"#, "a".repeat(length)))
            .send()
            .await;
        too_much(&response, over);
    }
}

// What the shims must not change: what a variant's fields read, and what may be left out.

#[request]
pub struct Unchanged {
    pub tagged: Option<OwnAdjacent>,
    pub untagged: Option<Unmarked>,
    pub sided: Option<Sided>,
}

endpoint!(PostUnchanged, Unchanged, post "/unchanged", |r| {
    serde_json::to_string(&(r.tagged, r.untagged, r.sided)).unwrap()
});

#[tokio::test]
async fn a_variants_fields_are_read_as_before() {
    let app = TestApp::new(base().endpoint::<PostUnchanged>()).await;
    let post = async |body: &str| {
        app.request(Method::POST, "/unchanged")
            .header("content-type", "application/json")
            .body(body.to_owned())
            .send()
            .await
    };
    for (body, read) in [
        (
            r#"{"tagged":{"t":"A","code":"5"},"untagged":{"code":6},"sided":{"t":"B"}}"#,
            r#"[{"t":"A","code":"5","size":null},{"size":null,"code":6},{"t":"B","c":null}]"#,
        ),
        (
            r#"{"sided":{"c":{"code":7},"t":"A"}}"#,
            r#"[null,null,{"t":"A","c":{"size":null,"code":7}}]"#,
        ),
    ] {
        assert_eq!(post(body).await.json(), json!(read), "{body}");
    }
    let refused = post(r#"{"tagged":{"t":"A","code":5}}"#).await;
    assert_eq!(refused.status(), 400, "{}", refused.text());

    for schema in [
        hworks::schemars::schema_for!(OwnAdjacent),
        hworks::schemars::schema_for!(Unmarked),
        hworks::schemars::schema_for!(Sided),
    ] {
        let schema = serde_json::to_string(&schema).unwrap();
        assert!(!schema.contains("default"), "{schema}");
    }
}

// A name a field filled from elsewhere is read under goes to no flattened map either.

#[request(form)]
pub struct Initialled {
    #[header("x-key")]
    #[serde(alias = "old-key")]
    pub x_key: Option<String>,
    #[claim("sub")]
    #[serde(alias = "who")]
    pub sub: Option<String>,
    #[serde(flatten)]
    pub rest: HashMap<String, String>,
}

endpoint!(PostInitialled, Initialled, post "/initialled", |r| {
    let rest: Vec<&String> = r.rest.keys().collect();
    format!("{:?} {:?} {rest:?}", r.x_key, r.sub)
});

#[tokio::test]
async fn a_header_or_claim_alias_is_not_left_for_a_forms_flattened_map() {
    let app = TestApp::new(base().endpoint::<PostInitialled>()).await;
    let response = app
        .request(Method::POST, "/initialled")
        .header("content-type", "application/x-www-form-urlencoded")
        .body("x_key=a&old-key=b&sub=c&who=d&more=e")
        .send()
        .await;
    assert_eq!(response.json(), json!(r#"None None ["more"]"#));
}

// A body that is not JSON is said not to be, wherever it goes wrong.

#[request]
pub struct Checked {
    pub a: Option<Vec<u32>>,
    pub b: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub c: u32,
}

fn lenient<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<u32, D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer)?;
    Ok(1)
}

#[request]
pub struct Gathered {
    pub a: Option<u32>,
    #[serde(flatten)]
    pub rest: HashMap<String, Value>,
}

endpoint!(PostChecked, Checked, post "/checked");
endpoint!(PostGathered, Gathered, post "/gathered");

#[tokio::test]
async fn a_body_that_is_not_json_is_refused_wherever_it_goes_wrong() {
    let app = base().endpoint::<PostChecked>().endpoint::<PostGathered>();
    let app = TestApp::new(app).await;
    let post = async |path: &str, body: &str| {
        app.request(Method::POST, path)
            .header("content-type", "application/json")
            .body(body.to_owned())
            .send()
            .await
    };
    let right = " { \"\\u0061\" : [ 1 , 2 ] , \"b\" : \"}]\\\"\" , \"c\" : {\"d\":[]} , \"e\" : -1.5e3 } \n";
    assert_eq!(post("/checked", right).await.status(), 200);
    assert_eq!(post("/checked", "{}").await.status(), 200);

    let not_json = "the request body is not valid JSON";
    for body in [
        "{",
        "{,}",
        "{}x",
        "{\"a\"}",
        "{\"a\" 1}",
        "{\"a\":}",
        "{\"a\":[1]",
        "{\"a\":[1]}}",
        "{\"a\":[1],}",
        "{\"a\":[1] \"b\":\"x\"}",
        "{\"a\":[1,,2]}",
        "{\"a\":[1}]",
        "{\"a\":tru}",
        "{\"a\":1x}",
        "{\"b\":\"x}",
        "{\"b\":\"\n\"}",
        "{\"b\":\"\\q\"}",
        "{\"a\n\":1}",
        "{\"c\":[1,,2]}",
        "{\"c\":{\"d\" 1}}",
        "{\"z\":[1,,2]}",
        "{\"z\":01}",
        "5x",
    ] {
        for path in ["/checked", "/gathered"] {
            let response = post(path, body).await;
            assert_eq!(response.status(), 400, "{path} {body:?}");
            let detail = response.problem().detail;
            assert_eq!(detail.as_deref(), Some(not_json), "{path} {body:?}");
        }
    }
    for body in ["[1]", "5", "\"x\"", "null"] {
        let response = post("/checked", body).await;
        let detail = response.problem().detail;
        assert_eq!(
            detail.as_deref(),
            Some("the request body must be a JSON object"),
            "{body:?}"
        );
    }
}
