#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
#[cfg(feature = "sqlite")]
use std::task::Poll;
use std::time::{Duration, SystemTime};

use hworks::http::Method;
use hworks::prelude::*;
use hworks::{Job, JobState, JobStore, NewJob, Running, StartOptions};
use tokio::net::TcpListener;
#[cfg(feature = "sqlite")]
use tokio::sync::watch;
use tokio::sync::{Semaphore, oneshot};
use tokio::time::Instant;

#[derive(Clone, Default)]
pub struct Journal(Arc<Mutex<Vec<String>>>);

impl Journal {
    fn write(&self, line: impl Into<String>) {
        self.0.lock().unwrap().push(line.into());
    }

    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    fn count(&self, line: &str) -> usize {
        self.lines().iter().filter(|l| *l == line).count()
    }
}

// Lets a test see a handler start, hold it, and see whether it was dropped unfinished.
#[derive(Clone)]
pub struct Gate {
    entered: Arc<Semaphore>,
    release: Arc<Semaphore>,
    dropped: Arc<AtomicUsize>,
    now: Arc<AtomicUsize>,
    most: Arc<AtomicUsize>,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            entered: Arc::new(Semaphore::new(0)),
            release: Arc::new(Semaphore::new(0)),
            dropped: Arc::default(),
            now: Arc::default(),
            most: Arc::default(),
        }
    }
}

impl Gate {
    async fn entered(&self) {
        within(self.entered.acquire()).await.unwrap().forget();
    }

    fn open(&self, jobs: usize) {
        self.release.add_permits(jobs);
    }

    fn dropped(&self) -> usize {
        self.dropped.load(Ordering::SeqCst)
    }

    async fn pass(&self) {
        struct Inside<'a>(&'a Gate, AtomicBool);
        impl Drop for Inside<'_> {
            fn drop(&mut self) {
                self.0.now.fetch_sub(1, Ordering::SeqCst);
                if !self.1.load(Ordering::SeqCst) {
                    self.0.dropped.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        let inside = Inside(self, AtomicBool::new(false));
        self.entered.add_permits(1);
        self.release.acquire().await.unwrap().forget();
        inside.1.store(true, Ordering::SeqCst);
    }
}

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

async fn pause(millis: u64) {
    tokio::time::sleep(Duration::from_millis(millis)).await;
}

// What HWorks logs.
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;

impl tracing::Subscriber for Capture {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "hworks"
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

// The lines that name this job.
fn logged(id: JobId) -> Vec<String> {
    let id = id.to_string();
    let lines = LINES.lock().unwrap();
    lines
        .iter()
        .filter(|line| line.contains(&id))
        .cloned()
        .collect()
}

#[command]
pub struct SendWelcomeEmail {
    pub user_id: u32,
}

#[command_handler]
pub struct WelcomeHandler {
    journal: Journal,
}

impl CommandHandler for WelcomeHandler {
    type Command = SendWelcomeEmail;

    async fn handle(&self, cmd: SendWelcomeEmail) -> Result<()> {
        self.journal.write(format!("welcomed {}", cmd.user_id));
        Ok(())
    }
}

#[response]
#[derive(Clone, Debug, PartialEq)]
pub struct ReportSummary {
    pub month: u32,
    pub rows: u64,
}

#[command(result = ReportSummary)]
pub struct BuildReport {
    pub month: u32,
}

#[command_handler]
pub struct ReportHandler {
    journal: Journal,
}

impl CommandHandler for ReportHandler {
    type Command = BuildReport;

    async fn handle(&self, cmd: BuildReport) -> Result<ReportSummary> {
        self.journal.write(format!("report {}", cmd.month));
        Ok(ReportSummary {
            month: cmd.month,
            rows: u64::from(cmd.month) * 10,
        })
    }
}

#[command]
pub struct Slow {
    pub number: u32,
}

#[command_handler]
pub struct SlowHandler {
    gate: Gate,
    journal: Journal,
}

impl CommandHandler for SlowHandler {
    type Command = Slow;

    async fn handle(&self, cmd: Slow) -> Result<()> {
        self.gate.pass().await;
        self.journal.write(format!("slow {}", cmd.number));
        Ok(())
    }
}

// Fails until it has been tried `fails` times.
#[command(result = u32)]
pub struct Flaky {
    pub fails: u32,
    pub panics: bool,
}

#[derive(Clone, Default)]
pub struct Tries(Arc<AtomicUsize>);

impl Tries {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

#[command_handler]
pub struct FlakyHandler {
    tries: Tries,
}

impl CommandHandler for FlakyHandler {
    type Command = Flaky;

    async fn handle(&self, cmd: Flaky) -> Result<u32> {
        let attempt = self.tries.0.fetch_add(1, Ordering::SeqCst) as u32 + 1;
        if attempt <= cmd.fails {
            assert!(!cmd.panics, "it broke");
            return Err(ApiError::internal("the mail server is down"));
        }
        Ok(attempt)
    }
}

#[command]
pub struct Chain {
    pub left: u32,
}

#[command_handler]
pub struct ChainHandler {
    jobs: Jobs,
    journal: Journal,
}

impl CommandHandler for ChainHandler {
    type Command = Chain;

    async fn handle(&self, cmd: Chain) -> Result<()> {
        self.journal.write(format!("chain {}", cmd.left));
        if cmd.left > 0 {
            self.jobs.enqueue(Chain { left: cmd.left - 1 }).await?;
        }
        Ok(())
    }
}

#[command(result = String)]
pub struct Login {
    pub password: String,
}

#[command_handler]
pub struct LoginHandler {
    tries: Tries,
}

impl CommandHandler for LoginHandler {
    type Command = Login;

    async fn handle(&self, cmd: Login) -> Result<String> {
        match self.tries.0.fetch_add(1, Ordering::SeqCst) {
            // A message that quotes the payload.
            0 => Err(ApiError::bad_request(format!("bad {}", cmd.password))),
            _ => Ok(format!("token-for-{}", cmd.password)),
        }
    }
}

#[command]
pub struct Unhandled;

#[command]
pub struct Tree {
    pub root: serde_json::Value,
}

#[command_handler]
pub struct TreeHandler;

impl CommandHandler for TreeHandler {
    type Command = Tree;

    async fn handle(&self, _: Tree) -> Result<()> {
        Ok(())
    }
}

#[command]
pub struct Rate {
    pub value: f64,
}

#[command_handler]
pub struct RateHandler;

impl CommandHandler for RateHandler {
    type Command = Rate;

    async fn handle(&self, _: Rate) -> Result<()> {
        Ok(())
    }
}

#[command(result = String)]
pub struct Repeat {
    pub text: String,
    pub times: usize,
}

#[command_handler]
pub struct RepeatHandler {
    tries: Tries,
}

impl CommandHandler for RepeatHandler {
    type Command = Repeat;

    async fn handle(&self, cmd: Repeat) -> Result<String> {
        self.tries.0.fetch_add(1, Ordering::SeqCst);
        Ok(cmd.text.repeat(cmd.times))
    }
}

#[command(stream = u32)]
pub struct Numbers;

#[command_handler]
pub struct NumbersHandler;

impl StreamHandler for NumbersHandler {
    type Command = Numbers;

    async fn handle(&self, _: Numbers, out: Sender<u32>) -> Result<()> {
        out.send(1).await
    }
}

#[command_middleware]
pub struct Around {
    journal: Journal,
}

impl CommandMiddleware for Around {
    async fn run(&self, command: &str, next: CommandNext) -> Result<CommandOutcome> {
        self.journal.write(format!("before {command}"));
        Ok(next.run().await)
    }
}

#[request]
pub struct NewUser {
    pub user_id: u32,
}

#[response]
pub struct Queued {
    pub job: JobId,
}

#[endpoint]
pub struct SignUp {
    jobs: Jobs,
}

impl Endpoint for SignUp {
    type Request = NewUser;
    type Response = Queued;

    fn configure(c: &mut Config<Self>) {
        c.post("/users").allow_anonymous();
    }

    async fn handle(&self, req: NewUser) -> Result<Queued> {
        let welcome = SendWelcomeEmail {
            user_id: req.user_id,
        };
        Ok(Queued {
            job: self.jobs.enqueue(welcome).await?,
        })
    }
}

#[request]
pub struct ByJob {
    pub id: JobId,
}

#[response]
pub struct Report {
    pub summary: Option<ReportSummary>,
}

#[endpoint]
pub struct ReportStatus {
    jobs: Jobs,
}

impl Endpoint for ReportStatus {
    type Request = ByJob;
    type Response = Report;

    fn configure(c: &mut Config<Self>) {
        c.get("/reports/{id}").allow_anonymous();
    }

    async fn handle(&self, req: ByJob) -> Result<Report> {
        let summary = self.jobs.result::<BuildReport>(req.id).await?;
        Ok(Report { summary })
    }
}

#[derive(Clone, Default)]
struct World {
    journal: Journal,
    gate: Gate,
    tries: Tries,
}

impl World {
    fn app(&self) -> App {
        App::new()
            .without_discovery()
            .service(self.journal.clone())
            .service(self.gate.clone())
            .service(self.tries.clone())
            .command_handler::<WelcomeHandler>()
            .command_handler::<ReportHandler>()
            .command_handler::<SlowHandler>()
            .command_handler::<FlakyHandler>()
            .command_handler::<ChainHandler>()
            .command_handler::<LoginHandler>()
            .command_handler::<NumbersHandler>()
            .endpoint::<SignUp>()
            .endpoint::<ReportStatus>()
    }

