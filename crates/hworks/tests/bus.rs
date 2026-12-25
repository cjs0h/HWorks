#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use hworks::http::Method;
use hworks::prelude::*;
use hworks::{AnyCommand, Phase, StartupError, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Barrier, Semaphore, oneshot};
use tokio::task::JoinHandle;

#[derive(Clone, Default)]
pub struct Journal(Arc<Mutex<Vec<String>>>);

impl Journal {
    fn write(&self, line: impl Into<String>) {
        self.0.lock().unwrap().push(line.into());
    }

    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }

    async fn has(&self, line: &str) {
        until(|| self.lines().iter().any(|l| l == line)).await;
    }
}

async fn within<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), work)
        .await
        .expect("it did not happen in time")
}

async fn until(mut done: impl FnMut() -> bool) {
    within(async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
}

async fn pause() {
    tokio::time::sleep(Duration::from_millis(50)).await;
}

#[derive(Clone, Default)]
pub struct Flag(Arc<AtomicBool>);

impl Flag {
    fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

struct SetOnDrop(Flag);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.set();
    }
}

// What HWorks logs.
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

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
        struct Message(String);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        LINES.lock().unwrap().push(message.0);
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

fn signed_in() -> Jwt {
    Jwt::hs256("a-secret-for-tests-that-is-long-enough")
}

fn bare() -> App {
    App::new().without_discovery()
}

#[command(result = String)]
pub struct GetFullName {
    pub first_name: String,
    pub last_name: String,
}

#[command_handler]
pub struct FullNameHandler;

impl CommandHandler for FullNameHandler {
    type Command = GetFullName;

    async fn handle(&self, cmd: GetFullName) -> Result<String> {
        Ok(format!("{} {}", cmd.first_name, cmd.last_name))
    }
}

#[derive(Debug)]
pub struct Missing;

impl fmt::Display for Missing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the row is missing")
    }
}

impl std::error::Error for Missing {}

#[command]
pub struct Register {
    pub email: String,
}

#[command_handler]
pub struct RegisterHandler {
    journal: Journal,
    bus: Bus,
}

impl CommandHandler for RegisterHandler {
    type Command = Register;

    async fn handle(&self, cmd: Register) -> Result<()> {
        match cmd.email.as_str() {
            "taken" => return Err(ApiError::invalid("email", "is already registered")),
            "busy" => return Err(ApiError::conflict("try later")),
            "missing" => Err(Missing)?,
            "panic" => panic!("the secret cause"),
            _ => {}
        }
        let name = GetFullName {
            first_name: "Ann".into(),
            last_name: cmd.email.clone(),
        };
        let name = self.bus.send(name).await?;
        self.journal.write(format!("registered {name}"));
        Ok(())
    }
}

#[request]
pub struct NameRequest {
    pub first: String,
    pub last: String,
}

#[endpoint]
pub struct FullName {
    bus: Bus,
}

impl Endpoint for FullName {
    type Request = NameRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/full-name").allow_anonymous();
    }

    async fn handle(&self, req: NameRequest) -> Result<String> {
        let command = GetFullName {
            first_name: req.first,
            last_name: req.last,
        };
        self.bus.send(command).await
    }
}

#[request]
pub struct SignUpRequest {
    pub email: String,
}

#[endpoint]
pub struct SignUp {
    bus: Bus,
}

impl Endpoint for SignUp {
    type Request = SignUpRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/sign-up").allow_anonymous();
    }

    async fn handle(&self, req: SignUpRequest) -> Result<NoContent> {
        self.bus.send(Register { email: req.email }).await?;
        Ok(NoContent)
    }
}

fn users(journal: &Journal) -> App {
    bare()
        .service(journal.clone())
        .endpoint::<FullName>()
        .endpoint::<SignUp>()
        .command_handler::<FullNameHandler>()
        .command_handler::<RegisterHandler>()
        .map_error(|_: Missing| ApiError::not_found())
}

fn email(email: &str) -> SignUpRequest {
    SignUpRequest {
        email: email.into(),
    }
}

fn john() -> NameRequest {
    NameRequest {
        first: "john".into(),
        last: "snow".into(),
    }
}

#[tokio::test]
async fn an_endpoint_sends_a_command_and_gets_its_result() {
    let journal = Journal::default();
    let app = TestApp::new(users(&journal)).await;
    let res = app.call::<FullName>(john()).await;
    assert_eq!(res.body(), "john snow");

    let res = app.call::<SignUp>(email("a@b.c")).await;
    assert_eq!(res.status(), 204, "{}", res.text());
    assert_eq!(journal.take(), ["registered Ann a@b.c"]);
}

#[tokio::test]
async fn an_error_from_a_handler_reaches_the_caller_unchanged() {
    let app = TestApp::new(users(&Journal::default())).await;

    let res = app.call::<SignUp>(email("taken")).await;
    assert_eq!(res.status(), 400);
    assert_eq!(res.problem().errors["email"], ["is already registered"]);
    let res = app.call::<SignUp>(email("busy")).await;
    assert_eq!(res.status(), 409);
    assert_eq!(res.problem().detail.as_deref(), Some("try later"));
    let res = app.call::<SignUp>(email("missing")).await;
    assert_eq!(res.status(), 404, "App::map_error applies");

    let error = app
        .bus()
        .send(Register {
            email: "taken".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error.errors().get("email").unwrap().len(), 1);
}

#[tokio::test]
async fn a_panic_in_a_handler_is_logged_and_hidden() {
    capture_logs();
    let app = TestApp::new(users(&Journal::default())).await;
    let res = app.call::<SignUp>(email("panic")).await;
    assert_eq!(res.status(), 500);
    assert!(!res.text().contains("secret"), "{}", res.text());
    let line = "`RegisterHandler` panicked while handling `Register`: the secret cause";
    assert_eq!(logged(line), 1);
    // The application goes on.
    assert_eq!(app.call::<FullName>(john()).await.body(), "john snow");
}

#[command(result = u32)]
pub struct Orphan;

#[endpoint]
pub struct SendOrphan {
    bus: Bus,
}

impl Endpoint for SendOrphan {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/orphan").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(self.bus.send(Orphan).await?.to_string())
    }
}

#[tokio::test]
async fn a_command_without_a_handler_is_a_logged_500_not_a_startup_problem() {
    capture_logs();
    let app = bare().endpoint::<SendOrphan>();
    let app = TestApp::new(app).await;
    let res = app.call::<SendOrphan>(()).await;
    assert_eq!(res.status(), 500);
    assert_eq!(res.problem().detail, None);
    assert!(logged("no handler for the command `Orphan`") >= 1);
}

#[tokio::test]
async fn without_discovery_only_what_was_added_is_there() {
    let app = TestApp::new(bare().endpoint::<FullName>()).await;
    assert_eq!(app.call::<FullName>(john()).await.status(), 500);
}

#[command_middleware]
pub struct Outer {
    journal: Journal,
}

impl CommandMiddleware for Outer {
    async fn run(&self, command: &str, next: CommandNext) -> Result<CommandOutcome> {
        self.journal.write(format!("outer before {command}"));
        let outcome = next.run().await;
        let ok = outcome.succeeded();
        self.journal.write(format!("outer after {command} {ok}"));
        Ok(outcome)
    }
}

#[command_middleware]
pub struct Inner {
    journal: Journal,
    bus: Bus,
}

impl CommandMiddleware for Inner {
    async fn run(&self, command: &str, next: CommandNext) -> Result<CommandOutcome> {
        self.journal.write(format!("inner before {command}"));
        let _: &Bus = &self.bus;
        let outcome = next.run().await;
        self.journal.write(format!("inner after {command}"));
        Ok(outcome)
    }
}

