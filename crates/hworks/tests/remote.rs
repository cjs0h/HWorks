#![cfg(feature = "remote")]
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
use hworks::StartOptions;
use hworks::axum::body::Body;
use hworks::axum::http::Request;
use hworks::http::Method;
use hworks::prelude::*;
use hworks::{
    CommandStream, Phase, Remote, RemoteFailure, RemoteServer, Setting, StatusCode, TestResponse,
    remote_failure,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use tokio_rustls::rustls::crypto::{CryptoProvider, aws_lc_rs};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::server::Acceptor;
use tokio_rustls::rustls::{CipherSuite, NamedGroup, ServerConfig, SignatureScheme};
use tokio_rustls::{LazyConfigAcceptor, TlsAcceptor};
use tower::ServiceExt;

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod databases;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
use databases::on_every_database;
#[cfg(all(
    target_os = "linux",
    any(feature = "sqlite", feature = "postgres", feature = "mysql")
))]
mod preload;

const KEY: &str = "0123456789abcdef-0123456789abcdef";
const OTHER_KEY: &str = "ffffffffffffffffffffffffffffffff";

const CALL_FULL_NAME: &str = "/_hworks/remote/commands/FullName";
const CLAIM: &str = "/_hworks/remote/events/claim";
const ROUTES: [&str; 6] = [
    CALL_FULL_NAME,
    "/_hworks/remote/streams/Count",
    "/_hworks/remote/queued/FullName",
    CLAIM,
    "/_hworks/remote/events/renew",
    "/_hworks/remote/events/confirm",
];

async fn within<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), work)
        .await
        .expect("it did not happen in time")
}

async fn until(mut done: impl FnMut() -> bool) {
    within(async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

async fn sleep(millis: u64) {
    tokio::time::sleep(Duration::from_millis(millis)).await;
}

// What HWorks logs.
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
// Every line of every target, with all that it says.
static EVERY_LINE: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;

impl tracing::Subscriber for Capture {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(String, String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
                self.1.push_str(&format!(" {}={value:?}", field.name()));
            }
        }
        let mut fields = Fields(String::new(), String::new());
        event.record(&mut fields);
        if event.metadata().target() == "hworks" {
            LINES.lock().unwrap().push(fields.0);
        }
        EVERY_LINE.lock().unwrap().push(fields.1);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

fn capture_logs() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| tracing::subscriber::set_global_default(Capture).unwrap());
}

fn logged(part: &str) -> usize {
    let lines = LINES.lock().unwrap();
    lines.iter().filter(|line| line.contains(part)).count()
}

fn cause(error: &ApiError) -> String {
    error.cause().map(ToString::to_string).unwrap_or_default()
}

fn bare() -> App {
    App::new().without_discovery()
}

// What the handlers of an application saw, shared with the test.
#[derive(Clone, Default)]
pub struct Journal(Arc<Mutex<Vec<String>>>);

impl Journal {
    fn write(&self, line: impl Into<String>) {
        self.0.lock().unwrap().push(line.into());
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[command(result = String)]
pub struct FullName {
    pub first: String,
    pub last: String,
}

#[command_handler]
pub struct FullNameHandler;

impl CommandHandler for FullNameHandler {
    type Command = FullName;

    async fn handle(&self, command: FullName) -> Result<String> {
        Ok(format!("{} {}", command.first, command.last))
    }
}

// As another application knows it, which does not fit.
#[command(name = "FullName", result = String)]
pub struct WrongShape {
    pub id: u32,
}

#[derive(Debug)]
pub struct Missing;

impl fmt::Display for Missing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the row is missing")
    }
}

impl std::error::Error for Missing {}

#[command(result = u32)]
pub struct Fail {
    pub how: String,
    pub note: String,
}

fn fail(how: &str) -> Fail {
    Fail {
        how: how.into(),
        note: "NOTE-OF-THE-PAYLOAD".into(),
    }
}

#[command_handler]
pub struct FailHandler;

impl CommandHandler for FailHandler {
    type Command = Fail;

    async fn handle(&self, command: Fail) -> Result<u32> {
        Err(match command.how.as_str() {
            "invalid" => ApiError::invalid("email", "is already registered"),
            "conflict" => ApiError::conflict("try later"),
            "coded" => ApiError::conflict("try later").with_code("too_early"),
            "unauthorized" => ApiError::unauthorized(),
            "missing" => Missing.into(),
            "panic" => panic!("the secret cause"),
            "internal" => ApiError::internal("the secret cause"),
            "unavailable" => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "come back"),
            "no-error" => ApiError::new(StatusCode::OK, "the secret cause"),
            _ => return Ok(7),
        })
    }
}

#[command_middleware]
pub struct Note {
    journal: Journal,
}

impl CommandMiddleware for Note {
    async fn run(&self, command: &str, next: CommandNext) -> Result<CommandOutcome> {
        self.journal.write(command);
        Ok(next.run().await)
    }
}

// Lets nothing through that is named "Count".
#[command_middleware]
pub struct Closed;

impl CommandMiddleware for Closed {
    async fn run(&self, command: &str, next: CommandNext) -> Result<CommandOutcome> {
        match command {
            "Count" => Err(ApiError::conflict("closed")),
            _ => Ok(next.run().await),
        }
    }
}

#[command(stream = u32)]
pub struct Count {
    pub to: u32,
    pub fail_at: Option<u32>,
}

#[command_handler]
pub struct CountHandler;

impl StreamHandler for CountHandler {
    type Command = Count;

    async fn handle(&self, command: Count, out: Sender<u32>) -> Result<()> {
        for number in 0..command.to {
            if command.fail_at == Some(number) {
                return Err(ApiError::conflict("stopped there"));
            }
            out.send(number).await?;
        }
        Ok(())
    }
}

// How far a handler got, and whether it has ended.
#[derive(Clone, Default)]
pub struct Progress {
    sent: Arc<AtomicUsize>,
    ended: Arc<AtomicBool>,
}

impl Progress {
    fn sent(&self) -> usize {
        self.sent.load(Ordering::SeqCst)
    }

    fn ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }
}

struct Ending(Progress);

impl Drop for Ending {
    fn drop(&mut self) {
        self.0.ended.store(true, Ordering::SeqCst);
    }
}

// Items of 64 KB, so that few of them fill what lies between the two applications.
#[command(stream = String)]
pub struct Flood {
    pub items: u32,
}

#[command_handler]
pub struct FloodHandler {
    progress: Progress,
}

impl StreamHandler for FloodHandler {
    type Command = Flood;

    async fn handle(&self, command: Flood, out: Sender<String>) -> Result<()> {
        let _ending = Ending(self.progress.clone());
        let item = "x".repeat(64 * 1024);
        for _ in 0..command.items {
            out.send(item.clone()).await?;
            self.progress.sent.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

// Sends one item, and then another one much later or never.
#[command(stream = u32)]
pub struct Quiet {
    pub millis: Option<u64>,
}

#[command_handler]
pub struct QuietHandler {
    progress: Progress,
}

impl StreamHandler for QuietHandler {
    type Command = Quiet;

    async fn handle(&self, command: Quiet, out: Sender<u32>) -> Result<()> {
        let _ending = Ending(self.progress.clone());
        out.send(0).await?;
        match command.millis {
            Some(millis) => sleep(millis).await,
            None => std::future::pending().await,
        }
        out.send(1).await?;
        Ok(())
    }
}

#[event]
pub struct OrderPlaced {
    pub id: u32,
}

// Another event than `OrderPlaced`: its name differs, if only in case.
#[event(name = "orderplaced")]
pub struct Quietly {
    pub id: u32,
}

#[event]
pub struct OrderCancelled {
    pub id: u32,
}

#[event]
pub struct Parcel {
    pub content: String,
}

#[event]
pub struct OrderShipped {
    pub id: u32,
}

#[event]
pub struct Bulky {
    pub content: String,
}

#[event]
pub struct Rejected {
    pub id: u32,
}

#[event_handler]
pub struct Rejects;

impl EventHandler for Rejects {
    type Event = Rejected;

    async fn handle(&self, _: &Rejected) -> Result<()> {
        Err(ApiError::conflict("never"))
    }
}

#[command(result = u32)]
pub struct Broken {
    pub conflict: bool,
}

#[command_handler]
pub struct BrokenHandler;

impl CommandHandler for BrokenHandler {
    type Command = Broken;

    async fn handle(&self, command: Broken) -> Result<u32> {
        Err(match command.conflict {
            true => ApiError::conflict("broken"),
            false => ApiError::internal("broken"),
        })
    }
}

// What a subscriber's handlers did, and how they are to behave.
#[derive(Clone, Default)]
pub struct Inbox(Arc<InboxState>);

#[derive(Default)]
struct InboxState {
    // Every time a handler ran, and the ids of those that succeeded.
    runs: Mutex<Vec<u32>>,
    done: Mutex<Vec<u32>>,
    // How often an id is still to fail.
    failures: Mutex<HashMap<u32, u32>>,
    // The first run for this id waits to be let go.
    stuck: Mutex<Option<u32>>,
    go: Notify,
    // How many of those that waited were stopped there.
    cut_off: AtomicUsize,
}

// Counts when it is dropped, which a handler does not get to if it is stopped while it waits.
struct CutOff<'a>(&'a AtomicUsize);

impl Drop for CutOff<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl Inbox {
    fn runs(&self) -> Vec<u32> {
        self.0.runs.lock().unwrap().clone()
    }

    fn done(&self) -> Vec<u32> {
        self.0.done.lock().unwrap().clone()
    }

    fn sorted(&self) -> Vec<u32> {
        let mut done = self.done();
        done.sort_unstable();
        done
    }

    fn has(&self, id: u32) -> bool {
        self.done().contains(&id)
    }

    fn fail(&self, id: u32, times: u32) {
        self.0.failures.lock().unwrap().insert(id, times);
    }

    async fn record(&self, id: u32) -> Result<()> {
        self.0.runs.lock().unwrap().push(id);
        let stuck = self.0.stuck.lock().unwrap().take_if(|stuck| *stuck == id);
        if stuck.is_some() {
            let cut_off = CutOff(&self.0.cut_off);
            self.0.go.notified().await;
            std::mem::forget(cut_off);
        }
        if let Some(times) = self.0.failures.lock().unwrap().get_mut(&id)
            && *times > 0
        {
            *times -= 1;
            return Err(ApiError::conflict("not yet"));
        }
        self.0.done.lock().unwrap().push(id);
        Ok(())
    }
}

#[event_handler]
pub struct Placed {
    inbox: Inbox,
}

impl EventHandler for Placed {
    type Event = OrderPlaced;

    async fn handle(&self, event: &OrderPlaced) -> Result<()> {
        self.inbox.record(event.id).await
    }
}

#[event_handler]
pub struct Cancelled {
    inbox: Inbox,
}

impl EventHandler for Cancelled {
    type Event = OrderCancelled;

    async fn handle(&self, event: &OrderCancelled) -> Result<()> {
        self.inbox.record(1000 + event.id).await
    }
}

// A second handler of the same event, which never fails.
#[event_handler]
pub struct Audited {
    journal: Journal,
}

impl EventHandler for Audited {
    type Event = OrderPlaced;

    async fn handle(&self, event: &OrderPlaced) -> Result<()> {
        self.journal.write(format!("audited {}", event.id));
        Ok(())
    }
}

fn placed(id: u32) -> OrderPlaced {
    OrderPlaced { id }
}

// An application that handles the commands of these tests.
fn handlers() -> App {
    bare()
        .service(Journal::default())
        .service(Progress::default())
        .command_handler::<FullNameHandler>()
        .command_handler::<CountHandler>()
        .command_handler::<FloodHandler>()
        .command_handler::<QuietHandler>()
}

fn served_commands() -> RemoteServer {
    RemoteServer::new(KEY)
        .command::<FullName>()
        .command::<Count>()
        .command::<Flood>()
        .command::<Quiet>()
}

// An application that serves them.
fn server() -> App {
    handlers().remote_server(served_commands().event::<OrderPlaced>())
}

// An application that sends them to `url`.
fn client_of(url: &str) -> App {
    bare().remote(remote_to(url))
}

fn remote_to(url: &str) -> Remote {
    Remote::new(url, KEY)
        .command::<FullName>()
        .command::<Count>()
        .command::<Flood>()
        .command::<Quiet>()
}

fn publisher(events: RemoteServer) -> App {
    bare().remote_server(events)
}

fn publishes() -> RemoteServer {
    RemoteServer::new(KEY)
        .event::<OrderPlaced>()
        .event::<OrderCancelled>()
}

fn subscriber(url: &str, inbox: &Inbox, name: &str) -> App {
    bare()
        .service(inbox.clone())
        .event_handler::<Placed>()
        .remote(Remote::new(url, KEY).subscribe::<OrderPlaced>(name))
}

// A subscriber that is linked to `server`, without a socket.
async fn linked(server: &TestApp, inbox: &Inbox, name: &str) -> TestApp {
    let client = TestApp::new(subscriber("http://publisher.test", inbox, name)).await;
    client.link(server).await;
    client
}

fn john() -> FullName {
    FullName {
        first: "john".into(),
        last: "snow".into(),
    }
}

// An application served on a real socket.
struct Served {
    url: String,
    address: SocketAddr,
    bus: Bus,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Served {
    async fn stop(self) {
        let _ = self.stop.send(());
        within(self.task).await.unwrap();
    }
}

async fn serve(app: App) -> Served {
    serve_on(app, TcpListener::bind("127.0.0.1:0").await.unwrap()).await
}

async fn serve_on(app: App, listener: TcpListener) -> Served {
    // Before an application that is served sets up logging of its own: the process has one.
    capture_logs();
    let address = listener.local_addr().unwrap();
    let started = Arc::new(OnceLock::new());
    let slot = started.clone();
    let app = app.on_start(Phase::AfterServices, |startup| async move {
        let _ = slot.set(startup.get::<Bus>()?);
        Ok(())
    });
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        app.serve_listener(listener, async {
            let _ = stopped.await;
        })
        .await
        .expect("the application serves");
    });
    until(|| started.get().is_some()).await;
    Served {
        url: format!("http://{address}"),
        address,
        bus: started.get().unwrap().clone(),
        stop,
        task,
    }
}

// A port that refuses connections, as one where nothing runs. It is that of the client's end
// of a connection, so it stays taken while the connection lives and no other test is handed it.
async fn refusing_port() -> ((TcpListener, TcpStream), SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap());
    let client = client.await.unwrap();
    let address = client.local_addr().unwrap();
    ((listener, client), address)
}

// A port that can be listened on later, and stays taken until then. Meanwhile connections to it
// are refused by Linux and get no answer from macOS.
fn held_port() -> (TcpSocket, SocketAddr) {
    let socket = TcpSocket::new_v4().unwrap();
    // So that the address can be taken again after what listened on it has stopped.
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let address = socket.local_addr().unwrap();
    (socket, address)
}

// A server that is not HWorks, and answers as a test wants.
#[derive(Clone)]
enum Behaviour {
    // Reads, and never answers.
    Silent,
    // Closes the connection without an answer.
    Close,
    // Answers these bytes and closes.
    Answer(Vec<u8>),
    // Answers these bytes and keeps the connection open.
    Stall(Vec<u8>),
    // Answers these bytes to every request of a connection.
    Keep(Vec<u8>),
    // Answers with what goes with the first path that the request line names, and closes.
    ByPath(Vec<(&'static str, Vec<u8>)>),
}

struct Fake {
    url: String,
    connections: Arc<AtomicUsize>,
}

impl Fake {
    async fn start(behaviour: Behaviour) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(answer(stream, behaviour.clone()));
            }
        });
        Self { url, connections }
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

async fn answer(mut stream: TcpStream, behaviour: Behaviour) {
    if matches!(behaviour, Behaviour::Silent) {
        let mut read = [0; 1024];
        while stream.read(&mut read).await.is_ok_and(|n| n > 0) {}
        return;
    }
    let Some(request) = request(&mut stream).await else {
        return;
    };
    match behaviour {
        Behaviour::Answer(bytes) => {
            let _ = stream.write_all(&bytes).await;
            let _ = stream.shutdown().await;
        }
        Behaviour::Stall(bytes) => {
            let _ = stream.write_all(&bytes).await;
            std::future::pending::<()>().await;
        }
        Behaviour::Keep(bytes) => {
            while stream.write_all(&bytes).await.is_ok()
                && self::request(&mut stream).await.is_some()
            {}
        }
        Behaviour::ByPath(answers) => {
            let line = request.lines().next().unwrap_or_default();
            if let Some((_, bytes)) = answers.iter().find(|(path, _)| line.contains(path)) {
                let _ = stream.write_all(bytes).await;
                let _ = stream.shutdown().await;
            }
        }
        Behaviour::Silent | Behaviour::Close => {}
    }
}

// A whole request, or closing would reset the connection.
async fn request(stream: &mut TcpStream) -> Option<String> {
    let mut request = Vec::new();
    let mut read = [0; 1024];
    loop {
        let Ok(count @ 1..) = stream.read(&mut read).await else {
            return None;
        };
        request.extend_from_slice(&read[..count]);
        let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
        let Some(head) = text.find("\r\n\r\n") else {
            continue;
        };
        let length = text[..head]
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if request.len() >= head + 4 + length {
            return Some(String::from_utf8_lossy(&request).into_owned());
        }
    }
}

