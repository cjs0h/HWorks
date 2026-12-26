#![forbid(unsafe_code)]

use std::fmt::Debug;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hworks::http::{Method, StatusCode};
use hworks::prelude::*;
use hworks::serde_json;
use hworks::{Authenticator, EventStream, RequestHead, SignInScheme};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<(Level, String)>>>);

struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl Subscriber for Capture {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == "hworks"
    }

    fn event(&self, event: &Event<'_>) {
        let mut message = Message(String::new());
        event.record(&mut message);
        let level = *event.metadata().level();
        self.0.lock().unwrap().push((level, message.0));
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn enter(&self, _: &Id) {}

    fn exit(&self, _: &Id) {}
}

#[endpoint]
pub struct Fails;

impl Endpoint for Fails {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/fails").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Err(std::io::Error::other("the disk is full").into())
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
        panic!("the index is corrupt")
    }
}

#[endpoint]
pub struct Refuses;

impl Endpoint for Refuses {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/refuses").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        let status = StatusCode::INTERNAL_SERVER_ERROR;
        Err(ApiError::new(status, "the ledger does not balance"))
    }
}

#[endpoint]
pub struct Unreachable;

impl Endpoint for Unreachable {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/unreachable").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        let status = StatusCode::SERVICE_UNAVAILABLE;
        let cause = std::io::Error::other("connection refused by 10.0.0.7");
        Err(ApiError::new(status, "the orders service is unreachable").with_cause(cause))
    }
}

#[endpoint]
pub struct Rejects;

impl Endpoint for Rejects {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/rejects").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Err(ApiError::bad_request("the order is not valid").with_cause("row 3 has no product"))
    }
}

#[derive(Debug)]
pub struct KeyStoreDown;

impl std::fmt::Display for KeyStoreDown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the key store is down")
    }
}

impl std::error::Error for KeyStoreDown {}

struct Keys;

impl Authenticator for Keys {
    fn scheme(&self) -> SignInScheme {
        SignInScheme::Custom("key".into())
    }

    fn applies(&self, head: &RequestHead) -> bool {
        head.headers.contains_key("x-key")
    }

    async fn authenticate(&self, _: &RequestHead) -> Result<Option<Principal>> {
        Err(KeyStoreDown.into())
    }
}

// Eight kilobytes each, however little of it is sent.
#[dto]
#[derive(Default)]
#[serde(default)]
pub struct Large {
    pub pad: [[u64; 32]; 32],
}

#[request]
pub struct Many {
    pub items: Vec<Large>,
}

#[endpoint]
pub struct Takes;

impl Endpoint for Takes {
    type Request = Many;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/takes").allow_anonymous();
        c.max_body(256);
    }

    async fn handle(&self, _: Many) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[tokio::test]
async fn a_body_over_the_memory_budget_is_explained_to_the_developer() {
    let capture = Capture::default();
    let _guard = tracing::subscriber::set_default(capture.clone());
    let app = TestApp::new(App::new()).await;
    let items = ["{}"; 40].join(",");
    let res = app
        .request(Method::POST, "/takes")
        .header("content-type", "application/json")
        .body(format!("{{\"items\":[{items}]}}"))
        .send()
        .await;
    assert_eq!(res.status(), 413);

    let logged = capture.0.lock().unwrap();
    let line = "`Takes`: a request needed more than 262144 bytes of memory, which is 8 times the \
                body limit of 256 and never less than 256 KiB: raise `max_body` to lift it";
    let lines = logged.iter().filter(|(_, m)| m == line);
    assert_eq!(lines.map(|(l, _)| *l).collect::<Vec<_>>(), [Level::DEBUG]);
}

#[request]
pub struct FileRequest {
    #[validate(skip)]
    pub name: String,
    pub beneath: bool,
}

#[endpoint]
pub struct ServesFile;

impl Endpoint for ServesFile {
    type Request = FileRequest;
    type Response = FileResponse;

    fn configure(c: &mut Config<Self>) {
        c.post("/file").allow_anonymous();
    }

    async fn handle(&self, req: FileRequest) -> Result<FileResponse> {
        Ok(match req.beneath {
            true => FileResponse::in_dir("served", req.name),
            false => FileResponse::path(req.name),
        })
    }
}