#[derive(Clone)]
pub struct Blocked(&'static str);

#[command_middleware]
pub struct Guard {
    blocked: Blocked,
}

impl CommandMiddleware for Guard {
    async fn run(&self, command: &str, next: CommandNext) -> Result<CommandOutcome> {
        if command == self.blocked.0 {
            return Err(ApiError::forbidden());
        }
        Ok(next.run().await)
    }
}

#[command_middleware]
pub struct FailsAfter;

impl CommandMiddleware for FailsAfter {
    async fn run(&self, _: &str, next: CommandNext) -> Result<CommandOutcome> {
        let _ = next.run().await;
        Err(ApiError::conflict("the transaction did not commit"))
    }
}

#[command_middleware]
pub struct Broken;

impl CommandMiddleware for Broken {
    async fn run(&self, _: &str, _: CommandNext) -> Result<CommandOutcome> {
        panic!("broken middleware")
    }
}

fn wrapped(journal: &Journal, blocked: &'static str) -> App {
    users(journal)
        .service(Blocked(blocked))
        .command_middleware::<Outer>()
        .command_middleware::<Guard>()
        .command_middleware::<Inner>()
}

#[tokio::test]
async fn middleware_wraps_every_command_in_the_order_given() {
    let journal = Journal::default();
    let app = TestApp::new(wrapped(&journal, "")).await;
    assert_eq!(app.call::<SignUp>(email("x")).await.status(), 204);
    assert_eq!(
        journal.take(),
        [
            "outer before Register",
            "inner before Register",
            "outer before GetFullName",
            "inner before GetFullName",
            "inner after GetFullName",
            "outer after GetFullName true",
            "registered Ann x",
            "inner after Register",
            "outer after Register true",
        ]
    );

    let res = app.call::<SignUp>(email("busy")).await;
    assert_eq!(res.status(), 409, "the handler's error stays the answer");
    assert_eq!(journal.take().last().unwrap(), "outer after Register false");
}

#[tokio::test]
async fn middleware_can_stop_a_command() {
    let journal = Journal::default();
    let app = TestApp::new(wrapped(&journal, "Register")).await;
    let res = app.call::<SignUp>(email("x")).await;
    assert_eq!(res.status(), 403);
    assert_eq!(
        journal.take(),
        ["outer before Register", "outer after Register false"],
        "neither the inner middleware nor the handler ran"
    );
}

#[tokio::test]
async fn middleware_that_fails_or_panics_fails_the_command() {
    let journal = Journal::default();
    let app = users(&journal)
        .command_middleware::<Outer>()
        .command_middleware::<FailsAfter>();
    let app = TestApp::new(app).await;
    let res = app.call::<FullName>(john()).await;
    assert_eq!(res.status(), 409);
    assert_eq!(
        journal.take().last().unwrap(),
        "outer after GetFullName false"
    );

    capture_logs();
    let app = users(&journal)
        .command_middleware::<Outer>()
        .command_middleware::<Broken>();
    let app = TestApp::new(app).await;
    assert_eq!(app.call::<FullName>(john()).await.status(), 500);
    assert_eq!(
        journal.take().last().unwrap(),
        "outer after GetFullName false"
    );
    assert!(logged("`Broken` panicked while handling `GetFullName`") >= 1);
}

#[command(stream = u32)]
pub struct GetNumbers {
    pub count: u32,
    pub fail_at: Option<u32>,
}

#[command_handler]
pub struct GetNumbersHandler;

impl StreamHandler for GetNumbersHandler {
    type Command = GetNumbers;

    async fn handle(&self, cmd: GetNumbers, out: Sender<u32>) -> Result<()> {
        for i in 0..cmd.count {
            if Some(i) == cmd.fail_at {
                return Err(ApiError::conflict("no more"));
            }
            out.send(i).await?;
        }
        Ok(())
    }
}

#[request]
pub struct NumbersRequest {
    pub count: u32,
    pub fail_at: Option<u32>,
}

#[endpoint]
pub struct Numbers {
    bus: Bus,
}

impl Endpoint for Numbers {
    type Request = NumbersRequest;
    type Response = Vec<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/numbers").allow_anonymous();
    }

    async fn handle(&self, req: NumbersRequest) -> Result<Vec<u32>> {
        let command = GetNumbers {
            count: req.count,
            fail_at: req.fail_at,
        };
        let mut numbers = self.bus.stream(command).await?;
        let mut all = Vec::new();
        while let Some(number) = numbers.next().await {
            all.push(number?);
        }
        Ok(all)
    }
}

fn numbers() -> App {
    bare()
        .endpoint::<Numbers>()
        .command_handler::<GetNumbersHandler>()
}

fn up_to(count: u32, fail_at: Option<u32>) -> NumbersRequest {
    NumbersRequest { count, fail_at }
}

fn get(count: u32, fail_at: Option<u32>) -> GetNumbers {
    GetNumbers { count, fail_at }
}

#[tokio::test]
async fn a_streaming_command_yields_its_items_and_then_its_error() {
    let app = TestApp::new(numbers()).await;
    let res = app.call::<Numbers>(up_to(5, None)).await;
    assert_eq!(res.body(), [0, 1, 2, 3, 4]);
    let res = app.call::<Numbers>(up_to(100, None)).await;
    assert_eq!(res.body().len(), 100, "more than the channel holds");
    let res = app.call::<Numbers>(up_to(5, Some(3))).await;
    assert_eq!(res.status(), 409);
    assert_eq!(res.problem().detail.as_deref(), Some("no more"));

    let mut stream = app.bus().stream(get(9, Some(2))).await.unwrap();
    assert_eq!(stream.next().await.unwrap().unwrap(), 0);
    assert_eq!(stream.next().await.unwrap().unwrap(), 1);
    let error = stream.next().await.unwrap().unwrap_err();
    assert_eq!(error.status(), StatusCode::CONFLICT);
    assert!(stream.next().await.is_none());
    assert!(stream.next().await.is_none());

    let mut stream = app.bus().stream(get(9, Some(0))).await.unwrap();
    assert!(stream.next().await.unwrap().is_err());
}

#[command(stream = u32)]
pub struct Endless;

#[derive(Clone, Default)]
pub struct Progress {
    sent: Arc<AtomicUsize>,
    dropped: Flag,
}

#[command_handler]
pub struct EndlessHandler {
    progress: Progress,
}

impl StreamHandler for EndlessHandler {
    type Command = Endless;