// An HTTP answer as a remote route would give it, when `marked`.
fn http(status: &str, marked: bool, body: &str) -> Vec<u8> {
    let mark = if marked { "hworks-remote: 1\r\n" } else { "" };
    format!(
        "HTTP/1.1 {status}\r\n{mark}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

// An answer whose length is not said, which ends when the connection does.
fn open_answer(body: &str) -> Vec<u8> {
    format!("HTTP/1.1 200 OK\r\nhworks-remote: 1\r\nconnection: close\r\n\r\n{body}").into_bytes()
}

async fn post(
    app: &TestApp,
    path: &str,
    key: &str,
    body: impl Into<Vec<u8>>,
) -> TestResponse<Value> {
    app.request(Method::POST, path)
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
}

async fn call(app: &TestApp, path: &str, body: Value) -> TestResponse<Value> {
    post(app, path, KEY, serde_json::to_vec(&body).unwrap()).await
}

fn claim_body(name: &str, events: &[&str], max: u32, wait_ms: u64) -> Value {
    json!({"subscriber": name, "events": events, "max": max, "wait_ms": wait_ms})
}

// What a subscriber `name` gets of `events` right now.
async fn claim(app: &TestApp, name: &str, events: &[&str], max: u32) -> Vec<Value> {
    let response = call(app, CLAIM, claim_body(name, events, max, 0)).await;
    assert_eq!(response.status(), 200, "{}", response.text());
    assert_eq!(response.header("hworks-remote"), Some("1"));
    let text = response.text();
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

async fn take(app: &TestApp, name: &str) -> Vec<Value> {
    claim(app, name, &["OrderPlaced"], 16).await
}

fn ids(deliveries: &[Value]) -> Vec<u64> {
    deliveries
        .iter()
        .map(|one| one["payload"]["id"].as_u64().unwrap())
        .collect()
}

// Renews or confirms, and says whether that changed anything.
async fn tell(app: &TestApp, what: &str, name: &str, delivery: &Value) -> bool {
    let body = json!({"subscriber": name, "id": delivery["id"], "claim": delivery["claim"]});
    let response = call(app, &format!("/_hworks/remote/events/{what}"), body).await;
    assert_eq!(response.status(), 200, "{}", response.text());
    response.json()["done"].as_bool().unwrap()
}

#[tokio::test]
async fn every_route_wants_the_key_before_anything_else() {
    let app = TestApp::new(server()).await;
    for route in ROUTES {
        let missing = app
            .request(Method::POST, route)
            .body("not even JSON")
            .send()
            .await;
        assert_eq!(missing.status(), 401, "{route}");
        for credentials in [
            format!("Bearer {OTHER_KEY}"),
            format!("Bearer {KEY}x"),
            format!("Bearer {}", &KEY[1..]),
            format!("bearer {KEY}"),
            format!("Basic {KEY}"),
            "Bearer ".to_owned(),
            KEY.to_owned(),
        ] {
            let wrong = app
                .request(Method::POST, route)
                .header("authorization", credentials)
                .body("not even JSON")
                .send()
                .await;
            assert_eq!(wrong.status(), 401, "{route}");
            // A wrong key is told no more than no key.
            assert_eq!(wrong.bytes(), missing.bytes(), "{route}");
            assert_eq!(wrong.header("hworks-remote"), None);
        }
    }
    let unknown = app
        .request(Method::POST, "/_hworks/remote/commands/Nope")
        .send()
        .await;
    assert_eq!(unknown.status(), 401);
    let right = call(&app, CALL_FULL_NAME, json!(john_json())).await;
    assert_eq!(right.status(), 200, "{}", right.text());
}

fn john_json() -> Value {
    json!({"first": "john", "last": "snow"})
}

#[tokio::test]
async fn the_body_of_a_call_without_the_key_is_never_read() {
    let app = TestApp::new(server()).await;
    for route in ROUTES {
        let read = Arc::new(AtomicBool::new(false));
        let flag = read.clone();
        let body = Body::from_stream(futures_util::stream::once(async move {
            flag.store(true, Ordering::SeqCst);
            Ok::<_, std::io::Error>(vec![b'{'])
        }));
        let request = Request::post(route)
            .header("authorization", format!("Bearer {OTHER_KEY}"))
            .body(body)
            .unwrap();
        let response = app.router().oneshot(request).await.unwrap();
        assert_eq!(response.status(), 401, "{route}");
        assert!(!read.load(Ordering::SeqCst), "{route}");
    }
}

#[tokio::test]
async fn the_remote_routes_are_not_in_the_openapi_document() {
    let app = server()
        .openapi("Orders", "1")
        .endpoint::<fixture_alpha::Ping>();
    let app = TestApp::new(app).await;
    let served = app.request(Method::GET, "/openapi.json").send().await;
    assert_eq!(served.status(), 200);
    let paths = served.json()["paths"].as_object().unwrap().clone();
    assert_eq!(paths.keys().collect::<Vec<_>>(), ["/alpha"]);
    assert!(!served.text().contains("_hworks"));
}

#[tokio::test]
async fn only_listed_names_are_reached() {
    capture_logs();
    // `Fail` is handled here, but not listed.
    let app = TestApp::new(server().command_handler::<FailHandler>()).await;
    let body = json!({"how": "ok", "note": ""});
    let unlisted = call(&app, "/_hworks/remote/commands/Fail", body.clone()).await;
    assert_eq!(unlisted.status(), 404);
    assert_eq!(unlisted.header("hworks-remote"), None);
    let long = "n".repeat(60_000);
    let too_long = format!("Full{}", "e".repeat(200));
    for name in [
        "Nope",
        "fullname",
        "..",
        "%2e%2e",
        "Full%00Name",
        &too_long,
        &long,
    ] {
        for kind in ["commands", "streams", "queued"] {
            let path = format!("/_hworks/remote/{kind}/{name}");
            let response = call(&app, &path, body.clone()).await;
            assert_eq!(response.status(), 404, "{path}");
            assert_eq!(response.bytes(), unlisted.bytes(), "{path}");
        }
    }
    let response = call(&app, "/_hworks/remote/streams/Fail", body.clone()).await;
    assert_eq!(response.bytes(), unlisted.bytes());

    // A long name is cut where it is logged. Only one line a second is written, so each of
    // these has an application of its own.
    let cut = format!("remote call `{}` failed: 404 Not Found", "n".repeat(64));
    let fresh = TestApp::new(server()).await;
    let path = format!("/_hworks/remote/commands/{long}");
    assert_eq!(call(&fresh, &path, body).await.status(), 404);
    assert_eq!(logged(&cut), 1);
    assert_eq!(logged(&"n".repeat(65)), 0);

    let response = call(
        &app,
        CLAIM,
        claim_body("billing", &["OrderCancelled"], 1, 0),
    )
    .await;
    assert_eq!(response.status(), 404);
    let long_event = "v".repeat(60_000);
    let response = call(&app, CLAIM, claim_body("billing", &[&long_event], 1, 0)).await;
    assert_eq!(response.status(), 404);
    assert_eq!(logged(&"v".repeat(65)), 0);
    // And what a name holds does not end its line.
    let fresh = TestApp::new(server()).await;
    let response = call(&fresh, CLAIM, claim_body("billing", &["two\nlines"], 1, 0)).await;
    assert_eq!(response.status(), 404);
    assert_eq!(logged("no event `two\\nlines` is published here"), 1);
    assert_eq!(logged("two\nlines"), 0);
}

// The rest of what was sent is not read, so the connection ends with the answer.
#[tokio::test]
async fn an_answer_to_what_is_turned_away_says_that_the_connection_ends() {
    let app = TestApp::new(publisher(publishes().max_body(100))).await;
    let large = vec![b' '; 101];
    for (status, path, key) in [
        (413, CLAIM, KEY),
        (401, CLAIM, OTHER_KEY),
        (404, CALL_FULL_NAME, KEY),
    ] {
        let response = post(&app, path, key, large.clone()).await;
        assert_eq!(response.status(), status);
        assert_eq!(response.header("connection"), Some("close"), "{status}");
    }
    let body = claim_body("billing", &["OrderPlaced"], 1, 0);
    let response = call(&app, CLAIM, body).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.header("connection"), None);
}

#[tokio::test]
async fn what_a_caller_sends_is_bounded() {
    let app = TestApp::new(server()).await;
    // 2 MB unless set.
    let large = vec![b' '; 2 * 1024 * 1024 + 1];
    for route in ROUTES {
        let response = post(&app, route, KEY, large.clone()).await;
        assert_eq!(response.status(), 413, "{route}");
    }
    let name = "a".repeat(1024 * 1024);
    let response = call(&app, CALL_FULL_NAME, json!({"first": name, "last": "b"})).await;
    assert_eq!(response.status(), 200);

    let small = publisher(publishes().max_body(100));
    let small = TestApp::new(small).await;
    let response = call(&small, CLAIM, claim_body("billing", &["OrderPlaced"], 1, 0)).await;
    assert_eq!(response.status(), 200, "{}", response.text());
    let name = "n".repeat(64);
    let response = call(&small, CLAIM, claim_body(&name, &["OrderPlaced"], 1, 0)).await;
    assert_eq!(response.status(), 413);

    // Nesting deeper than serde_json reads is refused, not followed.
    let deep = format!("{}{}", "[".repeat(200_000), "]".repeat(200_000));
    for route in ROUTES {
        let response = post(&app, route, KEY, deep.clone()).await;
        assert_eq!(response.status(), 400, "{route}");
    }
}

#[tokio::test]
async fn a_subscriber_name_is_checked_before_it_is_used() {
    let app = TestApp::new(publisher(publishes())).await;
    let long = "s".repeat(65);
    for name in ["", "a b", "a/b", "a,b", "é", "a\n", &long] {
        let response = call(&app, CLAIM, claim_body(name, &["OrderPlaced"], 1, 0)).await;
        assert_eq!(response.status(), 400, "{name:?}");
        for what in ["renew", "confirm"] {
            let body = json!({"subscriber": name, "id": 1, "claim": "0".repeat(32)});
            let path = format!("/_hworks/remote/events/{what}");
            assert_eq!(call(&app, &path, body).await.status(), 400, "{name:?}");
        }
    }
    for name in ["a", "Billing.worker-1_2", &"s".repeat(64)] {
        assert!(take(&app, name).await.is_empty());
    }
    for id in [json!("1"), json!(1.5), json!(u64::MAX), Value::Null] {
        let body = json!({"subscriber": "a", "id": id, "claim": "0".repeat(32)});
        let response = call(&app, "/_hworks/remote/events/confirm", body).await;
        assert_eq!(response.status(), 400, "{id}");
    }
    // A claim is 32 hex digits.
    let body = json!({"subscriber": "a", "id": 1, "claim": "0".repeat(10_000)});
    let response = call(&app, "/_hworks/remote/events/confirm", body).await;
    assert_eq!(response.status(), 400);
}

#[tokio::test]
async fn the_key_is_never_shown() {
    capture_logs();
    let server = RemoteServer::new(KEY).command::<FullName>();
    let remote = Remote::new("http://orders.test", KEY).command::<FullName>();
    assert!(!format!("{server:?}").contains(KEY));
    assert!(!format!("{remote:?}").contains(KEY));

    let short = "a-short-secret";
    let app = handlers().remote_server(RemoteServer::new(short).command::<FullName>());
    let error = app.into_router().await.expect_err("it must not start");
    assert!(error.to_string().contains("32 bytes"), "{error}");
    assert!(!error.to_string().contains(short), "{error}");
    let fallback = Env("HWORKS_TEST_UNSET_REMOTE_KEY").or(short);
    let app = bare().remote(Remote::new("http://a.test", fallback).command::<FullName>());
    let error = app.into_router().await.expect_err("it must not start");
    assert!(error.to_string().contains("32 bytes"), "{error}");
    assert!(!error.to_string().contains(short), "{error}");

    let app = TestApp::new(self::server()).await;
    let client = TestApp::new(client_of("http://unused.test")).await;
    client.link(&app).await;
    client.bus().send(john()).await.unwrap();
    post(&app, CALL_FULL_NAME, OTHER_KEY, "{}").await;
    post(&app, CALL_FULL_NAME, KEY, "{}").await;
    assert_eq!(logged(KEY), 0);
    assert_eq!(logged(OTHER_KEY), 0);
    assert_eq!(logged(short), 0);
}

#[tokio::test]
async fn send_runs_the_command_where_it_is_handled() {
    let journal = Journal::default();
    let app = bare()
        .service(journal.clone())
        .command_middleware::<Note>()
        .command_handler::<FullNameHandler>()
        .command_handler::<FailHandler>()
        .map_error(|_: Missing| ApiError::not_found())
        .remote_server(
            RemoteServer::new(KEY)
                .command::<FullName>()
                .command::<Fail>(),
        );
    let server = serve(app).await;
    let client = bare().remote(
        Remote::new(server.url.as_str(), KEY)
            .command::<FullName>()
            .command::<Fail>(),
    );
    let client = TestApp::new(client).await;

    assert_eq!(client.bus().send(john()).await.unwrap(), "john snow");
    assert_eq!(journal.take(), ["FullName"], "the server's middleware ran");
    assert_eq!(client.bus().send(fail("ok")).await.unwrap(), 7);

    let error = client.bus().send(fail("invalid")).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error.detail(), None);
    assert_eq!(
        error.errors().get("email").unwrap(),
        ["is already registered"]
    );
    let error = client.bus().send(fail("conflict")).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::CONFLICT);
    assert_eq!(error.detail(), Some("try later"));
    let error = client.bus().send(fail("unauthorized")).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::UNAUTHORIZED);
    let error = client.bus().send(fail("missing")).await.unwrap_err();
    assert_eq!(
        error.status(),
        StatusCode::NOT_FOUND,
        "App::map_error applies"
    );
    let error = client.bus().send(fail("unavailable")).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(error.detail(), Some("come back"));
    server.stop().await;
}

#[tokio::test]
async fn a_failure_of_the_server_reaches_the_caller_without_detail() {
    capture_logs();
    let app = bare()
        .command_handler::<FailHandler>()
        .remote_server(RemoteServer::new(KEY).command::<Fail>());
    let server = serve(app).await;
    let client = bare().remote(Remote::new(server.url.as_str(), KEY).command::<Fail>());
    let client = TestApp::new(client).await;
    for how in ["panic", "internal", "no-error"] {
        let error = client.bus().send(fail(how)).await.unwrap_err();
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR, "{how}");
        assert_eq!(error.detail(), None, "{how}");
        assert!(!cause(&error).contains("secret"), "{}", cause(&error));
        assert!(cause(&error).contains(&server.url), "{}", cause(&error));
        // The server says one failure of a command a second.
        if how == "panic" {
            sleep(1100).await;
        }
    }
    // The server says what happened, with the name, and never what was sent.
    let failed = "remote call `Fail` failed: 500 Internal Server Error";
    assert!(logged(&format!("{failed}: panic: the secret cause")) >= 1);
    assert!(logged(&format!("{failed}: the secret cause")) >= 1);
    client.bus().send(fail("conflict")).await.unwrap_err();
    assert!(logged("remote call `Fail` failed: 409 Conflict: try later") >= 1);
    assert_eq!(logged("NOTE-OF-THE-PAYLOAD"), 0);
    server.stop().await;
}

#[tokio::test]
async fn a_call_that_does_not_fit_is_refused_and_logged() {
    capture_logs();
    let server = serve(server()).await;
    let client = bare().remote(Remote::new(server.url.as_str(), KEY).command::<WrongShape>());
    let client = TestApp::new(client).await;
    let error = client
        .bus()
        .send(WrongShape { id: 3_141_592_653 })
        .await
        .unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(cause(&error).contains("same type"), "{}", cause(&error));
    let refused = "remote call `FullName` failed: 400 Bad Request: the payload is not a valid";
    assert!(logged(refused) >= 1);
    assert_eq!(logged("3141592653"), 0);
    server.stop().await;
}

#[tokio::test]
async fn an_error_arrives_whole_from_an_application_with_a_shape_of_its_own() {
    let app = bare()
        .command_handler::<FailHandler>()
        .error_body(|problem: Problem| problem.title)
        .remote_server(RemoteServer::new(KEY).command::<Fail>());
    let server = serve(app).await;
    let client = bare().remote(Remote::new(server.url.as_str(), KEY).command::<Fail>());
    let client = TestApp::new(client).await;
    let error = client.bus().send(fail("coded")).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::CONFLICT);
    assert_eq!(error.code(), Some("too_early"));
    assert_eq!(error.detail(), Some("try later"));
    server.stop().await;
}

// Its own way of reading a number goes wrong.
#[command(result = u32)]
pub struct Explosive {
    #[serde(deserialize_with = "explode")]
    pub value: u32,
}

fn explode<'de, D: serde::Deserializer<'de>>(_: D) -> std::result::Result<u32, D::Error> {
    panic!("this decoder panics")
}

#[command_handler]
pub struct ExplosiveHandler;

impl CommandHandler for ExplosiveHandler {
    type Command = Explosive;

    async fn handle(&self, command: Explosive) -> Result<u32> {
        Ok(command.value)
    }
}

#[tokio::test]
async fn a_decoder_that_panics_refuses_the_call_and_nothing_more() {
    let app = handlers()
        .command_handler::<ExplosiveHandler>()
        .remote_server(served_commands().command::<Explosive>());
    let server = serve(app).await;
    let client =
        client_of(&server.url).remote(Remote::new(server.url.as_str(), KEY).command::<Explosive>());
    let client = TestApp::new(client).await;
    let error = client.bus().send(Explosive { value: 1 }).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(cause(&error).contains("same type"), "{}", cause(&error));
    assert_eq!(client.bus().send(john()).await.unwrap(), "john snow");
    server.stop().await;
}

#[tokio::test]
async fn a_wrong_key_or_an_unlisted_command_is_an_error_without_detail() {
    let server = serve(server().command_handler::<FailHandler>()).await;
    let wrong = bare().remote(Remote::new(server.url.as_str(), OTHER_KEY).command::<FullName>());
    let wrong = TestApp::new(wrong).await;
    let error = wrong.bus().send(john()).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        cause(&error).contains("rejected the key"),
        "{}",
        cause(&error)
    );

    let unlisted = bare().remote(Remote::new(server.url.as_str(), KEY).command::<Fail>());
    let unlisted = TestApp::new(unlisted).await;
    let error = unlisted.bus().send(fail("ok")).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        cause(&error).contains("does not serve"),
        "{}",
        cause(&error)
    );
    server.stop().await;
}

#[tokio::test]
async fn a_server_that_is_down_is_tried_again_and_then_given_up() {
    let (_held, address) = refusing_port().await;
    let url = format!("http://{address}");
    let client = TestApp::new(client_of(&url)).await;
    let started = Instant::now();
    let error = within(client.bus().send(john())).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        cause(&error).contains("cannot connect to"),
        "{}",
        cause(&error)
    );
    // Three more tries, 100, 200 and 400 ms apart.
    assert!(started.elapsed() >= Duration::from_millis(700));
    let command = Count {
        to: 1,
        fail_at: None,
    };
    let error = within(client.bus().stream(command)).await.err().unwrap();
    assert!(
        cause(&error).contains("cannot connect to"),
        "{}",
        cause(&error)
    );
}

#[tokio::test]
async fn a_server_that_comes_up_meanwhile_is_reached() {
    capture_logs();
    let (socket, address) = held_port();
    let url = format!("http://{address}");
    let client = TestApp::new(client_of(&url)).await;
    let bus = client.bus();
    let refused = format!("cannot connect to {url}, trying again");
    let before = logged(&refused);
    let sending = tokio::spawn(async move { bus.send(john()).await });
    until(|| logged(&refused) > before).await;
    // From here on connections wait to be taken.
    let server = serve_on(server(), socket.listen(64).unwrap()).await;
    assert_eq!(within(sending).await.unwrap().unwrap(), "john snow");
    server.stop().await;
}

#[tokio::test]
async fn connecting_has_a_time_limit_of_its_own() {
    // It takes the connection, and then TLS never starts.
    let fake = Fake::start(Behaviour::Silent).await;
    let url = fake.url.replace("http://", "https://");
    let remote = Remote::new(url, KEY)
        .command::<FullName>()
        .connect_timeout(Duration::from_millis(200));
    let client = TestApp::new(bare().remote(remote)).await;
    let error = within(client.bus().send(john())).await.unwrap_err();
    assert!(
        cause(&error).contains("cannot connect to"),
        "{}",
        cause(&error)
    );
    until(|| fake.connections() == 4).await;
}

#[tokio::test]
async fn a_call_that_went_out_is_never_sent_again() {
    for behaviour in [Behaviour::Silent, Behaviour::Close] {
        let silent = matches!(behaviour, Behaviour::Silent);
        let fake = Fake::start(behaviour).await;
        let remote = Remote::new(fake.url.as_str(), KEY)
            .command::<FullName>()
            .timeout(Duration::from_millis(500));
        let client = TestApp::new(bare().remote(remote)).await;
        let error = within(client.bus().send(john())).await.unwrap_err();
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let expected = if silent {
            "did not answer within"
        } else {
            "no answer from"
        };
        assert!(cause(&error).contains(expected), "{}", cause(&error));
        sleep(500).await;
        assert_eq!(fake.connections(), 1);
    }
}

#[tokio::test]
async fn an_answer_is_not_taken_on_trust() {
    let elsewhere = Fake::start(Behaviour::Silent).await;
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let redirect = format!(
        "HTTP/1.1 302 Found\r\nlocation: {}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        elsewhere.url
    );
    let truncated = "HTTP/1.1 200 OK\r\nhworks-remote: 1\r\ncontent-length: 100\r\n\r\n\"ab";
    let cases: Vec<(Vec<u8>, &str)> = vec![
        (http("200 OK", false, "\"x\""), "answered 200 OK"),
        (http("200 OK", true, "not JSON"), "is not JSON"),
        (http("200 OK", true, &deep), "is not JSON"),
        (http("200 OK", true, "{\"a\": 1}"), ""),
        (
            http("200 OK", true, &"\"x\"".repeat(1000)),
            "larger than 1024 bytes",
        ),
        (open_answer(&"x".repeat(10_000)), "larger than 1024 bytes"),
        (truncated.into(), "broke off"),
        (http("409 Conflict", true, "<html>"), "cannot be read"),
        (
            http("409 Conflict", true, &"x".repeat(5000)),
            "cannot be read",
        ),
        (
            http("500 Internal Server Error", true, "boom"),
            "its log says why",
        ),
        (http("401 Unauthorized", false, ""), "rejected the key"),
        (http("404 Not Found", false, ""), "does not serve"),
        (http("418 I'm a teapot", false, ""), "answered 418"),
        (redirect.into_bytes(), "answered 302 Found"),
        (b"HTTP/1.1 200 OK\r\nbroken".to_vec(), "no answer from"),
    ];
    for (bytes, expected) in cases {
        let fake = Fake::start(Behaviour::Answer(bytes)).await;
        let remote = Remote::new(fake.url.as_str(), KEY)
            .command::<FullName>()
            .max_answer(1024);
        let client = TestApp::new(bare().remote(remote)).await;
        let error = within(client.bus().send(john())).await.unwrap_err();
        assert_eq!(
            error.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{expected}"
        );
        assert_eq!(error.detail(), None);
        assert!(
            cause(&error).contains(expected),
            "{expected}: {}",
            cause(&error)
        );
    }
    assert_eq!(elsewhere.connections(), 0, "no redirect is followed");
}

fn calls(url: &str) -> Remote {
    Remote::new(url, KEY)
        .command::<FullName>()
        .timeout(Duration::from_millis(500))
}

