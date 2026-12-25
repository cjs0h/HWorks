#![forbid(unsafe_code)]

use std::collections::HashMap;

use hworks::__private::{Flatten, Shape};
use hworks::http::Method;
use hworks::prelude::*;
use hworks::serde_json::{Value, json};
use hworks::{BodyLimit, FieldSource};

#[dto]
#[derive(Clone, Debug, PartialEq)]
pub enum Sort {
    Name,
    #[serde(rename = "newest")]
    Created,
}

#[request]
pub struct ReadRequest {
    pub org_id: u64,
    pub slug: String,
    pub page: Option<u32>,
    pub tag: Vec<String>,
    #[serde(default)]
    pub limit: u8,
    pub active: bool,
    pub sort: Option<Sort>,
    pub ratio: Option<f64>,
    pub initial: Option<char>,
    #[header("x-tenant-id")]
    pub tenant: String,
    #[header("x-retry")]
    pub retry: Option<u32>,
    #[claim("sub")]
    pub caller: String,
    #[claim("level")]
    pub level: i32,
    #[claim("team")]
    pub team: Option<String>,
}

#[endpoint]
pub struct Read;

impl Endpoint for Read {
    type Request = ReadRequest;
    type Response = ReadRequest;

    fn configure(c: &mut Config<Self>) {
        c.get("/orgs/{org_id}/items/{slug}");
    }

    async fn handle(&self, req: ReadRequest) -> Result<ReadRequest> {
        Ok(req)
    }
}

#[dto]
#[serde(rename_all = "camelCase")]
pub struct Address {
    pub post_code: String,
    pub city: Option<String>,
}

#[dto]
pub struct Line {
    pub name: String,
    pub quantity: u32,
}

#[request]
pub struct WriteRequest {
    pub id: u32,
    pub name: String,
    pub count: i64,
    #[query]
    pub dry_run: Option<bool>,
    pub address: Option<Address>,
    #[serde(default)]
    pub lines: Vec<Line>,
    pub sort: Option<Sort>,
    #[header("x-source")]
    pub source: Option<String>,
    #[claim("sub")]
    pub caller: Option<String>,
}

#[endpoint]
pub struct Create;

impl Endpoint for Create {
    type Request = WriteRequest;
    type Response = WriteRequest;

    fn configure(c: &mut Config<Self>) {
        c.post("/things/{id}").allow_anonymous();
    }

    async fn handle(&self, req: WriteRequest) -> Result<WriteRequest> {
        Ok(req)
    }
}

#[endpoint]
pub struct Replace;

impl Endpoint for Replace {
    type Request = WriteRequest;
    type Response = WriteRequest;

    fn configure(c: &mut Config<Self>) {
        c.put("/things/{id}").allow_anonymous();
    }

    async fn handle(&self, req: WriteRequest) -> Result<WriteRequest> {
        Ok(req)
    }
}

#[endpoint]
pub struct Change;

impl Endpoint for Change {
    type Request = WriteRequest;
    type Response = WriteRequest;

    fn configure(c: &mut Config<Self>) {
        c.patch("/things/{id}").allow_anonymous();
    }

    async fn handle(&self, req: WriteRequest) -> Result<WriteRequest> {
        Ok(req)
    }
}

#[request]
pub struct RemoveRequest {
    pub id: u32,
    pub force: Option<bool>,
}

#[endpoint]
pub struct Remove;

impl Endpoint for Remove {
    type Request = RemoveRequest;
    type Response = RemoveRequest;

    fn configure(c: &mut Config<Self>) {
        c.delete("/things/{id}").allow_anonymous();
    }

    async fn handle(&self, req: RemoveRequest) -> Result<RemoveRequest> {
        Ok(req)
    }
}

#[request]
#[serde(rename_all = "camelCase")]
pub struct PeopleRequest {
    pub first_name: String,
    #[serde(rename = "years")]
    pub age_in_years: Option<u8>,
    #[serde(alias = "nick")]
    pub nick_name: Option<String>,
}

#[endpoint]
pub struct People;

impl Endpoint for People {
    type Request = PeopleRequest;
    type Response = PeopleRequest;

    fn configure(c: &mut Config<Self>) {
        c.get("/people").allow_anonymous();
    }

    async fn handle(&self, req: PeopleRequest) -> Result<PeopleRequest> {
        Ok(req)
    }
}