    // It takes no notice of a refused `send`.
    async fn handle(&self, _: Endless, out: Sender<u32>) -> Result<()> {
        let _dropped = SetOnDrop(self.progress.dropped.clone());
        loop {
            if out.send(1).await.is_ok() {
                self.progress.sent.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
}

#[command(stream = u32)]
pub struct Silent;

#[command_handler]
pub struct SilentHandler {
    ended: Flag,
}

impl StreamHandler for SilentHandler {
    type Command = Silent;

    async fn handle(&self, _: Silent, out: Sender<u32>) -> Result<()> {
        let _ended = SetOnDrop(self.ended.clone());
        out.send(1).await?;
        std::future::pending().await
    }
}

// Two threads, so that a handler that never yields fails this test and does not hang it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stream_is_bounded_and_dropping_it_ends_the_handler() {
    let progress = Progress::default();
    let app = bare()
        .service(progress.clone())
        .command_handler::<EndlessHandler>();
    let app = TestApp::new(app).await;
    let mut stream = app.bus().stream(Endless).await.unwrap();
    pause().await;
    let held = progress.sent.load(Ordering::SeqCst);
    assert_eq!(held, 16, "the handler waits for its reader");
    stream.next().await.unwrap().unwrap();
    pause().await;
    assert_eq!(progress.sent.load(Ordering::SeqCst), held + 1);
    assert!(!progress.dropped.is_set());
    drop(stream);
    until(|| progress.dropped.is_set()).await;

    let ended = Flag::default();
    let app = bare()
        .service(ended.clone())
        .command_handler::<SilentHandler>();
    let app = TestApp::new(app).await;
    let mut stream = app.bus().stream(Silent).await.unwrap();
    assert_eq!(stream.next().await.unwrap().unwrap(), 1);
    assert!(!ended.is_set());
    drop(stream);
    until(|| ended.is_set()).await;
}

#[command(stream = u32)]
pub struct Exploding;

#[command_handler]
pub struct ExplodingHandler;

impl StreamHandler for ExplodingHandler {
    type Command = Exploding;

    async fn handle(&self, _: Exploding, out: Sender<u32>) -> Result<()> {
        out.send(7).await?;
        panic!("the fuse")
    }
}

#[tokio::test]
async fn a_streaming_command_can_panic_be_missing_or_be_stopped() {
    capture_logs();
    let app = bare().command_handler::<ExplodingHandler>();
    let app = TestApp::new(app).await;
    let mut stream = app.bus().stream(Exploding).await.unwrap();
    assert_eq!(stream.next().await.unwrap().unwrap(), 7);
    let error = stream.next().await.unwrap().unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(logged("`ExplodingHandler` panicked while handling `Exploding`: the fuse") >= 1);

    let error = app.bus().stream(Silent).await.err().unwrap();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(logged("no handler for the command `Silent`") >= 1);

    let journal = Journal::default();
    let app = numbers()
        .service(journal.clone())
        .service(Blocked("GetNumbers"))
        .command_middleware::<Outer>()
        .command_middleware::<Guard>();
    let app = TestApp::new(app).await;
    let error = app.bus().stream(get(3, None)).await.err().unwrap();
    assert_eq!(error.status(), StatusCode::FORBIDDEN);
    assert_eq!(app.call::<Numbers>(up_to(3, None)).await.status(), 403);
    assert_eq!(
        journal.take()[..2],
        ["outer before GetNumbers", "outer after GetNumbers false"]
    );
}

#[tokio::test]
async fn middleware_wraps_a_streaming_command_until_its_handler_returns() {
    let journal = Journal::default();
    let app = numbers()
        .service(journal.clone())
        .command_middleware::<Outer>();
    let app = TestApp::new(app).await;
    let res = app.call::<Numbers>(up_to(40, None)).await;
    assert_eq!(res.body().len(), 40);
    assert_eq!(
        journal.take(),
        ["outer before GetNumbers", "outer after GetNumbers true"]
    );
    let res = app.call::<Numbers>(up_to(5, Some(1))).await;
    assert_eq!(res.status(), 409);
    assert_eq!(journal.take()[1], "outer after GetNumbers false");
}

#[event]
pub struct OrderCreated {
    pub order_id: u32,
}

#[derive(Clone)]
pub struct Mailer {
    from: &'static str,
}

#[event_handler]
pub struct SendReceipt {
    journal: Journal,
    mail: Mailer,
}

impl EventHandler for SendReceipt {
    type Event = OrderCreated;

    async fn handle(&self, event: &OrderCreated) -> Result<()> {
        let from = self.mail.from;
        self.journal
            .write(format!("receipt {} from {from}", event.order_id));
        Ok(())
    }
}

#[event_handler]
pub struct ReserveStock {
    journal: Journal,
}

impl EventHandler for ReserveStock {
    type Event = OrderCreated;

    async fn handle(&self, event: &OrderCreated) -> Result<()> {
        self.journal.write(format!("reserved {}", event.order_id));
        Ok(())
    }
}

#[request]
pub struct OrderRequest {
    pub order_id: u32,
}

#[endpoint]
pub struct PlaceOrder {
    bus: Bus,
}

impl Endpoint for PlaceOrder {
    type Request = OrderRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/orders").allow_anonymous();
    }

    async fn handle(&self, req: OrderRequest) -> Result<NoContent> {
        let order_id = req.order_id;
        self.bus.publish(OrderCreated { order_id }).await?;
        Ok(NoContent)
    }
}

fn orders(journal: &Journal) -> App {
    bare()
        .service(journal.clone())
        .service(Mailer { from: "shop" })
        .endpoint::<PlaceOrder>()
        .event_handler::<SendReceipt>()
        .event_handler::<ReserveStock>()
}

#[tokio::test]
async fn every_handler_of_an_event_receives_it_before_publish_returns() {
    let journal = Journal::default();
    let app = TestApp::new(orders(&journal)).await;
    let res = app.call::<PlaceOrder>(OrderRequest { order_id: 4 }).await;
    assert_eq!(res.status(), 204, "{}", res.text());
    let mut lines = journal.take();
    lines.sort();
    assert_eq!(lines, ["receipt 4 from shop", "reserved 4"]);
}

#[event]
pub struct Unheard;

#[tokio::test]
async fn an_event_may_have_no_handler() {
    let app = TestApp::new(bare()).await;
    app.bus().publish(Unheard).await.unwrap();
    app.bus().publish_with(Unheard, Wait::Any).await.unwrap();
    app.bus().publish_with(Unheard, Wait::None).await.unwrap();
}

#[event]
pub struct Meet;

#[derive(Clone)]
pub struct Meeting(Arc<Barrier>);

#[event_handler]
pub struct MeetsFirst {
    meeting: Meeting,
}

impl EventHandler for MeetsFirst {
    type Event = Meet;

    async fn handle(&self, _: &Meet) -> Result<()> {
        self.meeting.0.wait().await;
        Ok(())
    }
}

#[event_handler]
pub struct MeetsSecond {
    meeting: Meeting,
}

impl EventHandler for MeetsSecond {
    type Event = Meet;

    async fn handle(&self, _: &Meet) -> Result<()> {
        self.meeting.0.wait().await;
        Ok(())
    }
}

#[tokio::test]
async fn event_handlers_run_at_the_same_time() {
    let app = bare()
        .service(Meeting(Arc::new(Barrier::new(2))))
        .event_handler::<MeetsFirst>()
        .event_handler::<MeetsSecond>();
    let app = TestApp::new(app).await;
    within(app.bus().publish(Meet)).await.unwrap();
}

#[event]
pub struct Shipped;

#[event_handler]
pub struct AuditFails;

impl EventHandler for AuditFails {
    type Event = Shipped;

    async fn handle(&self, _: &Shipped) -> Result<()> {
        Err(ApiError::conflict("the audit is closed"))
    }
}

#[event_handler]
pub struct BillPanics;

impl EventHandler for BillPanics {
    type Event = Shipped;

    async fn handle(&self, _: &Shipped) -> Result<()> {
        panic!("the card was declined")
    }
}

#[event_handler]
pub struct CountSucceeds {
    journal: Journal,
}

impl EventHandler for CountSucceeds {
    type Event = Shipped;

    async fn handle(&self, _: &Shipped) -> Result<()> {
        tokio::time::sleep(Duration::from_millis(30)).await;
        self.journal.write("counted");
        Ok(())
    }
}

#[tokio::test]
async fn publish_fails_once_all_handlers_have_finished_and_logs_each_failure() {
    capture_logs();
    let journal = Journal::default();
    let app = bare()
        .service(journal.clone())
        .event_handler::<CountSucceeds>()
        .event_handler::<BillPanics>()
        .event_handler::<AuditFails>();
    let app = TestApp::new(app).await;
    let error = app.bus().publish(Shipped).await.unwrap_err();
    assert_eq!(journal.take(), ["counted"], "all had finished");
    assert_eq!(error.status(), StatusCode::CONFLICT);
    assert_eq!(
        logged("the event handler `AuditFails` failed on `Shipped`"),
        1
    );
    assert_eq!(
        logged("the event handler `BillPanics` failed on `Shipped`"),
        1
    );
    assert_eq!(logged("`BillPanics` panicked while handling `Shipped`"), 1);

    app.bus().publish_with(Shipped, Wait::Any).await.unwrap();
    app.bus().publish_with(Shipped, Wait::None).await.unwrap();
    journal.has("counted").await;
    until(|| logged("the event handler `AuditFails` failed on `Shipped`") == 3).await;
}

#[event]
pub struct Timed;

#[derive(Clone)]
pub struct Gates {
    fast: Arc<Semaphore>,
    slow: Arc<Semaphore>,
    dropped: Flag,
}

impl Default for Gates {
    fn default() -> Self {
        Self {
            fast: Arc::new(Semaphore::new(0)),
            slow: Arc::new(Semaphore::new(0)),
            dropped: Flag::default(),
        }
    }
}

impl Gates {
    fn open(&self) {
        self.fast.add_permits(1);
        self.slow.add_permits(1);
    }
}

#[event_handler]
pub struct FastHandler {
    journal: Journal,
    gates: Gates,
}

impl EventHandler for FastHandler {
    type Event = Timed;