    async fn test(&self) -> TestApp {
        TestApp::new(self.app()).await
    }
}

fn flaky(fails: u32) -> Flaky {
    Flaky {
        fails,
        panics: false,
    }
}

fn lasting(millis: u64) -> JobOptions {
    JobOptions::new().expire_after(Duration::from_millis(millis))
}

// Runs the jobs that are due while the test goes on.
fn running_jobs(app: &TestApp) -> tokio::task::JoinHandle<()> {
    let app = app.clone();
    tokio::spawn(async move { app.run_jobs().await })
}

#[tokio::test]
async fn an_endpoint_queues_a_job_which_runs_only_when_a_test_says_so() {
    let world = World::default();
    let app = world.test().await;
    let queued = app.call::<SignUp>(NewUser { user_id: 7 }).await;
    let id = queued.body().job;
    assert_eq!(app.queued::<SendWelcomeEmail>().await[0].user_id, 7);
    assert!(app.queued::<BuildReport>().await.is_empty());

    // Longer than a worker would take to look.
    pause(1200).await;
    assert!(world.journal.lines().is_empty(), "no worker in a TestApp");

    app.run_jobs().await;
    assert_eq!(world.journal.lines(), ["welcomed 7"]);
    assert_eq!(
        app.jobs().result::<SendWelcomeEmail>(id).await.unwrap(),
        Some(())
    );
    app.run_jobs().await;
    assert_eq!(world.journal.lines().len(), 1, "a finished job stays done");
}

#[tokio::test]
async fn a_result_is_none_until_the_job_has_finished_and_only_for_its_own_command() {
    let world = World::default();
    let app = world.test().await;
    let jobs = app.jobs();
    let id = jobs.enqueue(BuildReport { month: 3 }).await.unwrap();
    let asked = || app.request(Method::GET, format!("/reports/{id}")).send();
    assert_eq!(jobs.result::<BuildReport>(id).await.unwrap(), None);
    assert_eq!(asked().await.text(), r#"{"summary":null}"#);

    app.run_jobs().await;
    let summary = ReportSummary { month: 3, rows: 30 };
    assert_eq!(jobs.result::<BuildReport>(id).await.unwrap(), Some(summary));
    assert_eq!(asked().await.text(), r#"{"summary":{"month":3,"rows":30}}"#);

    // Another command's id, even where its result would fit, and an id nobody was given.
    assert_eq!(jobs.result::<Flaky>(id).await.unwrap(), None);
    assert_eq!(jobs.result::<SendWelcomeEmail>(id).await.unwrap(), None);
    let unknown: JobId = "0".repeat(32).parse().unwrap();
    assert_eq!(jobs.result::<BuildReport>(unknown).await.unwrap(), None);

    let not_an_id = app.request(Method::GET, "/reports/nonsense").send().await;
    assert_eq!(not_an_id.status(), 400);
}

#[tokio::test]
async fn ids_are_random_and_convert_to_and_from_text() {
    let app = World::default().test().await;
    let mut seen = HashSet::new();
    for user_id in 0..100 {
        let id = app.jobs().enqueue(SendWelcomeEmail { user_id }).await;
        let id = id.unwrap();
        let text = id.to_string();
        assert_eq!(text.len(), 32);
        assert!(text.bytes().all(|b| b.is_ascii_hexdigit()), "{text}");
        assert_eq!(text.parse::<JobId>().unwrap(), id);
        assert_eq!(text.to_uppercase().parse::<JobId>().unwrap(), id);
        assert!(seen.insert(text));
    }
    // The top bits differ too, so the ids are not counted out.
    let tops: HashSet<&str> = seen.iter().map(|id| &id[..4]).collect();
    assert!(tops.len() > 90, "{tops:?}");
    for bad in ["", "1", &"g".repeat(32), &format!("+{}", "1".repeat(31))] {
        assert_eq!(bad.parse::<JobId>().unwrap_err().status(), 400, "{bad}");
    }
}

#[tokio::test]
async fn a_job_id_is_a_string_in_the_openapi_document() {
    let app = TestApp::new(World::default().app().openapi("Jobs", "1")).await;
    let res = app.request(Method::GET, "/openapi.json").send().await;
    let document = res.json();
    let id = serde_json::json!({ "type": "string", "pattern": "^[0-9a-fA-F]{32}$" });
    let asked = &document["paths"]["/reports/{id}"]["get"]["parameters"][0];
    assert_eq!(asked["name"], "id", "{asked}");
    assert_eq!(asked["schema"], id, "{asked}");
    let queued = &document["components"]["schemas"]["Queued"];
    assert_eq!(queued["properties"]["job"], id, "{queued}");
}

#[tokio::test]
async fn in_a_test_app_a_failed_job_is_due_again_at_once() {
    let world = World::default();
    let app = world.test().await;
    let id = app.jobs().enqueue(flaky(2)).await.unwrap();

    app.run_jobs().await;
    assert_eq!(world.tries.count(), 1, "not again in the same call");
    assert_eq!(app.jobs().result::<Flaky>(id).await.unwrap(), None);
    app.run_jobs().await;
    assert_eq!(world.tries.count(), 2);
    app.run_jobs().await;
    assert_eq!(world.tries.count(), 3);
    assert_eq!(app.jobs().result::<Flaky>(id).await.unwrap(), Some(3));
}

#[tokio::test]
async fn a_failed_job_is_tried_again_after_a_growing_delay() {
    capture_logs();
    let world = World::default();
    let running = serve(world.app()).await;
    let started = Instant::now();
    let id = jobs_of(&running).enqueue(flaky(2)).await.unwrap();

    // The first delay is a second, the second one two.
    until(|| world.tries.count() == 2).await;
    let second = started.elapsed();
    assert!(second >= Duration::from_millis(999), "{second:?}");
    until(|| world.tries.count() == 3).await;
    let third = started.elapsed() - second;
    assert!(third >= Duration::from_millis(1900), "{third:?}");
    running.shutdown().await;

    let lines = logged(id);
    assert_eq!(lines.len(), 2, "{lines:?}");
    for (line, parts) in lines.iter().zip([
        ["attempt 1", "tried again in 1 s"],
        ["attempt 2", "tried again in 2 s"],
    ]) {
        for part in parts.iter().chain(&["`Flaky`", "the mail server is down"]) {
            assert!(line.contains(part), "{line}");
        }
    }
}

#[tokio::test]
async fn a_command_can_have_waits_of_its_own_and_the_last_one_goes_on() {
    capture_logs();
    let world = World::default();
    // The other way round from the usual ones.
    let waits = [2, 1].map(Duration::from_secs);
    let settings = JobSettings::new()
        .retry_waits_for::<Flaky>([Duration::from_secs(60)])
        .retry_waits_for::<Flaky>(waits);
    let running = serve(world.app().jobs(settings)).await;
    let started = Instant::now();
    let id = jobs_of(&running).enqueue(flaky(3)).await.unwrap();

    let mut before = Duration::ZERO;
    for (tries, wait) in [(2, 1900), (3, 900), (4, 900)] {
        until(|| world.tries.count() == tries).await;
        let waited = started.elapsed() - before;
        assert!(waited >= Duration::from_millis(wait), "{tries}: {waited:?}");
        before = started.elapsed();
    }
    running.shutdown().await;
    let lines = logged(id);
    assert_eq!(lines.len(), 3, "{lines:?}");
    for (line, seconds) in lines.iter().zip([2, 1, 1]) {
        let part = format!("tried again in {seconds} s");
        assert!(line.contains(&part), "{line}");
    }
}

#[tokio::test]
async fn waits_of_its_own_count_for_the_expiry_but_make_no_test_wait() {
    const HOUR: Duration = Duration::from_secs(60 * 60);
    capture_logs();
    let world = World::default();
    let settings = JobSettings::new().retry_waits_for::<Flaky>([HOUR; 3]);
    let app = TestApp::new(world.app().jobs(settings)).await;
    let jobs = app.jobs();

    // Four hours and the three of its waits, where another command has the four.
    for (after, fits) in [(6, true), (8, false)] {
        let options = JobOptions::new().run_after(HOUR * after);
        let queued = jobs.enqueue_with(flaky(0), options).await;
        assert_eq!(queued.is_ok(), fits, "{after}");
    }
    let options = JobOptions::new().run_after(HOUR * 6);
    let other = jobs.enqueue_with(BuildReport { month: 1 }, options).await;
    assert!(other.is_err());

    let id = jobs.enqueue(flaky(1)).await.unwrap();
    app.run_jobs().await;
    app.run_jobs().await;
    assert_eq!(jobs.result::<Flaky>(id).await.unwrap(), Some(2));

    // What production would wait still says that this one has no time for another try.
    let options = JobOptions::new().expire_after(HOUR / 2);
    let id = jobs.enqueue_with(flaky(9), options).await.unwrap();
    app.run_jobs().await;
    let lines = logged(id);
    assert!(lines[0].contains("kept as failed"), "{lines:?}");
}

#[tokio::test]
async fn a_panic_is_a_failed_attempt() {
    capture_logs();
    let world = World::default();
    let app = world.test().await;
    let panics = Flaky {
        fails: 1,
        panics: true,
    };
    let id = app.jobs().enqueue(panics).await.unwrap();
    app.run_jobs().await;
    let lines = logged(id);
    assert!(lines[0].contains("panic: it broke"), "{lines:?}");
    assert!(lines[0].contains("tried again"), "{lines:?}");

    app.run_jobs().await;
    assert_eq!(app.jobs().result::<Flaky>(id).await.unwrap(), Some(2));
}

#[tokio::test]
async fn a_job_past_its_time_limit_is_stopped_and_is_a_failed_attempt() {
    capture_logs();
    let world = World::default();
    let settings = JobSettings::new()
        .time_limit(Duration::from_secs(60))
        .limits_for::<Slow>(1, Duration::from_millis(100));
    let app = TestApp::new(world.app().jobs(settings)).await;
    let id = app.jobs().enqueue(Slow { number: 1 }).await.unwrap();

    within(app.run_jobs()).await;
    assert_eq!(world.gate.dropped(), 1, "the handler was stopped");
    let lines = logged(id);
    assert!(
        lines[0].contains("passed its time limit of 100ms"),
        "{lines:?}"
    );

    world.gate.open(1);
    app.run_jobs().await;
    assert_eq!(world.journal.lines(), ["slow 1"]);
}

#[tokio::test]
async fn the_time_limit_of_every_queue_applies_where_a_command_has_none() {
    let world = World::default();
    let settings = JobSettings::new().time_limit(Duration::from_millis(100));
    let app = TestApp::new(world.app().jobs(settings)).await;
    app.jobs().enqueue(Slow { number: 1 }).await.unwrap();
    within(app.run_jobs()).await;
    assert_eq!(world.gate.dropped(), 1);
}

#[tokio::test]
async fn a_cancelled_job_never_runs() {
    let world = World::default();
    let app = world.test().await;
    let jobs = app.jobs();
    let id = jobs.enqueue(BuildReport { month: 1 }).await.unwrap();
    jobs.cancel(id).await.unwrap();
    app.run_jobs().await;
    assert!(world.journal.lines().is_empty());
    assert_eq!(jobs.result::<BuildReport>(id).await.unwrap(), None);
    // Cancelling what is done, or unknown, does nothing.
    jobs.cancel(id).await.unwrap();
    jobs.cancel("f".repeat(32).parse().unwrap()).await.unwrap();
    let done = jobs.enqueue(BuildReport { month: 2 }).await.unwrap();
    app.run_jobs().await;
    jobs.cancel(done).await.unwrap();
    assert!(jobs.result::<BuildReport>(done).await.unwrap().is_some());
}

#[tokio::test]
async fn a_running_job_that_is_cancelled_is_stopped_at_once_and_not_tried_again() {
    capture_logs();
    let world = World::default();
    let app = world.test().await;
    let id = app.jobs().enqueue(Slow { number: 1 }).await.unwrap();
    let run = running_jobs(&app);
    world.gate.entered().await;
    app.jobs().cancel(id).await.unwrap();
    within(run).await.unwrap();
    assert_eq!(world.gate.dropped(), 1);
    assert!(world.journal.lines().is_empty());
    assert!(logged(id)[0].contains("cancelled"), "{:?}", logged(id));

    world.gate.open(1);
    app.run_jobs().await;
    assert!(world.journal.lines().is_empty());
}

#[tokio::test]
async fn a_job_waits_for_run_after() {
    let world = World::default();
    let app = world.test().await;
    let later = JobOptions::new().run_after(Duration::from_millis(500));
    app.jobs()
        .enqueue_with(SendWelcomeEmail { user_id: 1 }, later)
        .await
        .unwrap();
    app.run_jobs().await;
    assert!(world.journal.lines().is_empty());
    pause(600).await;
    app.run_jobs().await;
    assert_eq!(world.journal.lines(), ["welcomed 1"]);
}

#[tokio::test]
async fn a_job_that_expires_before_it_runs_is_kept_as_failed() {
    capture_logs();
    let world = World::default();
    let app = world.test().await;
    let jobs = app.jobs();
    let id = jobs
        .enqueue_with(BuildReport { month: 1 }, lasting(50))
        .await
        .unwrap();
    pause(100).await;
    app.run_jobs().await;
    app.run_jobs().await;
    assert!(world.journal.lines().is_empty());
    assert_eq!(jobs.result::<BuildReport>(id).await.unwrap(), None);
    let lines = logged(id);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("expired after 0 attempts: kept as failed"));
    assert!(lines[0].contains("`BuildReport`"), "{lines:?}");
}

#[tokio::test]
async fn a_job_that_cannot_be_tried_again_before_it_expires_has_failed() {
    capture_logs();
    let world = World::default();
    let running = serve(world.app()).await;
    let jobs = jobs_of(&running);
    let id = jobs.enqueue_with(flaky(9), lasting(800)).await.unwrap();
    until(|| !logged(id).is_empty()).await;
    let lines = logged(id);
    assert!(
        lines[0].contains("expires before it can be tried again: kept as failed"),
        "{lines:?}"
    );
    pause(1500).await;
    assert_eq!(world.tries.count(), 1);
    assert_eq!(jobs.result::<Flaky>(id).await.unwrap(), None);
    running.shutdown().await;
}

#[tokio::test]
async fn a_job_that_would_expire_before_it_may_run_is_refused() {
    let app = World::default().test().await;
    let options = lasting(1000).run_after(Duration::from_secs(1));
    let error = app
        .jobs()
        .enqueue_with(BuildReport { month: 1 }, options)
        .await
        .unwrap_err();
    assert_eq!(error.status(), 500);
    let cause = error.cause().unwrap().to_string();
    assert!(
        cause.contains("`BuildReport`") && cause.contains("expire_after"),
        "{cause}"
    );
    // The default expiry is four hours after queuing.
    let in_five_hours = JobOptions::new().run_after(Duration::from_secs(5 * 60 * 60));
    let refused = app
        .jobs()
        .enqueue_with(BuildReport { month: 1 }, in_five_hours)
        .await;
    assert!(refused.is_err());
    let in_three_hours = JobOptions::new().run_after(Duration::from_secs(3 * 60 * 60));
    app.jobs()
        .enqueue_with(BuildReport { month: 1 }, in_three_hours)
        .await
        .unwrap();
    assert_eq!(app.queued::<BuildReport>().await.len(), 1);
}

#[tokio::test]
async fn queuing_a_command_without_a_handler_fails_at_once() {
    let app = World::default().test().await;
    let error = app.jobs().enqueue(Unhandled).await.unwrap_err();
    let cause = error.cause().unwrap().to_string();
    assert!(cause.contains("`Unhandled`"), "{cause}");
    assert!(cause.contains("#[command_handler]"), "{cause}");
    assert!(app.queued::<Unhandled>().await.is_empty());
}

#[tokio::test]
async fn a_command_that_could_not_be_read_back_is_refused_when_queued() {
    let app = TestApp::new(World::default().app().command_handler::<TreeHandler>()).await;
    let nested = |depth| {
        let leaf = serde_json::Value::Null;
        (0..depth).fold(leaf, |inner, _| serde_json::Value::Array(vec![inner]))
    };
    app.jobs()
        .enqueue(Tree { root: nested(100) })
        .await
        .unwrap();
    let error = app.jobs().enqueue(Tree { root: nested(200) }).await;
    let cause = error.unwrap_err().cause().unwrap().to_string();
    assert!(cause.contains("`Tree`"), "{cause}");
    assert!(
        cause.contains("could not be read back: a syntax error at line 1 column"),
        "{cause}"
    );
    assert_eq!(app.queued::<Tree>().await.len(), 1);
}

#[tokio::test]
async fn a_command_that_would_be_stored_as_something_else_is_refused_when_queued() {
    let app = TestApp::new(World::default().app().command_handler::<RateHandler>()).await;
    for value in [f64::NAN, f64::INFINITY] {
        let error = app.jobs().enqueue(Rate { value }).await.unwrap_err();
        assert_eq!(error.status(), 500);
        let cause = error.cause().unwrap().to_string();
        assert!(cause.contains("`Rate`"), "{cause}");
    }
    assert!(app.queued::<Rate>().await.is_empty());
    app.jobs().enqueue(Rate { value: 1.5 }).await.unwrap();
    assert_eq!(app.queued::<Rate>().await.len(), 1);
}

#[tokio::test]
async fn a_payload_or_a_result_over_the_size_limit_is_not_kept() {
    capture_logs();
    const MIB: usize = 1024 * 1024;
    // `{"text":"","times":1}` is 21 bytes.
    let payload = |size: usize| Repeat {
        text: "x".repeat(size - 21),
        times: 1,
    };
    // The result is a JSON string: the text and its two quotes.
    let result = |size: usize| Repeat {
        text: "x".repeat(2),
        times: (size - 2) / 2,
    };
    for (settings, limit) in [
        (JobSettings::new(), MIB),
        (JobSettings::new().size_limit(3 * MIB), 3 * MIB),
    ] {
        let world = World::default();
        let app = world
            .app()
            .command_handler::<RepeatHandler>()
            .jobs(settings);
        let app = TestApp::new(app).await;
        let jobs = app.jobs();
        let error = jobs.enqueue(payload(limit + 1)).await.unwrap_err();
        assert_eq!(error.status(), 413);
        assert!(app.queued::<Repeat>().await.is_empty());

        let whole = jobs.enqueue(payload(limit)).await.unwrap();
        let fits = jobs.enqueue(result(limit)).await.unwrap();
        let over = jobs.enqueue(result(limit + 2)).await.unwrap();
        app.run_jobs().await;
        app.run_jobs().await;
        assert_eq!(world.tries.count(), 3, "none of them ran twice");
        assert!(jobs.result::<Repeat>(fits).await.unwrap().is_some());
        assert!(jobs.result::<Repeat>(over).await.unwrap().is_none());
        // Only the payload that fills the limit leaves no room for its result to fail on.
        assert!(jobs.result::<Repeat>(whole).await.unwrap().is_some());
        let lines = logged(over);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("result too large"), "{lines:?}");
        assert!(lines[0].contains("kept as failed"), "{lines:?}");
        assert!(!lines[0].contains("xx"), "{lines:?}");
    }
}

#[tokio::test]
async fn a_job_goes_through_the_bus_so_middleware_and_fakes_apply() {
    let world = World::default();
    let app = TestApp::new(world.app().command_middleware::<Around>()).await;
    app.jobs()
        .enqueue(SendWelcomeEmail { user_id: 1 })
        .await
        .unwrap();
    app.run_jobs().await;
    assert_eq!(
        world.journal.lines(),
        ["before SendWelcomeEmail", "welcomed 1"]
    );

    let report = ReportSummary { month: 9, rows: 1 };
    let faked = report.clone();
    app.fake_handler::<BuildReport>(move |_| Ok(faked.clone()));
    // A command that only a fake handles.
    app.fake_handler::<Unhandled>(|_| Ok(()));
    let id = app.jobs().enqueue(BuildReport { month: 9 }).await.unwrap();
    let other = app.jobs().enqueue(Unhandled).await.unwrap();
    app.run_jobs().await;
    assert_eq!(
        app.jobs().result::<BuildReport>(id).await.unwrap(),
        Some(report)
    );
    assert_eq!(
        app.jobs().result::<Unhandled>(other).await.unwrap(),
        Some(())
    );
    assert!(!world.journal.lines().contains(&"report 9".to_owned()));
}

#[tokio::test]
async fn run_jobs_leaves_what_is_queued_meanwhile_for_the_next_call() {
    let world = World::default();
    let app = world.test().await;
    app.jobs().enqueue(Chain { left: 2 }).await.unwrap();
    within(app.run_jobs()).await;
    assert_eq!(world.journal.lines(), ["chain 2"]);
    app.run_jobs().await;
    assert_eq!(world.journal.lines(), ["chain 2", "chain 1"]);
    app.run_jobs().await;
    app.run_jobs().await;
    assert_eq!(world.journal.lines(), ["chain 2", "chain 1", "chain 0"]);
    assert_eq!(app.queued::<Chain>().await.len(), 3);
}

#[tokio::test]
async fn each_queue_runs_as_many_jobs_at_once_as_its_limit() {
    let cores = std::thread::available_parallelism().unwrap().get();
    let slow_limit =
        |number| JobSettings::new().limits_for::<Slow>(number, Duration::from_secs(60));
    for (settings, expected) in [
        (JobSettings::new(), cores),
        (JobSettings::new().max_concurrency(2), 2),
        (slow_limit(3).max_concurrency(1), 3),
    ] {
        let world = World::default();
        let app = TestApp::new(world.app().jobs(settings)).await;
        for number in 0..expected as u32 + 3 {
            app.jobs().enqueue(Slow { number }).await.unwrap();
        }
        let run = running_jobs(&app);
        for _ in 0..expected {
            world.gate.entered().await;
        }
        pause(50).await;
        assert_eq!(world.gate.most.load(Ordering::SeqCst), expected);
        world.gate.open(expected + 3);
        within(run).await.unwrap();
        assert_eq!(world.journal.lines().len(), expected + 3);
        assert_eq!(world.gate.most.load(Ordering::SeqCst), expected);
    }
}

#[tokio::test]
async fn logs_name_the_job_and_never_its_payload_or_result() {
    capture_logs();
    let world = World::default();
    let app = world.test().await;
    let login = Login {
        password: "hunter2".into(),
    };
    let id = app.jobs().enqueue(login).await.unwrap();
    app.run_jobs().await;
    app.run_jobs().await;
    assert_eq!(
        app.jobs().result::<Login>(id).await.unwrap().unwrap(),
        "token-for-hunter2"
    );
    let lines = logged(id);
    assert!(lines[0].contains("`Login`"), "{lines:?}");
    assert!(lines[0].contains("attempt 1"), "{lines:?}");
    assert!(lines[0].contains("400 Bad Request"), "{lines:?}");
    let all = LINES.lock().unwrap();
    assert!(all.iter().all(|line| !line.contains("hunter2")), "{all:?}");
}

#[test]
fn settings_that_cannot_work_are_startup_problems() {
    let settings = JobSettings::new()
        .max_concurrency(0)
        .retry_after_crash(Duration::from_secs(29))
        .limits_for::<BuildReport>(0, Duration::from_secs(1))
        .limits_for::<Numbers>(1, Duration::from_secs(1))
        .retry_waits_for::<BuildReport>([])
        .retry_waits_for::<Flaky>([Duration::from_secs(1), Duration::ZERO])
        // At once, and then after a while.
        .retry_waits_for::<Slow>([Duration::ZERO, Duration::from_secs(1)])
        .retry_waits_for::<Numbers>([Duration::MAX, Duration::MAX]);
    let assembled = World::default().app().jobs(settings).assemble();
    assert_eq!(
        assembled.problems(),
        [
            "App::jobs: JobSettings::max_concurrency(0) would never run a job: give it at \
             least 1",
            "App::jobs: JobSettings::retry_after_crash(29s) is out of range: give it from 30 \
             seconds to 24 hours",
            "App::jobs: limits_for::<BuildReport> gives a concurrency of 0, which would never \
             run `BuildReport`: give it at least 1",
            "App::jobs: retry_waits_for::<BuildReport> gives no wait to go on with: end the \
             list with one that is longer than zero",
            "App::jobs: retry_waits_for::<Flaky> gives no wait to go on with: end the list with \
             one that is longer than zero",
            "App::jobs: limits_for::<Numbers>: `Numbers` is a streaming command, which cannot \
             be queued: remove this limits_for",
            "App::jobs: retry_waits_for::<Numbers>: `Numbers` is a streaming command, which \
             cannot be queued: remove this retry_waits_for",
        ]
    );
}

#[test]
fn the_wait_after_a_crash_has_a_least_and_a_most() {
    for (wait, fits) in [
        (Duration::ZERO, false),
        (Duration::from_secs(30), true),
        (Duration::from_secs(24 * 60 * 60), true),
        (Duration::from_secs(24 * 60 * 60 + 1), false),
        (Duration::MAX, false),
    ] {
        let settings = JobSettings::new().retry_after_crash(wait);
        let assembled = World::default().app().jobs(settings).assemble();
        assert_eq!(assembled.problems().is_empty(), fits, "{wait:?}");
    }
}

#[tokio::test]
async fn settings_for_a_command_that_nothing_handles_are_a_startup_problem() {
    capture_logs();
    let second = Duration::from_secs(1);
    let settings = JobSettings::new()
        .retry_waits_for::<Unhandled>([second])
        .retry_waits_for::<BuildReport>([second])
        .limits_for::<Unhandled>(1, Duration::from_secs(1))
        .limits_for::<BuildReport>(1, Duration::from_secs(1));
    let error = World::default()
        .app()
        .jobs(settings)
        .into_router()
        .await
        .unwrap_err();
    let problems = error.to_string();
    for call in ["limits_for", "retry_waits_for"] {
        let problem = format!("App::jobs: {call}::<Unhandled>: nothing handles `Unhandled`");
        assert!(problems.contains(&problem), "{problems}");
    }
    assert!(problems.contains("#[command_handler]"), "{problems}");
    assert!(!problems.contains("BuildReport"), "{problems}");
}

// A store of the application's own.
#[derive(Clone, Default)]
struct Shelf {
    jobs: Arc<Mutex<BTreeMap<JobId, Job>>>,
    // The `limit` of each `due`, with the jobs then running.
    asked: Arc<Mutex<Vec<(usize, usize)>>>,
    gate: Gate,
    spoils: bool,
    // `claim` fails, and `claims` counts how often it was tried.
    refuses: bool,
    claims: Arc<AtomicUsize>,
}

impl Shelf {
    fn job(&self, id: JobId) -> Job {
        self.jobs.lock().unwrap()[&id].clone()
    }