#[tokio::test]
async fn a_call_that_never_left_is_told_apart() {
    let (_held, address) = refusing_port().await;
    let url = format!("http://{address}");
    let client = TestApp::new(client_of(&url)).await;
    let error = within(client.bus().send(john())).await.unwrap_err();
    assert_eq!(remote_failure(&error), Some(RemoteFailure::NotSent));
    // Unless it is handled, a 500 that says nothing.
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error.detail(), None);
    let command = Count {
        to: 1,
        fail_at: None,
    };
    let error = within(client.bus().stream(command)).await.err().unwrap();
    assert_eq!(remote_failure(&error), Some(RemoteFailure::NotSent));

    // The connection is taken and TLS never starts, with less time for the call than
    // connecting may take, and with too little for a second try.
    let fake = Fake::start(Behaviour::Silent).await;
    let url = fake.url.replace("http://", "https://");
    let short = calls(&url)
        .connect_timeout(Duration::from_millis(300))
        .timeout(Duration::from_millis(550));
    for remote in [calls(&url), short] {
        let client = TestApp::new(bare().remote(remote)).await;
        let error = within(client.bus().send(john())).await.unwrap_err();
        let failure = remote_failure(&error);
        assert_eq!(failure, Some(RemoteFailure::NotSent), "{}", cause(&error));
    }
}

#[tokio::test]
async fn a_call_that_may_have_run_is_told_apart() {
    let truncated = "HTTP/1.1 200 OK\r\nhworks-remote: 1\r\ncontent-length: 100\r\n\r\n\"ab";
    for behaviour in [
        Behaviour::Silent,
        Behaviour::Close,
        Behaviour::Answer(truncated.into()),
        Behaviour::Answer(http("200 OK", true, "not JSON")),
        // What answers is not the application.
        Behaviour::Answer(http("200 OK", false, "\"x\"")),
        Behaviour::Answer(http("502 Bad Gateway", false, "")),
    ] {
        let fake = Fake::start(behaviour).await;
        let client = TestApp::new(bare().remote(calls(&fake.url))).await;
        let error = within(client.bus().send(john())).await.unwrap_err();
        let failure = remote_failure(&error);
        assert_eq!(failure, Some(RemoteFailure::NoAnswer), "{}", cause(&error));
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.detail(), None);
    }
}

#[tokio::test]
async fn an_answer_of_the_other_application_is_no_transport_failure() {
    for answer in [
        http("401 Unauthorized", false, ""),
        http("404 Not Found", false, ""),
        http("409 Conflict", true, "<html>"),
        http("500 Internal Server Error", true, ""),
    ] {
        let fake = Fake::start(Behaviour::Answer(answer)).await;
        let client = TestApp::new(bare().remote(calls(&fake.url))).await;
        let error = within(client.bus().send(john())).await.unwrap_err();
        assert_eq!(remote_failure(&error), None, "{}", cause(&error));
    }

    // What the handler over there returned.
    let app = bare()
        .command_handler::<FailHandler>()
        .remote_server(RemoteServer::new(KEY).command::<Fail>());
    let server = TestApp::new(app).await;
    let app = bare().remote(Remote::new("http://fails.test", KEY).command::<Fail>());
    let client = TestApp::new(app).await;
    client.link(&server).await;
    for how in ["invalid", "conflict", "unavailable", "internal", "panic"] {
        let error = client.bus().send(fail(how)).await.unwrap_err();
        assert_eq!(remote_failure(&error), None, "{how}: {}", cause(&error));
    }
    assert_eq!(remote_failure(&ApiError::conflict("here")), None);
    assert_eq!(remote_failure(&ApiError::internal("here")), None);
}

async fn collect<T: Send + 'static>(mut items: CommandStream<T>) -> Vec<Result<T>> {
    let mut all = Vec::new();
    while let Some(item) = within(items.next()).await {
        all.push(item);
    }
    all
}

#[tokio::test]
async fn a_stream_brings_its_items_and_then_its_end_or_its_error() {
    let server = serve(server()).await;
    let client = TestApp::new(client_of(&server.url)).await;
    let bus = client.bus();
    let count = |to, fail_at| bus.stream(Count { to, fail_at });

    let items = collect(count(100, None).await.unwrap()).await;
    let items: Vec<u32> = items.into_iter().map(Result::unwrap).collect();
    assert_eq!(items, (0..100).collect::<Vec<_>>());

    let mut items = collect(count(5, Some(2)).await.unwrap()).await;
    let error = items.pop().unwrap().unwrap_err();
    assert_eq!(error.status(), StatusCode::CONFLICT);
    assert_eq!(error.detail(), Some("stopped there"));
    assert_eq!(remote_failure(&error), None);
    let items: Vec<u32> = items.into_iter().map(Result::unwrap).collect();
    assert_eq!(items, [0, 1]);
    server.stop().await;
}

#[tokio::test]
async fn a_stream_that_is_refused_before_it_starts_is_an_error() {
    let server = serve(server().command_middleware::<Closed>()).await;
    let client = TestApp::new(client_of(&server.url)).await;
    let command = Count {
        to: 1,
        fail_at: None,
    };
    let error = client.bus().stream(command).await.err().unwrap();
    assert_eq!(error.status(), StatusCode::CONFLICT);
    assert_eq!(error.detail(), Some("closed"));
    server.stop().await;
}

#[tokio::test]
async fn a_slow_reader_holds_the_handler_back() {
    let progress = Progress::default();
    let app = bare()
        .service(progress.clone())
        .command_handler::<FloodHandler>()
        .remote_server(RemoteServer::new(KEY).command::<Flood>());
    let server = serve(app).await;
    let client = bare().remote(Remote::new(server.url.as_str(), KEY).command::<Flood>());
    let client = TestApp::new(client).await;
    let mut items = client.bus().stream(Flood { items: 2000 }).await.unwrap();
    assert!(within(items.next()).await.unwrap().is_ok());
    sleep(500).await;
    let waiting = progress.sent();
    assert!(waiting < 1000, "{waiting} items of 64 KB were taken");
    let rest = collect(items).await;
    assert_eq!(rest.len(), 1999);
    assert!(rest.iter().all(Result::is_ok));
    server.stop().await;
}

#[tokio::test]
async fn dropping_the_stream_stops_the_handler_over_there() {
    let (busy, idle) = (Progress::default(), Progress::default());
    for (progress, command_is_busy) in [(&busy, true), (&idle, false)] {
        let app = bare()
            .service(progress.clone())
            .command_handler::<FloodHandler>()
            .command_handler::<QuietHandler>()
            .remote_server(RemoteServer::new(KEY).command::<Flood>().command::<Quiet>());
        let server = serve(app).await;
        let client = bare().remote(
            Remote::new(server.url.as_str(), KEY)
                .command::<Flood>()
                .command::<Quiet>(),
        );
        let client = TestApp::new(client).await;
        if command_is_busy {
            let mut items = client
                .bus()
                .stream(Flood { items: u32::MAX })
                .await
                .unwrap();
            within(items.next()).await.unwrap().unwrap();
            assert!(!progress.ended());
            drop(items);
        } else {
            let mut items = client.bus().stream(Quiet { millis: None }).await.unwrap();
            within(items.next()).await.unwrap().unwrap();
            assert!(!progress.ended());
            drop(items);
        }
        until(|| progress.ended()).await;
        server.stop().await;
    }
}

#[tokio::test]
async fn a_quiet_stream_stays_open_past_the_timeout() {
    let server = serve(server()).await;
    let remote = Remote::new(server.url.as_str(), KEY)
        .command::<Quiet>()
        .timeout(Duration::from_millis(1500));
    let client = TestApp::new(bare().remote(remote)).await;
    let items = client
        .bus()
        .stream(Quiet { millis: Some(3000) })
        .await
        .unwrap();
    let items = collect(items).await;
    let items: Vec<u32> = items.into_iter().map(Result::unwrap).collect();
    assert_eq!(items, [0, 1]);
    server.stop().await;
}

#[tokio::test]
async fn a_stream_cut_off_by_a_shutdown_is_an_error() {
    let grace = Duration::from_millis(300);
    let app = handlers()
        .shutdown_grace(grace)
        .remote_server(served_commands());
    let server = serve(app).await;
    let client = TestApp::new(client_of(&server.url)).await;
    let mut items = client.bus().stream(Quiet { millis: None }).await.unwrap();
    within(items.next()).await.unwrap().unwrap();
    let started = Instant::now();
    server.stop().await;
    assert!(started.elapsed() < Duration::from_secs(3));
    // Never taken for a stream that reached its end.
    let item = within(items.next()).await.expect("it does not just end");
    let error = item.unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(within(items.next()).await.is_none());
}

#[tokio::test]
async fn a_broken_stream_ends_in_an_error() {
    let cases = [
        // It ends without saying that it ended.
        (Behaviour::Answer(open_answer("{\"item\":1}\n")), "cut off"),
        (
            Behaviour::Answer(open_answer("{\"item\":1}\n{\"ite")),
            "cut off",
        ),
        (
            Behaviour::Answer(open_answer("{\"item\":1}\nnonsense\n")),
            "cannot be read",
        ),
        (
            Behaviour::Answer(open_answer(&format!(
                "{{\"item\":1}}\n{}",
                "1".repeat(5000)
            ))),
            "larger than Remote::max_answer",
        ),
        (
            Behaviour::Stall(open_answer("{\"item\":1}\n")),
            "went silent",
        ),
    ];
    for (behaviour, expected) in cases {
        let fake = Fake::start(behaviour).await;
        let remote = Remote::new(fake.url.as_str(), KEY)
            .command::<Count>()
            .max_answer(1024)
            .timeout(Duration::from_millis(500));
        let client = TestApp::new(bare().remote(remote)).await;
        let command = Count {
            to: 1,
            fail_at: None,
        };
        let items = collect(client.bus().stream(command).await.unwrap()).await;
        assert_eq!(items.len(), 2, "{expected}");
        assert_eq!(items[0].as_ref().unwrap(), &1);
        let error = items[1].as_ref().unwrap_err();
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(remote_failure(error), Some(RemoteFailure::NoAnswer));
        assert!(
            cause(error).contains(expected),
            "{expected}: {}",
            cause(error)
        );
    }
}

#[tokio::test]
async fn linked_test_apps_call_each_other_without_a_socket() {
    let progress = Progress::default();
    let journal = Journal::default();
    let app = bare()
        .service(journal.clone())
        .service(progress.clone())
        .command_middleware::<Note>()
        .command_handler::<FullNameHandler>()
        .command_handler::<CountHandler>()
        .command_handler::<QuietHandler>()
        .command_handler::<FloodHandler>()
        .remote_server(served_commands());
    let server = TestApp::new(app).await;
    let client = TestApp::new(client_of("http://unused.test")).await;
    client.link(&server).await;

    assert_eq!(client.bus().send(john()).await.unwrap(), "john snow");
    assert_eq!(journal.take(), ["FullName"]);
    let command = Count {
        to: 3,
        fail_at: None,
    };
    let items = collect(client.bus().stream(command).await.unwrap()).await;
    assert_eq!(items.len(), 3);

    let mut items = client.bus().stream(Quiet { millis: None }).await.unwrap();
    within(items.next()).await.unwrap().unwrap();
    drop(items);
    until(|| progress.ended()).await;
}

// Commands and events that two applications pass back and forth for ever.
#[command(result = u32)]
pub struct There;

#[command(result = u32)]
pub struct Back;

#[command_handler]
pub struct ThereHandler {
    journal: Journal,
    bus: Bus,
}

impl CommandHandler for ThereHandler {
    type Command = There;

    async fn handle(&self, _: There) -> Result<u32> {
        self.journal.write("there");
        self.bus.send(Back).await
    }
}

#[command_handler]
pub struct BackHandler {
    journal: Journal,
    bus: Bus,
}

impl CommandHandler for BackHandler {
    type Command = Back;

    async fn handle(&self, _: Back) -> Result<u32> {
        self.journal.write("back");
        self.bus.send(There).await
    }
}

#[event]
pub struct Struck;

#[event]
pub struct Returned;

#[event_handler]
pub struct ReturnServe {
    journal: Journal,
    bus: Bus,
}

impl EventHandler for ReturnServe {
    type Event = Struck;

    async fn handle(&self, _: &Struck) -> Result<()> {
        self.journal.write("return");
        self.bus.publish(Returned).await
    }
}

#[event_handler]
pub struct ServeAgain {
    journal: Journal,
    bus: Bus,
}

impl EventHandler for ServeAgain {
    type Event = Returned;

    async fn handle(&self, _: &Returned) -> Result<()> {
        self.journal.write("serve");
        self.bus.publish(Struck).await
    }
}

// The bus logs what it refuses at most once a second, and nothing logs it again: not one line
// for each refusal, nor one for each application it came back through.
fn assert_quiet(names: [&str; 2], since: Instant) {
    let lines = names.map(|name| logged(&format!("`{name}`")));
    let most = 2 * (since.elapsed().as_secs() + 1);
    let lines: usize = lines.iter().sum();
    assert!(lines as u64 <= most, "{lines} lines about {names:?}");
}

#[tokio::test]
async fn commands_two_applications_send_back_and_forth_end() {
    capture_logs();
    let journal = Journal::default();
    let near = bare()
        .service(journal.clone())
        .command_handler::<ThereHandler>()
        .remote_server(RemoteServer::new(KEY).command::<There>())
        .remote(Remote::new("http://far.test", KEY).command::<Back>());
    let far = bare()
        .service(journal.clone())
        .command_handler::<BackHandler>()
        .remote_server(RemoteServer::new(KEY).command::<Back>())
        .remote(Remote::new("http://near.test", KEY).command::<There>());
    let (near, far) = (TestApp::new(near).await, TestApp::new(far).await);
    near.link(&far).await;
    far.link(&near).await;
    let started = Instant::now();
    for _ in 0..20 {
        let error = within(near.bus().send(There)).await.unwrap_err();
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        // What the other bus refused did arrive.
        assert_eq!(remote_failure(&error), None);
        // As long a chain as inside one application.
        assert_eq!(journal.take().len(), 32);
    }
    assert_quiet(["There", "Back"], started);
}

#[tokio::test]
async fn events_two_applications_publish_to_each_other_end() {
    capture_logs();
    let journal = Journal::default();
    let near = bare()
        .service(journal.clone())
        .event_handler::<ServeAgain>()
        .remote_server(RemoteServer::new(KEY).event::<Struck>())
        .remote(Remote::new("http://far.test", KEY).subscribe::<Returned>("near"));
    let far = bare()
        .service(journal.clone())
        .event_handler::<ReturnServe>()
        .remote_server(RemoteServer::new(KEY).event::<Returned>())
        .remote(Remote::new("http://near.test", KEY).subscribe::<Struck>("far"));
    let (near, far) = (TestApp::new(near).await, TestApp::new(far).await);
    near.link(&far).await;
    far.link(&near).await;
    let started = Instant::now();
    for _ in 0..20 {
        near.bus().publish(Struck).await.unwrap();
    }
    for _ in 0..40 {
        within(far.receive_remote_events()).await;
        within(near.receive_remote_events()).await;
    }
    assert_eq!(journal.take().len(), 20 * 32);
    assert_quiet(["Struck", "Returned"], started);
}

// Streams that open each other for ever.
#[command(stream = u32)]
pub struct Hither;

#[command(stream = u32)]
pub struct Thither;

#[command_handler]
pub struct HitherHandler {
    journal: Journal,
    bus: Bus,
}

impl StreamHandler for HitherHandler {
    type Command = Hither;

    async fn handle(&self, _: Hither, out: Sender<u32>) -> Result<()> {
        self.journal.write("hither");
        let mut items = self.bus.stream(Thither).await?;
        while let Some(item) = items.next().await {
            out.send(item?).await?;
        }
        Ok(())
    }
}

#[command_handler]
pub struct ThitherHandler {
    journal: Journal,
    bus: Bus,
}

impl StreamHandler for ThitherHandler {
    type Command = Thither;

    async fn handle(&self, _: Thither, out: Sender<u32>) -> Result<()> {
        self.journal.write("thither");
        let mut items = self.bus.stream(Hither).await?;
        while let Some(item) = items.next().await {
            out.send(item?).await?;
        }
        Ok(())
    }
}

#[tokio::test]
async fn streams_two_applications_open_back_and_forth_end() {
    capture_logs();
    let journal = Journal::default();
    let near = bare()
        .service(journal.clone())
        .command_handler::<HitherHandler>()
        .remote_server(RemoteServer::new(KEY).command::<Hither>())
        .remote(Remote::new("http://far.test", KEY).command::<Thither>());
    let far = bare()
        .service(journal.clone())
        .command_handler::<ThitherHandler>()
        .remote_server(RemoteServer::new(KEY).command::<Thither>())
        .remote(Remote::new("http://near.test", KEY).command::<Hither>());
    let (near, far) = (TestApp::new(near).await, TestApp::new(far).await);
    near.link(&far).await;
    far.link(&near).await;
    let started = Instant::now();
    for _ in 0..20 {
        let items = collect(near.bus().stream(Hither).await.unwrap()).await;
        assert_eq!(items.len(), 1);
        let error = items[0].as_ref().unwrap_err();
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(journal.take().len(), 32);
    }
    assert_quiet(["Hither", "Thither"], started);
}

#[tokio::test]
async fn the_depth_a_caller_states_is_not_taken_on_trust() {
    let app = TestApp::new(server()).await;
    let stated = [
        (None, true),
        (Some("0"), true),
        (Some("31"), true),
        (Some("32"), false),
        (Some("4294967295"), false),
        (Some("4294967296"), false),
        (Some("-1"), false),
        (Some("deep"), false),
        (Some(""), false),
    ];
    let count = json!({"to": 1, "fail_at": null});
    let routes = [
        (CALL_FULL_NAME, serde_json::to_value(john()).unwrap()),
        ("/_hworks/remote/streams/Count", count),
    ];
    for (route, body) in routes {
        for (depth, runs) in stated {
            let mut request = app
                .request(Method::POST, route)
                .header("authorization", format!("Bearer {KEY}"))
                .body(serde_json::to_vec(&body).unwrap());
            if let Some(depth) = depth {
                request = request.header("hworks-depth", depth);
            }
            let response = within(request.send()).await;
            let status = if runs { 200 } else { 500 };
            assert_eq!(response.status(), status, "{route} at {depth:?}");
            // What the bus refused is marked, so that the caller does not log each one.
            let mark = (!runs).then_some("1");
            assert_eq!(response.header("hworks-refused"), mark, "{route}");
        }
    }
}

#[tokio::test]
async fn an_event_from_too_deep_is_not_run() {
    let stated = [
        (None, true),
        (Some(31), true),
        (Some(32), false),
        (Some(u64::from(u32::MAX)), false),
        (Some(u64::MAX), false),
    ];
    for (depth, runs) in stated {
        let mut delivery = json!({
            "id": 1,
            "claim": "0".repeat(32),
            "event": "OrderPlaced",
            "lease_ms": 30_000,
            "payload": placed(1),
        });
        if let Some(depth) = depth {
            delivery["depth"] = json!(depth);
        }
        let answer = http("200 OK", true, &format!("{delivery}\n"));
        let fake = Fake::start(Behaviour::Answer(answer)).await;
        let inbox = Inbox::default();
        let client = TestApp::new(subscriber(&fake.url, &inbox, "billing")).await;
        within(client.receive_remote_events()).await;
        assert_eq!(!inbox.runs().is_empty(), runs, "{depth:?}");
    }
}

// The subscriber's own handler of an event that another crate declares.
#[event_handler]
pub struct SawVisit {
    inbox: Inbox,
}

impl EventHandler for SawVisit {
    type Event = fixture_alpha::Visited;

    async fn handle(&self, event: &fixture_alpha::Visited) -> Result<()> {
        self.inbox.record(event.id).await
    }
}