#[tokio::test]
async fn the_name_of_a_file_that_is_not_served_is_not_logged() {
    let capture = Capture::default();
    let _guard = tracing::subscriber::set_default(capture.clone());
    let app = TestApp::new(App::new()).await;
    for (beneath, expected) in [(true, "from `served`"), (false, "may not contain `..`")] {
        capture.0.lock().unwrap().clear();
        let name = format!("../{}", "secret".repeat(100_000));
        let request = app.request(Method::POST, "/file");
        let request = request.json(&serde_json::json!({"name": name, "beneath": beneath}));
        let response: hworks::TestResponse<serde_json::Value> = request.send().await;
        assert_eq!(response.status(), 404);

        let logged = capture.0.lock().unwrap();
        assert!(
            logged.iter().any(|(_, line)| line.contains(expected)),
            "{beneath}"
        );
        assert!(
            !logged.iter().any(|(_, line)| line.contains("secret")),
            "{beneath}"
        );
    }
}

// Each variant reads what is inside before it finds its own key missing.
#[dto]
#[serde(untagged)]
pub enum Again {
    A { inner: Box<Again>, a: u32 },
    B { inner: Box<Again>, b: u32 },
    C { inner: Box<Again>, c: u32 },
    Leaf(String),
}

#[dto]
#[serde(tag = "kind")]
pub enum Chain {
    Link { next: Box<Chain> },
    End,
}

#[dto]
pub struct Inline {
    pub next: Option<Box<Inline>>,
    pub pad: Option<[[[u64; 32]; 32]; 16]>,
}

#[request]
pub struct Limited {
    pub again: Option<Again>,
    pub chain: Option<Chain>,
    pub inline: Option<Box<Inline>>,
}

#[endpoint]
pub struct Limits;

impl Endpoint for Limits {
    type Request = Limited;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/limits").allow_anonymous();
    }

    async fn handle(&self, _: Limited) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[tokio::test]