    fn change(
        &self,
        id: JobId,
        holds: impl Fn(&Job) -> bool,
        change: impl FnOnce(&mut Job),
    ) -> Result<bool> {
        let mut jobs = self.jobs.lock().unwrap();
        let job = jobs.get_mut(&id);
        let job = job.filter(|job| job.state == JobState::Pending && holds(job));
        Ok(job.map(change).is_some())
    }

    fn all(&self, limit: usize, holds: impl Fn(&Job) -> bool) -> Result<Vec<Job>> {
        let jobs = self.jobs.lock().unwrap();
        let held = jobs.values().filter(|job| job.state == JobState::Pending);
        Ok(held.filter(|job| holds(job)).take(limit).cloned().collect())
    }
}

fn owned(owner: &str) -> impl Fn(&Job) -> bool {
    move |job| job.owner.as_deref() == Some(owner)
}

// Its clock is this process's.
impl JobStore for Shelf {
    async fn add(&self, job: NewJob) -> Result<()> {
        let now = SystemTime::now();
        let payload = if self.spoils {
            // As after a deploy that changed the command.
            r#"{"old_field":"hunter3"}"#.to_owned()
        } else {
            job.payload
        };
        let job = Job {
            id: job.id,
            name: job.name,
            payload,
            state: JobState::Pending,
            attempts: 0,
            ready_at: now + job.run_after,
            expires_at: now + job.expire_after,
            owner: None,
            result: None,
        };
        self.jobs.lock().unwrap().insert(job.id, job);
        Ok(())
    }