#[dto]
pub struct Paging {
    pub page: u32,
    pub size: Option<u16>,
    #[serde(default)]
    pub reverse: bool,
}

#[request]
pub struct SearchRequest {
    #[serde(flatten)]
    pub paging: Paging,
}

#[endpoint]
pub struct Search;

impl Endpoint for Search {
    type Request = SearchRequest;
    type Response = SearchRequest;

    fn configure(c: &mut Config<Self>) {
        c.get("/search").allow_anonymous();
    }

    async fn handle(&self, req: SearchRequest) -> Result<SearchRequest> {
        Ok(req)
    }
}

#[request]
pub struct PostSearchRequest {
    pub term: String,
    #[query]
    #[serde(flatten)]
    pub paging: Paging,
}

#[endpoint]
pub struct PostSearch;

impl Endpoint for PostSearch {
    type Request = PostSearchRequest;
    type Response = PostSearchRequest;

    fn configure(c: &mut Config<Self>) {
        c.post("/search").allow_anonymous();
    }

    async fn handle(&self, req: PostSearchRequest) -> Result<PostSearchRequest> {
        Ok(req)
    }
}

#[request(form)]
pub struct CountsRequest {
    #[serde(flatten)]
    pub counts: HashMap<String, u32>,
}

#[endpoint]
pub struct Counts;

impl Endpoint for Counts {
    type Request = CountsRequest;
    type Response = CountsRequest;

    fn configure(c: &mut Config<Self>) {
        c.post("/counts").allow_anonymous();
    }

    async fn handle(&self, req: CountsRequest) -> Result<CountsRequest> {
        Ok(req)
    }
}

#[endpoint]
pub struct Nothing;

impl Endpoint for Nothing {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/nothing").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[request]
pub struct NoteRequest {
    pub text: String,
}

#[endpoint]
pub struct SmallNote;

impl Endpoint for SmallNote {
    type Request = NoteRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/notes").allow_anonymous();
        c.extensions_mut().insert(BodyLimit(64));
    }