    async fn handle(&self, _: &Timed) -> Result<()> {
        self.gates.fast.acquire().await?.forget();
        self.journal.write("fast");
        Ok(())
    }
}

#[event_handler]
pub struct SlowHandler {
    journal: Journal,
    gates: Gates,
}

impl EventHandler for SlowHandler {
    type Event = Timed;

    async fn handle(&self, _: &Timed) -> Result<()> {
        let _dropped = SetOnDrop(self.gates.dropped.clone());
        self.gates.slow.acquire().await?.forget();
        self.journal.write("slow");
        Ok(())
    }
}

fn timed(journal: &Journal, gates: &Gates) -> App {
    bare()
        .service(journal.clone())
        .service(gates.clone())
        .event_handler::<FastHandler>()
        .event_handler::<SlowHandler>()
}

#[tokio::test]
async fn wait_any_returns_with_the_first_handler_and_wait_none_at_once() {
    let (journal, gates) = (Journal::default(), Gates::default());
    let app = TestApp::new(timed(&journal, &gates)).await;

    gates.fast.add_permits(1);
    within(app.bus().publish_with(Timed, Wait::Any))
        .await
        .unwrap();
    assert_eq!(journal.take(), ["fast"]);
    gates.slow.add_permits(1);
    journal.has("slow").await;
    journal.take();

    within(app.bus().publish_with(Timed, Wait::None))
        .await
        .unwrap();
    assert!(journal.take().is_empty());
    gates.open();
    journal.has("fast").await;
    journal.has("slow").await;
}

#[command(result = u32, name = "billing.charge")]
pub struct ChargeCard;

#[command_handler]
pub struct ChargeHandler;

impl CommandHandler for ChargeHandler {
    type Command = ChargeCard;

    async fn handle(&self, _: ChargeCard) -> Result<u32> {
        Ok(1)
    }
}

#[event(name = "billing.charged")]
pub struct CardCharged;

#[event_handler]
pub struct OnCharged;

impl EventHandler for OnCharged {
    type Event = CardCharged;