    async fn get(&self, id: JobId) -> Result<Option<Job>> {
        Ok(self.jobs.lock().unwrap().get(&id).cloned())
    }

    async fn due(&self, name: &str, limit: usize) -> Result<Vec<Job>> {
        if name == "Slow" {
            let running = self.gate.now.load(Ordering::SeqCst);
            self.asked.lock().unwrap().push((limit, running));
        }
        let now = SystemTime::now();
        self.all(limit, |job| {
            job.name == name && job.ready_at <= now && job.expires_at > now
        })
    }

    async fn claim(&self, id: JobId, owner: &str, lease: Duration) -> Result<bool> {
        self.claims.fetch_add(1, Ordering::SeqCst);
        if self.refuses {
            // So that a worker that does spin leaves this test able to say so.
            tokio::task::yield_now().await;
            return Err(ApiError::internal("the shelf is read-only"));
        }
        let now = SystemTime::now();
        self.change(
            id,
            |job| job.owner.is_none() && job.ready_at <= now && job.expires_at > now,
            |job| {
                job.owner = Some(owner.to_owned());
                job.ready_at = now + lease;
                job.attempts += 1;
            },
        )
    }

    async fn renew(&self, id: JobId, owner: &str, lease: Duration) -> Result<bool> {
        self.change(id, owned(owner), |job| {
            job.ready_at = SystemTime::now() + lease;
        })
    }

