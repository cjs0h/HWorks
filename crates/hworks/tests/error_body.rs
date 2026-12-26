#![forbid(unsafe_code)]

use std::time::Duration;

use hworks::http::Method;
use hworks::prelude::*;
use hworks::serde_json::{Value, json};
use hworks::{StatusCode, TestResponse};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[path = "databases/logs.rs"]
mod logs;
use logs::Logs;

#[response]
pub struct ErrorBody {
    pub error: ErrorInfo,
}

#[dto]
pub struct ErrorInfo {
    pub code: String,
    pub message: String,
}

#[derive(Debug)]
pub struct SoldOut;

impl std::fmt::Display for SoldOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the secret shelf is empty")
    }
}

impl std::error::Error for SoldOut {}

#[request]
pub struct FailRequest {
    pub how: String,
    #[validate(length(min = 2))]
    pub name: Option<String>,
}

#[endpoint]
pub struct Fail;

impl Endpoint for Fail {
    type Request = FailRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/fail/{how}").allow_anonymous();
    }

    async fn handle(&self, req: FailRequest) -> Result<NoContent> {
        Err(match req.how.as_str() {
            "taken" => ApiError::conflict("the username is taken").with_code("username_taken"),
            "conflict" => ApiError::conflict("already done"),
            "invalid" => ApiError::invalid("name", "is reserved"),
            "reserved" => ApiError::invalid("name", "is reserved").with_code("name_reserved"),
            "teapot" => ApiError::new(StatusCode::IM_A_TEAPOT, "no coffee"),
            "sold-out" => SoldOut.into(),
            "internal" => ApiError::internal("the secret cause").with_code("disk_full"),
            _ => ApiError::not_found(),
        })
    }
}

#[endpoint]
pub struct Members;

impl Endpoint for Members {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/members").roles(["admin"]);
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[request]
pub struct ExportRequest {
    pub bytes: usize,
}

#[endpoint]
pub struct Export;

impl Endpoint for Export {
    type Request = ExportRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/exports").allow_anonymous().idempotent();
    }

    async fn handle(&self, req: ExportRequest) -> Result<String> {
        Ok("x".repeat(req.bytes))
    }
}

#[request]
pub struct SignUpRequest {
    pub name: String,
}

#[endpoint]
pub struct SignUp;

impl Endpoint for SignUp {
    type Request = SignUpRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/sign-ups").allow_anonymous().idempotent();
    }

    async fn handle(&self, req: SignUpRequest) -> Result<NoContent> {
        Err(ApiError::invalid("name", format!("{} is taken", req.name)))
    }
}

#[endpoint]
pub struct Slow;

impl Endpoint for Slow {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/slow").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        tokio::time::sleep(Duration::from_secs(60)).await;
        Ok(NoContent)
    }
}

fn plain() -> App {
    App::new()
        .jwt(Jwt::hs256("a-test-secret-that-is-long-enough-for-hs256"))
        .map_error(|_: SoldOut| ApiError::conflict("sold out").with_code("sold_out"))
        .openapi("Errors", "1")
}

fn enveloped() -> App {
    plain().error_body(|problem: Problem| ErrorBody {
        error: ErrorInfo {
            code: problem.code,
            message: problem.detail.unwrap_or(problem.title),
        },
    })
}

async fn get(app: &TestApp, path: &str) -> TestResponse<Value> {
    app.request(Method::GET, path).send().await
}

#[track_caller]
fn assert_error(response: &TestResponse<Value>, status: u16, code: &str, message: &str) {
    assert_eq!(response.status(), status);
    assert_eq!(response.header("content-type"), Some("application/json"));
    assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(
        response.json(),
        json!({ "error": { "code": code, "message": message } })
    );
}

