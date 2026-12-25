#![forbid(unsafe_code)]
// Idempotency records in a database that applications share.
#![cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
use std::time::Instant;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request};
#[cfg(feature = "sqlite")]
use futures_util::StreamExt;
use futures_util::future::{join, join_all};
use hworks::prelude::*;
#[cfg(feature = "sqlite")]
use hworks::sea_orm::{ConnectOptions, TransactionTrait};
use hworks::sea_orm::{ConnectionTrait, Database};
use hworks::{Running, StartOptions};
use serde::Serialize;
use serde_json::{Value, json};
#[cfg(feature = "postgres")]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(feature = "postgres")]
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tower::ServiceExt;

mod databases;
use databases::on_every_database;

// One for each instance of the application.
#[derive(Clone, Default)]
struct Runs {
    count: Arc<AtomicU32>,
    entered: Arc<Notify>,
    hang: Arc<AtomicBool>,
    #[cfg(feature = "sqlite")]
    stalled: Arc<Notify>,
}

impl Runs {
    fn count(&self) -> u32 {
        self.count.load(Ordering::SeqCst)
    }

    async fn run(&self) -> u32 {
        let number = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        self.entered.notify_one();
        if self.hang.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        number
    }
}

#[request]
pub struct Payment {
    pub amount: u32,
}

#[response]
pub struct Receipt {
    pub amount: u32,
}

#[endpoint]
pub struct Pay {
    runs: Runs,
}

impl Endpoint for Pay {
    type Request = Payment;
    type Response = Created<Receipt>;

    fn configure(c: &mut Config<Self>) {
        c.post("/pay").allow_anonymous().idempotent();
    }

    async fn handle(&self, req: Payment) -> Result<Created<Receipt>> {
        let number = self.runs.run().await;
        let receipt = Receipt { amount: req.amount };
        Ok(Created::at(format!("/receipts/{number}"), receipt))
    }
}

#[endpoint]
pub struct Hold {
    runs: Runs,
}

impl Endpoint for Hold {
    type Request = Payment;
    type Response = Receipt;

    fn configure(c: &mut Config<Self>) {
        c.post("/hold")
            .allow_anonymous()
            .idempotent_for(Duration::from_secs(3));
    }

    async fn handle(&self, req: Payment) -> Result<Receipt> {
        self.runs.run().await;
        Ok(Receipt { amount: req.amount })
    }
}

// Answers with a body that gives one piece and then nothing, and says when it is waited on.
#[cfg(feature = "sqlite")]
#[endpoint]
pub struct Stall {
    runs: Runs,
}

#[cfg(feature = "sqlite")]
impl Endpoint for Stall {
    type Request = Payment;
    type Response = Raw;

    fn configure(c: &mut Config<Self>) {
        c.post("/stall").allow_anonymous().idempotent();
    }

    async fn handle(&self, _: Payment) -> Result<Raw> {
        self.runs.run().await;
        let stalled = self.runs.stalled.clone();
        let piece = futures_util::stream::once(async { Ok::<_, std::io::Error>(vec![b'x']) });
        let rest = futures_util::stream::once(async move {
            stalled.notify_one();
            std::future::pending().await
        });
        let body = Body::from_stream(piece.chain(rest));
        Ok(Raw(axum::http::Response::new(body)))
    }
}

static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Logs;

impl tracing::Subscriber for Logs {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.level() <= &tracing::Level::WARN
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Line(String);
        impl tracing::field::Visit for Line {
            fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!("{value:?} "));
            }
        }
        let mut line = Line(String::new());
        event.record(&mut line);
        LOGGED.lock().unwrap().push(line.0);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

// What any application of this file warned about.
fn warned(text: &str) -> Vec<String> {
    let lines = LOGGED.lock().unwrap();
    lines
        .iter()
        .filter(|line| line.contains(text))
        .cloned()
        .collect()
}

fn app(url: &str, runs: &Runs) -> App {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| tracing::subscriber::set_global_default(Logs).unwrap());
    let app = App::new()
        .without_discovery()
        .endpoint::<Pay>()
        .endpoint::<Hold>();
    #[cfg(feature = "sqlite")]
    let app = app.endpoint::<Stall>();
    app.service(runs.clone())
        .database(url)
        .shutdown_grace(Duration::from_millis(100))
}