#[tokio::test]
async fn two_applications_limited_to_their_own_crates_are_linked() {
    // Alpha handles `Greet` and publishes `Visited`; beta calls and subscribes.
    let server = App::new()
        .discover_in(["fixture-alpha"])
        .jwt(Jwt::hs256(KEY))
        .remote_server(
            RemoteServer::new(KEY)
                .command::<fixture_alpha::Greet>()
                .event::<fixture_alpha::Visited>(),
        );
    let server = TestApp::new(server).await;
    let inbox = Inbox::default();
    let client = App::new()
        .discover_in(["fixture-beta"])
        .jwt(Jwt::hs256(KEY))
        .service(inbox.clone())
        .event_handler::<SawVisit>()
        .remote(
            Remote::new("http://alpha.test", KEY)
                .command::<fixture_alpha::Greet>()
                .subscribe::<fixture_alpha::Visited>("beta"),
        );
    let client = TestApp::new(client).await;
    client.link(&server).await;

    let name = "ann".to_owned();
    let greeting = client.bus().send(fixture_alpha::Greet { name }).await;
    assert_eq!(greeting.unwrap(), "hello ann from alpha 1");
    // Beta's own handlers are beta's, and stay where they are.
    let name = "ann".to_owned();
    let farewell = client.bus().send(fixture_beta::Farewell { name }).await;
    assert_eq!(farewell.unwrap(), "goodbye ann from beta");

    let visit = fixture_alpha::Visited { id: 77 };
    server.bus().publish(visit).await.unwrap();
    assert!(fixture_alpha::visited(77));
    assert!(inbox.done().is_empty());
    client.receive_remote_events().await;
    assert_eq!(inbox.done(), [77]);
}

#[tokio::test]
async fn a_publish_queues_the_event_without_waiting_for_anyone() {
    let server = publisher(publishes().known_subscribers(["billing"]));
    let server = TestApp::new(server).await;
    within(server.bus().publish(placed(1))).await.unwrap();
    // The known subscriber finds it when it first connects.
    let inbox = Inbox::default();
    let client = linked(&server, &inbox, "billing").await;
    client.receive_remote_events().await;
    assert_eq!(inbox.done(), [1]);
    client.receive_remote_events().await;
    assert_eq!(inbox.runs(), [1], "a confirmed event is gone");
    assert!(take(&server, "billing").await.is_empty());
}

#[tokio::test]
async fn without_a_database_the_startup_log_says_where_events_wait() {
    capture_logs();
    let _server = TestApp::new(publisher(publishes())).await;
    let line = "will not survive a restart: remote event queues";
    assert!(logged(line) >= 1);
}

#[tokio::test]
async fn an_unknown_subscriber_gets_events_from_its_first_connection_on() {
    let server = TestApp::new(publisher(publishes())).await;
    server.bus().publish(placed(1)).await.unwrap();
    let inbox = Inbox::default();
    let client = linked(&server, &inbox, "late").await;
    server.bus().publish(placed(2)).await.unwrap();
    client.receive_remote_events().await;
    assert_eq!(inbox.done(), [2]);
}

#[tokio::test]
async fn one_name_shares_a_queue_and_each_name_has_its_own() {
    let server = TestApp::new(publisher(publishes())).await;
    let (billing, audit) = (Inbox::default(), Inbox::default());
    let one = linked(&server, &billing, "billing").await;
    let two = linked(&server, &billing, "billing").await;
    let other = linked(&server, &audit, "audit").await;
    for id in 0..40 {
        server.bus().publish(placed(id)).await.unwrap();
    }
    tokio::join!(
        one.receive_remote_events(),
        two.receive_remote_events(),
        other.receive_remote_events()
    );
    // Once between the two instances of one name.
    assert_eq!(billing.sorted(), (0..40).collect::<Vec<_>>());
    assert_eq!(audit.sorted(), (0..40).collect::<Vec<_>>());
}

#[tokio::test]
async fn an_event_that_failed_comes_again_later() {
    let server = publisher(publishes().event_lease(Duration::from_millis(300)));
    let server = TestApp::new(server).await;
    let inbox = Inbox::default();
    inbox.fail(1, 1);
    let client = linked(&server, &inbox, "billing").await;
    server.bus().publish(placed(1)).await.unwrap();
    server.bus().publish(placed(2)).await.unwrap();
    client.receive_remote_events().await;
    assert_eq!(
        inbox.done(),
        [2],
        "a failed one does not hold back the next"
    );
    // Not at once: it waits for its hold to end, and then a second more.
    client.receive_remote_events().await;
    assert_eq!(inbox.runs().len(), 2);
    sleep(1500).await;
    client.receive_remote_events().await;
    assert_eq!(inbox.done(), [2, 1]);
    assert_eq!(inbox.runs().iter().filter(|&&id| id == 1).count(), 2);
}

#[tokio::test]
async fn an_event_is_confirmed_only_when_every_handler_succeeded() {
    let server = publisher(publishes().event_lease(Duration::from_millis(100)));
    let server = TestApp::new(server).await;
    let (inbox, journal) = (Inbox::default(), Journal::default());
    inbox.fail(1, 1);
    let client = subscriber("http://publisher.test", &inbox, "billing")
        .service(journal.clone())
        .event_handler::<Audited>();
    let client = TestApp::new(client).await;
    client.link(&server).await;
    server.bus().publish(placed(1)).await.unwrap();
    client.receive_remote_events().await;
    assert_eq!(journal.take(), ["audited 1"]);
    sleep(1300).await;
    client.receive_remote_events().await;
    assert_eq!(inbox.done(), [1]);
    assert_eq!(journal.take(), ["audited 1"], "both run again");
    assert!(take(&server, "billing").await.is_empty());
}

#[tokio::test]
async fn an_event_that_cannot_be_read_is_not_confirmed() {
    capture_logs();
    let server = publisher(publishes().event_lease(Duration::from_millis(100)));
    let server = TestApp::new(server).await;
    // A subscriber whose `OrderPlaced` wants a field that the publisher does not send.
    let client = bare()
        .event_handler::<OnShipped>()
        .service(Inbox::default())
        .remote(Remote::new("http://publisher.test", KEY).subscribe::<Shipped>("shipping"));
    let client = TestApp::new(client).await;
    client.link(&server).await;
    server.bus().publish(placed(9)).await.unwrap();
    client.receive_remote_events().await;
    assert!(logged("the payload of the event `OrderPlaced` cannot be read") >= 1);
    assert!(logged("an event `OrderPlaced` of http://publisher.test was not handled") >= 1);
    sleep(1300).await;
    assert_eq!(
        ids(&take(&server, "shipping").await),
        [9],
        "it is still there"
    );
}

#[event(name = "OrderPlaced")]
pub struct Shipped {
    pub parcel: String,
}

#[event_handler]
pub struct OnShipped;

impl EventHandler for OnShipped {
    type Event = Shipped;

    async fn handle(&self, _: &Shipped) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_claim_holds_its_event_until_its_lease_runs_out() {
    let server = publisher(publishes().event_lease(Duration::from_millis(1000)));
    let server = TestApp::new(server).await;
    assert!(take(&server, "billing").await.is_empty());
    server.bus().publish(placed(1)).await.unwrap();
    server.bus().publish(placed(2)).await.unwrap();
    holds(&server).await;
}

// A subscriber `billing` is registered and events 1 and 2 wait for it, on a 1 s lease.
async fn holds(server: &TestApp) {
    let first = claim(server, "billing", &["OrderPlaced"], 1).await;
    assert_eq!(ids(&first), [1]);
    assert_eq!(first[0]["lease_ms"], 1000);
    // Another instance of the name gets the next one, and then nothing.
    let second = take(server, "billing").await;
    assert_eq!(ids(&second), [2]);
    assert!(take(server, "billing").await.is_empty());
    let (first, second) = (&first[0], &second[0]);
    sleep(600).await;
    assert!(tell(server, "renew", "billing", first).await);
    sleep(600).await;
    // The second one's lease has run out, so its claim changes nothing any more.
    assert!(!tell(server, "renew", "billing", second).await);
    assert!(!tell(server, "confirm", "billing", second).await);
    // It is not out again at once: it waits a second more.
    assert!(take(server, "billing").await.is_empty());
    let mut forged = first.clone();
    forged["claim"] = json!("0".repeat(32));
    assert!(!tell(server, "confirm", "billing", &forged).await);
    assert!(!tell(server, "confirm", "audit", first).await);
    // The first was renewed, so it is still held.
    assert!(tell(server, "confirm", "billing", first).await);
    assert!(!tell(server, "confirm", "billing", first).await);
    sleep(1200).await;
    let again = take(server, "billing").await;
    assert_eq!(ids(&again), [2]);
    assert_ne!(again[0]["claim"], second["claim"]);
    assert!(!tell(server, "confirm", "billing", second).await);
    assert!(tell(server, "confirm", "billing", &again[0]).await);
}

#[tokio::test]
async fn a_lease_longer_than_any_time_is_still_a_lease() {
    let server = publisher(publishes().event_lease(Duration::MAX));
    let server = TestApp::new(server).await;
    assert!(take(&server, "billing").await.is_empty());
    server.bus().publish(placed(1)).await.unwrap();
    let first = take(&server, "billing").await;
    assert_eq!(ids(&first), [1]);
    assert!(take(&server, "billing").await.is_empty());
    assert!(tell(&server, "confirm", "billing", &first[0]).await);
}

#[tokio::test]
async fn an_event_nobody_confirms_expires() {
    let life = Duration::from_millis(300);
    let server = publisher(publishes().expire_events_after(life));
    let server = TestApp::new(server).await;
    assert!(take(&server, "billing").await.is_empty());
    server.bus().publish(placed(1)).await.unwrap();
    sleep(500).await;
    assert!(take(&server, "billing").await.is_empty());
}

#[tokio::test]
async fn the_server_logs_what_expired() {
    capture_logs();
    let life = Duration::from_millis(200);
    let events = publishes()
        .known_subscribers(["expiry-test"])
        .expire_events_after(life);
    let server = serve(publisher(events)).await;
    server.bus.publish(placed(1)).await.unwrap();
    let line = "removed 1 events that expired before they were confirmed: `expiry-test` 1";
    until(|| logged(line) >= 1).await;
    server.stop().await;
}

#[tokio::test]
async fn a_claim_waits_for_an_event() {
    let server = TestApp::new(publisher(publishes())).await;
    let waiting = {
        let server = server.clone();
        tokio::spawn(async move {
            let body = claim_body("billing", &["OrderPlaced"], 16, 10_000);
            call(&server, CLAIM, body).await.text()
        })
    };
    // Just after it has looked for itself, as it does every half second.
    sleep(600).await;
    assert!(!waiting.is_finished());
    let published = Instant::now();
    server.bus().publish(placed(7)).await.unwrap();
    let text = within(waiting).await.unwrap();
    assert!(text.contains("\"id\":7"), "{text}");
    // The publish woke it: it did not have to look again.
    assert!(published.elapsed() < Duration::from_millis(300));
}

#[tokio::test]
async fn there_is_room_for_64_subscribers_that_are_not_known() {
    let server = publisher(publishes().known_subscribers(["billing"]));
    let server = TestApp::new(server).await;
    fills(&server).await;
}

// With `billing` known and no other subscriber registered yet.
async fn fills(server: &TestApp) {
    for number in 0..64 {
        assert!(take(server, &format!("s{number}")).await.is_empty());
    }
    let response = call(
        server,
        CLAIM,
        claim_body("one-more", &["OrderPlaced"], 0, 0),
    )
    .await;
    assert_eq!(response.status(), 403);
    // Those with a queue keep it, and the known ones need no room.
    assert!(take(server, "s0").await.is_empty());
    assert!(take(server, "billing").await.is_empty());
    // `S0` is another name than `s0`, so it would need a place of its own.
    let response = call(server, CLAIM, claim_body("S0", &["OrderPlaced"], 0, 0)).await;
    assert_eq!(response.status(), 403);
}

#[tokio::test]
async fn a_subscriber_over_a_socket_gets_events_and_outlives_both_restarting() {
    let inbox = Inbox::default();
    let (socket, address) = held_port();
    let url = format!("http://{address}");
    // Nobody listens yet: it keeps trying.
    let first = serve(subscriber(&url, &inbox, "restarts")).await;
    sleep(300).await;
    let publisher_app = || publisher(publishes().known_subscribers(["restarts"]));
    let server = serve_on(publisher_app(), socket.listen(64).unwrap()).await;
    server.bus.publish(placed(1)).await.unwrap();
    until(|| inbox.has(1)).await;

    // What is published while it is down reaches it when it is back (16.7).
    let started = Instant::now();
    first.stop().await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "an open poll ends"
    );
    sleep(200).await;
    server.bus.publish(placed(2)).await.unwrap();
    sleep(200).await;
    assert!(!inbox.has(2));
    let second = serve(subscriber(&url, &inbox, "restarts")).await;
    until(|| inbox.has(2)).await;

    // And it comes back to a publisher that was restarted. A poll is open when it stops.
    sleep(200).await;
    let started = Instant::now();
    server.stop().await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a waiting claim ends"
    );
    let listener = TcpListener::bind(address).await.unwrap();
    let server = serve_on(publisher_app(), listener).await;
    server.bus.publish(placed(3)).await.unwrap();
    until(|| inbox.has(3)).await;
    assert_eq!(inbox.done(), [1, 2, 3]);
    second.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn a_slow_or_failing_event_holds_back_no_other_one() {
    let server = serve(publisher(publishes().known_subscribers(["slow"]))).await;
    let inbox = Inbox::default();
    *inbox.0.stuck.lock().unwrap() = Some(1);
    inbox.fail(2, 1);
    server.bus.publish(placed(1)).await.unwrap();
    let client = serve(subscriber(&server.url, &inbox, "slow")).await;
    until(|| inbox.runs().contains(&1)).await;
    for id in 2..30 {
        server.bus.publish(placed(id)).await.unwrap();
    }
    until(|| inbox.done().len() == 27).await;
    assert!(!inbox.has(1) && !inbox.has(2));
    inbox.0.go.notify_one();
    until(|| inbox.has(1)).await;
    client.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn a_test_app_never_connects_on_its_own() {
    let fake = Fake::start(Behaviour::Silent).await;
    let inbox = Inbox::default();
    let _client = TestApp::new(subscriber(&fake.url, &inbox, "billing")).await;
    sleep(500).await;
    assert_eq!(fake.connections(), 0);
}

#[tokio::test]
async fn a_later_remote_server_replaces_the_earlier_one() {
    let app = handlers()
        .remote_server(RemoteServer::new(OTHER_KEY).command::<FullName>())
        .remote_server(RemoteServer::new(KEY).command::<FullName>());
    let server = TestApp::new(app).await;
    let client = TestApp::new(client_of("http://unused.test")).await;
    client.link(&server).await;
    assert_eq!(client.bus().send(john()).await.unwrap(), "john snow");
}

#[tokio::test]
async fn remotes_with_one_address_are_one() {
    capture_logs();
    let server = serve(server()).await;
    // Once as it is written, and once from a setting and with a slash at its end.
    let slashed = format!("{}/", server.url);
    let also = Env("HWORKS_TEST_UNSET_REMOTE_URL").or(slashed.as_str());
    let client = bare()
        .remote(Remote::new(server.url.as_str(), KEY).command::<FullName>())
        .remote(
            Remote::new(also, KEY)
                .command::<FullName>()
                .command::<Count>(),
        );
    let client = TestApp::new(client).await;
    assert_eq!(client.bus().send(john()).await.unwrap(), "john snow");
    let command = Count {
        to: 2,
        fail_at: None,
    };
    let items = within(client.bus().stream(command)).await.unwrap();
    assert_eq!(collect(items).await.len(), 2);
    for name in ["FullName", "Count"] {
        let line = format!("command {name} -> {} (remote)", server.url);
        assert_eq!(logged(&line), 1, "{line}");
    }
    server.stop().await;
}

// What one of them sets holds for both, unless a later one sets it too.
#[tokio::test]
async fn remotes_that_are_one_keep_what_was_set() {
    let large = format!("\"{}\"", "x".repeat(2000));
    let fake = Fake::start(Behaviour::Answer(http("200 OK", true, &large))).await;
    let remote = || Remote::new(fake.url.as_str(), KEY);
    let client = bare()
        .remote(remote().command::<FullName>().max_answer(1024))
        .remote(remote().command::<Count>());
    let client = TestApp::new(client).await;
    let error = within(client.bus().send(john())).await.unwrap_err();
    assert!(
        cause(&error).contains("larger than 1024 bytes"),
        "{}",
        cause(&error)
    );
}

#[tokio::test]
async fn an_event_subscribed_at_two_addresses_comes_from_both() {
    let publisher_app = || publisher(publishes().known_subscribers(["both"]));
    let (one, two) = (serve(publisher_app()).await, serve(publisher_app()).await);
    one.bus.publish(placed(1)).await.unwrap();
    two.bus.publish(placed(2)).await.unwrap();
    let inbox = Inbox::default();
    let app = subscriber(&one.url, &inbox, "both")
        .remote(Remote::new(two.url.as_str(), KEY).subscribe::<OrderPlaced>("both"));
    let client = serve(app).await;
    until(|| inbox.sorted() == [1, 2]).await;
    client.stop().await;
    one.stop().await;
    two.stop().await;
}

#[tokio::test]
async fn each_link_takes_the_next_of_two_publishers() {
    let publisher_app = || TestApp::new(publisher(publishes()));
    let (one, two) = (publisher_app().await, publisher_app().await);
    let inbox = Inbox::default();
    let app = subscriber("http://one.test", &inbox, "both")
        .remote(Remote::new("http://two.test", KEY).subscribe::<OrderPlaced>("both"));
    let client = TestApp::new(app).await;
    client.link(&one).await;
    client.link(&two).await;
    one.bus().publish(placed(1)).await.unwrap();
    two.bus().publish(placed(2)).await.unwrap();
    client.receive_remote_events().await;
    assert_eq!(inbox.sorted(), [1, 2]);
}

#[tokio::test]
async fn a_command_is_listed_at_one_address() {
    let app = bare()
        .remote(Remote::new("http://one.test", KEY).command::<FullName>())
        .remote(Remote::new("http://two.test/", KEY).command::<FullName>());
    let problem = problems(app).await;
    let expected = "`FullName` is listed on a Remote at http://one.test and on one at \
                    http://two.test: list it at one address";
    assert!(problem.contains(expected), "{problem}");

    let app = bare()
        .remote(Remote::new("http://one.test", KEY).command::<FullName>())
        .remote(Remote::new("http://one.test", OTHER_KEY).command::<Count>());
    let problem = problems(app).await;
    let expected = "two Remotes at http://one.test have different keys";
    assert!(problem.contains(expected), "{problem}");
    assert!(!problem.contains(KEY) && !problem.contains(OTHER_KEY));
}

async fn problems(app: App) -> String {
    let error = app.into_router().await.expect_err("it must not start");
    error.to_string()
}

#[tokio::test]
async fn a_command_has_a_handler_on_one_side_only() {
    // Check 15.
    let app = handlers().remote(Remote::new("http://a.test", KEY).command::<FullName>());
    let problem = problems(app).await;
    assert!(
        problem.contains("`FullName` has a handler here and is also listed on a Remote"),
        "{problem}"
    );
    assert!(problem.contains(".command::<FullName>()"), "{problem}");

    // Check 16, on both sides. A command with no handler is never passed on to another one.
    let app = bare()
        .remote_server(RemoteServer::new(KEY).command::<FullName>())
        .remote(Remote::new("http://a.test", KEY).command::<FullName>());
    let problem = problems(app).await;
    assert!(
        problem.contains("`FullName` is listed on RemoteServer but has no handler here"),
        "{problem}"
    );
    assert!(problem.contains("#[command_handler]"), "{problem}");
    let app = bare().remote(Remote::new("http://a.test", KEY).subscribe::<OrderPlaced>("a"));
    let problem = problems(app).await;
    assert!(
        problem.contains("`OrderPlaced` is subscribed on a Remote but has no handler here"),
        "{problem}"
    );
    assert!(problem.contains("#[event_handler]"), "{problem}");
}

#[command(name = "FullName")]
pub struct SameCommandName;

#[event(name = "OrderPlaced")]
pub struct SameEventName {}

#[tokio::test]
async fn two_types_of_one_name_are_a_problem() {
    // Check 21, between what is handled and what is listed.
    let app = handlers().remote(Remote::new("http://a.test", KEY).command::<SameCommandName>());
    let problem = problems(app).await;
    assert!(
        problem.contains("are both commands named `FullName`"),
        "{problem}"
    );
    assert!(problem.contains("#[command(name = \"..\")]"), "{problem}");
    // Between two lists, with no handler for either.
    let app = bare()
        .remote_server(RemoteServer::new(KEY).event::<OrderPlaced>())
        .remote(Remote::new("http://a.test", KEY).subscribe::<SameEventName>("a"));
    let problem = problems(app).await;
    assert!(
        problem.contains("are both events named `OrderPlaced`"),
        "{problem}"
    );
    assert!(problem.contains("#[event(name = \"..\")]"), "{problem}");
    assert!(problem.contains("SameEventName"), "{problem}");
}

#[command(name = "has space")]
pub struct BadName;

#[tokio::test]
async fn what_cannot_work_is_found_at_start() {
    let app = bare().remote(Remote::new("http://a.test", KEY).command::<BadName>());
    let problem = problems(app).await;
    assert!(
        problem.contains("`BadName`: the name \"has space\""),
        "{problem}"
    );

    let events = publishes()
        .event_lease(Duration::ZERO)
        .expire_events_after(Duration::ZERO);
    let problem = problems(publisher(events)).await;
    assert!(
        problem.contains("RemoteServer::event_lease: a claim that lasts no time"),
        "{problem}"
    );
    assert!(
        problem.contains("RemoteServer::expire_events_after: every event"),
        "{problem}"
    );

    let remote = Remote::new("http://a.test", KEY)
        .subscribe::<OrderPlaced>("a")
        .handler_time_limit(Duration::ZERO);
    let app = bare()
        .service(Inbox::default())
        .event_handler::<Placed>()
        .remote(remote);
    let problem = problems(app).await;
    assert!(
        problem.contains("Remote::handler_time_limit: handlers that get no time"),
        "{problem}"
    );

    let app = publisher(publishes().known_subscribers(["a b"]));
    let problem = problems(app).await;
    assert!(
        problem.contains("RemoteServer::known_subscribers: \"a b\" is not a subscriber name"),
        "{problem}"
    );
    let inbox = Inbox::default();
    let problem = problems(subscriber("http://a.test", &inbox, "")).await;
    assert!(
        problem.contains("Remote::subscribe: \"\" is not a subscriber name"),
        "{problem}"
    );

    for url in [
        "orders:3000",
        "ftp://orders",
        "http://user:hunter2@orders",
        "http://orders/?key=hunter2",
    ] {
        let app = bare().remote(Remote::new(url, KEY).command::<FullName>());
        let problem = problems(app).await;
        assert!(problem.contains("http:// or https://"), "{url}: {problem}");
        assert!(!problem.contains("hunter2"), "{problem}");
    }
    let app =
        bare().remote(Remote::new(Env("HWORKS_TEST_UNSET_REMOTE_URL"), KEY).command::<FullName>());
    let problem = problems(app).await;
    assert!(
        problem.contains("HWORKS_TEST_UNSET_REMOTE_URL"),
        "{problem}"
    );
    let app = publisher(RemoteServer::new(Env("HWORKS_TEST_UNSET_REMOTE_KEY")));
    let problem = problems(app).await;
    assert!(
        problem.contains("HWORKS_TEST_UNSET_REMOTE_KEY"),
        "{problem}"
    );
    let app = publisher(RemoteServer::new(format!("{KEY} with spaces")));
    let problem = problems(app).await;
    assert!(problem.contains("printable ASCII"), "{problem}");

    let app = publisher(publishes()).endpoint::<Taken>();
    let problem = problems(app).await;
    assert!(
        problem.contains("is reserved for remote calls"),
        "{problem}"
    );
    assert!(problem.contains("Taken"), "{problem}");
}

#[tokio::test]
async fn a_setting_that_cannot_be_used_is_named_without_its_value() {
    let weak = || Env("HWORKS_TEST_UNSET_REMOTE_KEY").or("hunter2");
    let calls =
        |url: Setting, key: Setting| bare().remote(Remote::new(url, key).command::<FullName>());
    let at = || Setting::from("http://a.test");
    for (app, expected) in [
        (
            publisher(RemoteServer::new(weak())),
            "RemoteServer::new: the key from the fallback of \
             Env(\"HWORKS_TEST_UNSET_REMOTE_KEY\") is shorter than 32 bytes",
        ),
        (
            calls(at(), weak()),
            "Remote::new: the key from the fallback of Env(\"HWORKS_TEST_UNSET_REMOTE_KEY\") is \
             shorter than 32 bytes",
        ),
        // Cargo sets it for tests, and it is too short for a key.
        (
            calls(at(), Env("CARGO_PKG_VERSION").into()),
            "Remote::new: the key from the environment variable `CARGO_PKG_VERSION` is \
             shorter than 32 bytes",
        ),
        (
            calls(
                Env("HWORKS_TEST_UNSET_REMOTE_URL").or("http://u:hunter2@a.test"),
                KEY.into(),
            ),
            "Remote::new: the URL from the fallback of Env(\"HWORKS_TEST_UNSET_REMOTE_URL\") \
             must be an http:// or https:// address",
        ),
        (
            publisher(RemoteServer::new("hunter2")),
            "RemoteServer::new: the key is shorter than 32 bytes",
        ),
        (
            calls(at(), "hunter2".into()),
            "Remote::new: the key is shorter than 32 bytes",
        ),
    ] {
        let problem = problems(app).await;
        assert!(problem.contains(expected), "{expected}: {problem}");
        for hidden in ["hunter2", env!("CARGO_PKG_VERSION"), "hworks::"] {
            assert!(!problem.contains(hidden), "{hidden}: {problem}");
        }
    }
}

// This program links the handlers of its own tests and of the fixtures, as one that links two
// applications does.
#[test]
fn a_forgotten_discover_in_is_named() {
    let problem = |app: App, part: &str| {
        let problems = app.assemble().problems().to_vec();
        let found = problems.into_iter().find(|problem| problem.contains(part));
        found.expect("the application has the problem")
    };
    let greets = |app: App| {
        app.remote(Remote::new("http://alpha.test", KEY).command::<fixture_alpha::Greet>())
    };
    let hint = "limit each with `App::discover_in([..])`";
    let here = "`Greet` has a handler here and is also listed on a Remote";

    assert!(problem(greets(App::new()), here).ends_with(hint));
    let limited = App::new().discover_in(["fixture-alpha"]);
    assert!(!problem(greets(limited), here).contains(hint));

    let same = Remote::new("http://a.test", KEY).command::<SameCommandName>();
    let both = "are both commands named `FullName`";
    assert!(problem(App::new().remote(same.clone()), both).ends_with(hint));
    assert!(!problem(handlers().remote(same), both).contains(hint));
    // Neither of two that are only listed was found by accident.
    let listed = App::new()
        .remote_server(RemoteServer::new(KEY).event::<OrderPlaced>())
        .remote(Remote::new("http://a.test", KEY).subscribe::<SameEventName>("a"));
    let both = "are both events named `OrderPlaced`";
    let problem = problem(listed, both);
    assert!(!problem.contains("discover_in"), "{problem}");
}

#[endpoint]
pub struct Taken;

impl Endpoint for Taken {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/_hworks/remote/mine").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(String::new())
    }
}