#[tokio::test]
async fn every_error_of_an_endpoint_has_the_shape_of_the_application() {
    let app = TestApp::new(enveloped()).await;
    for (path, status, code, message) in [
        ("taken", 409, "username_taken", "the username is taken"),
        ("conflict", 409, "conflict", "already done"),
        (
            "invalid",
            400,
            "validation_failed",
            "One or more fields are invalid",
        ),
        (
            "reserved",
            400,
            "name_reserved",
            "One or more fields are invalid",
        ),
        (
            "x?name=a",
            400,
            "validation_failed",
            "One or more fields are invalid",
        ),
        ("teapot", 418, "im_a_teapot", "no coffee"),
        ("sold-out", 409, "sold_out", "sold out"),
        ("internal", 500, "disk_full", "Internal Server Error"),
        ("x", 404, "not_found", "Not Found"),
    ] {
        let response = get(&app, &format!("/fail/{path}")).await;
        assert_error(&response, status, code, message);
    }
}

#[tokio::test]
async fn what_answers_outside_an_endpoint_has_it_too() {
    let app = TestApp::new(enveloped()).await;
    assert_error(&get(&app, "/nowhere").await, 404, "not_found", "Not Found");

    let deleted = app.request(Method::DELETE, "/members").send().await;
    assert_error(
        &deleted,
        405,
        "method_not_allowed",
        "this path does not take that method",
    );

    let stranger = get(&app, "/members").await;
    assert_error(&stranger, 401, "unauthorized", "Unauthorized");
    assert_eq!(stranger.header("www-authenticate"), Some("Bearer"));
    let member = app.as_user(Principal::new("u1"));
    let refused = get(&member, "/members").await;
    assert_error(&refused, 403, "forbidden", "Forbidden");
}

#[tokio::test]
async fn an_idempotent_endpoint_has_it_too() {
    let app = TestApp::new(enveloped()).await;
    let export = async |key: Option<&str>, bytes: usize| {
        let mut request = app.request(Method::POST, "/exports");
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
        }
        request.json(&json!({ "bytes": bytes })).send().await
    };

    let without = export(None, 1).await;
    assert_eq!(without.status(), 400);
    assert!(without.json()["error"]["code"].is_string());

    assert_eq!(export(Some("a"), 1).await.status(), 200);
    assert_error(
        &export(Some("a"), 2).await,
        422,
        "unprocessable_entity",
        "this Idempotency-Key was used for a different request",
    );

    assert_eq!(export(Some("b"), 2 << 20).await.status(), 200);
    assert_error(
        &export(Some("b"), 2 << 20).await,
        500,
        "internal_server_error",
        "the request was completed, but its response was not kept and cannot be replayed",
    );
}