    async fn handle(&self, _: NoteRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[request]
pub struct FilesRequest {
    pub path: String,
}

#[endpoint]
pub struct Files;

impl Endpoint for Files {
    type Request = FilesRequest;
    type Response = FilesRequest;

    fn configure(c: &mut Config<Self>) {
        c.get("/files/{*path}").allow_anonymous();
    }

    async fn handle(&self, req: FilesRequest) -> Result<FilesRequest> {
        Ok(req)
    }
}

async fn app() -> TestApp {
    TestApp::new(App::new().jwt(Jwt::hs256("test-secret-test-secret-test-secret"))).await
}

fn caller() -> Principal {
    Principal::new("u1").claim("level", 3)
}

fn errors(problem: &hworks::Problem) -> Vec<(&str, &str)> {
    problem
        .errors
        .iter()
        .map(|(field, messages)| (field.as_str(), messages[0].as_str()))
        .collect()
}

const READ: &str = "/orgs/7/items/abc";

async fn read(app: &TestApp, query: &str) -> hworks::TestResponse<Value> {
    app.as_user(caller())
        .request(Method::GET, format!("{READ}?{query}"))
        .header("x-tenant-id", "t1")
        .send()
        .await
}

#[tokio::test]
async fn every_source_fills_its_fields() {
    let app = app().await;
    let res = app
        .as_user(caller().claim("team", "core"))
        .request(
            Method::GET,
            "/orgs/7/items/a%20b?page=2&tag=x&tag=y&limit=5&active=true&sort=newest&ratio=1.5\
             &initial=z&ignored=1",
        )
        .header("X-Tenant-Id", "t1")
        .header("x-retry", "4")
        .send()
        .await;
    assert_eq!(res.status(), 200, "{}", res.text());
    assert_eq!(
        res.json(),
        json!({
            "org_id": 7, "slug": "a b", "page": 2, "tag": ["x", "y"], "limit": 5,
            "active": true, "sort": "newest", "ratio": 1.5, "initial": "z",
            "tenant": "t1", "retry": 4, "caller": "u1", "level": 3, "team": "core",
        })
    );
}

#[tokio::test]
async fn optional_and_default_fields_may_be_absent() {
    let app = app().await;
    let res = read(&app, "tag=x&active=false").await;
    assert_eq!(res.status(), 200, "{}", res.text());
    let body = res.json();
    assert_eq!(body["page"], Value::Null);
    assert_eq!(body["limit"], 0);
    assert_eq!(body["sort"], Value::Null);
    assert_eq!(body["retry"], Value::Null);
    assert_eq!(body["team"], Value::Null);
    assert_eq!(body["tag"], json!(["x"]));
}

#[tokio::test]
async fn text_that_does_not_convert_names_the_field() {
    let app = app().await;
    let cases = [
        (
            "active=true&tag=x&page=two",
            "page",
            "must be a whole number",
        ),
        ("active=true&tag=x&page=-1", "page", "is out of range"),
        (
            "active=true&tag=x&page=99999999999",
            "page",
            "is out of range",
        ),
        ("active=true&tag=x&limit=300", "limit", "is out of range"),
        ("active=yes&tag=x", "active", "must be true or false"),
        ("active=true&tag=x&ratio=NaN", "ratio", "must be a number"),
        ("active=true&tag=x&ratio=inf", "ratio", "must be a number"),
        (
            "active=true&tag=x&initial=ab",
            "initial",
            "must be a single character",
        ),
        (
            "active=true&tag=x&sort=oldest",
            "sort",
            "must be one of `Name`, `newest`",
        ),
        (
            "active=true&tag=x&page=1&page=2",
            "page",
            "must be given only once",
        ),
        ("tag=x", "active", "is required"),
        ("active=true", "tag", "is required"),
    ];
    for (query, field, message) in cases {
        let res = read(&app, query).await;
        assert_eq!(res.status(), 400, "{query}: {}", res.text());
        assert_eq!(errors(&res.problem()), [(field, message)], "{query}");
    }
}

#[tokio::test]
async fn route_header_and_claim_errors_use_their_wire_names() {
    let app = app().await;
    let res = app
        .as_user(caller())
        .request(Method::GET, "/orgs/abc/items/x?active=true&tag=x")
        .header("x-tenant-id", "t1")
        .send()
        .await;
    assert_eq!(
        errors(&res.problem()),
        [("org_id", "must be a whole number")]
    );

    let res = app
        .as_user(caller())
        .request(Method::GET, format!("{READ}?active=true&tag=x"))
        .send()
        .await;
    assert_eq!(res.status(), 400);
    assert_eq!(errors(&res.problem()), [("x-tenant-id", "is required")]);

    let res = app
        .as_user(caller())
        .request(Method::GET, format!("{READ}?active=true&tag=x"))
        .header("x-tenant-id", "t1")
        .header("x-retry", "soon")
        .send()
        .await;
    assert_eq!(
        errors(&res.problem()),
        [("x-retry", "must be a whole number")]
    );

    let res = app
        .as_user(Principal::new("u1").claim("level", "high"))
        .request(Method::GET, format!("{READ}?active=true&tag=x"))
        .header("x-tenant-id", "t1")
        .send()
        .await;
    assert_eq!(
        errors(&res.problem()),
        [("level", "must be a whole number")]
    );
}

#[tokio::test]
async fn a_claim_string_reads_as_a_number() {
    let app = app().await;
    let res = app
        .as_user(Principal::new("u1").claim("level", "12"))
        .request(Method::GET, format!("{READ}?active=true&tag=x"))
        .header("x-tenant-id", "t1")
        .send()
        .await;
    assert_eq!(res.status(), 200, "{}", res.text());
    assert_eq!(res.json()["level"], 12);
}

#[tokio::test]
async fn a_missing_required_claim_is_forbidden() {
    let app = app().await;
    let res = app
        .as_user(Principal::new("u1"))
        .request(Method::GET, format!("{READ}?active=true&tag=x&level=5"))
        .header("x-tenant-id", "t1")
        .header("level", "5")
        .send()
        .await;
    assert_eq!(res.status(), 403, "{}", res.text());
    assert_eq!(
        res.problem().detail.as_deref(),
        Some("your sign-in lacks the `level` claim")
    );
}

#[tokio::test]
async fn a_client_cannot_supply_another_sources_value() {
    let app = app().await;
    let res = read(
        &app,
        "active=true&tag=x&caller=admin&level=99&tenant=other&org_id=1&slug=evil&retry=9",
    )
    .await;
    assert_eq!(res.status(), 200, "{}", res.text());
    let body = res.json();
    assert_eq!(body["caller"], "u1");
    assert_eq!(body["level"], 3);
    assert_eq!(body["tenant"], "t1");
    assert_eq!(body["org_id"], 7);
    assert_eq!(body["slug"], "abc");
    assert_eq!(body["retry"], Value::Null);

    // Anonymous, so nothing may arrive under the claim or header fields' names.
    let res = app
        .request(Method::POST, "/things/5")
        .json(&json!({
            "id": 99, "name": "n", "count": 1, "caller": "admin", "source": "body",
            "dry_run": true,
        }))
        .send()
        .await;
    assert_eq!(res.status(), 200, "{}", res.text());
    let body = res.json();
    assert_eq!(body["id"], 5);
    assert_eq!(body["caller"], Value::Null);
    assert_eq!(body["source"], Value::Null);
    assert_eq!(body["dry_run"], Value::Null);
}

#[tokio::test]
async fn post_put_and_patch_read_a_json_body() {
    let app = app().await;
    for method in [Method::POST, Method::PUT, Method::PATCH] {
        let res = app
            .request(method, "/things/5?dry_run=true&name=ignored")
            .header("x-source", "cli")
            .json(&json!({
                "name": "n", "count": -4, "sort": "Name", "extra": {"deep": [1]},
                "address": {"postCode": "10001"},
                "lines": [{"name": "a", "quantity": 2}],
            }))
            .send()
            .await;
        assert_eq!(res.status(), 200, "{}", res.text());
        assert_eq!(
            res.json(),
            json!({
                "id": 5, "name": "n", "count": -4, "dry_run": true, "sort": "Name",
                "address": {"postCode": "10001", "city": null},
                "lines": [{"name": "a", "quantity": 2}],
                "source": "cli", "caller": null,
            })
        );
    }
}

#[tokio::test]
async fn body_values_are_not_converted_from_text() {
    let app = app().await;
    let cases = [
        (
            json!({"name": "n", "count": "1"}),
            "count",
            "must be a whole number",
        ),
        (
            json!({"name": "n", "count": 1.5}),
            "count",
            "must be a whole number",
        ),
        (json!({"name": 5, "count": 1}), "name", "must be text"),
        (json!({"count": 1}), "name", "is required"),
        (
            json!({"name": "n", "count": 1, "lines": 3}),
            "lines",
            "must be a list",
        ),
        (
            json!({"name": "n", "count": 1, "address": {}}),
            "address.postCode",
            "is required",
        ),
        (
            json!({"name": "n", "count": 1, "address": "x"}),
            "address",
            "must be an object",
        ),
        (
            json!({"name": "n", "count": 1, "lines": [{"name": "a", "quantity": -1}]}),
            "lines[0].quantity",
            "is out of range",
        ),
        (
            json!({"name": "n", "count": 1, "lines": [{"name": "a", "quantity": 1}, {}]}),
            "lines[1].name",
            "is required",
        ),
    ];
    for (body, field, message) in cases {
        let res = app
            .request(Method::POST, "/things/5")
            .json(&body)
            .send()
            .await;
        assert_eq!(res.status(), 400, "{body}: {}", res.text());
        assert_eq!(errors(&res.problem()), [(field, message)], "{body}");
    }
}

#[tokio::test]
async fn a_body_must_be_a_json_object_of_a_json_type() {
    let app = app().await;
    let post = || app.request(Method::POST, "/things/5");

    let res = post().send().await;
    assert_eq!(errors(&res.problem()), [("name", "is required")]);

    let res = post()
        .header("content-type", "text/plain")
        .body("{}")
        .send()
        .await;
    assert_eq!(res.status(), 415);
    let res = post().body(r#"{"name":"n","count":1}"#).send().await;
    assert_eq!(res.status(), 415);

    let res = post()
        .header("content-type", "application/vnd.shop+json; charset=utf-8")
        .body(r#"{"name":"n","count":1}"#)
        .send()
        .await;
    assert_eq!(res.status(), 200);

    for (body, detail) in [
        ("{", "the request body is not valid JSON"),
        ("[1]", "the request body must be a JSON object"),
        ("null", "the request body must be a JSON object"),
    ] {
        let res = post()
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await;
        assert_eq!(res.status(), 400);
        assert_eq!(res.problem().detail.as_deref(), Some(detail), "{body}");
    }

    let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
    let res = post()
        .header("content-type", "application/json")
        .body(format!("{{\"name\":{deep}}}"))
        .send()
        .await;
    assert_eq!(res.status(), 400);
}

#[tokio::test]
async fn a_body_over_the_limit_is_refused() {
    let app = app().await;
    let big = json!({"name": "n".repeat(2 * 1024 * 1024), "count": 1});
    let res = app
        .request(Method::POST, "/things/5")
        .json(&big)
        .send()
        .await;
    assert_eq!(res.status(), 413, "{}", res.text());

    let fits = json!({"name": "n".repeat(1024 * 1024), "count": 1});
    let res = app
        .request(Method::POST, "/things/5")
        .json(&fits)
        .send()
        .await;
    assert_eq!(res.status(), 200);

    let res = app
        .request(Method::POST, "/notes")
        .json(&json!({"text": "short"}))
        .send()
        .await;
    assert_eq!(res.status(), 204);
    let res = app
        .request(Method::POST, "/notes")
        .json(&json!({"text": "x".repeat(100)}))
        .send()
        .await;
    assert_eq!(res.status(), 413);
}

#[tokio::test]
async fn delete_reads_the_query_string() {
    let app = app().await;
    let res = app
        .request(Method::DELETE, "/things/3?force=true")
        .send()
        .await;
    assert_eq!(res.json(), json!({"id": 3, "force": true}));
}

#[tokio::test]
async fn serde_names_are_the_client_names() {
    let app = app().await;
    let res = app
        .request(Method::GET, "/people?firstName=Ann&years=30&nick=A")
        .send()
        .await;
    assert_eq!(res.status(), 200, "{}", res.text());
    assert_eq!(
        res.json(),
        json!({"firstName": "Ann", "years": 30, "nickName": "A"})
    );

    let res = app
        .request(Method::GET, "/people?first_name=Ann&years=x")
        .send()
        .await;
    assert_eq!(res.status(), 400);
    let problem = res.problem();
    let (field, message) = errors(&problem)[0];
    assert!(
        (field, message) == ("years", "must be a whole number")
            || (field, message) == ("firstName", "is required")
    );
}

#[tokio::test]
async fn flattened_fields_convert_text_and_keep_their_sources() {
    let app = app().await;
    let res = app
        .request(Method::GET, "/search?page=2&size=10&reverse=true")
        .send()
        .await;
    assert_eq!(res.status(), 200, "{}", res.text());
    assert_eq!(res.json(), json!({"page": 2, "size": 10, "reverse": true}));
    let res = app.request(Method::GET, "/search?page=x").send().await;
    assert_eq!(errors(&res.problem()), [("page", "must be a whole number")]);
    let res = app.request(Method::GET, "/search").send().await;
    assert_eq!(res.status(), 400);

    let res = app
        .request(Method::POST, "/search?page=3&reverse=true")
        .json(&json!({"term": "t", "page": 9}))
        .send()
        .await;
    assert_eq!(res.status(), 200, "{}", res.text());
    assert_eq!(
        res.json(),
        json!({"term": "t", "page": 3, "size": null, "reverse": true})
    );
}

#[tokio::test]
async fn a_flattened_map_converts_its_values() {
    let app = app().await;
    let post = async |body: &'static str| {
        app.request(Method::POST, "/counts")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
    };
    let res = post("a=1&b=2").await;
    assert_eq!(res.json(), json!({"a": 1, "b": 2}), "{}", res.status());
    let res = post("a=x").await;
    assert_eq!(errors(&res.problem()), [("a", "must be a whole number")]);
}

#[tokio::test]
async fn a_wildcard_takes_the_rest_of_the_path() {
    let app = app().await;
    let res = app.request(Method::GET, "/files/a/b%20c.txt").send().await;
    assert_eq!(res.json(), json!({"path": "a/b c.txt"}));
}

#[tokio::test]
async fn a_path_that_is_not_utf8_is_refused() {
    let app = app().await;
    let res = app.request(Method::GET, "/files/%ff").send().await;
    assert_eq!(res.status(), 400, "{}", res.text());
}

#[tokio::test]
async fn an_endpoint_without_input_ignores_the_body() {
    let app = app().await;
    let res = app
        .request(Method::POST, "/nothing")
        .body("not json")
        .send()
        .await;
    assert_eq!(res.status(), 204);
}

#[tokio::test]
async fn typed_calls_put_every_field_back_where_binding_reads_it() {
    let app = app().await;
    let res = app
        .as_user(caller().claim("team", "core"))
        .call::<Read>(ReadRequest {
            org_id: 9,
            slug: "a/b ?#%".into(),
            page: Some(1),
            tag: vec!["x y".into(), "&=".into()],
            limit: 2,
            active: true,
            sort: Some(Sort::Created),
            ratio: None,
            initial: Some('q'),
            tenant: "t9".into(),
            retry: None,
            caller: "ignored".into(),
            level: 0,
            team: None,
        })
        .await;
    assert_eq!(res.status(), 200, "{}", res.text());
    // A type with marked fields is read by binding alone, so the answer is read as JSON.
    let body = res.json();
    assert_eq!(
        (&body["org_id"], &body["slug"]),
        (&json!(9), &json!("a/b ?#%"))
    );
    assert_eq!(body["tag"], json!(["x y", "&="]));
    assert_eq!(body["sort"], json!(Sort::Created));
    assert_eq!(
        (&body["tenant"], &body["caller"]),
        (&json!("t9"), &json!("u1"))
    );
    assert_eq!((&body["level"], &body["team"]), (&json!(3), &json!("core")));

    let res = app
        .call::<Create>(WriteRequest {
            id: 4,
            name: "n".into(),
            count: 2,
            dry_run: Some(false),
            address: Some(Address {
                post_code: "p".into(),
                city: None,
            }),
            lines: Vec::new(),
            sort: None,
            source: Some("test".into()),
            caller: None,
        })
        .await;
    assert_eq!(res.status(), 200, "{}", res.text());
    let body = res.json();
    assert_eq!(
        (&body["id"], &body["dry_run"], &body["source"]),
        (&json!(4), &json!(false), &json!("test"))
    );
    assert_eq!(body["address"]["postCode"], json!("p"));

    let res = app
        .call::<Search>(SearchRequest {
            paging: Paging {
                page: 1,
                size: None,
                reverse: false,
            },
        })
        .await;
    assert_eq!(res.body().paging.page, 1);
}

#[tokio::test]
async fn the_model_records_every_field() {
    let app = app().await;
    let meta = app
        .model()
        .endpoints()
        .iter()
        .find(|e| e.name == "Read")
        .unwrap();
    let field = |name: &str| meta.request.fields.iter().find(|f| f.name == name).unwrap();

    assert_eq!(field("org_id").source, FieldSource::Route);
    assert_eq!(field("page").source, FieldSource::Query);
    assert!(field("page").optional);
    assert!(field("tag").repeated && !field("tag").optional);
    assert!(field("limit").optional);
    assert_eq!(field("tenant").source, FieldSource::Header);
    assert_eq!(field("tenant").wire_name, "x-tenant-id");
    assert_eq!(field("caller").source, FieldSource::Claim);
    assert_eq!(field("caller").wire_name, "sub");

    let mut generator = hworks::schemars::SchemaGenerator::default();
    let schema = meta.request.schema(&mut generator);
    assert!(schema.get("properties").is_some());
    let org = meta
        .request
        .field_schema(field("org_id"), &mut generator)
        .unwrap();
    assert_eq!(org.get("type").and_then(Value::as_str), Some("integer"));
}

#[tokio::test]
async fn recorded_names_match_the_schema() {
    #[request]
    #[serde(rename_all = "SCREAMING-KEBAB-CASE")]
    struct Kebab {
        first_value: u8,
        r#type: u8,
    }
    #[request]
    #[serde(rename_all(deserialize = "PascalCase", serialize = "UPPERCASE"))]
    struct Pascal {
        some_long_name: u8,
    }

    let fields = |shape| match shape {
        Shape::Fields(fields) => fields,
        _ => Vec::new(),
    };
    for (declared, schema) in [
        (
            fields(<Kebab as Flatten>::shape()),
            hworks::schemars::schema_for!(Kebab),
        ),
        (
            fields(<Pascal as Flatten>::shape()),
            hworks::schemars::schema_for!(Pascal),
        ),
    ] {
        let properties = schema.get("properties").and_then(Value::as_object).unwrap();
        for field in &declared {
            assert!(
                properties.contains_key(field.serde_name),
                "{}",
                field.serde_name
            );
        }
    }
    let names: Vec<_> = fields(<Kebab as Flatten>::shape())
        .iter()
        .map(|f| (f.name, f.serde_name))
        .collect();
    assert_eq!(names, [("first_value", "FIRST-VALUE"), ("type", "TYPE")]);
    let pascal = &fields(<Pascal as Flatten>::shape())[0];
    assert_eq!(
        (pascal.serde_name, pascal.serialize_name),
        ("SomeLongName", "SOME_LONG_NAME")
    );
}