// A CA of its own, and a certificate from it for "localhost".
fn certificates() -> (String, CertificateDer<'static>, PrivateKeyDer<'static>) {
    let [authority, certificate, key] = pems(&rcgen::PKCS_ECDSA_P384_SHA384);
    let certificate = CertificateDer::from_pem_slice(certificate.as_bytes()).unwrap();
    let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).unwrap();
    (authority, certificate, key)
}

// An authority, and a certificate of it for localhost with its key.
fn pems(algorithm: &'static rcgen::SignatureAlgorithm) -> [String; 3] {
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer,
        KeyPair, KeyUsagePurpose,
    };
    let ca_key = KeyPair::generate_for(algorithm).unwrap();
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    ca.distinguished_name
        .push(DnType::CommonName, "HWorks test CA");
    let ca_pem = ca.self_signed(&ca_key).unwrap().pem();
    let issuer = Issuer::new(ca, ca_key);
    let key = KeyPair::generate_for(algorithm).unwrap();
    let mut leaf = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf = leaf.signed_by(&key, &issuer).unwrap();
    [ca_pem, leaf.pem(), key.serialize_pem()]
}

// TLS in front of `upstream`, on a port of its own.
async fn tls_in_front(
    upstream: SocketAddr,
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> u16 {
    let provider = CryptoProvider {
        kx_groups: aws_lc_rs::ALL_KX_GROUPS.to_vec(),
        ..aws_lc_rs::default_provider()
    };
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut plain = TcpStream::connect(upstream).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut tls, &mut plain).await;
            });
        }
    });
    port
}

#[tokio::test]
async fn an_https_certificate_from_an_unknown_authority_is_refused() {
    let server = serve(server()).await;
    let (_, certificate, key) = certificates();
    let port = tls_in_front(server.address, certificate, key).await;
    let client = TestApp::new(client_of(&format!("https://localhost:{port}"))).await;
    let error = within(client.bus().send(john())).await.unwrap_err();
    assert!(cause(&error).contains("certificate"), "{}", cause(&error));
    server.stop().await;
}

// The key exchanges, ciphers and signatures that a call over https:// offers.
async fn offered(
    remote: fn(&str) -> Remote,
) -> (Vec<NamedGroup>, Vec<CipherSuite>, Vec<SignatureScheme>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = bare().remote(remote(&format!("https://localhost:{port}")));
    let client = TestApp::new(app).await;
    let hello = async {
        let (tcp, _) = listener.accept().await.unwrap();
        let begun = LazyConfigAcceptor::new(Acceptor::default(), tcp).await;
        let begun = begun.unwrap();
        let hello = begun.client_hello();
        (
            hello.named_groups().unwrap().to_vec(),
            hello.cipher_suites().to_vec(),
            hello.signature_schemes().to_vec(),
        )
    };
    let bus = client.bus();
    tokio::select! {
        offered = within(hello) => offered,
        answer = bus.send(john()) => panic!("no server answered {answer:?}"),
    }
}

#[tokio::test]
async fn a_call_over_https_offers_only_post_quantum_key_exchanges_and_that_of_cnsa_2_0_first() {
    let (key_exchanges, ciphers, signatures) = offered(remote_to).await;
    assert_eq!(
        key_exchanges,
        [
            NamedGroup::MLKEM1024,
            NamedGroup::secp384r1MLKEM1024,
            NamedGroup::X25519MLKEM768
        ]
    );
    assert_eq!(ciphers, [CipherSuite::TLS13_AES_256_GCM_SHA384]);
    assert!(signatures.contains(&SignatureScheme::ECDSA_NISTP384_SHA384));
}

#[tokio::test]
async fn cnsa_only_offers_nothing_else() {
    let (key_exchanges, ciphers, signatures) = offered(|url| remote_to(url).cnsa_only()).await;
    assert_eq!(key_exchanges, [NamedGroup::MLKEM1024]);
    assert_eq!(ciphers, [CipherSuite::TLS13_AES_256_GCM_SHA384]);
    assert_eq!(signatures, [SignatureScheme::ML_DSA_87]);
}

#[tokio::test]
async fn cnsa_only_refuses_an_address_without_tls() {
    let problem = problems(bare().remote(remote_to("http://orders.test").cnsa_only())).await;
    let expected = "Remote::cnsa_only: http://orders.test is plain http:// to another machine";
    assert!(problem.contains(expected), "{problem}");
    // Two with the same address are one, which the later one does not loosen.
    let app = bare()
        .remote(Remote::new("http://orders.test", KEY).cnsa_only())
        .remote(remote_to("http://orders.test"));
    let problem = problems(app).await;
    assert!(problem.contains(expected), "{problem}");

    let server = serve(server()).await;
    let here = remote_to(&format!("http://{}", server.address)).cnsa_only();
    let client = TestApp::new(bare().remote(here)).await;
    let name = within(client.bus().send(john())).await.unwrap();
    assert_eq!(name, "john snow");
    server.stop().await;
}

// Which certificates are trusted comes from the system, which `SSL_CERT_FILE` stands in for on
// Linux. It is set for a process of its own: this runs the test named `test` again in a child, which
// trusts `authorities` and finds `address` in `ADDRESS`.
#[cfg(target_os = "linux")]
async fn again_trusting(authorities: &str, test: &'static str, address: String) {
    static NUMBER: AtomicUsize = AtomicUsize::new(0);
    let number = NUMBER.fetch_add(1, Ordering::Relaxed);
    let file = format!("hworks-test-ca-{}-{number}.pem", std::process::id());
    let file = std::env::temp_dir().join(file);
    std::fs::write(&file, authorities).unwrap();
    let trusted = file.clone();
    let child = tokio::task::spawn_blocking(move || {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test])
            .env(ADDRESS, address)
            .env("SSL_CERT_FILE", &trusted)
            .output()
            .unwrap()
    });
    let output = within(child).await.unwrap();
    std::fs::remove_file(&file).unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{said}");
    assert!(said.contains("1 passed"), "{said}");
}

#[cfg(target_os = "linux")]
const ADDRESS: &str = "HWORKS_TEST_TLS_ADDRESS";

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_trusted_https_certificate_is_checked_for_its_host_name() {
    if let Ok(port) = std::env::var(ADDRESS) {
        let client = TestApp::new(client_of(&format!("https://localhost:{port}"))).await;
        assert_eq!(client.bus().send(john()).await.unwrap(), "john snow");
        let command = Count {
            to: 3,
            fail_at: None,
        };
        let items = collect(client.bus().stream(command).await.unwrap()).await;
        assert_eq!(items.len(), 3);
        // The certificate is not for this name.
        let client = TestApp::new(client_of(&format!("https://127.0.0.1:{port}"))).await;
        let error = client.bus().send(john()).await.unwrap_err();
        assert!(cause(&error).contains("certificate"), "{}", cause(&error));
        return;
    }
    let server = serve(server()).await;
    let (authority, certificate, key) = certificates();
    let port = tls_in_front(server.address, certificate, key).await;
    let test = "a_trusted_https_certificate_is_checked_for_its_host_name";
    again_trusting(&authority, test, port.to_string()).await;
    server.stop().await;
}

#[cfg(all(target_os = "linux", feature = "tls-aws-lc-rs"))]
#[tokio::test(flavor = "multi_thread")]
async fn cnsa_only_on_both_sides_makes_a_call_and_takes_no_older_certificate() {
    if let Ok(ports) = std::env::var(ADDRESS) {
        let (of_cnsa, older) = ports.split_once(',').unwrap();
        let of_cnsa = format!("https://localhost:{of_cnsa}");
        let older = format!("https://localhost:{older}");
        for remote in [
            remote_to(&of_cnsa).cnsa_only(),
            remote_to(&of_cnsa),
            remote_to(&older),
        ] {
            let client = TestApp::new(bare().remote(remote)).await;
            assert_eq!(client.bus().send(john()).await.unwrap(), "john snow");
        }
        // That one has ML-KEM-1024 too, and is trusted.
        let client = TestApp::new(bare().remote(remote_to(&older).cnsa_only())).await;
        let error = client.bus().send(john()).await.unwrap_err();
        assert_eq!(remote_failure(&error), Some(RemoteFailure::NotSent));
        return;
    }
    let [authority, certificate, key] = pems(&rcgen::PKCS_ML_DSA_87);
    let tls = hworks::Tls::new(certificate, key).cnsa_only();
    let of_cnsa = serve(server().tls(tls)).await;
    let (older_authority, certificate, key) = certificates();
    let plain = serve(server()).await;
    let older = tls_in_front(plain.address, certificate, key).await;
    let test = "cnsa_only_on_both_sides_makes_a_call_and_takes_no_older_certificate";
    let ports = format!("{},{older}", of_cnsa.address.port());
    again_trusting(&(authority + &older_authority), test, ports).await;
    of_cnsa.stop().await;
    plain.stop().await;
}

// What would look like a card number where something else belongs.
const SECRET: &str = "4111111111111111";

#[tokio::test]
async fn an_answer_that_cannot_be_read_is_not_quoted() {
    let problem = format!("{{\"status\":\"{SECRET}\"}}");
    let fake = Fake::start(Behaviour::Answer(http("409 Conflict", true, &problem))).await;
    let client = TestApp::new(client_of(&fake.url)).await;
    let error = within(client.bus().send(john())).await.unwrap_err();
    let expected = "cannot be read as a `Problem`: a value that does not fit at line 1 column";
    assert!(cause(&error).contains(expected), "{}", cause(&error));
    assert!(!cause(&error).contains(SECRET), "{}", cause(&error));

    let frame = format!("{{\"{SECRET}\":1}}\n");
    let fake = Fake::start(Behaviour::Answer(open_answer(&frame))).await;
    let client = TestApp::new(client_of(&fake.url)).await;
    let command = Count {
        to: 1,
        fail_at: None,
    };
    let items = within(client.bus().stream(command)).await.unwrap();
    let error = collect(items).await.remove(0).unwrap_err();
    let expected = "a line of the answer cannot be read as a `Frame`: a value that does not fit";
    assert!(cause(&error).contains(expected), "{}", cause(&error));
    assert!(!cause(&error).contains(SECRET), "{}", cause(&error));
}

#[tokio::test]
async fn what_a_publisher_sends_is_not_quoted() {
    capture_logs();
    let broken = format!(
        "{{\"id\":\"{SECRET}\",\"claim\":\"c\",\"event\":\"OrderPlaced\",\"lease_ms\":1}}\n"
    );
    let good = "{\"id\":1,\"claim\":\"c\",\"event\":\"OrderPlaced\",\"lease_ms\":30000,\
                \"payload\":{\"id\":1}}\n";
    let done = http("200 OK", true, &format!("{{\"done\":\"{SECRET}\"}}"));
    let fake = Fake::start(Behaviour::ByPath(vec![
        ("/events/claim", open_answer(&format!("{broken}{good}"))),
        ("/events/confirm", done),
    ]))
    .await;
    let client = serve(subscriber(&fake.url, &Inbox::default(), "quoted")).await;
    let wrong = "cannot be read: a value that does not fit";
    let delivery = format!("a `Delivery` of {} {wrong}", fake.url);
    let confirm = format!("the `Done` of {} {wrong}", fake.url);
    until(|| logged(&delivery) >= 1 && logged(&confirm) >= 1).await;
    client.stop().await;
    assert_eq!(logged(SECRET), 0);
}

#[tokio::test]
async fn what_a_caller_sends_is_not_quoted() {
    capture_logs();
    let number: u64 = SECRET.parse().unwrap();
    let cases = [
        (
            CLAIM,
            json!({"subscriber": "a", "events": ["OrderPlaced"], "max": SECRET, "wait_ms": 0}),
            "a `Claim` cannot be read",
        ),
        (
            "/_hworks/remote/events/renew",
            json!({"subscriber": "a", "id": SECRET, "claim": "c"}),
            "a `Ticket` cannot be read",
        ),
        (
            CALL_FULL_NAME,
            json!({"first": number, "last": "b"}),
            "the payload is not a valid `FullName`: a `FullName` cannot be read",
        ),
        (
            "/_hworks/remote/streams/Count",
            json!({"to": SECRET, "fail_at": null}),
            "a `Count` cannot be read",
        ),
    ];
    for (path, body, expected) in cases {
        // Only one line a second is written for each kind, so each has its own application.
        let app = TestApp::new(server()).await;
        let response = call(&app, path, body).await;
        assert_eq!(response.status(), 400, "{path}");
        let expected = format!("{expected}: a value that does not fit at line 1 column");
        assert!(response.text().contains(&expected), "{}", response.text());
        assert!(!response.text().contains(SECRET), "{}", response.text());
        assert!(logged(&expected) >= 1, "{path}");
    }
    assert_eq!(logged(SECRET), 0);
}

#[tokio::test]
async fn a_problem_from_over_there_is_passed_on_at_a_bounded_length() {
    let problem = json!({
        "type": "about:blank",
        "title": "x",
        "status": 409,
        "code": "c".repeat(100_000),
        "detail": "d".repeat(100_000),
        "errors": {"first": ["e".repeat(60_000)], "second": ["e".repeat(60_000)]},
    });
    let answer = http("409 Conflict", true, &problem.to_string());
    let fake = Fake::start(Behaviour::Answer(answer)).await;
    let client = TestApp::new(client_of(&fake.url)).await;
    let error = within(client.bus().send(john())).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::CONFLICT);
    assert_eq!(error.detail().map(str::len), Some(2048 + 3));
    assert_eq!(error.code().map(str::len), Some(2048 + 3));
    let passed_on = error.problem().errors;
    assert_eq!(passed_on.keys().collect::<Vec<_>>(), ["first"]);
}