async fn start(app: App, testing: bool) -> std::result::Result<Running, String> {
    let options = StartOptions {
        background: false,
        testing,
    };
    let started = app.assemble().start(options).await;
    started.map_err(|error| error.to_string())
}

async fn instance(url: &str) -> (Running, Runs) {
    let runs = Runs::default();
    (start(app(url, &runs), true).await.unwrap(), runs)
}

#[derive(Debug)]
struct Answer {
    status: u16,
    replayed: bool,
    location: Option<String>,
    retry_after: Option<String>,
    body: Value,
}

async fn send(app: &Running, path: &str, key: &str, amount: impl Serialize) -> Answer {
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("content-type", "application/json")
        .header("idempotency-key", key)
        .body(Body::from(json!({ "amount": amount }).to_string()))
        .unwrap();
    let response = app.router().oneshot(request).await.unwrap();
    let (head, body) = response.into_parts();
    let header = |name: &str| {
        let value = head.headers.get(name)?;
        Some(value.to_str().unwrap().to_owned())
    };
    let body = to_bytes(body, usize::MAX).await.unwrap();
    Answer {
        status: head.status.as_u16(),
        replayed: header("idempotent-replayed").is_some(),
        location: header("location"),
        retry_after: header("retry-after"),
        body: serde_json::from_slice(&body).unwrap(),
    }
}

// Of two answers to one key sent at once, the one that `handle` made. The other was told to
// wait, or got the same again if it came late.
fn only_one_ran(first: Answer, second: Answer, status: u16, key: &str) -> Answer {
    let ran = |answer: &Answer| answer.status == status && !answer.replayed;
    let (done, other) = match ran(&first) {
        true => (first, second),
        false => (second, first),
    };
    assert!(ran(&done) && !ran(&other), "{key}: {done:?} {other:?}");
    match other.status {
        409 => assert_eq!(other.retry_after.as_deref(), Some("1"), "{key}"),
        _ => assert_eq!((other.status, &other.body), (status, &done.body), "{key}"),
    }
    done
}

async fn one_of_two_instances_runs_handle(url: String) {
    let (one, one_runs) = instance(&url).await;
    let (other, other_runs) = instance(&url).await;
    let ran = || one_runs.count() + other_runs.count();

    let keys: Vec<String> = (0..10).map(|n| format!("key-{n}")).collect();
    let answers = join_all(
        keys.iter()
            .map(|key| join(send(&one, "/pay", key, 7), send(&other, "/pay", key, 7))),
    )
    .await;
    assert_eq!(ran(), 10);
    for (key, (first, second)) in keys.iter().zip(answers) {
        let done = only_one_ran(first, second, 201, key);
        assert!(done.location.is_some());

        // Either of them, and one started later, sends it again.
        let (third, _) = instance(&url).await;
        for app in [&one, &other, &third] {
            let again = send(app, "/pay", key, 7).await;
            assert_eq!((again.status, again.replayed), (201, true), "{key}");
            assert_eq!(again.location, done.location);
            assert_eq!(again.body, done.body);
        }
        assert_eq!(send(&other, "/pay", key, 8).await.status, 422);
    }
    assert_eq!(ran(), 10);
    assert_eq!(warned("survive a restart"), Vec::<String>::new());
}
on_every_database!(one_of_two_instances_runs_handle);

// As `serve` starts them, all at the same moment, each making the table if it finds none.
async fn four_instances_start_together_on_an_empty_database(url: String) {
    let db = Database::connect(url.as_str()).await.unwrap();
    for round in 0..5 {
        let starts = (0..4).map(|_| {
            let runs = Runs::default();
            let app = app(&url, &runs).migrate_on_start();
            tokio::spawn(async move { (start(app, false).await, runs) })
        });
        let mut instances = Vec::new();
        for started in join_all(starts.collect::<Vec<_>>()).await {
            let (running, runs) = started.unwrap();
            let running = running.unwrap_or_else(|why| panic!("round {round}: {why}"));
            instances.push((running, runs));
        }
        let all = instances.iter();
        let answers = join_all(all.map(|(app, _)| send(app, "/pay", "k", 7))).await;
        let ran: u32 = instances.iter().map(|(_, runs)| runs.count()).sum();
        assert_eq!(ran, 1, "round {round}: {answers:?}");
        for (app, _) in &instances {
            let again = send(app, "/pay", "k", 7).await;
            assert_eq!((again.status, again.replayed), (201, true), "round {round}");
        }
        drop(instances);
        let dropped = db.execute_unprepared("DROP TABLE hworks_idempotency");
        dropped.await.unwrap();
    }
}
on_every_database!(four_instances_start_together_on_an_empty_database);