    async fn take_over(&self, id: JobId, from: &str, to: &str, lease: Duration) -> Result<bool> {
        let now = SystemTime::now();
        self.change(
            id,
            |job| owned(from)(job) && job.ready_at <= now,
            |job| {
                job.owner = Some(to.to_owned());
                job.ready_at = now + lease;
            },
        )
    }

    async fn finish(&self, id: JobId, owner: &str, result: String) -> Result<bool> {
        self.change(id, owned(owner), |job| {
            job.state = JobState::Succeeded;
            job.result = Some(result);
        })
    }

    async fn release(&self, id: JobId, owner: &str, delay: Duration) -> Result<bool> {
        self.change(id, owned(owner), |job| {
            job.owner = None;
            job.ready_at = SystemTime::now() + delay;
        })
    }

    async fn fail(&self, id: JobId, owner: &str, why: Option<String>) -> Result<bool> {
        self.change(id, owned(owner), |job| {
            job.state = JobState::Failed;
            job.result = why;
        })
    }

    async fn fail_expiring(&self, id: JobId, owner: &str, within: Duration) -> Result<bool> {
        let until = SystemTime::now() + within;
        self.change(
            id,
            |job| owned(owner)(job) && job.expires_at <= until,
            |job| job.state = JobState::Failed,
        )
    }

    async fn cancel(&self, id: JobId) -> Result<bool> {
        self.change(id, |_| true, |job| job.state = JobState::Cancelled)
    }

    async fn overdue(&self, limit: usize) -> Result<Vec<Job>> {
        let now = SystemTime::now();
        self.all(limit, |job| job.ready_at <= now && job.expires_at <= now)
    }

    async fn expire(&self, id: JobId) -> Result<bool> {
        let now = SystemTime::now();
        self.change(
            id,
            |job| job.ready_at <= now && job.expires_at <= now,
            |job| job.state = JobState::Failed,
        )
    }