    async fn handle(&self, _: &CardCharged) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn names_are_the_type_names_unless_given_and_handlers_are_logged() {
    assert_eq!(<GetFullName as AnyCommand>::NAME, "GetFullName");
    assert_eq!(<ChargeCard as AnyCommand>::NAME, "billing.charge");
    assert_eq!(<OrderCreated as hworks::Event>::NAME, "OrderCreated");
    assert_eq!(<CardCharged as hworks::Event>::NAME, "billing.charged");

    capture_logs();
    let journal = Journal::default();
    let app = bare()
        .service(journal.clone())
        .command_handler::<ChargeHandler>()
        .command_handler::<GetNumbersHandler>()
        .event_handler::<OnCharged>()
        .command_middleware::<Outer>();
    let app = TestApp::new(app).await;
    app.bus().send(ChargeCard).await.unwrap();
    assert_eq!(journal.take()[0], "outer before billing.charge");
    for line in [
        "command billing.charge -> ChargeHandler",
        "command GetNumbers -> GetNumbersHandler",
        "event billing.charged -> OnCharged",
    ] {
        assert!(logged(line) >= 1, "{line}");
    }
}

#[processor]
pub struct Announce {
    bus: Bus,
}

impl<E: Endpoint> PreProcessor<E> for Announce {
    async fn run(&self, _: &mut PreContext<'_, E>) -> Result<()> {
        self.bus.publish(OrderCreated { order_id: 1 }).await
    }
}

#[service]
pub struct Sales {
    bus: Bus,
}

#[endpoint]
pub struct Sell {
    sales: Sales,
}

impl Endpoint for Sell {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/sell")
            .allow_anonymous()
            .pre_processor::<Announce>();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        let name = GetFullName {
            first_name: "a".into(),
            last_name: "b".into(),
        };
        self.sales.bus.send(name).await
    }
}

#[tokio::test]
async fn processors_and_services_can_have_a_bus() {
    let journal = Journal::default();
    let app = orders(&journal)
        .endpoint::<Sell>()
        .command_handler::<FullNameHandler>();
    let app = TestApp::new(app).await;
    assert_eq!(app.call::<Sell>(()).await.body(), "a b");
    assert_eq!(journal.take().len(), 2);
}

#[derive(Clone)]
pub struct Late(&'static str);

#[command(result = String)]
pub struct AskLate;

#[command_handler]
pub struct AskLateHandler {
    late: Late,
}

impl CommandHandler for AskLateHandler {
    type Command = AskLate;

    async fn handle(&self, _: AskLate) -> Result<String> {
        Ok(self.late.0.to_owned())
    }
}

#[derive(Clone)]
pub struct Scheduler {
    bus: Bus,
    greeted: String,
}

#[derive(Clone)]
pub struct Witness(#[allow(dead_code)] Arc<SetOnDrop>);

#[endpoint]
pub struct Scheduled {
    scheduler: Scheduler,
}

impl Endpoint for Scheduled {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/scheduled").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        let late = self.scheduler.bus.send(AskLate).await?;
        Ok(format!("{} {late}", self.scheduler.greeted))
    }
}

#[tokio::test]
async fn a_factory_gets_the_bus_and_keeping_it_keeps_nothing_alive() {
    let dropped = Flag::default();
    let witness = Witness(Arc::new(SetOnDrop(dropped.clone())));
    let app = bare()
        .endpoint::<Scheduled>()
        .command_handler::<FullNameHandler>()
        .command_handler::<AskLateHandler>()
        .service(witness)
        .service_with(|s| async move {
            let bus = s.get::<Bus>()?;
            let name = GetFullName {
                first_name: "at".into(),
                last_name: "start".into(),
            };
            let greeted = bus.send(name).await.map_err(|e| format!("{e:?}"))?;
            Ok(Scheduler { bus, greeted })
        })
        // Registered after the factory has run; its handler still finds it.
        .provide(Phase::AfterServices, |_| async { Ok(Late("late")) });
    let app = TestApp::new(app).await;
    assert_eq!(app.call::<Scheduled>(()).await.body(), "at start late");
    let kept = app.services().get::<Scheduler>().unwrap();
    assert_eq!(kept.bus.send(AskLate).await.unwrap(), "late");

    assert!(!dropped.is_set());
    drop(app);
    assert!(dropped.is_set(), "the services outlived the application");
    let error = kept.bus.send(AskLate).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn background_work_and_routes_use_the_bus() {
    let journal = Journal::default();
    let seen = journal.clone();
    let routed = journal.clone();
    let name = |first: &str, last: &str| GetFullName {
        first_name: first.into(),
        last_name: last.into(),
    };
    let app = bare()
        .command_handler::<FullNameHandler>()
        .background(move |s| async move {
            let bus = s.get::<Bus>().unwrap();
            drop(s);
            seen.write(bus.send(name("back", "ground")).await.unwrap());
        })
        .route(Method::GET, "/raw", move |s| {
            let bus = s.get::<Bus>().unwrap();
            axum::routing::get(move || async move {
                routed.write(bus.send(name("by", "route")).await.unwrap());
            })
        });
    let running = app.assemble().start(Default::default()).await.unwrap();
    journal.has("back ground").await;
    // Only what `into_router` gives is left.
    let router = running.into_router();
    let request = axum::extract::Request::get("/raw")
        .body(axum::body::Body::empty())
        .unwrap();
    tower::ServiceExt::oneshot(router, request).await.unwrap();
    assert_eq!(journal.take(), ["back ground", "by route"]);
}

#[tokio::test]
async fn the_test_helper_lists_what_was_sent_and_published() {
    let journal = Journal::default();
    let app = users(&journal)
        .service(Mailer { from: "shop" })
        .endpoint::<PlaceOrder>()
        .endpoint::<Numbers>()
        .command_handler::<GetNumbersHandler>();
    let app = TestApp::new(app).await;
    assert!(app.sent::<Register>().is_empty());

    app.call::<SignUp>(email("x")).await;
    app.call::<Numbers>(up_to(2, None)).await;
    app.call::<PlaceOrder>(OrderRequest { order_id: 8 }).await;
    app.call::<PlaceOrder>(OrderRequest { order_id: 9 }).await;

    assert_eq!(app.sent::<Register>()[0].email, "x");
    assert_eq!(app.sent::<GetFullName>()[0].last_name, "x");
    assert_eq!(app.sent::<GetNumbers>()[0].count, 2);
    let published = app.published::<OrderCreated>();
    let ids: Vec<u32> = published.iter().map(|e| e.order_id).collect();
    assert_eq!(ids, [8, 9]);
    assert!(app.published::<Shipped>().is_empty());
}

#[tokio::test]
async fn the_test_helper_replaces_handlers() {
    let journal = Journal::default();
    let app = users(&journal)
        .endpoint::<SendOrphan>()
        .endpoint::<Numbers>()
        .command_handler::<GetNumbersHandler>()
        .command_middleware::<Outer>();
    let app = TestApp::new(app).await;

    app.fake_handler::<GetFullName>(|cmd| Ok(format!("fake {}", cmd.first_name)));
    assert_eq!(app.call::<FullName>(john()).await.body(), "fake john");
    assert_eq!(
        app.bus()
            .send(Register { email: "y".into() })
            .await
            .err()
            .map(|e| e.status()),
        None
    );
    assert!(journal.take().contains(&"registered fake Ann".to_owned()));

    // A command with no handler at all.
    app.fake_handler::<Orphan>(|_| Ok(7));
    assert_eq!(app.call::<SendOrphan>(()).await.body(), "7");
    assert_eq!(journal.take().len(), 2, "middleware still wraps the fake");

    app.fake_handler::<Orphan>(|_| Err(ApiError::invalid("orphan", "no")));
    assert_eq!(app.call::<SendOrphan>(()).await.status(), 400);

    app.fake_stream_handler::<GetNumbers>(|cmd| Ok(vec![cmd.count; 2]));
    assert_eq!(app.call::<Numbers>(up_to(9, None)).await.body(), [9, 9]);
}

struct Server {
    address: SocketAddr,
    stop: oneshot::Sender<()>,
    task: JoinHandle<std::result::Result<(), StartupError>>,
}

async fn serve(app: App) -> Server {
    capture_logs();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(app.serve_listener(listener, async move {
        let _ = stopped.await;
    }));
    Server {
        address,
        stop,
        task,
    }
}

async fn post(address: SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "POST {path} HTTP/1.1\r\nhost: test\r\nconnection: close\r\ncontent-length: 0\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

#[endpoint]
pub struct LeaveWork {
    bus: Bus,
}

impl Endpoint for LeaveWork {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/leave-work").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        self.bus.publish_with(Timed, Wait::None).await?;
        Ok(NoContent)
    }
}

#[derive(Clone)]
pub struct Hold {
    entered: Flag,
    release: Arc<Semaphore>,
}

#[endpoint]
pub struct LeaveWorkLate {
    bus: Bus,
    hold: Hold,
}

impl Endpoint for LeaveWorkLate {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/leave-work-late").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        self.hold.entered.set();
        self.hold.release.acquire().await?.forget();
        self.bus.publish_with(Timed, Wait::None).await?;
        Ok(NoContent)
    }
}

#[tokio::test]
async fn shutdown_waits_for_the_work_left_by_wait_none() {
    let (journal, gates) = (Journal::default(), Gates::default());
    let server = serve(timed(&journal, &gates).endpoint::<LeaveWork>()).await;
    let response = post(server.address, "/leave-work").await;
    assert!(response.starts_with("HTTP/1.1 204"), "{response}");
    server.stop.send(()).unwrap();
    pause().await;
    assert!(!server.task.is_finished(), "handlers are still running");
    gates.open();
    within(server.task).await.unwrap().unwrap();
    assert_eq!(journal.lines().len(), 2);
}

#[tokio::test]
async fn shutdown_waits_for_work_started_by_a_request_that_was_still_running() {
    let (journal, gates) = (Journal::default(), Gates::default());
    let hold = Hold {
        entered: Flag::default(),
        release: Arc::new(Semaphore::new(0)),
    };
    let app = timed(&journal, &gates)
        .service(hold.clone())
        .endpoint::<LeaveWorkLate>();
    let server = serve(app).await;
    let address = server.address;
    let request = tokio::spawn(async move { post(address, "/leave-work-late").await });
    until(|| hold.entered.is_set()).await;
    server.stop.send(()).unwrap();
    pause().await;
    hold.release.add_permits(1);
    let response = within(request).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 204"), "{response}");
    pause().await;
    assert!(!server.task.is_finished(), "handlers are still running");
    gates.open();
    within(server.task).await.unwrap().unwrap();
    assert_eq!(journal.lines().len(), 2);
}

#[tokio::test]
async fn work_is_cut_off_when_the_grace_period_ends() {
    capture_logs();
    let (journal, gates) = (Journal::default(), Gates::default());
    let app = timed(&journal, &gates)
        .endpoint::<LeaveWork>()
        .shutdown_grace(Duration::from_millis(100));
    let server = serve(app).await;
    post(server.address, "/leave-work").await;
    server.stop.send(()).unwrap();
    within(server.task).await.unwrap().unwrap();
    assert!(gates.dropped.is_set());
    assert!(journal.lines().is_empty());
    until(|| logged("`Timed`: runs cut off before they had finished: 2") >= 1).await;
}

#[event]
pub struct Left;

#[event_handler]
pub struct LeftHandler;

impl EventHandler for LeftHandler {
    type Event = Left;

    async fn handle(&self, _: &Left) -> Result<()> {
        std::future::pending().await
    }
}

#[event]
pub struct LeftToo;

#[event_handler]
pub struct LeftTooHandler;

impl EventHandler for LeftTooHandler {
    type Event = LeftToo;

    async fn handle(&self, _: &LeftToo) -> Result<()> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn what_is_cut_off_is_told_in_one_line_for_each_event() {
    capture_logs();
    let (lend, borrowed) = oneshot::channel();
    let running = bare()
        .event_handler::<LeftHandler>()
        .event_handler::<LeftTooHandler>()
        .shutdown_grace(Duration::from_millis(50))
        .background(move |s| async move {
            let _ = lend.send(s.get::<Bus>().unwrap());
        })
        .assemble()
        .start(Default::default())
        .await
        .unwrap();
    let bus = within(borrowed).await.unwrap();
    for _ in 0..30 {
        bus.publish_with(Left, Wait::None).await.unwrap();
    }
    bus.publish_with(LeftToo, Wait::None).await.unwrap();
    within(running.shutdown()).await;
    until(|| logged("`LeftToo`: runs cut off before they had finished: 1") == 1).await;
    assert_eq!(
        logged("`Left`: runs cut off before they had finished: 30"),
        1
    );
    assert_eq!(logged("`Left`"), 1);
}

fn problems(app: App) -> Vec<String> {
    app.assemble().problems().to_vec()
}

#[command]
pub struct Duplicated;

macro_rules! duplicated {
    ($($name:ident),*) => {$(
        #[command_handler]
        pub struct $name;

        impl CommandHandler for $name {
            type Command = Duplicated;

            async fn handle(&self, _: Duplicated) -> Result<()> {
                Ok(())
            }
        }
    )*};
}

duplicated!(DupA, DupB);

#[test]
fn check_14_one_handler_per_command() {
    let app = bare().command_handler::<DupB>().command_handler::<DupA>();
    assert_eq!(
        problems(app),
        ["`DupA` and `DupB` handle the same command `Duplicated`: keep one handler per command"]
    );
    let twice = bare().command_handler::<DupA>().command_handler::<DupA>();
    assert!(problems(twice).is_empty());
}

macro_rules! namesakes {
    ($module:ident) => {
        pub mod $module {
            use hworks::prelude::*;

            #[command]
            pub struct Report;

            #[command_handler]
            pub struct ReportHandler;

            impl CommandHandler for ReportHandler {
                type Command = Report;

                async fn handle(&self, _: Report) -> Result<()> {
                    Ok(())
                }
            }

            #[event]
            pub struct Closed;

            #[event_handler]
            pub struct OnClosed;

            impl EventHandler for OnClosed {
                type Event = Closed;

                async fn handle(&self, _: &Closed) -> Result<()> {
                    Ok(())
                }
            }
        }
    };
}

namesakes!(sales);
namesakes!(stock);

#[command(name = "billing.charged")]
pub struct SameNameAsAnEvent;

#[command_handler]
pub struct SameNameHandler;

impl CommandHandler for SameNameHandler {
    type Command = SameNameAsAnEvent;

    async fn handle(&self, _: SameNameAsAnEvent) -> Result<()> {
        Ok(())
    }
}

#[test]
fn check_21_no_two_commands_or_events_with_one_name() {
    let commands = bare()
        .command_handler::<sales::ReportHandler>()
        .command_handler::<stock::ReportHandler>();
    assert_eq!(
        problems(commands),
        [
            "`bus::sales::Report` and `bus::stock::Report` are both commands named `Report`: \
             give one of them another name with #[command(name = \"..\")]"
        ]
    );
    let events = bare()
        .event_handler::<sales::OnClosed>()
        .event_handler::<stock::OnClosed>();
    assert_eq!(
        problems(events),
        [
            "`bus::sales::Closed` and `bus::stock::Closed` are both events named `Closed`: \
             give one of them another name with #[event(name = \"..\")]"
        ]
    );
    let across = bare()
        .command_handler::<SameNameHandler>()
        .event_handler::<OnCharged>();
    assert!(problems(across).is_empty(), "a command and an event");
}

#[derive(Clone)]
pub struct Smtp;

#[service]
pub struct Outbox {
    #[allow(dead_code)]
    smtp: Smtp,
}

#[command]
pub struct Mail;

#[command_handler]
pub struct MailHandler {
    #[allow(dead_code)]
    smtp: Smtp,
}

impl CommandHandler for MailHandler {
    type Command = Mail;

    async fn handle(&self, _: Mail) -> Result<()> {
        Ok(())
    }
}

#[command(stream = u32)]
pub struct MailAll;

#[command_handler]
pub struct MailAllHandler {
    #[allow(dead_code)]
    outbox: Outbox,
}

impl StreamHandler for MailAllHandler {
    type Command = MailAll;

    async fn handle(&self, _: MailAll, _: Sender<u32>) -> Result<()> {
        Ok(())
    }
}

#[event_handler]
pub struct MailOnOrder {
    #[allow(dead_code)]
    smtp: Smtp,
}

impl EventHandler for MailOnOrder {
    type Event = OrderCreated;

    async fn handle(&self, _: &OrderCreated) -> Result<()> {
        Ok(())
    }
}

#[command_middleware]
pub struct MailMiddleware {
    #[allow(dead_code)]
    smtp: Smtp,
}

impl CommandMiddleware for MailMiddleware {
    async fn run(&self, _: &str, next: CommandNext) -> Result<CommandOutcome> {
        Ok(next.run().await)
    }
}

#[test]
fn check_6_handlers_and_middleware_need_their_services() {
    let app = || {
        bare()
            .command_handler::<MailHandler>()
            .command_handler::<MailAllHandler>()
            .event_handler::<MailOnOrder>()
            .command_middleware::<MailMiddleware>()
    };
    let missing = |owner: &str| {
        format!(
            "`{owner}`: nothing provides `Smtp` for the field `smtp`: register it with \
             App::service or App::service_with, or mark the type #[service] or #[mapper]"
        )
    };
    let mut found = problems(app());
    found.sort();
    assert_eq!(
        found,
        [
            missing("MailHandler"),
            missing("MailMiddleware"),
            missing("MailOnOrder"),
            missing("Outbox"),
        ]
    );
    assert!(problems(app().service(Smtp)).is_empty());
    assert!(problems(app().service_with(|_| async { Ok(Smtp) })).is_empty());
}

#[command]
pub struct Who;

#[command_handler]
pub struct WhoHandler {
    #[allow(dead_code)]
    who: Principal,
}

impl CommandHandler for WhoHandler {
    type Command = Who;

    async fn handle(&self, _: Who) -> Result<()> {
        Ok(())
    }
}

#[event_handler]
pub struct StateOnOrder {
    #[allow(dead_code)]
    state: RequestState<u32>,
}

impl EventHandler for StateOnOrder {
    type Event = OrderCreated;

    async fn handle(&self, _: &OrderCreated) -> Result<()> {
        Ok(())
    }
}

#[command_middleware]
pub struct WhoMiddleware {
    #[allow(dead_code)]
    user: Option<Principal>,
}

impl CommandMiddleware for WhoMiddleware {
    async fn run(&self, _: &str, next: CommandNext) -> Result<CommandOutcome> {
        Ok(next.run().await)
    }
}

#[test]
fn check_10_handlers_and_middleware_take_nothing_from_a_request() {
    let app = bare()
        .jwt(signed_in())
        .command_handler::<WhoHandler>()
        .event_handler::<StateOnOrder>()
        .command_middleware::<WhoMiddleware>();
    let refused = |owner: &str, noun: &str, field: &str, held: &str| {
        format!(
            "`{owner}` is a {noun}: the field `{field}` holds `{held}`, which only endpoints \
             and processors can take; pass it in as an argument instead"
        )
    };
    assert_eq!(
        problems(app),
        [
            refused("WhoHandler", "command handler", "who", "Principal"),
            refused(
                "StateOnOrder",
                "event handler",
                "state",
                "RequestState<u32>"
            ),
            refused(
                "WhoMiddleware",
                "command middleware",
                "user",
                "Option<Principal>"
            ),
        ]
    );
}

#[tokio::test]
async fn a_start_that_fails_keeps_nothing_alive() {
    let dropped = Flag::default();
    let witness = Witness(Arc::new(SetOnDrop(dropped.clone())));
    let app = bare()
        .service(witness)
        .service_with(|_| async { Err::<Late, _>("no connection".into()) });
    let failed = app.assemble().start(Default::default()).await;
    assert!(failed.is_err());
    drop(failed);
    assert!(dropped.is_set());
}

#[tokio::test]
async fn middleware_sees_a_missing_handler_of_either_kind_of_command() {
    let journal = Journal::default();
    let app = bare()
        .service(journal.clone())
        .command_middleware::<Outer>();
    let app = TestApp::new(app).await;
    assert!(app.bus().send(Orphan).await.is_err());
    assert!(app.bus().stream(Silent).await.is_err());
    assert_eq!(
        journal.take(),
        [
            "outer before Orphan",
            "outer after Orphan false",
            "outer before Silent",
            "outer after Silent false",
        ]
    );
}

#[derive(Clone, Default)]
pub struct Shelf(Arc<Mutex<Option<CommandOutcome>>>);

// Keeps the outcome of the first command and gives it to the next one, which it does not run.
#[command_middleware]
pub struct Replays {
    shelf: Shelf,
}

impl CommandMiddleware for Replays {
    async fn run(&self, _: &str, next: CommandNext) -> Result<CommandOutcome> {
        let kept = self.shelf.0.lock().unwrap().take();
        if let Some(kept) = kept {
            return Ok(kept);
        }
        let outcome = next.run().await;
        *self.shelf.0.lock().unwrap() = Some(outcome);
        Err(ApiError::conflict("kept"))
    }
}

// Runs every command, and answers with the outcome of the one before.
#[command_middleware]
pub struct Swaps {
    shelf: Shelf,
}

impl CommandMiddleware for Swaps {
    async fn run(&self, _: &str, next: CommandNext) -> Result<CommandOutcome> {
        let outcome = next.run().await;
        let earlier = self.shelf.0.lock().unwrap().replace(outcome);
        earlier.ok_or_else(|| ApiError::conflict("kept"))
    }
}

fn full_name(first: &str) -> GetFullName {
    GetFullName {
        first_name: first.into(),
        last_name: "doe".into(),
    }
}

#[tokio::test]
async fn an_outcome_of_another_call_cannot_stand_for_a_command_that_did_not_run() {
    capture_logs();
    let app = users(&Journal::default())
        .service(Shelf::default())
        .command_middleware::<Replays>();
    let app = TestApp::new(app).await;
    let first = app.bus().send(full_name("ann")).await.unwrap_err();
    assert_eq!(first.status(), StatusCode::CONFLICT);
    let second = app.bus().send(full_name("bob")).await.unwrap_err();
    assert_eq!(second.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let line =
        "a command middleware reported success for `GetFullName` without running the command";
    assert!(logged(line) >= 1);

    let app = numbers()
        .service(Shelf::default())
        .command_middleware::<Replays>();
    let app = TestApp::new(app).await;
    let mut first = app.bus().stream(get(1, None)).await.unwrap();
    while first.next().await.is_some() {}
    let second = app.bus().stream(get(1, None)).await.err().unwrap();
    assert_eq!(second.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn a_caller_never_gets_the_result_of_another_call() {
    let app = users(&Journal::default())
        .service(Shelf::default())
        .command_middleware::<Swaps>();
    let app = TestApp::new(app).await;
    assert!(app.bus().send(full_name("ann")).await.is_err());
    let second = app.bus().send(full_name("bob")).await.unwrap();
    assert_eq!(second, "bob doe");
}

#[command(result = u32)]
pub struct Down {
    pub levels: u32,
}

#[command_handler]
pub struct DownHandler {
    bus: Bus,
}

impl CommandHandler for DownHandler {
    type Command = Down;

    async fn handle(&self, command: Down) -> Result<u32> {
        let Some(levels) = command.levels.checked_sub(1) else {
            return Ok(0);
        };
        Ok(1 + self.bus.send(Down { levels }).await?)
    }
}

#[command(stream = u32)]
pub struct Mirror {
    pub levels: u32,
}

#[command_handler]
pub struct MirrorHandler {
    bus: Bus,
}

impl StreamHandler for MirrorHandler {
    type Command = Mirror;

    async fn handle(&self, command: Mirror, out: Sender<u32>) -> Result<()> {
        let Some(levels) = command.levels.checked_sub(1) else {
            return out.send(0).await;
        };
        let mut inner = self.bus.stream(Mirror { levels }).await?;
        while let Some(item) = inner.next().await {
            out.send(item?).await?;
        }
        Ok(())
    }
}

#[event]
pub struct Echo {
    pub levels: u32,
    pub detached: bool,
}

#[event_handler]
pub struct EchoHandler {
    bus: Bus,
    journal: Journal,
}

impl EventHandler for EchoHandler {
    type Event = Echo;

    async fn handle(&self, event: &Echo) -> Result<()> {
        self.journal.write("echo");
        let Some(levels) = event.levels.checked_sub(1) else {
            return Ok(());
        };
        let next = Echo {
            levels,
            detached: event.detached,
        };
        if event.detached {
            self.bus.publish_with(next, Wait::None).await
        } else {
            self.bus.publish(next).await
        }
    }
}

#[tokio::test]
async fn calls_from_handlers_nest_at_most_32_deep() {
    capture_logs();
    let app = bare().command_handler::<DownHandler>();
    let app = TestApp::new(app).await;
    let bus = app.bus();
    let down = |levels| bus.send(Down { levels });
    // The first call and 31 from handlers.
    assert_eq!(down(31).await.unwrap(), 31);
    for levels in [32, u32::MAX] {
        let error = down(levels).await.unwrap_err();
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
    assert_eq!(down(31).await.unwrap(), 31, "the count is of one call only");
}

#[tokio::test]
async fn streams_and_events_that_are_waited_for_nest_no_deeper() {
    let journal = Journal::default();
    let app = bare()
        .service(journal.clone())
        .command_handler::<MirrorHandler>()
        .event_handler::<EchoHandler>();
    let app = TestApp::new(app).await;
    for (levels, deepest) in [(31, true), (32, false), (100, false)] {
        let mut stream = app.bus().stream(Mirror { levels }).await.unwrap();
        let first = within(stream.next()).await.unwrap();
        assert_eq!(first.is_ok(), deepest, "{levels}");
    }

    let echo = |levels, detached| Echo { levels, detached };
    app.bus().publish(echo(31, false)).await.unwrap();
    assert_eq!(journal.take().len(), 32);
    assert!(app.bus().publish(echo(100, false)).await.is_err());
    assert_eq!(journal.take().len(), 32);
    // Nothing waits for these, and they are one chain all the same.
    app.bus().publish(echo(100, true)).await.unwrap();
    until(|| journal.lines().len() >= 32).await;
    pause().await;
    assert_eq!(journal.take().len(), 32);
}

#[event]
pub struct Again {
    pub any: bool,
}

#[event_handler]
pub struct AgainHandler {
    bus: Bus,
    journal: Journal,
}

impl EventHandler for AgainHandler {
    type Event = Again;

    async fn handle(&self, event: &Again) -> Result<()> {
        self.journal.write("again");
        let wait = if event.any { Wait::Any } else { Wait::None };
        self.bus.publish_with(Again { any: event.any }, wait).await
    }
}

#[tokio::test]
async fn an_endless_chain_of_events_ends_at_32() {
    let journal = Journal::default();
    let app = bare()
        .service(journal.clone())
        .event_handler::<AgainHandler>();
    let app = TestApp::new(app).await;
    for any in [false, true] {
        app.bus()
            .publish_with(Again { any }, Wait::None)
            .await
            .unwrap();
        until(|| journal.lines().len() >= 32).await;
        pause().await;
        assert_eq!(journal.take().len(), 32, "any: {any}");
    }
}

#[derive(Clone, Default)]
pub struct Runs {
    started: Arc<AtomicUsize>,
    finished: Arc<AtomicUsize>,
    gate: Arc<Gate>,
}

pub struct Gate(Semaphore);

impl Default for Gate {
    fn default() -> Self {
        Self(Semaphore::new(0))
    }
}

impl Runs {
    fn started(&self) -> usize {
        self.started.load(Ordering::SeqCst)
    }

    fn finished(&self) -> usize {
        self.finished.load(Ordering::SeqCst)
    }

    fn let_through(&self, runs: usize) {
        self.gate.0.add_permits(runs);
    }

    // Until no more of them start.
    async fn settled(&self) {
        within(async {
            loop {
                let before = self.started();
                pause().await;
                if before == self.started() {
                    break;
                }
            }
        })
        .await;
    }
}

#[event]
pub struct Forked;

#[event_handler]
pub struct ForkHandler {
    bus: Bus,
    runs: Runs,
}

impl EventHandler for ForkHandler {
    type Event = Forked;

    async fn handle(&self, _: &Forked) -> Result<()> {
        self.runs.started.fetch_add(1, Ordering::SeqCst);
        for _ in 0..2 {
            // A refused one is not this handler's failure.
            let _ = self.bus.publish_with(Forked, Wait::None).await;
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_handler_that_publishes_twice_over_and_over_comes_to_an_end() {
    let runs = Runs::default();
    let app = bare()
        .service(runs.clone())
        .event_handler::<ForkHandler>()
        .max_running_event_handlers(100);
    let app = TestApp::new(app).await;
    app.bus().publish_with(Forked, Wait::None).await.unwrap();
    runs.settled().await;
    // No more than 100 at once, and no chain longer than 32.
    let ran = runs.started();
    assert!((100..=3200).contains(&ran), "{ran}");
    app.bus().publish_with(Forked, Wait::None).await.unwrap();
}

#[event]
pub struct Held;

#[event_handler]
pub struct HeldHandler {
    runs: Runs,
}

impl EventHandler for HeldHandler {
    type Event = Held;

    async fn handle(&self, _: &Held) -> Result<()> {
        self.runs.started.fetch_add(1, Ordering::SeqCst);
        self.runs.gate.0.acquire().await?.forget();
        self.runs.finished.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[event]
pub struct Paired;

#[event_handler]
pub struct FirstOfPair {
    runs: Runs,
}

impl EventHandler for FirstOfPair {
    type Event = Paired;

    async fn handle(&self, _: &Paired) -> Result<()> {
        self.runs.started.fetch_add(1, Ordering::SeqCst);
        panic!("the first of the pair")
    }
}

#[event_handler]
pub struct SecondOfPair {
    runs: Runs,
}

impl EventHandler for SecondOfPair {
    type Event = Paired;

    async fn handle(&self, _: &Paired) -> Result<()> {
        self.runs.started.fetch_add(1, Ordering::SeqCst);
        Err(ApiError::conflict("the second of the pair"))
    }
}

#[tokio::test]
async fn no_more_event_handlers_run_at_once_than_allowed() {
    let runs = Runs::default();
    let app = bare()
        .service(runs.clone())
        .event_handler::<HeldHandler>()
        .max_running_event_handlers(2);
    let app = TestApp::new(app).await;
    let bus = app.bus();
    bus.publish_with(Held, Wait::None).await.unwrap();
    bus.publish_with(Held, Wait::None).await.unwrap();
    let full = [
        within(bus.publish(Held)).await,
        within(bus.publish_with(Held, Wait::Any)).await,
        bus.publish_with(Held, Wait::None).await,
    ];
    for refused in full {
        let status = refused.unwrap_err().status();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }
    runs.settled().await;
    assert_eq!(runs.started(), 2);
    assert_eq!(app.published::<Held>().len(), 2);

    // Their places are free once they are done.
    runs.let_through(3);
    until(|| runs.finished() == 2).await;
    within(bus.publish(Held)).await.unwrap();
    assert_eq!(runs.finished(), 3);
}

#[tokio::test]
async fn a_publish_runs_all_of_its_handlers_or_none() {
    let runs = Runs::default();
    let app = bare()
        .service(runs.clone())
        .event_handler::<HeldHandler>()
        .event_handler::<FirstOfPair>()
        .event_handler::<SecondOfPair>()
        .max_running_event_handlers(2);
    let app = TestApp::new(app).await;
    let bus = app.bus();
    // One of the two places is taken, so there is no room for the pair.
    bus.publish_with(Held, Wait::None).await.unwrap();
    until(|| runs.started() == 1).await;
    assert!(within(bus.publish(Paired)).await.is_err());
    pause().await;
    assert_eq!(runs.started(), 1);
    runs.let_through(1);
    until(|| runs.finished() == 1).await;
    // The one panics and the other fails: both free their places.
    for _ in 0..2 {
        assert!(within(bus.publish(Paired)).await.is_err());
    }
    assert_eq!(runs.started(), 5);
}

#[test]
fn a_limit_below_the_handlers_of_one_event_is_a_startup_problem() {
    let pair = |most| {
        bare()
            .service(Runs::default())
            .event_handler::<HeldHandler>()
            .event_handler::<FirstOfPair>()
            .event_handler::<SecondOfPair>()
            .max_running_event_handlers(most)
    };
    assert_eq!(
        problems(pair(1)),
        [
            "the event `Paired` has 2 handlers and `max_running_event_handlers` is 1, so no \
             publish of it could run them: raise the limit to 2 or more"
        ]
    );
    assert!(problems(pair(2)).is_empty());
}

#[tokio::test]
async fn at_most_100_000_event_handlers_run_at_once_unless_set() {
    let runs = Runs::default();
    let app = bare().service(runs.clone()).event_handler::<HeldHandler>();
    let app = TestApp::new(app).await;
    let bus = app.bus();
    for n in 0..100_000 {
        let published = bus.publish_with(Held, Wait::None).await;
        assert!(published.is_ok(), "{n}");
    }
    assert!(bus.publish_with(Held, Wait::None).await.is_err());
    runs.let_through(100_000);
    until(|| runs.finished() == 100_000).await;
}

#[command(stream = u32)]
pub struct Stalls;

#[command_handler]
pub struct StallsHandler;

impl StreamHandler for StallsHandler {
    type Command = Stalls;

    async fn handle(&self, _: Stalls, out: Sender<u32>) -> Result<()> {
        out.send(1).await?;
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_stream_that_is_cut_off_does_not_end_as_if_it_were_complete() {
    let (lend, borrowed) = oneshot::channel();
    let running = bare()
        .command_handler::<StallsHandler>()
        .shutdown_grace(Duration::from_millis(50))
        .background(move |s| async move {
            let _ = lend.send(s.get::<Bus>().unwrap());
        })
        .assemble()
        .start(Default::default())
        .await
        .unwrap();
    let bus = within(borrowed).await.unwrap();
    let mut items = bus.stream(Stalls).await.unwrap();
    assert_eq!(items.next().await.unwrap().unwrap(), 1);
    within(running.shutdown()).await;
    let error = within(items.next()).await.unwrap().unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(items.next().await.is_none());
}

// A condition on writing is no skip: JSON still carries the field when it has a value.
#[command]
pub struct Measure {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    pub value: f64,
}

#[event]
pub struct Keyed {
    pub by_pair: HashMap<(u8, u8), u8>,
}

fn panic_of<T>(work: impl FnOnce() -> T) -> String {
    let caught = std::panic::catch_unwind(AssertUnwindSafe(work));
    *caught.err().expect("no panic").downcast().unwrap()
}

#[tokio::test]
async fn a_value_json_cannot_carry_is_named_with_the_reason() {
    let app = TestApp::new(bare()).await;
    app.fake_handler::<Measure>(|_| Ok(()));
    let measure = |value| Measure { unit: None, value };
    app.bus().send(measure(1.5)).await.unwrap();
    assert_eq!(app.sent::<Measure>()[0].value, 1.5);

    app.bus().send(measure(f64::NAN)).await.unwrap();
    let why = panic_of(|| app.sent::<Measure>());
    assert_eq!(why, "`bus::Measure` cannot be carried as JSON: data error");

    let by_pair = HashMap::from([((1, 2), 3)]);
    app.bus().publish(Keyed { by_pair }).await.unwrap();
    let why = panic_of(|| app.published::<Keyed>());
    assert_eq!(why, "`bus::Keyed` cannot be carried as JSON: syntax error");
}