async fn the_limit_a_request_came_to_is_named() {
    let capture = Capture::default();
    let _guard = tracing::subscriber::set_default(capture.clone());
    let app = TestApp::new(App::new()).await;
    let again = |levels: usize, leaf: &str| {
        let open = r#"{"inner":"#.repeat(levels);
        format!(r#"{open}"{leaf}"{}"#, r#","c":1}"#.repeat(levels))
    };
    // Short enough that the work is that which a short body may always have.
    let retried = again(3, &"x".repeat(4000));
    let deep = again(4, "");
    let chain = format!(
        r#"{}{{"kind":"End"}}{}"#,
        r#"{"kind":"Link","next":"#.repeat(32),
        "}".repeat(32)
    );
    let inline = format!("{}{{}}{}", r#"{"next":"#.repeat(20), "}".repeat(20));
    for (field, value, status) in [
        ("again", retried, 413),
        ("again", deep, 413),
        ("chain", chain, 413),
        ("inline", inline, 400),
    ] {
        let res = app
            .request(Method::POST, "/limits")
            .header("content-type", "application/json")
            .body(format!(r#"{{"{field}":{value}}}"#))
            .send()
            .await;
        assert_eq!(res.status(), status, "{}", res.text());
    }

    let logged = capture.0.lock().unwrap();
    for line in [
        "`Limits`: a request took more than 65536 units of work to read, one for each value and \
         for each byte of text: it may take 16 for each byte it sent that is not white space, and \
         never fewer than 65536. An untagged enum reads a value again for each variant that it \
         tries",
        "`Limits`: a request had untagged enums more than 4 deep inside each other, each of which \
         tries all of its variants again",
        "`Limits`: a request had tagged values more than 32 deep inside each other, each of which \
         is read from a copy of it",
        "`Limits`: a request had values inside each other whose types come to more than 1310720 \
         bytes: box what a type that holds itself keeps inline",
    ] {
        let lines = logged.iter().filter(|(_, m)| m == line);
        assert_eq!(
            lines.map(|(l, _)| *l).collect::<Vec<_>>(),
            [Level::DEBUG],
            "{logged:?}"
        );
    }
}

#[tokio::test]
async fn a_panic_while_mapping_a_sign_in_error_is_a_logged_500() {
    let capture = Capture::default();
    let _guard = tracing::subscriber::set_default(capture.clone());
    let app = App::new()
        .authenticator(Keys)
        .map_error::<KeyStoreDown>(|_| panic!("the mapping is broken"));
    let app = TestApp::new(app).await;
    let res = app
        .request(Method::GET, "/fails")
        .header("x-key", "k")
        .send()
        .await;
    assert_eq!(res.status(), 500);
    assert_eq!(res.problem().detail, None);

    let logged = capture.0.lock().unwrap();
    let line = "500 Internal Server Error: panic in map_error: the mapping is broken";
    assert!(
        logged
            .iter()
            .any(|(l, m)| *l == Level::ERROR && m.contains(line)),
        "{logged:?}"
    );
}

#[tokio::test]
async fn the_start_failures_and_panics_are_logged_to_the_subscriber() {
    let capture = Capture::default();
    let _guard = tracing::subscriber::set_default(capture.clone());
    let app = TestApp::new(App::new()).await;
    for path in ["/fails", "/panics", "/refuses"] {
        let res = app.request(Method::GET, path).send().await;
        assert_eq!(res.status(), 500);
        assert_eq!(res.problem().detail, None, "{path}");
    }

    let logged = capture.0.lock().unwrap();
    for (level, part) in [
        (Level::INFO, "GET /fails"),
        (Level::ERROR, "500 Internal Server Error: the disk is full"),
        (Level::ERROR, "panic: the index is corrupt"),
        (
            Level::ERROR,
            "500 Internal Server Error: the ledger does not balance",
        ),
    ] {
        assert!(
            logged.iter().any(|(l, m)| *l == level && m.contains(part)),
            "{part}: {logged:?}"
        );
    }
}

#[tokio::test]
async fn a_cause_is_logged_once_whatever_the_status_and_is_never_told() {
    let capture = Capture::default();
    let _guard = tracing::subscriber::set_default(capture.clone());
    let app = TestApp::new(App::new()).await;
    for (path, status, detail, cause, line) in [
        (
            "/unreachable",
            503,
            Some("the orders service is unreachable"),
            "connection refused by 10.0.0.7",
            "503 Service Unavailable: the orders service is unreachable: ",
        ),
        (
            "/rejects",
            400,
            Some("the order is not valid"),
            "row 3 has no product",
            "400 Bad Request: the order is not valid: ",
        ),
        (
            "/fails",
            500,
            None,
            "the disk is full",
            "500 Internal Server Error: ",
        ),
    ] {
        let res = app.request(Method::GET, path).send().await;
        assert_eq!(res.status(), status);
        assert_eq!(res.problem().detail.as_deref(), detail, "{path}");
        assert!(!res.text().contains(cause), "{path}: {}", res.text());
        let logged = capture.0.lock().unwrap();
        let lines: Vec<_> = logged.iter().filter(|(_, m)| m.contains(cause)).collect();
        assert_eq!(lines, [&(Level::ERROR, format!("{line}{cause}"))], "{path}");
    }

    let error = ApiError::bad_request("the order is not valid").with_cause("row 3 has no product");
    assert!(format!("{error:?}").contains("row 3 has no product"));
    assert!(!format!("{error}").contains("row 3 has no product"));
}

// serde's text quotes the value it could not take.
const MARKER: &str = "card-4111111111111111";

fn misread() -> serde_json::Error {
    serde_json::from_str::<u32>(&format!("\"{MARKER}\"")).unwrap_err()
}

// An error of the application's own that says serde's text as part of its own.
#[derive(Debug)]
pub struct Unloaded(serde_json::Error);

impl std::fmt::Display for Unloaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the settings cannot be loaded: {}", self.0)
    }
}

impl std::error::Error for Unloaded {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

#[cfg(feature = "sqlite")]
fn from_the_database(how: &str) -> hworks::sea_orm::DbErr {
    use hworks::sea_orm::{DbErr, RuntimeErr, SqlxError};
    match how {
        "column" => DbErr::Json(misread().to_string()),
        _ => {
            let source = Box::new(misread());
            let index = "0".to_owned();
            let error = SqlxError::ColumnDecode { index, source };
            DbErr::Query(RuntimeErr::SqlxError(Arc::new(error)))
        }
    }
}

#[request]
pub struct Misread {
    pub how: String,
}

#[endpoint]
pub struct Misreads;

impl Endpoint for Misreads {
    type Request = Misread;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/misreads/{how}").allow_anonymous();
    }

    async fn handle(&self, req: Misread) -> Result<NoContent> {
        Err(match req.how.as_str() {
            "plain" => misread().into(),
            "wrapped" => Unloaded(misread()).into(),
            "io" => std::io::Error::from(misread()).into(),
            "detail" => ApiError::bad_request(misread().to_string()).with_cause(misread()),
            #[cfg(feature = "sqlite")]
            how => from_the_database(how).into(),
            #[cfg(not(feature = "sqlite"))]
            _ => ApiError::not_found(),
        })
    }
}

#[command]
pub struct Import;

#[command_handler]
pub struct ImportHandler;

impl CommandHandler for ImportHandler {
    type Command = Import;

    async fn handle(&self, _: Import) -> Result<()> {
        Err(Unloaded(misread()).into())
    }
}

#[endpoint]
pub struct MisreadStream;

impl Endpoint for MisreadStream {
    type Request = ();
    type Response = EventStream<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/misreads").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<EventStream<u32>> {
        Ok(EventStream::new("number", |out| async move {
            out.send(serde_json::from_str(&format!("\"{MARKER}\""))?)
                .await
        }))
    }
}

#[tokio::test]
async fn no_log_line_quotes_a_value_serde_met() {
    assert!(misread().to_string().contains(MARKER));
    let capture = Capture::default();
    let _guard = tracing::subscriber::set_default(capture.clone());
    let app = TestApp::new(App::new()).await;
    let place = format!(" at line 1 column {}", MARKER.len() + 2);
    let failed = "500 Internal Server Error: JSON data error";
    let mut cases = vec![
        ("plain", 500, format!("{failed}{place}")),
        ("wrapped", 500, format!("{failed}{place}")),
        ("io", 500, format!("{failed}{place}")),
        (
            "detail",
            400,
            format!("400 Bad Request: JSON data error{place}"),
        ),
    ];
    if cfg!(feature = "sqlite") {
        cases.push(("column", 500, failed.to_owned()));
        cases.push(("decode", 500, format!("{failed}{place}")));
    }
    for (how, status, line) in cases {
        let res = app
            .request(Method::GET, format!("/misreads/{how}"))
            .send()
            .await;
        assert_eq!(res.status(), status, "{how}");
        let mut logged = capture.0.lock().unwrap();
        assert!(logged.contains(&(Level::ERROR, line)), "{how}: {logged:?}");
        assert!(logged.iter().all(|(_, m)| !m.contains(MARKER)), "{how}");
        logged.clear();
    }

    app.jobs().enqueue(Import).await.unwrap();
    app.run_jobs().await;
    {
        let logged = capture.0.lock().unwrap();
        let job = format!("failed: {failed}{place}; it is tried again");
        let said = |(_, m): &(Level, String)| m.contains(&job);
        assert!(logged.iter().any(said), "{logged:?}");
    }

    app.request(Method::GET, "/misreads").send().await;
    let line = format!("the `number` event stream failed: JSON data error{place}");
    let said = async {
        while !capture
            .0
            .lock()
            .unwrap()
            .contains(&(Level::ERROR, line.clone()))
        {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), said)
        .await
        .unwrap_or_else(|_| panic!("{:?}", capture.0.lock().unwrap()));
    let logged = capture.0.lock().unwrap();
    assert!(
        logged.iter().all(|(_, m)| !m.contains(MARKER)),
        "{logged:?}"
    );
}

#[tokio::test]
async fn an_error_given_a_cause_is_not_mapped_into_another() {
    let app = App::new().map_error::<std::io::Error>(|_| ApiError::conflict("mapped"));
    let app = TestApp::new(app).await;
    let mapped = app.request(Method::GET, "/fails").send().await;
    assert_eq!(mapped.status(), 409);
    let kept = app.request(Method::GET, "/unreachable").send().await;
    assert_eq!(kept.status(), 503);
}