// Publishes until the subscriber has got something: it is there from its first claim on.
async fn publish_until(server: &Served, inbox: &Inbox) {
    within(async {
        let mut id = 0;
        while inbox.done().is_empty() {
            server.bus.publish(placed(id)).await.unwrap();
            id += 1;
            sleep(100).await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_subscriber_that_is_gone_gives_up_its_place() {
    capture_logs();
    let events = publishes()
        .expire_events_after(Duration::from_secs(2))
        .max_unlisted_subscribers(1);
    let server = serve(publisher(events)).await;
    let (first, second) = (Inbox::default(), Inbox::default());
    let one = serve(subscriber(&server.url, &first, "gone-soon")).await;
    publish_until(&server, &first).await;
    let two = serve(subscriber(&server.url, &second, "waiting")).await;
    until(|| logged("so `waiting` is refused") >= 1).await;
    one.stop().await;
    publish_until(&server, &second).await;
    let forgotten = "forgot subscribers that have not connected for 2s, and removed the";
    until(|| logged(forgotten) >= 1).await;
    assert!(logged("events that waited for them: `gone-soon`") >= 1);
    two.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn the_number_of_unknown_subscribers_is_a_setting() {
    let none = publishes()
        .known_subscribers(["billing"])
        .max_unlisted_subscribers(0);
    let server = TestApp::new(publisher(none)).await;
    let body = claim_body("anyone", &["OrderPlaced"], 0, 0);
    let response = call(&server, CLAIM, body).await;
    assert_eq!(response.status(), 403);
    let why = "RemoteServer::max_unlisted_subscribers is 0";
    assert!(response.text().contains(why), "{}", response.text());
    assert!(take(&server, "billing").await.is_empty());

    let server = TestApp::new(publisher(publishes().max_unlisted_subscribers(2))).await;
    assert!(take(&server, "a").await.is_empty());
    assert!(take(&server, "b").await.is_empty());
    let response = call(&server, CLAIM, claim_body("c", &["OrderPlaced"], 0, 0)).await;
    assert_eq!(response.status(), 403);
}

#[tokio::test]
async fn an_event_is_at_most_a_mebibyte_unless_the_limit_is_raised() {
    const MIB: usize = 1024 * 1024;
    // The JSON around the content is 14 bytes.
    let parcel = |bytes: usize| Parcel {
        content: "x".repeat(bytes - 14),
    };
    let events = || {
        let events = RemoteServer::new(KEY).event::<Parcel>();
        events.known_subscribers(["billing"])
    };
    let server = TestApp::new(publisher(events())).await;
    server.bus().publish(parcel(MIB)).await.unwrap();
    let error = server.bus().publish(parcel(MIB + 1)).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(claim(&server, "billing", &["Parcel"], 16).await.len(), 1);

    let server = TestApp::new(publisher(events().event_size_limit(2 * MIB))).await;
    server.bus().publish(parcel(MIB + 1)).await.unwrap();
    assert_eq!(claim(&server, "billing", &["Parcel"], 16).await.len(), 1);
}

#[tokio::test]
async fn a_known_subscriber_gets_what_it_asks_for_once_it_has_connected() {
    let server = TestApp::new(publisher(publishes().known_subscribers(["billing"]))).await;
    let publish = async |id| server.bus().publish(OrderCancelled { id }).await.unwrap();
    // Before its first connection, every listed event.
    server.bus().publish(placed(1)).await.unwrap();
    publish(2).await;
    assert_eq!(ids(&take(&server, "billing").await), [1]);
    // It has not asked for the other one yet, so no more of those are queued. What was
    // queued stays.
    publish(3).await;
    let got = claim(&server, "billing", &["OrderCancelled"], 16).await;
    assert_eq!(ids(&got), [2]);
    // Once it has asked, they are queued, whatever it asks for later.
    publish(4).await;
    server.bus().publish(placed(5)).await.unwrap();
    assert_eq!(ids(&take(&server, "billing").await), [5]);
    publish(6).await;
    let got = claim(&server, "billing", &["OrderCancelled"], 16).await;
    assert_eq!(ids(&got), [4, 6]);
}

#[tokio::test]
async fn handlers_that_take_too_long_are_stopped_and_the_event_comes_again() {
    capture_logs();
    let events = publishes()
        .known_subscribers(["limited"])
        .event_lease(Duration::from_millis(300));
    let server = serve(publisher(events)).await;
    let inbox = Inbox::default();
    *inbox.0.stuck.lock().unwrap() = Some(1);
    server.bus.publish(placed(1)).await.unwrap();
    let remote = Remote::new(server.url.as_str(), KEY)
        .subscribe::<OrderPlaced>("limited")
        .handler_time_limit(Duration::from_millis(500));
    let app = bare()
        .service(inbox.clone())
        .event_handler::<Placed>()
        .remote(remote);
    let client = serve(app).await;
    until(|| inbox.has(1)).await;
    assert_eq!(inbox.runs(), [1, 1]);
    assert_eq!(inbox.0.cut_off.load(Ordering::SeqCst), 1);
    let line = format!(
        "the handlers of an event `OrderPlaced` of {} did not finish within 500ms",
        server.url
    );
    assert!(logged(&line) >= 1);
    client.stop().await;
    server.stop().await;
}

// A subscriber that cannot renew its hold stops the handlers before the lease is over, by its
// own clock: after that the publisher may give the event to someone else.
#[tokio::test]
async fn handlers_are_stopped_when_their_hold_cannot_be_renewed() {
    capture_logs();
    let events = publishes()
        .known_subscribers(["cut"])
        .event_lease(Duration::from_secs(2));
    let server = serve(publisher(events)).await;
    let inbox = Inbox::default();
    *inbox.0.stuck.lock().unwrap() = Some(1);
    let client = serve(subscriber(&server.url, &inbox, "cut")).await;
    let url = server.url.clone();
    server.bus.publish(placed(1)).await.unwrap();
    until(|| inbox.runs() == [1]).await;
    let started = Instant::now();
    let stopping = tokio::spawn(server.stop());
    until(|| inbox.0.cut_off.load(Ordering::SeqCst) == 1).await;
    let after = started.elapsed();
    assert!(after < Duration::from_secs(4), "{after:?}");
    let line = format!("lost hold of an event `OrderPlaced` of {url}");
    assert!(logged(&line) >= 1);
    assert!(inbox.done().is_empty());
    client.stop().await;
    within(stopping).await.unwrap();
}

// What no log line may show, wherever the payload that holds it goes.
const MARKER: &str = "marker-4111-1111-1111-1111";

#[command(result = u32)]
pub struct Marked {
    pub how: String,
    pub note: String,
}

#[command_handler]
pub struct MarkedHandler;

impl CommandHandler for MarkedHandler {
    type Command = Marked;

    async fn handle(&self, command: Marked) -> Result<u32> {
        misbehave(&command.how, &command.note).await?;
        Ok(1)
    }
}

// Fails as `how` says, never with the note in words of its own. serde's error quotes it.
async fn misbehave(how: &str, note: &str) -> Result<()> {
    match how {
        "error" => Err(ApiError::conflict("not now")),
        "internal" => Err(ApiError::internal("broken")),
        "serde" => {
            serde_json::from_str::<u32>(&format!("\"{note}\""))?;
            Ok(())
        }
        "panic" => panic!("broken"),
        "slow" => {
            sleep(2_000).await;
            Ok(())
        }
        _ => Ok(()),
    }
}

#[command(stream = u32)]
pub struct MarkedStream {
    pub note: String,
}

#[command_handler]
pub struct MarkedStreamHandler;

impl StreamHandler for MarkedStreamHandler {
    type Command = MarkedStream;

    async fn handle(&self, command: MarkedStream, _: Sender<u32>) -> Result<()> {
        misbehave("serde", &command.note).await
    }
}

#[command(result = u32, name = "Typed")]
pub struct Typed {
    pub amount: u32,
}

#[command_handler]
pub struct TypedHandler;

impl CommandHandler for TypedHandler {
    type Command = Typed;

    async fn handle(&self, command: Typed) -> Result<u32> {
        Ok(command.amount)
    }
}

// What a caller of another version might send under that name.
#[command(result = u32, name = "Typed")]
pub struct Mistyped {
    pub amount: String,
}

#[command(result = u32)]
pub struct Unlisted {
    pub note: String,
}

#[event]
pub struct Jotted {
    pub how: String,
    pub text: String,
}

// What a subscriber of another version might take under that name.
#[event(name = "Jotted")]
pub struct Misjotted {
    pub text: u32,
}

#[event_handler]
pub struct Jots;

impl EventHandler for Jots {
    type Event = Jotted;

    async fn handle(&self, event: &Jotted) -> Result<()> {
        misbehave(&event.how, &event.text).await
    }
}

#[event_handler]
pub struct Misjots;

impl EventHandler for Misjots {
    type Event = Misjotted;

    async fn handle(&self, _: &Misjotted) -> Result<()> {
        Ok(())
    }
}

fn marked(how: &str) -> Marked {
    Marked {
        how: how.into(),
        note: MARKER.into(),
    }
}

fn marked_server() -> App {
    let commands = RemoteServer::new(KEY)
        .command::<Marked>()
        .command::<MarkedStream>()
        .command::<Typed>();
    bare()
        .command_handler::<MarkedHandler>()
        .command_handler::<MarkedStreamHandler>()
        .command_handler::<TypedHandler>()
        .remote_server(commands)
}

// Commands that fail or are refused, sent, streamed and queued, each with the marker.
async fn commands_with_the_marker() {
    // One line a second is written of a command's failures, so each has a server of its own.
    for how in ["error", "internal", "serde", "panic"] {
        let server = serve(marked_server()).await;
        let remote = Remote::new(server.url.as_str(), KEY).command::<Marked>();
        let client = TestApp::new(bare().remote(remote)).await;
        client.bus().send(marked(how)).await.unwrap_err();
        server.stop().await;
    }
    let server = serve(marked_server()).await;
    let url = server.url.as_str();
    // Refused: a wrong key, a name that is not listed, a type that does not fit, too much.
    let remote = Remote::new(url, OTHER_KEY).command::<Marked>();
    let stranger = TestApp::new(bare().remote(remote)).await;
    stranger.bus().send(marked("ok")).await.unwrap_err();
    let remote = Remote::new(url, KEY)
        .command::<Unlisted>()
        .command::<Mistyped>()
        .command::<Marked>()
        .command::<MarkedStream>();
    let client = TestApp::new(bare().remote(remote)).await;
    let note = MARKER.to_owned();
    client.bus().send(Unlisted { note }).await.unwrap_err();
    let amount = MARKER.to_owned();
    client.bus().send(Mistyped { amount }).await.unwrap_err();
    let mut large = marked("ok");
    large.note = MARKER.repeat(100_000);
    client.bus().send(large).await.unwrap_err();
    let note = MARKER.to_owned();
    let items = client.bus().stream(MarkedStream { note }).await.unwrap();
    assert!(collect(items).await.iter().any(Result::is_err));
    let remote = Remote::new(url, KEY).command::<Marked>();
    let (queueing, jobs) = queueing(remote, JobSettings::new()).await;
    let failed = "remote call `Marked` failed: 500";
    let before = logged(failed);
    jobs.enqueue(marked("serde")).await.unwrap();
    until(|| logged(failed) > before).await;
    queueing.stop().await;
    server.stop().await;
    for line in [
        "remote call `Marked` failed: 401",
        "remote call `Unlisted` failed: 404",
        "remote call `Typed` failed: 400",
        "remote call `Marked` failed: 413",
        "remote call `MarkedStream` failed: 500",
        "a value that does not fit",
    ] {
        assert!(logged(line) >= 1, "{line}");
    }
}

// Subscribers that take the marker, fail on it, are too slow with it and cannot read it.
async fn subscribers_of_the_marker(publisher: &Served) -> [Served; 2] {
    let remote = Remote::new(publisher.url.as_str(), KEY)
        .subscribe::<Jotted>("jots")
        .handler_time_limit(Duration::from_millis(500));
    let jots = serve(bare().event_handler::<Jots>().remote(remote)).await;
    let remote = Remote::new(publisher.url.as_str(), KEY).subscribe::<Misjotted>("misjots");
    let misjots = serve(bare().event_handler::<Misjots>().remote(remote)).await;
    [jots, misjots]
}

fn jotted(how: &str) -> Jotted {
    Jotted {
        how: how.into(),
        text: MARKER.into(),
    }
}

fn jots_publisher() -> App {
    let events = RemoteServer::new(KEY)
        .event::<Jotted>()
        .known_subscribers(["jots", "misjots"])
        .event_size_limit(1000);
    publisher(events)
}

// Publishes events that are delivered, one that is too large, and waits for what is said of
// all of that. Then no line of any target shows the marker.
async fn events_with_the_marker(publisher: Served) {
    let subscribers = subscribers_of_the_marker(&publisher).await;
    for how in ["ok", "error", "serde", "panic", "slow"] {
        publisher.bus.publish(jotted(how)).await.unwrap();
    }
    let mut large = jotted("ok");
    large.text = MARKER.repeat(100);
    publisher.bus.publish(large).await.unwrap_err();
    let unhandled = format!("an event `Jotted` of {} was not handled", publisher.url);
    let lines = [
        "the event handler `Jots` failed on `Jotted`: JSON data error",
        "`Jots` panicked while handling `Jotted`",
        "did not finish within 500ms",
        "the payload of the event `Jotted` cannot be read",
        "an event `Jotted` was not queued",
        "the event `Jotted` was not passed on",
        &unhandled,
    ];
    until(|| lines.iter().all(|line| logged(line) >= 1)).await;
    for one in subscribers {
        one.stop().await;
    }
    publisher.stop().await;
}

fn says_nothing_of_the_marker() {
    let lines = EVERY_LINE.lock().unwrap();
    let shown: Vec<&String> = lines.iter().filter(|line| line.contains(MARKER)).collect();
    assert!(shown.is_empty(), "{shown:#?}");
}

#[tokio::test]
async fn no_log_line_shows_what_a_payload_holds() {
    capture_logs();
    // What would be shown if serde's text were logged.
    let quoted = serde_json::from_str::<u32>(&format!("\"{MARKER}\"")).unwrap_err();
    assert!(quoted.to_string().contains(MARKER));
    commands_with_the_marker().await;
    events_with_the_marker(serve(jots_publisher()).await).await;
    // And when there is no room to queue one.
    let full = RemoteServer::new(KEY)
        .event::<Jotted>()
        .known_subscribers(["jots"])
        .memory_queue_limit(10);
    let full = TestApp::new(publisher(full)).await;
    full.bus().publish(jotted("ok")).await.unwrap_err();
    says_nothing_of_the_marker();
}

// The sum of the counts that the lines holding `part` end with.
fn counted(part: &str) -> u64 {
    let lines = LINES.lock().unwrap();
    let lines = lines.iter().filter(|line| line.contains(part));
    lines
        .map(|line| {
            let end = line.rsplit_once('(').unwrap().1;
            end.split(' ').next().unwrap().parse::<u64>().unwrap()
        })
        .sum()
}

#[tokio::test]
async fn requests_that_are_turned_away_are_logged_once_a_second() {
    capture_logs();
    let app = TestApp::new(server()).await;
    let path = "/_hworks/remote/commands/Hammered";
    let line = "remote call `Hammered` failed: 401 Unauthorized";
    let started = Instant::now();
    for _ in 0..200 {
        assert_eq!(post(&app, path, OTHER_KEY, "{}").await.status(), 401);
    }
    let seconds = usize::try_from(started.elapsed().as_secs()).unwrap();
    assert!(logged(line) <= 1 + seconds, "{} lines", logged(line));
    // What was not written is counted in the next line.
    sleep(1100).await;
    post(&app, path, OTHER_KEY, "{}").await;
    assert_eq!(counted(line), 201);
}

// An event that only the test below sends.
#[event]
pub struct Garbled {
    pub id: u32,
}

#[event_handler]
pub struct OnGarbled;

impl EventHandler for OnGarbled {
    type Event = Garbled;

    async fn handle(&self, _: &Garbled) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn what_a_publisher_can_cause_is_logged_once_a_second() {
    capture_logs();
    let mut body = String::new();
    for id in 0..100 {
        let unasked = format!(
            "{{\"id\":{id},\"claim\":\"c\",\"event\":\"Unasked\",\"lease_ms\":1,\
             \"payload\":null}}\n"
        );
        let garbled = format!(
            "{{\"id\":{id},\"claim\":\"c\",\"event\":\"Garbled\",\"lease_ms\":1,\
             \"payload\":null}}\n"
        );
        body.push_str("not a delivery\n");
        body.push_str(&unasked);
        body.push_str(&garbled);
    }
    let fake = Fake::start(Behaviour::Answer(open_answer(&body))).await;
    let started = Instant::now();
    let remote = Remote::new(fake.url.as_str(), KEY).subscribe::<Garbled>("flooded");
    let client = serve(bare().event_handler::<OnGarbled>().remote(remote)).await;
    until(|| fake.connections() >= 3).await;
    // While the application runs, the bus says this one at once and then once a second.
    let unreadable = "the payload of the event `Garbled` cannot be read";
    let lines = logged(unreadable);
    let seconds = usize::try_from(started.elapsed().as_secs()).unwrap();
    assert!(lines <= 1 + seconds, "{lines}");
    client.stop().await;
    let seconds = usize::try_from(started.elapsed().as_secs()).unwrap();
    for line in [
        format!("a `Delivery` of {} cannot be read", fake.url),
        format!(
            "{} sent an event `Unasked` that was not asked for",
            fake.url
        ),
        format!("an event `Garbled` of {} was not handled", fake.url),
    ] {
        let lines = logged(&line);
        assert!((1..=1 + seconds).contains(&lines), "{line}: {lines}");
    }
    // The bus's own line: the first at once, one a second, and what is left at the stop.
    let lines = logged(unreadable);
    assert!((1..=2 + seconds).contains(&lines), "{lines}");
}

#[tokio::test]
async fn events_waiting_in_memory_are_bounded() {
    let events = || {
        let events = RemoteServer::new(KEY).event::<Parcel>();
        events.known_subscribers(["billing"])
    };
    // With what a copy takes besides, just under 1 MiB each: 64 fit into 64 MiB.
    let parcel = || Parcel {
        content: "x".repeat(1024 * 1024 - 1000),
    };
    let server = TestApp::new(publisher(events())).await;
    for _ in 0..64 {
        server.bus().publish(parcel()).await.unwrap();
    }
    let error = server.bus().publish(parcel()).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let why = "RemoteServer::memory_queue_limit";
    assert!(cause(&error).contains(why), "{}", cause(&error));

    let server = TestApp::new(publisher(events().memory_queue_limit(100))).await;
    let empty = Parcel {
        content: String::new(),
    };
    server.bus().publish(empty).await.unwrap_err();
}

// Writes "cut off" unless the handler gets to its end.
struct Unfinished(Option<Journal>);

impl Drop for Unfinished {
    fn drop(&mut self) {
        if let Some(journal) = &self.0 {
            journal.write("cut off");
        }
    }
}

async fn work(journal: &Journal, millis: u64) -> Result<u32> {
    journal.write("started");
    let mut unfinished = Unfinished(Some(journal.clone()));
    sleep(millis).await;
    unfinished.0 = None;
    journal.write("finished");
    Ok(7)
}

fn holds_line(journal: &Journal, line: &str) -> bool {
    journal.0.lock().unwrap().iter().any(|one| one == line)
}

#[command(result = u32)]
pub struct Slow {
    pub millis: u64,
}

#[command_handler]
pub struct SlowHandler {
    journal: Journal,
}

impl CommandHandler for SlowHandler {
    type Command = Slow;

    async fn handle(&self, command: Slow) -> Result<u32> {
        work(&self.journal, command.millis).await
    }
}

// As `Slow`, for the test that sends it directly: what the server logs names the command.
#[command(result = u32)]
pub struct Dawdle {
    pub millis: u64,
}

#[command_handler]
pub struct DawdleHandler {
    journal: Journal,
}

impl CommandHandler for DawdleHandler {
    type Command = Dawdle;

    async fn handle(&self, command: Dawdle) -> Result<u32> {
        work(&self.journal, command.millis).await
    }
}

fn slow_server(journal: &Journal) -> App {
    bare()
        .service(journal.clone())
        .command_handler::<SlowHandler>()
        .command_handler::<DawdleHandler>()
        .remote_server(RemoteServer::new(KEY).command::<Slow>().command::<Dawdle>())
}

// An application that sends the commands of `remote` from a job queue in memory.
async fn queueing(remote: Remote, settings: JobSettings) -> (Served, Jobs) {
    let jobs = Arc::new(OnceLock::new());
    let slot = jobs.clone();
    let app =
        bare()
            .jobs(settings)
            .remote(remote)
            .on_start(Phase::AfterServices, |startup| async move {
                let _ = slot.set(startup.get::<Jobs>()?);
                Ok(())
            });
    let served = serve(app).await;
    (served, jobs.get().unwrap().clone())
}

#[tokio::test]
async fn a_queued_command_may_take_longer_than_a_call() {
    let journal = Journal::default();
    let server = serve(slow_server(&journal)).await;
    let remote = Remote::new(server.url.as_str(), KEY)
        .command::<Slow>()
        .timeout(Duration::from_millis(500));
    let (client, jobs) = queueing(remote, JobSettings::new()).await;
    // Longer than the silence that ends it, so signs of life have to come.
    let id = jobs.enqueue(Slow { millis: 4500 }).await.unwrap();
    let result = within(async {
        loop {
            if let Some(result) = jobs.result::<Slow>(id).await.unwrap() {
                return result;
            }
            sleep(20).await;
        }
    })
    .await;
    assert_eq!(result, 7);
    assert_eq!(journal.take(), ["started", "finished"]);
    client.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn a_call_is_bound_by_its_time_and_the_handler_is_then_cut_off() {
    capture_logs();
    let journal = Journal::default();
    let server = serve(slow_server(&journal)).await;
    let remote = Remote::new(server.url.as_str(), KEY)
        .command::<Dawdle>()
        .timeout(Duration::from_millis(500));
    let client = TestApp::new(bare().remote(remote)).await;
    let bus = client.bus();
    let sending = bus.send(Dawdle { millis: 60_000 });
    let error = within(sending).await.unwrap_err();
    assert_eq!(remote_failure(&error), Some(RemoteFailure::NoAnswer));
    let line = "the caller of `Dawdle` went away, so its handler was cut off";
    until(|| logged(line) >= 1).await;
    assert_eq!(journal.take(), ["started", "cut off"]);
    server.stop().await;
}

#[tokio::test]
async fn a_queued_command_is_still_bound_by_the_time_limit_of_its_job() {
    capture_logs();
    let journal = Journal::default();
    let server = serve(slow_server(&journal)).await;
    let remote = Remote::new(server.url.as_str(), KEY).command::<Slow>();
    let settings = JobSettings::new().time_limit(Duration::from_millis(1234));
    let (_client, jobs) = queueing(remote, settings).await;
    jobs.enqueue(Slow { millis: 60_000 }).await.unwrap();
    let line = "(`Slow`), attempt 1 passed its time limit of 1.234s";
    until(|| logged(line) >= 1 && holds_line(&journal, "cut off")).await;
}

#[tokio::test]
async fn a_queued_command_is_given_up_when_the_other_application_goes_silent() {
    capture_logs();
    let headers = "HTTP/1.1 200 OK\r\nhworks-remote: 1\r\n\r\n";
    let fake = Fake::start(Behaviour::Stall(headers.into())).await;
    let remote = Remote::new(fake.url.as_str(), KEY)
        .command::<Slow>()
        .timeout(Duration::from_millis(500));
    let (_client, jobs) = queueing(remote, JobSettings::new()).await;
    jobs.enqueue(Slow { millis: 0 }).await.unwrap();
    let line = format!("from {}: the stream went silent", fake.url);
    until(|| logged(&line) >= 1).await;
}

// The warnings about plain HTTP that name this port.
fn warned(port: u16) -> usize {
    let lines = LINES.lock().unwrap();
    let port = format!(":{port} is plain http:// to another machine");
    lines
        .iter()
        .filter(|line| line.contains(&port) && line.contains("its key travels unencrypted"))
        .count()
}

#[tokio::test]
async fn plain_http_to_another_machine_is_warned_about_at_start() {
    capture_logs();
    let to = |url: String| bare().remote(Remote::new(url, KEY).command::<FullName>());
    let far = [
        ("warn.test", 39_001),
        ("10.1.2.3", 39_002),
        ("[2001:db8::1]", 39_003),
    ];
    for (host, port) in far {
        TestApp::new(to(format!("http://{host}:{port}/"))).await;
        assert_eq!(warned(port), 1, "{host}");
    }
    let near = [
        "http://localhost",
        "http://127.1.2.3",
        "http://[::1]",
        "http://orders.localhost",
        "http://[::ffff:127.0.0.1]",
        "https://warn.test",
    ];
    for (port, host) in (39_010..).zip(near) {
        TestApp::new(to(format!("{host}:{port}"))).await;
        assert_eq!(warned(port), 0, "{host}");
    }
    // Once for two `Remote`s that are one.
    let remote = || Remote::new("http://warn.test:39020", KEY);
    let app = bare()
        .remote(remote().command::<FullName>())
        .remote(remote().command::<Count>());
    TestApp::new(app).await;
    assert_eq!(warned(39_020), 1);
}

#[tokio::test]
async fn no_proxy_of_the_environment_is_used() {
    // In the process that this test starts below, whose environment names a proxy.
    if std::env::var_os("HWORKS_TEST_BEHIND_A_PROXY").is_some() {
        // Nothing listens there, so a direct call is refused.
        let (_held, address) = refusing_port().await;
        let remote = Remote::new(format!("http://{address}"), KEY)
            .command::<FullName>()
            .connect_timeout(Duration::from_millis(200));
        let client = TestApp::new(bare().remote(remote)).await;
        let error = within(client.bus().send(john())).await.unwrap_err();
        let failure = remote_failure(&error);
        assert_eq!(failure, Some(RemoteFailure::NotSent), "{}", cause(&error));
        return;
    }
    // It would answer for that address.
    let proxy = Fake::start(Behaviour::Answer(http("200 OK", true, "\"x\""))).await;
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", "no_proxy_of_the_environment_is_used"])
        .env("HWORKS_TEST_BEHIND_A_PROXY", "1");
    for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        child.env(name, &proxy.url);
    }
    for name in ["NO_PROXY", "no_proxy", "REQUEST_METHOD"] {
        child.env_remove(name);
    }
    let run = tokio::task::spawn_blocking(move || child.output());
    let output = run.await.unwrap().unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && said.contains("1 passed"),
        "{said}"
    );
    assert_eq!(proxy.connections(), 0);
}

#[tokio::test]
async fn an_event_is_held_for_as_long_as_its_handlers_run() {
    let events = publishes().event_lease(Duration::from_millis(1500));
    let server = TestApp::new(publisher(events)).await;
    let inbox = Inbox::default();
    *inbox.0.stuck.lock().unwrap() = Some(1);
    let client = linked(&server, &inbox, "billing").await;
    server.bus().publish(placed(1)).await.unwrap();
    let watching = async {
        until(|| inbox.runs() == [1]).await;
        // Without renewals it would go out again after the lease and a second: 2.5 s.
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(4) {
            let got = take(&server, "billing").await;
            assert!(got.is_empty(), "handed out while it is handled");
            sleep(100).await;
        }
        inbox.0.go.notify_one();
    };
    within(async { tokio::join!(client.receive_remote_events(), watching) }).await;
    assert_eq!(inbox.done(), [1]);
}

#[tokio::test]
async fn a_claim_hands_out_16_events_at_most() {
    let server = TestApp::new(publisher(publishes().known_subscribers(["billing"]))).await;
    for id in 0..40 {
        server.bus().publish(placed(id)).await.unwrap();
    }
    let got = claim(&server, "billing", &["OrderPlaced"], 1000).await;
    assert_eq!(got.len(), 16);
}

#[tokio::test]
async fn an_idle_connection_is_given_up_before_the_other_side_closes_it() {
    let answer = "HTTP/1.1 200 OK\r\nhworks-remote: 1\r\ncontent-length: 3\r\n\r\n\"x\"";
    let fake = Fake::start(Behaviour::Keep(answer.into())).await;
    let client = TestApp::new(client_of(&fake.url)).await;
    for _ in 0..2 {
        assert_eq!(within(client.bus().send(john())).await.unwrap(), "x");
        // The connection goes back to be used again in its own time.
        sleep(200).await;
    }
    assert_eq!(fake.connections(), 1, "calls that follow share one");
    // Past 15 seconds, and well before the 30 after which HWorks closes one.
    sleep(16_000).await;
    within(client.bus().send(john())).await.unwrap();
    assert_eq!(fake.connections(), 2);
}

// Claims and confirms all that `name` gets of `events`, and says which ids there were.
async fn drain(app: &TestApp, name: &str, events: &[&str]) -> Vec<u64> {
    let mut all = Vec::new();
    loop {
        let got = claim(app, name, events, 16).await;
        if got.is_empty() {
            all.sort_unstable();
            return all;
        }
        for one in &got {
            assert!(tell(app, "confirm", name, one).await);
        }
        all.extend(ids(&got));
    }
}

// Events that a publisher took are not lost to what a subscriber asks for, by whichever of its
// instances and in whatever order. `server` starts a publisher that knows the subscriber it is
// given, and `passes` lets time go by for one.
async fn keeps_what_it_took(
    server: impl AsyncFn(&'static str) -> TestApp,
    passes: impl AsyncFn(&TestApp, Duration),
) {
    let both = ["OrderPlaced", "OrderCancelled"];
    // The first claim names another event than what waits.
    let first = server("audit").await;
    for id in 0..10 {
        first.bus().publish(placed(id)).await.unwrap();
    }
    let got = claim(&first, "audit", &["OrderCancelled"], 16).await;
    assert!(got.is_empty(), "{got:?}");
    let got = drain(&first, "audit", &["OrderPlaced"]).await;
    assert_eq!(got, (0..10).collect::<Vec<_>>());

    // A rolling deploy: the new version asks for one event more and then is away for a while,
    // as the old one goes on asking.
    let rolled = server("billing").await;
    assert!(take(&rolled, "billing").await.is_empty());
    assert!(claim(&rolled, "billing", &both, 16).await.is_empty());
    for id in 0..10 {
        rolled.bus().publish(OrderCancelled { id }).await.unwrap();
        assert!(take(&rolled, "billing").await.is_empty());
    }
    passes(&rolled, Duration::from_secs(85)).await;
    let got = drain(&rolled, "billing", &both).await;
    assert_eq!(got, (0..10).collect::<Vec<_>>());

    // What is published once it asks for an event again, after it did not, stays.
    let again = server("ship").await;
    for events in [["OrderPlaced"], ["OrderCancelled"], ["OrderPlaced"]] {
        assert!(claim(&again, "ship", &events, 16).await.is_empty());
    }
    for id in 0..20 {
        again.bus().publish(placed(id)).await.unwrap();
    }
    let got = drain(&again, "ship", &["OrderPlaced"]).await;
    assert_eq!(got, (0..20).collect::<Vec<_>>());
}

#[tokio::test(start_paused = true)]
async fn what_a_subscriber_asks_for_deletes_nothing() {
    let server = async |known| {
        let events = publishes().known_subscribers([known]);
        TestApp::new(publisher(events)).await
    };
    keeps_what_it_took(server, async |_: &TestApp, by| {
        tokio::time::advance(by).await
    })
    .await;
}

// The events that the instances of one subscriber ask for, one each.
const ASKED: [&str; 3] = ["OrderPlaced", "OrderCancelled", "OrderShipped"];

// Six instances of one subscriber ask, at once and in one order after another, either of two
// instances of the publisher, while these publish 30 of each.
async fn ask_for_different_events(servers: [&TestApp; 2]) {
    let ask = async |round: usize| {
        let asking = (0..6).map(|instance| {
            let server = servers[(instance + round) % 2];
            let event = ASKED[(instance * (round + 1) + round) % 3];
            async move { claim(server, "mixed", &[event], 0).await }
        });
        assert!(join_all(asking).await.iter().all(Vec::is_empty));
    };
    ask(0).await;
    let publishing = join_all((0..30).map(|id| {
        let bus = servers[id as usize % 2].bus();
        async move {
            bus.publish(placed(id)).await.unwrap();
            bus.publish(OrderCancelled { id }).await.unwrap();
            bus.publish(OrderShipped { id }).await.unwrap();
        }
    }));
    let asking = async {
        for round in 1..5 {
            ask(round).await;
        }
    };
    tokio::join!(publishing, asking);
}

async fn each_instance_gets_its_own(server: &TestApp) {
    let all: Vec<u64> = (0..30).collect();
    for event in ASKED.iter().rev() {
        assert_eq!(drain(server, "mixed", &[event]).await, all, "{event}");
    }
}

#[tokio::test]
async fn instances_that_ask_for_different_events_each_get_theirs() {
    let server = TestApp::new(publisher(publishes().event::<OrderShipped>())).await;
    ask_for_different_events([&server, &server]).await;
    each_instance_gets_its_own(&server).await;
}

#[tokio::test]
async fn a_silent_subscriber_that_is_not_known_never_fails_a_publish() {
    capture_logs();
    let events = RemoteServer::new(KEY)
        .event::<Parcel>()
        .known_subscribers(["billing"]);
    let server = TestApp::new(publisher(events)).await;
    assert!(claim(&server, "silent", &["Parcel"], 0).await.is_empty());
    let content = "x".repeat(1_000_000);
    for number in 0..100 {
        let parcel = Parcel {
            content: content.clone(),
        };
        let published = server.bus().publish(parcel).await;
        assert!(published.is_ok(), "{number}: {published:?}");
        let got = claim(&server, "billing", &["Parcel"], 1).await;
        assert!(tell(&server, "confirm", "billing", &got[0]).await);
    }
    assert!(logged("of the oldest events of subscribers that are not known") >= 1);
    // The silent one holds half of what the queues may take.
    let mut held = 0;
    loop {
        let got = claim(&server, "silent", &["Parcel"], 16).await;
        if got.is_empty() {
            break;
        }
        held += got.len();
    }
    assert!((30..=34).contains(&held), "{held}");
}

// Says when `line` was written more often than `a_second` allows since `started`.
fn assert_not_more(line: &str, a_second: usize, started: Instant) {
    let seconds = usize::try_from(started.elapsed().as_secs()).unwrap();
    let lines = logged(line);
    assert!((1..=a_second + seconds).contains(&lines), "{line}: {lines}");
}

#[tokio::test]
async fn a_command_that_keeps_failing_is_logged_once_a_second() {
    capture_logs();
    let app = bare()
        .command_handler::<BrokenHandler>()
        .remote_server(RemoteServer::new(KEY).command::<Broken>());
    let server = TestApp::new(app).await;
    let path = "/_hworks/remote/commands/Broken";
    let fail = async |conflict: bool| {
        let status = call(&server, path, json!({"conflict": conflict})).await;
        assert_eq!(status.status(), if conflict { 409 } else { 500 });
    };
    let started = Instant::now();
    for conflict in [true, false] {
        for _ in 0..100 {
            fail(conflict).await;
        }
    }
    // Failures of the server are told apart from those of its callers.
    let conflicts = "remote call `Broken` failed: 409 Conflict";
    let internal = "remote call `Broken` failed: 500 Internal Server Error";
    assert_not_more(conflicts, 1, started);
    assert_not_more(internal, 1, started);
    // What was not written is counted in the next line.
    sleep(1100).await;
    fail(true).await;
    fail(false).await;
    assert_eq!((counted(conflicts), counted(internal)), (101, 101));
}

#[tokio::test]
async fn an_event_too_large_to_queue_is_logged_once_a_second() {
    capture_logs();
    let events = RemoteServer::new(KEY)
        .event::<Bulky>()
        .known_subscribers(["billing"])
        .event_size_limit(100);
    let server = TestApp::new(publisher(events)).await;
    let publish = async || {
        let content = "x".repeat(200);
        let published = server.bus().publish(Bulky { content }).await;
        assert_eq!(
            published.unwrap_err().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
    };
    let started = Instant::now();
    for _ in 0..100 {
        publish().await;
    }
    let refused = "an event `Bulky` was not queued";
    assert_not_more(refused, 1, started);
    // And what the bus says of it, as of anything that keeps failing, ten times a second.
    assert_not_more("the event `Bulky` was not passed on", 10, started);
    sleep(1100).await;
    publish().await;
    assert_eq!(counted(refused), 101);
}

#[tokio::test]
async fn a_handler_that_fails_for_every_event_of_a_publisher_is_logged_ten_times_a_second() {
    capture_logs();
    let events = RemoteServer::new(KEY)
        .event::<Rejected>()
        .known_subscribers(["rejects"]);
    let server = TestApp::new(publisher(events)).await;
    let remote = Remote::new("http://publisher.test", KEY).subscribe::<Rejected>("rejects");
    let client = TestApp::new(bare().event_handler::<Rejects>().remote(remote)).await;
    client.link(&server).await;
    for id in 0..100 {
        server.bus().publish(Rejected { id }).await.unwrap();
    }
    let started = Instant::now();
    client.receive_remote_events().await;
    let line = "the event handler `Rejects` failed on `Rejected`";
    assert_not_more(line, 10, started);
    assert!(logged(line) >= 10, "{}", logged(line));
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod on_databases {
    use futures_util::future::join_all;
    use hworks::Db;
    use hworks::sea_orm::{ConnectionTrait, DbBackend, Statement};

    use super::*;

    fn stored(url: &str, events: RemoteServer) -> App {
        publisher(events).database(url)
    }

    // A second instance of a publisher in a process of its own, whose wall clock the test
    // moves by minutes and hours while the first one's stays right. No instance compares its
    // clock with a time that another wrote, so nothing may change.
    #[cfg(target_os = "linux")]
    mod skew {
        use std::io::{BufRead, BufReader, Read};
        use std::path::Path;
        use std::process::{Child, Command, Stdio};
        use std::time::{SystemTime, UNIX_EPOCH};

        use crate::databases::{self, Engine};
        use crate::preload::Preload;
        use crate::*;

        // The database of the second instance, and the file that says how far off its clock is.
        const DATABASE: &str = "HWORKS_TEST_SKEWED_DATABASE";
        const CLOCK: &str = "HWORKS_TEST_SKEWED_CLOCK";

        // Loaded into the second instance, it adds to its wall clock the seconds in that file.
        const SHIM: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

int clock_gettime(clockid_t clock, struct timespec *now) {
    static int (*real)(clockid_t, struct timespec *);
    if (!real) *(void **)&real = dlsym(RTLD_NEXT, "clock_gettime");
    int result = real(clock, now);
    const char *path = getenv("HWORKS_TEST_SKEWED_CLOCK");
    if (result == 0 && path && (clock == CLOCK_REALTIME || clock == CLOCK_REALTIME_COARSE)) {
        FILE *file = fopen(path, "r");
        long seconds = 0;
        if (file) {
            if (fscanf(file, "%ld", &seconds) != 1) seconds = 0;
            fclose(file);
        }
        now->tv_sec += seconds;
    }
    return result;
}
"#;

        #[command(result = i64)]
        pub struct WallClock {}

        #[command_handler]
        pub struct WallClockHandler;

        impl CommandHandler for WallClockHandler {
            type Command = WallClock;

            async fn handle(&self, _: WallClock) -> Result<i64> {
                Ok(wall_millis())
            }
        }

        #[command(result = u32)]
        pub struct PublishThere {
            pub cancelled: bool,
            pub ids: Vec<u32>,
        }

        #[command_handler]
        pub struct PublishThereHandler {
            bus: Bus,
        }

        impl CommandHandler for PublishThereHandler {
            type Command = PublishThere;

            async fn handle(&self, command: PublishThere) -> Result<u32> {
                for id in command.ids {
                    match command.cancelled {
                        true => self.bus.publish(OrderCancelled { id }).await?,
                        false => self.bus.publish(placed(id)).await?,
                    }
                }
                Ok(0)
            }
        }

        fn wall_millis() -> i64 {
            let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            i64::try_from(since.as_millis()).unwrap()
        }

        // Both instances are this application.
        fn instance(database: &str) -> App {
            let events = publishes()
                .command::<WallClock>()
                .command::<PublishThere>()
                .known_subscribers(["billing"])
                .event_lease(Duration::from_secs(1))
                .expire_events_after(Duration::from_secs(8));
            bare()
                .command_handler::<WallClockHandler>()
                .command_handler::<PublishThereHandler>()
                .remote_server(events)
                .database(database)
                .migrate_on_start()
        }

        // The second instance, for as long as this lives.
        struct Elsewhere {
            process: Child,
            url: String,
        }

        impl Drop for Elsewhere {
            fn drop(&mut self) {
                let _ = self.process.kill();
                let _ = self.process.wait();
            }
        }

        async fn elsewhere(test: &str, database: &str, shim: &Preload, clock: &Path) -> Elsewhere {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", test, "--ignored", "--nocapture"])
                .env(CLOCK, clock)
                .env(DATABASE, database)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            let mut process = shim.load(&mut command).spawn().unwrap();
            let lines = BufReader::new(process.stdout.take().unwrap()).lines();
            let mut started = Elsewhere {
                process,
                url: String::new(),
            };
            let url = tokio::task::spawn_blocking(move || {
                let mut lines = lines.map_while(std::result::Result::ok);
                let url = lines.find_map(|line| Some(line.split_once("serving ")?.1.to_owned()));
                // Read to its end, so that the other process never waits for this one.
                std::thread::spawn(move || lines.for_each(drop));
                url
            });
            let url = within(url).await.unwrap();
            started.url = url.expect("the second instance did not start");
            started
        }

        // What the second instance does: it serves until the first one closes the pipe.
        async fn second(database: String) {
            let served = serve(instance(&database)).await;
            println!("serving {}", served.url);
            let closed =
                tokio::task::spawn_blocking(|| std::io::stdin().read_to_end(&mut Vec::new()));
            closed.await.unwrap().unwrap();
            served.stop().await;
        }

        // The subscriber protocol, spoken to an instance over a socket.
        async fn ask(url: &str, path: &str, body: Value) -> String {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let response = client
                .post(format!("{url}{path}"))
                .header("authorization", format!("Bearer {KEY}"))
                .header("content-type", "application/json")
                .body(body.to_string())
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 200);
            response.text().await.unwrap()
        }

        async fn claim_at(url: &str, name: &str, event: &str) -> Vec<Value> {
            let text = ask(url, CLAIM, claim_body(name, &[event], 16, 0)).await;
            let lines = text.lines().filter(|line| !line.is_empty());
            lines
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }

        async fn tell_at(url: &str, what: &str, delivery: &Value) -> bool {
            let body = json!({
                "subscriber": "billing", "id": delivery["id"], "claim": delivery["claim"]
            });
            let text = ask(url, &format!("/_hworks/remote/events/{what}"), body).await;
            let answer: Value = serde_json::from_str(&text).unwrap();
            answer["done"].as_bool().unwrap()
        }

        fn sorted(deliveries: &[Value]) -> Vec<u64> {
            let mut ids = ids(deliveries);
            ids.sort_unstable();
            ids
        }

        async fn clocks_apart(database: String, test: &str) {
            let shim = Preload::build(SHIM, &[]);
            let clock = shim.file("clock");
            // Replaced in one step, so that it is never read half written.
            let set = |seconds: i64| {
                std::fs::write(shim.file("next"), seconds.to_string()).unwrap();
                std::fs::rename(shim.file("next"), &clock).unwrap();
            };
            set(0);

            let here = serve(instance(&database)).await;
            let there = elsewhere(test, &database, &shim, &clock).await;
            let remote = Remote::new(there.url.as_str(), KEY)
                .command::<WallClock>()
                .command::<PublishThere>();
            let client = TestApp::new(bare().remote(remote)).await;
            let publish_there = async |cancelled, ids: &[u32]| {
                let ids = ids.to_vec();
                client
                    .bus()
                    .send(PublishThere { cancelled, ids })
                    .await
                    .unwrap();
            };
            let set_there = async |offset: i64| {
                set(offset);
                let wrong = client.bus().send(WallClock {}).await.unwrap() - wall_millis();
                let wrong = wrong - offset * 1000;
                assert!(
                    wrong.abs() < 30_000,
                    "the clock did not move by {offset} s: {wrong}"
                );
            };
            let claim_there = async || claim_at(&there.url, "billing", "OrderPlaced").await;
            let claim_here = async || claim_at(&here.url, "billing", "OrderPlaced").await;

            // One from each of two clocks four hours apart: kept for as long as any other.
            set_there(7200).await;
            publish_there(true, &[900]).await;
            set_there(-7200).await;
            publish_there(true, &[901]).await;
            let published = tokio::time::Instant::now();

            for (round, offset) in [180, -180, 7200, -7200].into_iter().enumerate() {
                set_there(offset).await;
                let first_id = u32::try_from(round * 4).unwrap();
                publish_there(false, &[first_id, first_id + 1]).await;
                for id in [first_id + 2, first_id + 3] {
                    here.bus.publish(placed(id)).await.unwrap();
                }
                let all: Vec<u64> = (first_id..first_id + 4).map(u64::from).collect();
                // One holder at a time, whoever claims first.
                let (first, second) = match round % 2 {
                    0 => (&there.url, &here.url),
                    _ => (&here.url, &there.url),
                };
                let held = claim_at(first, "billing", "OrderPlaced").await;
                assert_eq!(sorted(&held), all, "{offset}");
                let other = claim_at(second, "billing", "OrderPlaced").await;
                assert!(other.is_empty(), "{offset}: {other:?}");
                for one in &held {
                    assert!(tell_at(second, "renew", one).await, "{offset}");
                }
                assert!(claim_at(first, "billing", "OrderPlaced").await.is_empty());
                // And not for ever: the lease of a second runs out, and the wait of one.
                sleep(2_300).await;
                let again = claim_at(second, "billing", "OrderPlaced").await;
                assert_eq!(sorted(&again), all, "{offset}");
                assert!(claim_at(first, "billing", "OrderPlaced").await.is_empty());
                for one in &held {
                    assert!(!tell_at(first, "confirm", one).await, "{offset}");
                }
                for one in &again {
                    assert!(tell_at(first, "confirm", one).await, "{offset}");
                }
            }

            // The two from the start have expired, on time.
            tokio::time::sleep_until(published + Duration::from_millis(8_500)).await;
            let expired = claim_at(&here.url, "billing", "OrderCancelled").await;
            assert!(expired.is_empty(), "{expired:?}");

            // A clock that steps while events are held.
            set_there(0).await;
            publish_there(false, &[100, 101]).await;
            let held = claim_there().await;
            assert_eq!(sorted(&held), [100, 101]);
            for offset in [7200, -7200, 180] {
                set_there(offset).await;
                for one in &held {
                    assert!(tell_at(&there.url, "renew", one).await, "{offset}");
                }
                assert!(claim_here().await.is_empty(), "{offset}");
                assert!(claim_there().await.is_empty(), "{offset}");
            }
            for one in &held {
                assert!(tell_at(&here.url, "confirm", one).await);
            }

            // Both sweep while the second one's clock is far off, either way: nothing goes
            // early, and nobody is forgotten.
            set_there(-7200).await;
            assert!(
                claim_at(&there.url, "drifter", "OrderPlaced")
                    .await
                    .is_empty()
            );
            publish_there(false, &[200, 201]).await;
            set_there(7200).await;
            sleep(4_500).await;
            here.bus.publish(placed(202)).await.unwrap();
            for name in ["billing", "drifter"] {
                let got = claim_at(&here.url, name, "OrderPlaced").await;
                assert_eq!(sorted(&got), [200, 201, 202], "{name}");
            }

            drop(there);
            here.stop().await;
        }

        async fn on(engine: Engine, test: &str) {
            // In the process that this test starts, it is the second instance.
            if let Ok(database) = std::env::var(DATABASE) {
                return second(database).await;
            }
            databases::run(engine, |database| clocks_apart(database, test)).await;
        }

        macro_rules! engines {
            ($($name:ident $engine:ident $needs:literal),*) => {$(
                #[tokio::test]
                #[ignore = $needs]
                async fn $name() {
                    let test = concat!("on_databases::skew::", stringify!($name));
                    on(Engine::$engine, test).await;
                }
            )*};
        }

        engines!(
            sqlite Sqlite "needs `cc` and LD_PRELOAD",
            postgres Postgres
                "needs `cc`, LD_PRELOAD and a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL",
            mysql Mysql "needs `cc`, LD_PRELOAD and a MySQL server: set HWORKS_TEST_MYSQL_URL",
            mariadb MariaDb
                "needs `cc`, LD_PRELOAD and a MariaDB server: set HWORKS_TEST_MARIADB_URL"
        );
    }

    pub async fn waits_in_the_database(url: String) {
        let events = || publishes().known_subscribers(["billing"]);
        let server = TestApp::new(stored(&url, events())).await;
        server.bus().publish(placed(1)).await.unwrap();
        drop(server);
        // Another instance, later: the event is still there.
        let server = TestApp::new(stored(&url, events())).await;
        let inbox = Inbox::default();
        let client = linked(&server, &inbox, "billing").await;
        client.receive_remote_events().await;
        assert_eq!(inbox.done(), [1]);
        client.receive_remote_events().await;
        assert_eq!(inbox.runs(), [1]);

        // What cannot be queued for everyone is an error to the publisher.
        let db = server.services().get::<Db>().unwrap();
        db.execute_unprepared("DROP TABLE hworks_remote_events")
            .await
            .unwrap();
        let error = server.bus().publish(placed(2)).await.unwrap_err();
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    pub async fn holds_each_claim(url: String) {
        let events = publishes().event_lease(Duration::from_millis(1000));
        let server = TestApp::new(stored(&url, events)).await;
        assert!(take(&server, "billing").await.is_empty());
        server.bus().publish(placed(1)).await.unwrap();
        server.bus().publish(placed(2)).await.unwrap();
        holds(&server).await;
    }

    pub async fn expires_events(url: String) {
        let events = publishes().expire_events_after(Duration::from_millis(300));
        let server = TestApp::new(stored(&url, events)).await;
        assert!(take(&server, "billing").await.is_empty());
        server.bus().publish(placed(1)).await.unwrap();
        sleep(500).await;
        assert!(take(&server, "billing").await.is_empty());
    }

    pub async fn caps_subscribers(url: String) {
        let events = publishes().known_subscribers(["billing"]);
        let server = TestApp::new(stored(&url, events)).await;
        fills(&server).await;
    }

    pub async fn is_shared_by_instances(url: String) {
        let events = || publishes().known_subscribers(["billing", "audit"]);
        let one = TestApp::new(stored(&url, events())).await;
        let two = TestApp::new(stored(&url, events())).await;

        // Both register subscribers at once, and none is lost.
        let register = |server: TestApp, name: String, event: &'static str| async move {
            let response = call(&server, CLAIM, claim_body(&name, &[event], 0, 0)).await;
            assert_eq!(response.status(), 200, "{}", response.text());
        };
        let mut registering = Vec::new();
        for number in 0..10 {
            let server = if number % 2 == 0 { &one } else { &two };
            registering.push(register(
                server.clone(),
                format!("d{number}"),
                "OrderPlaced",
            ));
        }
        registering.push(register(one.clone(), "both".into(), "OrderPlaced"));
        registering.push(register(two.clone(), "both".into(), "OrderCancelled"));
        within(join_all(registering)).await;

        // Both publish while instances of one subscriber name receive from each.
        let (billing, audit) = (Inbox::default(), Inbox::default());
        let receivers = [
            (linked(&one, &billing, "billing").await, billing.clone()),
            (linked(&two, &billing, "billing").await, billing.clone()),
            (linked(&one, &audit, "audit").await, audit.clone()),
            (linked(&two, &audit, "audit").await, audit.clone()),
        ];
        let publishing = join_all((0..100).map(|id| {
            let bus = if id % 2 == 0 { one.bus() } else { two.bus() };
            async move { bus.publish(placed(id)).await.unwrap() }
        }));
        let receiving = join_all(receivers.iter().map(|(client, inbox)| async move {
            while inbox.done().len() < 100 {
                client.receive_remote_events().await;
                sleep(10).await;
            }
        }));
        within(async { tokio::join!(publishing, receiving) }).await;
        // Nothing fails here, so each event ran once for each name.
        assert_eq!(billing.sorted(), (0..100).collect::<Vec<_>>());
        assert_eq!(audit.sorted(), (0..100).collect::<Vec<_>>());

        for number in 0..10 {
            let got = claim(&two, &format!("d{number}"), &["OrderPlaced"], 16).await;
            assert_eq!(got.len(), 16, "d{number}");
        }
        one.bus().publish(OrderCancelled { id: 1 }).await.unwrap();
        let got = claim(&one, "both", &["OrderCancelled"], 16).await;
        assert_eq!(got.len(), 1);
        let got = claim(&two, "both", &["OrderPlaced"], 16).await;
        assert_eq!(got.len(), 16);
    }

    // MySQL and MariaDB compare text without regard to case unless the column says otherwise.
    pub async fn keeps_names_that_differ_in_case_apart(url: String) {
        let events = publishes()
            .event::<Quietly>()
            .known_subscribers(["billing", "Billing"]);
        let server = TestApp::new(stored(&url, events)).await;
        for name in ["audit", "Audit"] {
            let got = claim(&server, name, &["OrderPlaced"], 0).await;
            assert!(got.is_empty());
        }
        server.bus().publish(placed(1)).await.unwrap();
        server.bus().publish(Quietly { id: 2 }).await.unwrap();
        // First to connect, and it asks for the other of the two events: what was queued for it
        // under `OrderPlaced` stays.
        let got = claim(&server, "billing", &["orderplaced"], 16).await;
        assert_eq!(ids(&got), [2]);
        for name in ["Billing", "audit", "Audit"] {
            let got = claim(&server, name, &["OrderPlaced"], 16).await;
            assert_eq!(ids(&got), [1], "{name}");
        }

        // A claim is one subscriber's, written as it was handed out.
        assert!(!tell(&server, "confirm", "BILLING", &got[0]).await);
        assert!(!tell(&server, "confirm", "Billing", &got[0]).await);
        let mut shouted = got[0].clone();
        let upper = shouted["claim"].as_str().unwrap().to_ascii_uppercase();
        shouted["claim"] = json!(upper);
        assert!(!tell(&server, "confirm", "billing", &shouted).await);
        assert!(tell(&server, "confirm", "billing", &got[0]).await);
        let got = claim(&server, "billing", &["OrderPlaced"], 16).await;
        assert_eq!(ids(&got), [1]);
    }

    // Sets back every time that is stored, which is as if the database's clock had gone on.
    async fn set_back(server: &TestApp, by: Duration) {
        let db = server.services().get::<Db>().unwrap();
        let by = by.as_millis();
        for statement in [
            format!(
                "UPDATE hworks_remote_events SET due = due - {by}, \
                 expires_at = expires_at - {by}, held_until = held_until - {by}"
            ),
            format!("UPDATE hworks_remote_payloads SET expires_at = expires_at - {by}"),
            format!("UPDATE hworks_remote_subscribers SET seen_at = seen_at - {by}"),
        ] {
            db.execute_unprepared(&statement).await.unwrap();
        }
    }

    pub async fn keeps_every_event_it_took(url: String) {
        let server = async |known: &'static str| {
            let events = publishes().known_subscribers([known]);
            TestApp::new(stored(&url, events)).await
        };
        keeps_what_it_took(server, async |server: &TestApp, by| {
            set_back(server, by).await
        })
        .await;

        // A restart, after which the first instance back asks for one event only.
        let events = ["OrderPlaced", "OrderCancelled"];
        let before = server("down").await;
        for event in events {
            assert!(claim(&before, "down", &[event], 16).await.is_empty());
        }
        for id in 0..40 {
            before.bus().publish(placed(id)).await.unwrap();
            before.bus().publish(OrderCancelled { id }).await.unwrap();
        }
        set_back(&before, Duration::from_secs(66)).await;
        drop(before);
        let after = server("down").await;
        for event in events {
            let got = drain(&after, "down", &[event]).await;
            assert_eq!(got, (0..40).collect::<Vec<_>>(), "{event}");
        }
    }

    pub async fn keeps_payloads_out_of_the_log(url: String) {
        capture_logs();
        let publisher = serve(jots_publisher().database(&url).migrate_on_start()).await;
        // One that is stored broken, with the marker in it, for both subscribers.
        publisher.bus.publish(jotted("ok")).await.unwrap();
        let db = hworks::sea_orm::Database::connect(url.as_str())
            .await
            .unwrap();
        let backend = db.get_database_backend();
        let value = match backend {
            DbBackend::Postgres => "CAST($1 AS json)",
            _ => "?",
        };
        let broken = format!("\"broken {MARKER}\"");
        let update = format!("UPDATE hworks_remote_payloads SET payload = {value}");
        let update = Statement::from_sql_and_values(backend, update, [broken.into()]);
        db.execute_raw(update).await.unwrap();
        events_with_the_marker(publisher).await;
        let unread = "a queued event `Jotted` cannot be read";
        assert!(logged(unread) >= 1);
        // The statements are among the lines that are looked at.
        let statement = "INSERT INTO";
        assert!(
            EVERY_LINE
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.contains(statement))
        );

        // And when the queue cannot be written.
        let publisher = serve(jots_publisher().database(&url).migrate_on_start()).await;
        db.execute_unprepared("DROP TABLE hworks_remote_payloads")
            .await
            .unwrap();
        publisher.bus.publish(jotted("ok")).await.unwrap_err();
        publisher.stop().await;
        says_nothing_of_the_marker();
    }

    pub async fn gives_each_instance_its_own(url: String) {
        let server = async || {
            let events = publishes().event::<OrderShipped>();
            TestApp::new(stored(&url, events)).await
        };
        let (one, two) = (server().await, server().await);
        ask_for_different_events([&one, &two]).await;
        drop((one, two));
        each_instance_gets_its_own(&server().await).await;
    }

    // Instances that first start together on an empty database all start.
    pub async fn starts_together(url: String) {
        let start = |_| {
            let app = publisher(publishes())
                .database(url.as_str())
                .migrate_on_start();
            app.assemble().start(StartOptions {
                background: false,
                testing: false,
            })
        };
        let started = join_all((0..4).map(start)).await;
        let refused: Vec<String> = started
            .into_iter()
            .filter_map(|one| one.err())
            .map(|error| error.to_string())
            .collect();
        assert!(refused.is_empty(), "{refused:?}");
    }

    // The client has no handler of its own and no `App::jobs`, and still gets its job table.
    pub async fn runs_queued_commands_elsewhere(url: String) {
        let journal = Journal::default();
        let app = bare()
            .service(journal.clone())
            .command_middleware::<Note>()
            .command_handler::<FullNameHandler>()
            .remote_server(RemoteServer::new(KEY).command::<FullName>());
        let server = serve(app).await;
        let jobs = Arc::new(OnceLock::new());
        let slot = jobs.clone();
        let app = bare()
            .remote(Remote::new(server.url.as_str(), KEY).command::<FullName>())
            .database(url.as_str())
            .migrate_on_start()
            .on_start(Phase::AfterServices, |startup| async move {
                let _ = slot.set(startup.get::<Jobs>()?);
                Ok(())
            });
        let client = serve(app).await;
        let jobs: &Jobs = jobs.get().unwrap();
        let id = jobs.enqueue(john()).await.unwrap();
        let result = within(async {
            loop {
                if let Some(result) = jobs.result::<FullName>(id).await.unwrap() {
                    return result;
                }
                sleep(10).await;
            }
        });
        assert_eq!(result.await, "john snow");
        assert_eq!(journal.take(), ["FullName"]);
        client.stop().await;
        server.stop().await;
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
use on_databases::{
    caps_subscribers, expires_events, gives_each_instance_its_own, holds_each_claim,
    is_shared_by_instances, keeps_every_event_it_took, keeps_names_that_differ_in_case_apart,
    keeps_payloads_out_of_the_log, runs_queued_commands_elsewhere, starts_together,
    waits_in_the_database,
};
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
on_every_database!(waits_in_the_database);
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
on_every_database!(holds_each_claim);
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
on_every_database!(expires_events);
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
on_every_database!(caps_subscribers);
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
on_every_database!(is_shared_by_instances);
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
on_every_database!(runs_queued_commands_elsewhere);
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
on_every_database!(keeps_names_that_differ_in_case_apart);
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
on_every_database!(starts_together);
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
on_every_database!(keeps_every_event_it_took);
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
on_every_database!(gives_each_instance_its_own);
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
on_every_database!(keeps_payloads_out_of_the_log);

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn only_a_command_that_can_be_queued_asks_for_a_job_table() {
    let start = |remote: Remote| {
        let app = bare().remote(remote).database("sqlite::memory:");
        app.assemble().start(StartOptions {
            background: false,
            testing: false,
        })
    };
    let remote = || Remote::new("http://away.test", KEY);
    assert!(start(remote().command::<Count>()).await.is_ok());
    let Err(error) = start(remote().command::<FullName>()).await else {
        panic!("the application started without its job table");
    };
    assert!(error.to_string().contains("hworks_jobs"), "{error}");
}