    async fn remove(&self) -> Result<u64> {
        let now = SystemTime::now();
        let mut jobs = self.jobs.lock().unwrap();
        let before = jobs.len();
        jobs.retain(|_, job| job.state == JobState::Pending || job.expires_at > now);
        Ok((before - jobs.len()) as u64)
    }
}

#[tokio::test]
async fn a_store_of_the_applications_own_keeps_the_jobs() {
    let shelf = Shelf::default();
    let settings = JobSettings::new().store(shelf.clone());
    let app = TestApp::new(World::default().app().jobs(settings)).await;
    let id = app.jobs().enqueue(BuildReport { month: 4 }).await.unwrap();
    let job = shelf.job(id);
    assert_eq!(
        (job.name.as_str(), job.payload.as_str()),
        ("BuildReport", r#"{"month":4}"#)
    );
    // A job expires four hours after it was queued.
    let lifetime = job.expires_at.duration_since(job.ready_at).unwrap();
    assert_eq!(lifetime, Duration::from_secs(4 * 60 * 60));

    app.run_jobs().await;
    let job = shelf.job(id);
    assert_eq!((job.state, job.attempts), (JobState::Succeeded, 1));
    assert_eq!(job.result.as_deref(), Some(r#"{"month":4,"rows":40}"#));
    let shown = format!("{job:?}");
    assert!(
        !shown.contains("month") && !shown.contains("rows"),
        "{shown}"
    );
}

#[tokio::test]
async fn a_payload_that_can_no_longer_be_read_fails_the_job_at_once() {
    capture_logs();
    let world = World::default();
    let shelf = Shelf {
        spoils: true,
        ..Shelf::default()
    };
    let settings = JobSettings::new().store(shelf.clone());
    let app = TestApp::new(world.app().jobs(settings)).await;
    let id = app.jobs().enqueue(BuildReport { month: 1 }).await.unwrap();
    within(app.run_jobs()).await;
    app.run_jobs().await;
    let job = shelf.job(id);
    assert_eq!((job.state, job.attempts), (JobState::Failed, 1));
    assert!(world.journal.lines().is_empty());
    let lines = logged(id);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("the payload is not a valid `BuildReport`"),
        "{lines:?}"
    );
    assert!(lines[0].contains("kept as failed"), "{lines:?}");
    assert!(!lines[0].contains("hunter3"), "{lines:?}");
}

#[tokio::test]
async fn a_queue_never_loads_more_due_jobs_than_it_has_free_slots() {
    let world = World::default();
    let shelf = Shelf {
        gate: world.gate.clone(),
        ..Shelf::default()
    };
    let settings = JobSettings::new().max_concurrency(3).store(shelf.clone());
    let running = serve(world.app().jobs(settings)).await;
    let jobs = jobs_of(&running);
    for number in 0..10 {
        jobs.enqueue(Slow { number }).await.unwrap();
    }
    for _ in 0..3 {
        world.gate.entered().await;
    }
    // Longer than the queue waits before it looks again.
    pause(1200).await;
    let looks = shelf.asked.lock().unwrap().len();
    pause(2000).await;
    let after = shelf.asked.lock().unwrap().len();
    assert!(after - looks <= 3, "a full queue spins: {}", after - looks);

    world.gate.open(10);
    until(|| world.journal.lines().len() == 10).await;
    let asked = shelf.asked.lock().unwrap().clone();
    assert!(
        asked.iter().all(|(limit, running)| limit + running <= 3),
        "{asked:?}"
    );
    running.shutdown().await;
}

#[tokio::test]
async fn a_store_that_cannot_claim_does_not_make_the_worker_spin() {
    let shelf = Shelf {
        refuses: true,
        ..Shelf::default()
    };
    let settings = JobSettings::new().store(shelf.clone());
    let running = serve(World::default().app().jobs(settings)).await;
    let jobs = jobs_of(&running);
    jobs.enqueue(SendWelcomeEmail { user_id: 1 }).await.unwrap();
    pause(1500).await;
    let claims = shelf.claims.load(Ordering::SeqCst);
    assert!((1..=2).contains(&claims), "{claims} claims in 1.5 s");
    running.shutdown().await;
}

// Started as `serve` starts an application, with its workers.
async fn serve(app: App) -> Running {
    let options = StartOptions {
        background: true,
        testing: false,
    };
    app.assemble().start(options).await.unwrap()
}

fn jobs_of(running: &Running) -> Jobs {
    running.services().get().unwrap()
}

async fn has_result(jobs: &Jobs, id: JobId) -> bool {
    jobs.result::<SendWelcomeEmail>(id).await.unwrap().is_some()
}

#[tokio::test]
async fn the_workers_of_a_served_application_run_what_is_queued() {
    capture_logs();
    let world = World::default();
    let (sender, receiver) = oneshot::channel();
    let app = world.app().service_with(|s| async move {
        let _ = sender.send(s.get::<Jobs>()?);
        Ok(())
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(app.serve_listener(listener, async {
        let _ = stopped.await;
    }));
    let jobs = within(receiver).await.unwrap();
    let id = jobs.enqueue(SendWelcomeEmail { user_id: 1 }).await.unwrap();
    until(|| world.journal.count("welcomed 1") == 1).await;
    let later = JobOptions::new().run_after(Duration::from_millis(300));
    jobs.enqueue_with(SendWelcomeEmail { user_id: 2 }, later)
        .await
        .unwrap();
    until(|| world.journal.count("welcomed 2") == 1).await;
    within(async {
        while !has_result(&jobs, id).await {
            pause(5).await;
        }
    })
    .await;
    stop.send(()).unwrap();
    within(server).await.unwrap().unwrap();
}

#[tokio::test]
async fn on_shutdown_no_job_is_taken_and_running_ones_get_the_grace_period() {
    let world = World::default();
    let settings = JobSettings::new().max_concurrency(1);
    let running = serve(world.app().jobs(settings)).await;
    let jobs = jobs_of(&running);
    let first = jobs.enqueue(Slow { number: 1 }).await.unwrap();
    world.gate.entered().await;
    let second = jobs.enqueue(Slow { number: 2 }).await.unwrap();
    let stopping = tokio::spawn(async move {
        running.shutdown().await;
        running
    });
    pause(100).await;
    assert!(!stopping.is_finished(), "it waits for the running job");
    world.gate.open(2);
    let running = within(stopping).await.unwrap();
    assert_eq!(world.journal.lines(), ["slow 1"]);
    let jobs = jobs_of(&running);
    assert!(jobs.result::<Slow>(first).await.unwrap().is_some());
    assert!(jobs.result::<Slow>(second).await.unwrap().is_none());
    assert_eq!(world.gate.dropped(), 0);
}

#[tokio::test]
async fn a_job_cut_off_by_a_shutdown_is_given_back_at_once() {
    capture_logs();
    let shelf = Shelf::default();
    let world = World::default();
    let settings = JobSettings::new().store(shelf.clone());
    let app = world.app().jobs(settings.clone());
    let first = serve(app.shutdown_grace(Duration::from_millis(100))).await;
    let id = jobs_of(&first).enqueue(Slow { number: 1 }).await.unwrap();
    world.gate.entered().await;
    within(first.shutdown()).await;
    assert_eq!(world.gate.dropped(), 1);
    let job = shelf.job(id);
    assert_eq!((job.state, job.owner), (JobState::Pending, None));
    assert!(job.ready_at <= SystemTime::now(), "not after the lease");
    assert!(logged(id)[0].contains("will run again"), "{:?}", logged(id));

    world.gate.open(1);
    let second = serve(world.app().jobs(settings)).await;
    until(|| world.journal.count("slow 1") == 1).await;
    second.shutdown().await;
}

#[tokio::test]
async fn without_a_database_the_start_says_that_jobs_are_lost_on_restart() {
    capture_logs();
    World::default().test().await;
    let lines = LINES.lock().unwrap();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("kept in memory, and will not survive a restart: jobs")),
        "{lines:?}"
    );
}

#[cfg(feature = "sqlite")]
mod databases;
#[cfg(feature = "sqlite")]
use databases::{Engine, FreshDatabase, on_every_database};
#[cfg(feature = "sqlite")]
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseTransaction, Statement, TransactionTrait,
};

// Who ran what.
#[cfg(feature = "sqlite")]
#[derive(Clone)]
pub struct Instance {
    name: &'static str,
    ran: Arc<Mutex<Vec<(u32, &'static str)>>>,
    // The instances that have started a job.
    started: watch::Sender<HashSet<&'static str>>,
}

#[cfg(feature = "sqlite")]
#[command(result = String)]
pub struct Count {
    pub number: u32,
}

#[cfg(feature = "sqlite")]
#[command_handler]
pub struct CountHandler {
    instance: Instance,
}

#[cfg(feature = "sqlite")]
impl CommandHandler for CountHandler {
    type Command = Count;

    async fn handle(&self, cmd: Count) -> Result<String> {
        let run = (cmd.number, self.instance.name);
        self.instance.ran.lock().unwrap().push(run);
        // No job ends before both instances hold one, or one instance could be through them all
        // before the other has had its first look.
        let started = &self.instance.started;
        started.send_modify(|names| {
            names.insert(self.instance.name);
        });
        let mut seen = started.subscribe();
        let both = seen.wait_for(|names| names.len() == 2).await;
        drop(both.expect("the instance keeps the sender"));
        Ok(format!("{} on {}", cmd.number, self.instance.name))
    }
}

#[cfg(feature = "sqlite")]
async fn every_job_runs_in_exactly_one_of_two_instances(url: String) {
    // Enough at once that statements get in each other's way.
    capture_logs();
    const JOBS: u32 = 300;
    let ran = Arc::default();
    let started = watch::Sender::default();
    let start = |name| {
        let instance = Instance {
            name,
            ran: Arc::clone(&ran),
            started: started.clone(),
        };
        let app = App::new()
            .without_discovery()
            .service(instance)
            .command_handler::<CountHandler>()
            .jobs(JobSettings::new().max_concurrency(16))
            .database(&url)
            .migrate_on_start();
        serve(app)
    };
    let (first, second) = (start("first").await, start("second").await);
    let jobs = [jobs_of(&first), jobs_of(&second)];
    // A pool gives up after 5 s, which on a busy machine is less than it takes to open its
    // connections all at once, on the test's one thread, or to get through 300 in a queue. So
    // they are opened first, each on its own, and only a few are queued at a time.
    for running in [&first, &second] {
        let db: Db = running.services().get().unwrap();
        let mut open = Vec::new();
        for _ in 0..10 {
            open.push(db.begin().await.unwrap());
        }
        for one in open {
            one.rollback().await.unwrap();
        }
    }
    let queued = (0..JOBS).map(|number| jobs[number as usize % 2].enqueue(Count { number }));
    let queued = futures_util::stream::StreamExt::buffered(futures_util::stream::iter(queued), 16);
    let ids: Vec<Result<JobId>> = futures_util::stream::StreamExt::collect(queued).await;
    let ids: Vec<JobId> = ids.into_iter().map(Result::unwrap).collect();

    let results = within(async {
        let mut results = Vec::new();
        for (number, id) in ids.iter().enumerate() {
            loop {
                // Either instance reads what the other stored.
                let jobs = &jobs[(number + 1) % 2];
                if let Some(result) = jobs.result::<Count>(*id).await.unwrap() {
                    results.push(result);
                    break;
                }
                pause(20).await;
            }
        }
        results
    })
    .await;
    // Shutting down waits for every job still running, a second run among them.
    first.shutdown().await;
    second.shutdown().await;

    let ran = ran.lock().unwrap().clone();
    let mut numbers: Vec<u32> = ran.iter().map(|(number, _)| *number).collect();
    numbers.sort_unstable();
    assert_eq!(numbers, (0..JOBS).collect::<Vec<_>>(), "each exactly once");
    assert_eq!(started.borrow().len(), 2, "both took part: {ran:?}");
    for (number, name) in ran {
        assert_eq!(results[number as usize], format!("{number} on {name}"));
    }
    let lines = LINES.lock().unwrap().clone();
    let locked: Vec<&String> = lines
        .iter()
        .filter(|line| line.contains("eadlock") || line.contains("database is locked"))
        .collect();
    assert!(
        locked.is_empty(),
        "{} of them: {:?}",
        locked.len(),
        locked.first()
    );
}
#[cfg(feature = "sqlite")]
on_every_database!(every_job_runs_in_exactly_one_of_two_instances);

// Jobs survive a restart, with payloads and results larger than MySQL's TEXT holds and
// numbers that a JSON column would not keep exactly.
#[cfg(feature = "sqlite")]
#[command(result = Echo)]
pub struct Large {
    pub text: String,
    pub whole: u64,
    pub part: f64,
}

#[cfg(feature = "sqlite")]
#[response]
#[derive(Debug, PartialEq)]
pub struct Echo {
    pub text: String,
    pub whole: u64,
    pub part: f64,
}

#[cfg(feature = "sqlite")]
#[command_handler]
pub struct LargeHandler;

#[cfg(feature = "sqlite")]
impl CommandHandler for LargeHandler {
    type Command = Large;

    async fn handle(&self, cmd: Large) -> Result<Echo> {
        Ok(Echo {
            text: cmd.text,
            whole: cmd.whole,
            part: cmd.part,
        })
    }
}

#[cfg(feature = "sqlite")]
async fn jobs_are_kept_in_the_database_as_they_were_queued(url: String) {
    let app = || {
        App::new()
            .without_discovery()
            .command_handler::<LargeHandler>()
            .database(&url)
    };
    let large = || Large {
        text: "é\u{0}\"\\ ".repeat(40_000),
        whole: u64::MAX,
        part: 0.1 + 0.2,
    };
    let first = TestApp::new(app()).await;
    let id = first.jobs().enqueue(large()).await.unwrap();
    let cancelled = first.jobs().enqueue(large()).await.unwrap();
    first.jobs().cancel(cancelled).await.unwrap();
    let expired = first
        .jobs()
        .enqueue_with(large(), lasting(50))
        .await
        .unwrap();
    drop(first);
    pause(100).await;

    let second = TestApp::new(app()).await;
    second.run_jobs().await;
    let echo = second.jobs().result::<Large>(id).await.unwrap().unwrap();
    let sent = large();
    assert_eq!(
        (echo.text, echo.whole, echo.part),
        (sent.text, sent.whole, sent.part)
    );
    for id in [cancelled, expired] {
        assert!(second.jobs().result::<Large>(id).await.unwrap().is_none());
    }
}
#[cfg(feature = "sqlite")]
on_every_database!(jobs_are_kept_in_the_database_as_they_were_queued);

#[cfg(feature = "sqlite")]
async fn a_start_that_changes_no_tables_asks_for_the_jobs_table(url: String) {
    let app = || World::default().app().database(&url);
    let options = StartOptions {
        background: false,
        testing: false,
    };
    let error = app().assemble().start(options).await.err().unwrap();
    let error = error.to_string();
    assert!(error.contains("`hworks_jobs`"), "{error}");
    assert!(error.contains("cargo hworks migrate"), "{error}");
    serve(app().migrate_on_start()).await.shutdown().await;
    serve(app()).await.shutdown().await;
    // Looked at again, the table is as its entity has it.
    capture_logs();
    serve(app().migrate_on_start()).await.shutdown().await;
    let lines = LINES.lock().unwrap().clone();
    let differs: Vec<&String> = lines
        .iter()
        .filter(|line| line.contains("HWorks' own tables: "))
        .collect();
    assert!(differs.is_empty(), "{differs:?}");

    // An application with nothing to queue needs no table, and nor does one with its own store.
    let without = App::new().without_discovery().database(&url);
    let own = app().jobs(JobSettings::new().store(Shelf::default()));
    serve(without).await.shutdown().await;
    serve(own).await.shutdown().await;
}
#[cfg(feature = "sqlite")]
on_every_database!(a_start_that_changes_no_tables_asks_for_the_jobs_table);

// The table is made once, and the queue is shared, by instances that start together.
#[cfg(feature = "sqlite")]
async fn four_instances_start_together_and_share_the_queue(url: String) {
    let world = World::default();
    let starting = (0..4).map(|_| {
        let app = world.app().database(&url).migrate_on_start();
        tokio::spawn(serve(app))
    });
    let running: Vec<Running> = within(futures_util::future::join_all(starting))
        .await
        .into_iter()
        .map(|started| started.expect("every instance starts"))
        .collect();
    // Each queues one in a transaction of its own, which needs the four to agree on the store.
    let mut ids = Vec::new();
    for (user_id, instance) in (0..).zip(&running) {
        let transaction = db_of(instance).begin().await.unwrap();
        let email = SendWelcomeEmail { user_id };
        let id = jobs_of(instance).enqueue_in(&transaction, email).await;
        ids.push(id.unwrap());
        transaction.commit().await.unwrap();
    }
    let jobs = jobs_of(&running[0]);
    for id in ids {
        within(async {
            while !has_result(&jobs, id).await {
                pause(20).await;
            }
        })
        .await;
    }
    for instance in running {
        instance.shutdown().await;
    }
    for user_id in 0..4 {
        assert_eq!(world.journal.count(&format!("welcomed {user_id}")), 1);
    }
}
#[cfg(feature = "sqlite")]
on_every_database!(four_instances_start_together_and_share_the_queue);

#[cfg(feature = "sqlite")]
fn db_of(running: &Running) -> Db {
    running.services().get().unwrap()
}

#[cfg(feature = "sqlite")]
async fn rows(db: &Db) -> i64 {
    let count = "SELECT COUNT(*) AS n FROM hworks_jobs";
    let count = Statement::from_string(db.get_database_backend(), count);
    let row = db.query_one_raw(count).await.unwrap().unwrap();
    row.try_get("", "n").unwrap()
}

#[cfg(feature = "sqlite")]
async fn queued_in(jobs: &Jobs, db: &Db, user_id: u32) -> (DatabaseTransaction, JobId) {
    let transaction = db.begin().await.unwrap();
    let email = SendWelcomeEmail { user_id };
    let id = jobs.enqueue_in(&transaction, email).await.unwrap();
    (transaction, id)
}

#[cfg(feature = "sqlite")]
async fn all_run(jobs: &Jobs, ids: &[JobId]) {
    within(async {
        for id in ids {
            while !has_result(jobs, *id).await {
                pause(20).await;
            }
        }
    })
    .await;
}

#[cfg(feature = "sqlite")]
async fn a_job_queued_in_a_transaction_exists_once_that_commits(url: String) {
    let world = World::default();
    let running = serve(world.app().database(&url).migrate_on_start()).await;
    let (db, jobs) = (db_of(&running), jobs_of(&running));

    // Rolled back, or dropped without a commit, there is no job.
    let (transaction, _) = queued_in(&jobs, &db, 1).await;
    transaction.rollback().await.unwrap();
    let (transaction, _) = queued_in(&jobs, &db, 2).await;
    drop(transaction);
    assert_eq!(rows(&db).await, 0);

    let (transaction, id) = queued_in(&jobs, &db, 3).await;
    // Nobody else sees it before the commit.
    assert_eq!(rows(&db).await, 0);
    let mut expected = vec!["welcomed 3".to_owned()];
    // Nor does it hold up others; SQLite has one writer at a time.
    if !url.starts_with("sqlite") {
        let email = SendWelcomeEmail { user_id: 4 };
        let other = within(jobs.enqueue(email)).await.unwrap();
        all_run(&jobs, &[other]).await;
        expected.insert(0, "welcomed 4".to_owned());
    }
    transaction.commit().await.unwrap();
    all_run(&jobs, &[id]).await;
    assert_eq!(world.journal.lines(), expected);

    // Many at once, while the workers claim what is there.
    let before = rows(&db).await;
    let many = (10..40).map(|user_id| {
        let (jobs, db) = (jobs.clone(), db.clone());
        tokio::spawn(async move {
            let (transaction, id) = queued_in(&jobs, &db, user_id).await;
            transaction.commit().await.unwrap();
            id
        })
    });
    let ids: Vec<JobId> = within(futures_util::future::join_all(many))
        .await
        .into_iter()
        .map(|id| id.unwrap())
        .collect();
    all_run(&jobs, &ids).await;
    assert_eq!(rows(&db).await, before + 30);
    running.shutdown().await;
}
#[cfg(feature = "sqlite")]
on_every_database!(a_job_queued_in_a_transaction_exists_once_that_commits);

#[cfg(feature = "sqlite")]
async fn in_a_test_app_a_job_queued_in_a_transaction_counts_once_that_commits(url: String) {
    let world = World::default();
    let app = TestApp::new(world.app().database(&url)).await;
    let (db, jobs) = (app.services().get::<Db>().unwrap(), app.jobs());
    let queued = async || {
        let queued = app.queued::<SendWelcomeEmail>().await;
        queued.iter().map(|c| c.user_id).collect::<Vec<_>>()
    };

    let (transaction, _) = queued_in(&jobs, &db, 1).await;
    transaction.rollback().await.unwrap();
    let (transaction, _) = queued_in(&jobs, &db, 2).await;
    assert_eq!(queued().await, [0; 0]);
    transaction.commit().await.unwrap();
    assert_eq!(queued().await, [2]);
    app.run_jobs().await;
    assert_eq!(world.journal.lines(), ["welcomed 2"]);
    assert_eq!(queued().await, [2]);
}
#[cfg(feature = "sqlite")]
on_every_database!(in_a_test_app_a_job_queued_in_a_transaction_counts_once_that_commits);

#[cfg(feature = "sqlite")]
async fn a_job_queued_in_a_transaction_keeps_to_its_options(url: String) {
    let world = World::default();
    let app = TestApp::new(world.app().database(&url)).await;
    let (db, jobs) = (app.services().get::<Db>().unwrap(), app.jobs());
    let email = |user_id| SendWelcomeEmail { user_id };
    let later = JobOptions::new().run_after(Duration::from_millis(1500));

    let transaction = db.begin().await.unwrap();
    let queued = jobs.enqueue_in_with(&transaction, email(1), later).await;
    queued.unwrap();
    transaction.rollback().await.unwrap();
    assert_eq!(rows(&db).await, 0);

    // Refused as `enqueue_with` refuses it, with nothing written.
    let transaction = db.begin().await.unwrap();
    let never = lasting(1000).run_after(Duration::from_secs(1));
    let refused = jobs.enqueue_in_with(&transaction, email(2), never).await;
    let cause = refused.unwrap_err().cause().unwrap().to_string();
    assert!(cause.contains("expire_after"), "{cause}");
    let queued = jobs.enqueue_in_with(&transaction, email(3), later).await;
    queued.unwrap();
    let queued = jobs
        .enqueue_in_with(&transaction, email(4), lasting(50))
        .await;
    queued.unwrap();
    transaction.commit().await.unwrap();
    assert_eq!(rows(&db).await, 2);

    // The fourth has expired by now, and the third is not due yet.
    pause(100).await;
    app.run_jobs().await;
    assert!(world.journal.lines().is_empty());
    pause(1600).await;
    app.run_jobs().await;
    assert_eq!(world.journal.lines(), ["welcomed 3"]);
}
#[cfg(feature = "sqlite")]
on_every_database!(a_job_queued_in_a_transaction_keeps_to_its_options);

// The pool of a database in memory has one connection, which the transaction holds.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn enqueue_in_asks_the_pool_for_no_second_connection() {
    let world = World::default();
    let app = TestApp::new(world.app().database("sqlite::memory:")).await;
    let db = app.services().get::<Db>().unwrap();
    let (transaction, _) = queued_in(&app.jobs(), &db, 1).await;
    transaction.commit().await.unwrap();
    app.run_jobs().await;
    assert_eq!(world.journal.lines(), ["welcomed 1"]);
}

// The kind of database `url` is of, to make a second one on the same server.
#[cfg(feature = "sqlite")]
fn engine_of(url: &str) -> Engine {
    let port = |url: &str| url::Url::parse(url).ok().and_then(|url| url.port());
    let mariadb = std::env::var("HWORKS_TEST_MARIADB_URL").ok();
    match url.split(':').next() {
        Some("sqlite") => Engine::Sqlite,
        Some("postgres") => Engine::Postgres,
        _ if mariadb.is_some_and(|other| port(&other) == port(url)) => Engine::MariaDb,
        _ => Engine::Mysql,
    }
}

#[cfg(feature = "sqlite")]
async fn enqueue_in_writes_nothing_to_another_database(url: String) {
    let world = World::default();
    let app = world
        .app()
        .command_handler::<RateHandler>()
        .command_handler::<RepeatHandler>();
    let running = serve(app.database(&url).migrate_on_start()).await;
    let (db, jobs) = (db_of(&running), jobs_of(&running));
    let other = FreshDatabase::create(engine_of(&url)).await;
    let elsewhere = Database::connect(other.url.as_str()).await.unwrap();

    // A table of the caller's, in the other database.
    let own = "CREATE TABLE theirs (n INT NOT NULL)";
    elsewhere.execute_unprepared(own).await.unwrap();

    // Without hworks' tables, and then with tables of its own, as another application's has.
    for tables in [false, true] {
        if tables {
            let theirs = World::default().app().database(&other.url);
            serve(theirs.migrate_on_start()).await.shutdown().await;
        }
        let transaction = elsewhere.begin().await.unwrap();
        let write = "INSERT INTO theirs VALUES (1)";
        transaction.execute_unprepared(write).await.unwrap();
        let email = SendWelcomeEmail { user_id: 1 };
        let error = jobs.enqueue_in(&transaction, email).await.unwrap_err();
        let cause = error.cause().unwrap().to_string();
        assert!(cause.contains("another database"), "{cause}");
        // The refusal leaves the transaction as it was: what the caller wrote in it, before and
        // after, is there once it commits, although the error was ignored. Only where there is no
        // table the statement fails, and PostgreSQL gives up the transaction with it.
        let given_up = !tables && url.starts_with("postgres");
        let later = transaction.execute_unprepared(write).await;
        assert_eq!(later.is_err(), given_up);
        transaction.commit().await.unwrap();
        let count = "SELECT COUNT(*) AS n FROM theirs";
        let count = Statement::from_string(elsewhere.get_database_backend(), count);
        let row = elsewhere.query_one_raw(count).await.unwrap().unwrap();
        let written: i64 = row.try_get("", "n").unwrap();
        let expected = match (tables, url.starts_with("postgres")) {
            (false, true) => 0,
            (false, false) | (true, true) => 2,
            (true, false) => 4,
        };
        assert_eq!(written, expected);
        if tables {
            assert_eq!(rows(&elsewhere).await, 0);
        }
    }
    assert_eq!(rows(&db).await, 0);
    elsewhere.close().await.unwrap();
    other.remove().await;

    // Another pool for the same database is the same database.
    let again = Database::connect(url.as_str()).await.unwrap();
    let (transaction, id) = queued_in(&jobs, &again, 2).await;
    transaction.commit().await.unwrap();
    all_run(&jobs, &[id]).await;

    // What `enqueue` refuses is refused here too, and writes nothing.
    let transaction = db.begin().await.unwrap();
    let rate = Rate { value: f64::NAN };
    let error = jobs.enqueue_in(&transaction, rate).await.unwrap_err();
    let cause = error.cause().unwrap().to_string();
    assert!(cause.contains("does not read back"), "{cause}");
    let large = Repeat {
        text: "x".repeat(2 * 1024 * 1024),
        times: 1,
    };
    let error = jobs.enqueue_in(&transaction, large).await.unwrap_err();
    assert_eq!(error.status(), 413);
    transaction.commit().await.unwrap();
    assert_eq!(rows(&db).await, 1);
    again.close().await.unwrap();
    running.shutdown().await;
}
#[cfg(feature = "sqlite")]
on_every_database!(enqueue_in_writes_nothing_to_another_database);

// Polls the future at most `polls` times and then drops it, as a time limit of the caller's may,
// wherever that leaves it.
#[cfg(feature = "sqlite")]
async fn abandoned<F: Future>(future: F, polls: u32) -> Option<F::Output> {
    let mut future = std::pin::pin!(future);
    let mut left = polls;
    std::future::poll_fn(move |context| {
        if left == 0 {
            return Poll::Ready(None);
        }
        left -= 1;
        match future.as_mut().poll(context) {
            Poll::Ready(output) => Poll::Ready(Some(output)),
            Poll::Pending if left == 0 => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

// Wherever the caller drops `enqueue_in`, its transaction is still open, with the job in it or
// not, or it has failed: a commit that succeeds keeps all that the caller wrote, and nothing
// written through it outlasts a rollback.
#[cfg(feature = "sqlite")]
async fn an_abandoned_enqueue_in_leaves_the_callers_transaction_whole(url: String) {
    let app = World::default().app().database(&url).migrate_on_start();
    let app = TestApp::new(app).await;
    let db: Db = app.services().get().unwrap();
    let jobs = app.jobs();
    let own = "CREATE TABLE theirs (n INT NOT NULL)";
    db.execute_unprepared(own).await.unwrap();
    let email = || SendWelcomeEmail { user_id: 1 };
    // The caller's pools. A drop can fall within the preparing of the insert too, on PostgreSQL
    // with a second pool that keeps no statement. sqlx cannot be left there on MySQL (see
    // `what_seaorm_does_by_itself`), so the one connection there has prepared it before.
    let pools = match engine_of(&url) {
        Engine::Sqlite => [db.clone(), db.clone()],
        Engine::Postgres => {
            let keeps_none = format!("{url}?statement-cache-capacity=0");
            [db.clone(), Database::connect(keeps_none).await.unwrap()]
        }
        _ => {
            let mut one = ConnectOptions::new(url.clone());
            one.max_connections(1);
            let one = Database::connect(one).await.unwrap();
            let transaction = one.begin().await.unwrap();
            jobs.enqueue_in(&transaction, email()).await.unwrap();
            transaction.rollback().await.unwrap();
            [one.clone(), one]
        }
    };
    let count = async |sql: String| -> i64 {
        let sql = Statement::from_string(db.get_database_backend(), sql);
        let row = db.query_one_raw(sql).await.unwrap().unwrap();
        row.try_get("", "n").unwrap()
    };
    let (mut cut_off, mut finished) = (0, 0);
    for round in 0..50 {
        let pool = &pools[usize::from(round % 4 >= 2)];
        let commits = round % 2 == 0;
        let (before, jobs_before) = (10 * round, rows(&db).await);
        let write = |number| format!("INSERT INTO theirs VALUES ({number})");
        let transaction = pool.begin().await.unwrap();
        transaction
            .execute_unprepared(&write(before))
            .await
            .unwrap();
        let polls = round / 4 % 6;
        let done = abandoned(jobs.enqueue_in(&transaction, email()), polls).await;
        match done {
            Some(_) => finished += 1,
            None => cut_off += 1,
        }
        let later = transaction.execute_unprepared(&write(before + 1)).await;
        let ended = match commits {
            true => transaction.commit().await,
            false => transaction.rollback().await,
        };
        let case = format!(
            "round {round}, dropped after {polls} polls: enqueue_in {}, the later write {:?}, the \
             end {ended:?}",
            if done.is_some() {
                "finished"
            } else {
                "cut off"
            },
            later.as_ref().map(|_| ()),
        );
        let written = format!(
            "SELECT COUNT(*) AS n FROM theirs WHERE n IN ({before}, {})",
            before + 1
        );
        let (written, queued) = (count(written).await, rows(&db).await - jobs_before);
        if commits && ended.is_ok() {
            assert_eq!(written, 2, "what the caller wrote is missing; {case}");
            assert!(later.is_ok(), "a failed transaction was committed; {case}");
            assert!((0..=1).contains(&queued), "{queued} jobs; {case}");
            if matches!(done, Some(Ok(_))) {
                assert_eq!(queued, 1, "the job is missing; {case}");
            }
        } else {
            assert_eq!(
                (written, queued),
                (0, 0),
                "it was written on its own; {case}"
            );
            assert!(
                !commits || later.is_err(),
                "a usable transaction did not commit; {case}"
            );
        }
    }
    // Both ways of it were seen.
    assert!(
        cut_off >= 8 && finished >= 8,
        "{cut_off} cut off, {finished} finished"
    );
}
#[cfg(feature = "sqlite")]
on_every_database!(an_abandoned_enqueue_in_leaves_the_callers_transaction_whole);

// Two things that SeaORM and sqlx do with nothing of hworks in it, and that no `enqueue_in` can
// undo.
#[cfg(feature = "sqlite")]
async fn what_seaorm_does_by_itself(url: String) {
    let engine = engine_of(&url);
    let url = match engine {
        Engine::Sqlite => url,
        _ => format!("{url}?statement-cache-capacity=0"),
    };
    let db = Database::connect(url).await.unwrap();
    let own = "CREATE TABLE theirs (n INT NOT NULL)";
    db.execute_unprepared(own).await.unwrap();

    // PostgreSQL gives up a transaction in which a statement failed, and sqlx says that
    // committing it succeeded.
    let transaction = db.begin().await.unwrap();
    let write = "INSERT INTO theirs VALUES (1)";
    transaction.execute_unprepared(write).await.unwrap();
    let nowhere = "INSERT INTO nowhere VALUES (1)";
    assert!(transaction.execute_unprepared(nowhere).await.is_err());
    transaction.commit().await.unwrap();
    let count = "SELECT COUNT(*) AS n FROM theirs";
    let count = Statement::from_string(db.get_database_backend(), count);
    let row = db.query_one_raw(count).await.unwrap().unwrap();
    let written: i64 = row.try_get("", "n").unwrap();
    let kept = match engine {
        Engine::Postgres => 0,
        _ => 1,
    };
    assert_eq!(written, kept);

    // sqlx takes the first reply to the preparing of a statement on MySQL for the only one, so
    // one abandoned there leaves the next statement to read the rest, and it never answers or
    // answers with an error.
    let transaction = db.begin().await.unwrap();
    let placeholder = match engine {
        Engine::Postgres => "SELECT CAST($1 AS BIGINT)",
        _ => "SELECT ?",
    };
    let values = [1i64.into()];
    let prepared = Statement::from_sql_and_values(db.get_database_backend(), placeholder, values);
    assert!(
        abandoned(transaction.execute_raw(prepared), 1)
            .await
            .is_none()
    );
    let next = transaction.execute_unprepared("SELECT 1");
    let next = tokio::time::timeout(Duration::from_secs(10), next).await;
    let answered = matches!(next, Ok(Ok(_)));
    assert_eq!(
        answered,
        matches!(engine, Engine::Sqlite | Engine::Postgres)
    );
}
#[cfg(feature = "sqlite")]
on_every_database!(what_seaorm_does_by_itself);

// With jobs in memory, or in a store of the application's own, there is no transaction to join.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn enqueue_in_says_that_it_needs_a_database() {
    let file = FreshDatabase::create(Engine::Sqlite).await;
    let own = Database::connect(file.url.as_str()).await.unwrap();
    let in_memory = World::default().app();
    let shelved = World::default()
        .app()
        .database(&file.url)
        .jobs(JobSettings::new().store(Shelf::default()));
    for app in [in_memory, shelved] {
        let app = TestApp::new(app).await;
        let transaction = own.begin().await.unwrap();
        let email = SendWelcomeEmail { user_id: 1 };
        let error = app.jobs().enqueue_in(&transaction, email).await;
        let cause = error.unwrap_err().cause().unwrap().to_string();
        assert!(cause.contains("kept in a database"), "{cause}");
        assert!(app.queued::<SendWelcomeEmail>().await.is_empty());
    }
    own.close().await.unwrap();
    file.remove().await;
}