// As though the five minutes of every claim had passed.
async fn end_the_claims(url: &str) {
    let db = Database::connect(url).await.unwrap();
    let earlier = "UPDATE hworks_idempotency SET expires_at = expires_at - 300000";
    db.execute_unprepared(earlier).await.unwrap();
}

async fn a_key_is_held_until_its_holder_stops_and_its_claim_ends(url: String) {
    let (holder, holder_runs) = instance(&url).await;
    let (other, other_runs) = instance(&url).await;
    holder_runs.hang.store(true, Ordering::SeqCst);
    let holder = Arc::new(holder);
    let held = holder.clone();
    let request = tokio::spawn(async move { send(&held, "/hold", "k", 7).await });
    holder_runs.entered.notified().await;

    // Longer than the retention time of three seconds, which says nothing about the claim.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(send(&other, "/hold", "k", 7).await.status, 409);

    holder.shutdown().await;
    assert_eq!(request.await.unwrap().status, 503);
    assert_eq!(send(&other, "/hold", "k", 7).await.status, 409);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(send(&other, "/hold", "k", 7).await.status, 409);
    assert_eq!(other_runs.count(), 0);
    end_the_claims(&url).await;
    assert_eq!(send(&other, "/hold", "k", 7).await.status, 200);
    assert_eq!(other_runs.count(), 1);

    // An expired record is taken over by one of those who ask for it at once.
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let (third, third_runs) = instance(&url).await;
    let (first, second) = join(send(&other, "/hold", "k", 9), send(&third, "/hold", "k", 9)).await;
    only_one_ran(first, second, 200, "k");
    assert_eq!(other_runs.count() + third_runs.count(), 2);
}
on_every_database!(a_key_is_held_until_its_holder_stops_and_its_claim_ends);

async fn a_missing_table_stops_the_start_and_names_the_command(url: String) {
    let runs = Runs::default();
    let missing = start(app(&url, &runs), false).await.err().unwrap();
    for part in ["`hworks_idempotency`", "cargo hworks migrate"] {
        assert!(missing.contains(part), "{missing}");
    }
    // Without an idempotent endpoint there is no table to look for.
    let bare = App::new().without_discovery().database(url.as_str());
    start(bare, false).await.unwrap();

    start(app(&url, &runs).migrate_on_start(), false)
        .await
        .unwrap();
    let running = start(app(&url, &runs), false).await.unwrap();
    assert_eq!(send(&running, "/pay", "k", 7).await.status, 201);
    // Looked at again, the table is as the application expects it.
    start(app(&url, &runs).migrate_on_start(), false)
        .await
        .unwrap();
    assert_eq!(warned("schema sync"), Vec::<String>::new());
}
on_every_database!(a_missing_table_stops_the_start_and_names_the_command);

// Sends, and says how long the answer took.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
async fn timed<T>(answer: impl Future<Output = T>) -> (T, Duration) {
    let sent = Instant::now();
    let answer = tokio::time::timeout(Duration::from_secs(15), answer).await;
    (answer.expect("no answer in 15 s"), sent.elapsed())
}

// Calls of the store are given up after 5 seconds.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
fn assert_given_up(waited: Duration) {
    let limit = Duration::from_secs(5);
    assert!((limit..limit * 2).contains(&waited), "{waited:?}");
}