#[tokio::test]
async fn a_request_cut_off_by_a_shutdown_has_it_too() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let app = enveloped().shutdown_grace(Duration::from_millis(200));
    let server = tokio::spawn(app.serve_listener(listener, async move {
        let _ = stopped.await;
    }));
    let mut client = TcpStream::connect(address).await.unwrap();
    client
        .write_all(b"GET /slow HTTP/1.1\r\nhost: test\r\n\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    stop.send(()).unwrap();

    let mut answer = String::new();
    client.read_to_string(&mut answer).await.unwrap();

    assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");
    let body = answer.split("\r\n\r\n").nth(1).unwrap();
    assert_eq!(
        body,
        r#"{"error":{"code":"service_unavailable","message":"the server is shutting down"}}"#
    );
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn the_standard_shape_has_the_code() {
    let app = TestApp::new(plain()).await;
    let taken = get(&app, "/fail/taken").await;
    assert_eq!(
        taken.header("content-type"),
        Some("application/problem+json")
    );
    assert_eq!(
        taken.json(),
        json!({
            "type": "about:blank",
            "title": "Conflict",
            "status": 409,
            "code": "username_taken",
            "detail": "the username is taken",
        })
    );
    assert_eq!(get(&app, "/nowhere").await.problem().code, "not_found");
}

#[test]
fn an_error_keeps_its_code_through_a_problem() {
    let error = ApiError::conflict("taken").with_code("username_taken");
    assert_eq!(error.code(), Some("username_taken"));
    assert_eq!(
        ApiError::from(error.problem()).code(),
        Some("username_taken")
    );
    assert_eq!(ApiError::not_found().code(), None);

    let older = r#"{"type":"about:blank","title":"Conflict","status":409}"#;
    let older: Problem = hworks::serde_json::from_str(older).unwrap();
    assert_eq!(ApiError::from(older).problem().code, "conflict");
}

#[tokio::test]
async fn a_shape_that_cannot_be_made_is_an_empty_500_and_a_log_line() {
    let app = plain().error_body(|problem: Problem| -> String {
        match problem.status {
            404 => panic!("no shape for {}", problem.code),
            _ => problem.code,
        }
    });
    let app = TestApp::new(app).await;
    let (logs, _guard) = Logs::capture();

    let response = get(&app, "/nowhere").await;

    assert_eq!(response.status(), 500);
    assert_eq!(response.text(), "");
    let line = "panic in App::error_body: no shape for not_found";
    assert_eq!(logs.lines_with(line).len(), 1);
    assert_eq!(get(&app, "/members").await.json(), json!("unauthorized"));
}

#[test]
fn the_document_describes_the_shape_of_the_application() {
    let assembled = enveloped().assemble();
    assert_eq!(assembled.problems(), Vec::<String>::new());
    let document = assembled.model().openapi_document(None).unwrap();

    let shape = json!({ "$ref": "#/components/schemas/ErrorBody" });
    assert_eq!(document["x-hworks-error"], shape);
    for (path, status) in [("/members", "401"), ("/fail/{how}", "400")] {
        assert_eq!(
            document["paths"][path]["get"]["responses"][status]["content"],
            json!({ "application/json": { "schema": shape } })
        );
    }
    let schemas = &document["components"]["schemas"];
    assert_eq!(
        schemas["ErrorBody"]["properties"]["error"],
        json!({ "$ref": "#/components/schemas/ErrorInfo" })
    );
    assert_eq!(schemas["ErrorInfo"]["required"], json!(["code", "message"]));
    assert_eq!(schemas["Problem"], Value::Null);
}

#[test]
fn the_shape_is_described_where_no_endpoint_lists_an_error() {
    let app = App::new()
        .without_discovery()
        .endpoint::<Slow>()
        .openapi("Errors", "1")
        .error_body(|problem| ErrorInfo {
            code: problem.code,
            message: problem.title,
        });
    let document = app.assemble().model().openapi_document(None).unwrap();
    assert_eq!(
        document["x-hworks-error"],
        json!({ "$ref": "#/components/schemas/ErrorInfo" })
    );
    assert!(document["components"]["schemas"]["ErrorInfo"].is_object());
}

#[test]
fn the_document_of_the_standard_shape_has_no_mark() {
    let document = plain().assemble().model().openapi_document(None).unwrap();
    assert_eq!(document["x-hworks-error"], Value::Null);
    assert_eq!(
        document["components"]["schemas"]["Problem"]["required"],
        json!(["type", "title", "status", "code"])
    );
}

#[tokio::test]
async fn a_test_reads_the_problem_behind_the_shape() {
    let app = TestApp::new(enveloped()).await;
    let invalid = app.request(Method::GET, "/fail/invalid").send().await;
    assert_eq!(invalid.json()["error"]["code"], "validation_failed");
    let problem = invalid.problem();
    assert_eq!(problem.status, 400);
    assert_eq!(problem.code, "validation_failed");
    assert_eq!(problem.errors["name"], ["is reserved"]);
    let missing = app.request(Method::GET, "/nowhere").send().await;
    assert_eq!(missing.problem().code, "not_found");
}

#[tokio::test]
async fn a_test_reads_the_problem_of_an_idempotent_endpoint_and_of_its_replay() {
    let app = TestApp::new(enveloped()).await;
    let sign_up = async |key: &str, name: &str| {
        app.request(Method::POST, "/sign-ups")
            .header("idempotency-key", key)
            .json(&json!({ "name": name }))
            .send()
            .await
    };
    for replayed in [None, Some("true")] {
        for (key, name) in [("a", "Ada"), ("b", "Bob")] {
            let response = sign_up(key, name).await;
            assert_eq!(response.header("idempotent-replayed"), replayed);
            assert_eq!(response.json()["error"]["code"], "validation_failed");
            let problem = response.problem();
            assert_eq!(problem.status, 400);
            assert_eq!(problem.errors["name"], [format!("{name} is taken")]);
        }
    }
}