// Sends again until the status is `wanted`, for what is done in the background.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
async fn eventually(app: &Running, key: &str, wanted: u16) -> Answer {
    let started = Instant::now();
    loop {
        let answer = send(app, "/pay", key, 7).await;
        if answer.status == wanted {
            return answer;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{key}: {answer:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

// SQLite has no connection that could fall silent. A write lock held by another one leaves the
// statements that write without an answer.
#[cfg(feature = "sqlite")]
async fn locked_file(url: String) {
    let patient = || {
        let mut options = ConnectOptions::new(url.as_str());
        options.map_sqlx_sqlite_opts(|sqlite| sqlite.busy_timeout(Duration::from_secs(60)));
        options
    };
    let locked = async || {
        let db = Database::connect(url.as_str()).await.unwrap();
        let lock = db.begin().await.unwrap();
        let write = "DELETE FROM hworks_idempotency WHERE 0 = 1";
        lock.execute_unprepared(write).await.unwrap();
        lock
    };
    let started = async || {
        let runs = Runs::default();
        let app = app(&url, &runs).database(patient());
        (Arc::new(start(app, true).await.unwrap()), runs)
    };

    let (app, runs) = started().await;
    let lock = locked().await;
    let (answer, waited) = timed(send(&app, "/pay", "claim", 7)).await;
    assert_given_up(waited);
    assert_eq!(
        (answer.status, answer.retry_after.as_deref()),
        (503, Some("1"))
    );
    assert_eq!(runs.count(), 0);
    lock.rollback().await.unwrap();
    assert!(!eventually(&app, "claim", 201).await.replayed);
    assert_eq!(runs.count(), 1);

    let (app, runs) = started().await;
    let sender = app.clone();
    let request = tokio::spawn(async move { send(&sender, "/pay", "finish", 7).await });
    runs.entered.notified().await;
    let lock = locked().await;
    let (answer, waited) = timed(request).await;
    assert_given_up(waited);
    assert_eq!(answer.unwrap().status, 201);
    lock.rollback().await.unwrap();
    assert!(eventually(&app, "finish", 201).await.replayed);
    assert_eq!(runs.count(), 1);
}

// A way to a PostgreSQL server on which a connection can be made to fall silent in the middle of
// a statement.
#[cfg(feature = "postgres")]
#[derive(Clone, Default)]
struct Relay(Arc<Mutex<Option<(&'static str, bool)>>>);

#[cfg(feature = "postgres")]
impl Relay {
    // The relay, and the URL of the database of `url` by way of it.
    async fn open(url: &str) -> (Self, String) {
        let mut url = url::Url::parse(url).unwrap();
        let server = format!("{}:{}", url.host_str().unwrap(), url.port().unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        url.set_host(Some("127.0.0.1")).unwrap();
        url.set_port(Some(listener.local_addr().unwrap().port()))
            .unwrap();
        url.set_query(Some("sslmode=disable"));
        let relay = Self::default();
        let joined = relay.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let server = TcpStream::connect(server.as_str()).await.unwrap();
                joined.clone().join(client, server);
            }
        });
        (relay, url.into())
    }

    // The next connection to send `at` falls silent. `delivered`: the statement still reaches
    // the server and is run, and only its answer is lost.
    fn silence(&self, at: &'static str, delivered: bool) {
        *self.0.lock().unwrap() = Some((at, delivered));
    }

    fn takes(&self, sent: &[u8]) -> Option<bool> {
        let mut armed = self.0.lock().unwrap();
        let (at, delivered) = (*armed)?;
        sent.windows(at.len())
            .any(|part| part == at.as_bytes())
            .then(|| {
                *armed = None;
                delivered
            })
    }

    fn join(self, client: TcpStream, server: TcpStream) {
        let (mut from_client, mut to_client) = client.into_split();
        let (mut from_server, mut to_server) = server.into_split();
        let silent = Arc::new(AtomicBool::new(false));
        let quiet = silent.clone();
        tokio::spawn(async move {
            let mut bytes = vec![0; 64 * 1024];
            while let Ok(read @ 1..) = from_server.read(&mut bytes).await {
                if !quiet.load(Ordering::SeqCst)
                    && to_client.write_all(&bytes[..read]).await.is_err()
                {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            let mut bytes = vec![0; 64 * 1024];
            // The statement has been prepared: what is sent next runs it.
            let mut running_next = false;
            while let Ok(read @ 1..) = from_client.read(&mut bytes).await {
                if silent.load(Ordering::SeqCst) {
                    continue;
                }
                if running_next {
                    silent.store(true, Ordering::SeqCst);
                } else if let Some(delivered) = self.takes(&bytes[..read]) {
                    if !delivered {
                        silent.store(true, Ordering::SeqCst);
                        continue;
                    }
                    running_next = true;
                }
                if to_server.write_all(&bytes[..read]).await.is_err() {
                    break;
                }
            }
        });
    }
}

#[cfg(feature = "postgres")]
async fn silent_connection(url: String) {
    // An instance of its own for each case: its connections have not prepared the statement.
    let started = async || {
        let (relay, through) = Relay::open(&url).await;
        let (app, runs) = instance(&through).await;
        (relay, app, runs)
    };
    let logged = |call: &str| {
        let line = format!("did not answer a {call} within 5 seconds");
        assert!(!warned(&line).is_empty(), "{line}");
    };

    // The claim is made, and its answer lost.
    let (relay, app, runs) = started().await;
    relay.silence(r#"INSERT INTO "hworks_idempotency""#, true);
    let (answer, waited) = timed(send(&app, "/pay", "claim", 7)).await;
    assert_given_up(waited);
    assert_eq!(
        (answer.status, answer.retry_after.as_deref()),
        (503, Some("1"))
    );
    assert_eq!(runs.count(), 0);
    logged("claim");
    assert!(!eventually(&app, "claim", 201).await.replayed);
    assert_eq!(runs.count(), 1);

    // The outcome does not reach the server.
    let (relay, app, runs) = started().await;
    relay.silence(r#"UPDATE "hworks_idempotency""#, false);
    let (answer, waited) = timed(send(&app, "/pay", "finish", 7)).await;
    assert_given_up(waited);
    assert_eq!(answer.status, 201);
    logged("write");
    assert!(eventually(&app, "finish", 201).await.replayed);
    assert_eq!(runs.count(), 1);

    // Nor does the release of a request that was refused.
    let (relay, app, runs) = started().await;
    relay.silence(r#"DELETE FROM "hworks_idempotency""#, false);
    let (answer, waited) = timed(send(&app, "/pay", "release", "seven")).await;
    assert_given_up(waited);
    assert_eq!(answer.status, 400);
    logged("release");
    assert!(!eventually(&app, "release", 201).await.replayed);
    assert_eq!(runs.count(), 1);
}

// `handle` has run when its body is given up on, so the key is not freed: not for the instance
// that ran it, and not for another one.
#[cfg(feature = "sqlite")]
async fn stalled_body(url: String) {
    let (app, runs) = instance(&url).await;
    let other = start(self::app(&url, &runs), true).await.unwrap();
    // The 30 seconds that a body may give nothing pass at once.
    let idle = async {
        runs.stalled.notified().await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::time::resume();
    };
    let first = tokio::time::timeout(Duration::from_secs(60), send(&app, "/stall", "k", 7));
    let (first, ()) = join(first, idle).await;
    let first = first.expect("the stalled body is given up on");
    assert_eq!(first.status, 500, "{first:?}");
    assert!(!first.replayed);
    assert_eq!(first.body.get("detail"), None, "{first:?}");

    for app in [&app, &other] {
        let (again, _) = timed(send(app, "/stall", "k", 7)).await;
        assert_eq!(again.status, 500, "{again:?}");
        assert!(again.replayed);
        assert_eq!(
            again.body["detail"],
            "the request was completed, but its response was not kept and cannot be replayed"
        );
        assert_eq!(send(app, "/stall", "k", 8).await.status, 422);
    }
    assert_eq!(runs.count(), 1);
}

#[cfg(feature = "sqlite")]
mod after_a_stalled_body_a_retry_does_not_run_handle {
    #[tokio::test]
    async fn sqlite() {
        super::databases::run(super::databases::Engine::Sqlite, super::stalled_body).await;
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod a_statement_with_no_answer_is_given_up_after_five_seconds {
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite() {
        super::databases::run(super::databases::Engine::Sqlite, super::locked_file).await;
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    #[ignore = "needs a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
    async fn postgres() {
        super::databases::run(super::databases::Engine::Postgres, super::silent_connection).await;
    }
}
