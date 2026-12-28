use std::cell::Cell;
use std::collections::HashSet;
use std::future::pending;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{Method, StatusCode};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::sync::Semaphore;
use tracing::subscriber::{DefaultGuard, NoSubscriber};

use super::memory::{Cap, MemoryStore};
use super::store::{DynJobStore, JobStore};
use super::worker::retry_delay;
use super::{Job, JobId, JobState, Jobs, NewJob};
use crate::app::{App, Running, StartOptions};
use crate::bus::seams::CommandSender;
use crate::bus::{Bus, CommandStream, JsonText};
use crate::log::captured;
use crate::prelude::*;
use crate::services::inject::{Dependency, Inject, Kind, Scope};
use crate::testing::TestApp;

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
#[path = "../../tests/databases/mod.rs"]
#[allow(clippy::duplicate_mod)] // the database tests load it too
mod databases;

#[test]
fn the_retry_delay_doubles_from_a_second_to_five_minutes() {
    let seconds: Vec<u64> = [1, 2, 3, 4, 9, 10, 11, u32::MAX]
        .map(|attempt| retry_delay(attempt).as_secs())
        .to_vec();
    assert_eq!(seconds, [1, 2, 4, 8, 256, 300, 300, 300]);
}

fn seconds(count: u64) -> Duration {
    Duration::from_secs(count)
}

#[tokio::test]
async fn waits_that_never_end_make_a_job_that_never_expires() {
    let settings = JobSettings::new().retry_waits_for::<Elsewhere>([Duration::MAX, seconds(1)]);
    let own = &settings.waits[0];
    assert_eq!(own.total(), Duration::MAX);
    let waits = [0, 1, 2, 3, u32::MAX].map(|attempt| own.after(attempt));
    let [never, second] = [Duration::MAX, seconds(1)];
    assert_eq!(waits, [never, never, second, second, second]);

    let app = App::new()
        .without_discovery()
        .jobs(settings)
        .service_with(|services| async move {
            services.get::<Bus>()?.set_sender::<Elsewhere>(Doubles)?;
            Ok(())
        });
    let app = TestApp::new(app).await;
    let id = app.jobs().enqueue(Elsewhere { number: 1 }).await.unwrap();
    app.run_jobs().await;
    let result = app.jobs().result::<Elsewhere>(id).await.unwrap();
    assert_eq!(result, Some(2));
}

const AT_ONCE: Duration = Duration::ZERO;
const HOUR: Duration = Duration::from_secs(3600);

fn new_job(name: &str, run_after: Duration, expire_after: Duration) -> NewJob {
    NewJob {
        id: JobId::random().unwrap(),
        name: name.to_owned(),
        payload: r#"{"n":1}"#.to_owned(),
        run_after,
        expire_after,
    }
}

// What every store does; the workers rely on it. The store keeps the time, so what the test waits
// for, it waits for by asking the store.
async fn keeps_the_contract(store: &dyn DynJobStore) {
    let add = async |name: &str, run_after, expire_after| {
        let job = new_job(name, run_after, expire_after);
        store.add(job.clone()).await.unwrap();
        job.id
    };
    let get = async |id| store.get(id).await.unwrap().unwrap();
    let due = async |name, limit| -> Vec<JobId> {
        let due = store.due(name, limit).await.unwrap();
        due.iter().map(|job| job.id).collect()
    };
    let claim = async |id, owner| store.claim(id, owner, HOUR).await.unwrap();

    let a = add("X", AT_ONCE, HOUR).await;
    let b = add("X", Duration::from_millis(50), HOUR).await;
    let later = add("X", HOUR, HOUR * 2).await;
    let c = add("Y", AT_ONCE, HOUR).await;
    let kept = get(a).await;
    assert_eq!(
        (kept.name.as_str(), kept.payload.as_str(), kept.state),
        ("X", r#"{"n":1}"#, JobState::Pending)
    );
    // Both from one look at the clock.
    assert_eq!(kept.expires_at.duration_since(kept.ready_at).unwrap(), HOUR);
    assert_eq!((kept.attempts, kept.owner, kept.result), (0, None, None));
    assert!(store.get(JobId::random().unwrap()).await.unwrap().is_none());

    until(async || due("X", 10).await == [a, b]).await;
    assert_eq!(due("X", 1).await, [a]);
    assert_eq!(due("Y", 10).await, [c]);
    assert!(!claim(later, "one").await, "not ready yet");

    // One claim wins, and lasts as long as it says.
    assert!(claim(a, "one").await);
    assert!(!claim(a, "two").await);
    assert_eq!(due("X", 10).await, [b]);
    let take_over = async |id, from, to| store.take_over(id, from, to, HOUR).await.unwrap();
    assert!(!take_over(a, "one", "two").await, "its claim is running");
    let short = Duration::from_millis(50);
    assert!(store.renew(a, "one", short).await.unwrap());
    // Ended, it is due again, and still owned: it can be taken over, but not claimed.
    until(async || due("X", 10).await.contains(&a)).await;
    assert_eq!(get(a).await.owner.as_deref(), Some("one"));
    assert!(!claim(a, "two").await);
    assert!(!take_over(a, "three", "two").await);
    assert!(take_over(a, "one", "two").await);
    assert!(!take_over(a, "one", "two").await);
    let taken = get(a).await;
    assert_eq!((taken.attempts, taken.owner.as_deref()), (1, Some("two")));
    assert_eq!(due("X", 10).await, [b]);

    // The instance that lost it changes nothing.
    assert!(!store.renew(a, "one", HOUR * 9).await.unwrap());
    assert!(!store.finish(a, "one", "1".into()).await.unwrap());
    assert!(!store.release(a, "one", AT_ONCE).await.unwrap());
    assert!(!store.fail(a, "one", None).await.unwrap());
    assert!(!store.fail_expiring(a, "one", HOUR * 9).await.unwrap());
    let unchanged = get(a).await;
    assert_eq!(unchanged.state, JobState::Pending);
    assert_eq!(unchanged.ready_at, taken.ready_at);

    // Given up, it is claimed again and that is another attempt.
    assert!(store.release(a, "two", AT_ONCE).await.unwrap());
    assert_eq!(get(a).await.owner, None);
    until(async || due("X", 10).await.contains(&a)).await;
    assert!(claim(a, "two").await);
    assert_eq!(get(a).await.attempts, 2);

    assert!(store.finish(a, "two", r#""done""#.into()).await.unwrap());
    let done = get(a).await;
    assert_eq!(done.state, JobState::Succeeded);
    assert_eq!(done.result.as_deref(), Some(r#""done""#));
    assert_eq!(done.owner, None);
    assert!(!store.finish(a, "two", "2".into()).await.unwrap());
    assert!(!store.renew(a, "two", HOUR).await.unwrap());
    assert!(!store.cancel(a).await.unwrap());
    assert!(!claim(a, "three").await);
    assert!(!take_over(a, "two", "three").await);

    assert!(claim(b, "one").await);
    assert!(store.release(b, "one", HOUR).await.unwrap());
    assert!(due("X", 10).await.is_empty());
    assert!(!claim(b, "one").await);
    assert!(!store.renew(b, "one", HOUR).await.unwrap());

    assert!(claim(c, "one").await);
    let why = Some(r#""why""#.to_owned());
    assert!(store.fail(c, "one", why.clone()).await.unwrap());
    let failed = get(c).await;
    assert_eq!((failed.state, failed.result), (JobState::Failed, why));
    assert!(due("Y", 10).await.is_empty());

    // Failed only if it expires soon enough.
    let expiring = add("F", AT_ONCE, HOUR).await;
    assert!(claim(expiring, "one").await);
    let within = async |within| store.fail_expiring(expiring, "one", within).await.unwrap();
    assert!(!within(seconds(60)).await);
    assert_eq!(get(expiring).await.state, JobState::Pending);
    assert!(within(HOUR * 2).await);
    assert_eq!(get(expiring).await.state, JobState::Failed);

    let cancelled = add("Z", AT_ONCE, HOUR).await;
    assert!(claim(cancelled, "one").await);
    assert!(store.cancel(cancelled).await.unwrap());
    assert!(!store.cancel(cancelled).await.unwrap());
    assert!(!store.renew(cancelled, "one", HOUR).await.unwrap());
    assert!(!store.finish(cancelled, "one", "1".into()).await.unwrap());
    assert_eq!(get(cancelled).await.state, JobState::Cancelled);

    // Expiry: not run any more, and marked once nothing holds it.
    let stale = add("E", AT_ONCE, seconds(3)).await;
    let held = add("E", AT_ONCE, seconds(3)).await;
    assert!(claim(held, "one").await);
    assert!(!store.expire(later).await.unwrap());
    let overdue = async || -> Vec<JobId> {
        let overdue = store.overdue(10).await.unwrap();
        overdue.iter().map(|job| job.id).collect()
    };
    until(async || overdue().await == [stale]).await;
    assert!(due("E", 10).await.is_empty());
    assert!(!claim(stale, "one").await);
    assert!(!store.expire(held).await.unwrap());
    assert!(store.expire(stale).await.unwrap());
    assert!(!store.expire(stale).await.unwrap());
    assert_eq!(get(stale).await.state, JobState::Failed);

    // Only finished jobs past their expiry go.
    let gone = add("R", AT_ONCE, Duration::from_millis(1)).await;
    assert!(store.cancel(gone).await.unwrap());
    let mut removed = 0;
    until(async || {
        removed += store.remove().await.unwrap();
        removed >= 2
    })
    .await;
    assert_eq!(removed, 2, "the stale one and the cancelled one");
    for id in [stale, gone] {
        assert!(store.get(id).await.unwrap().is_none());
    }
    for id in [a, c, cancelled, expiring] {
        assert!(store.get(id).await.unwrap().is_some());
    }
    for id in [b, held, later] {
        assert_eq!(get(id).await.state, JobState::Pending);
    }

    // Names and owners are compared exactly: these are three queues.
    let exact = add("Case", AT_ONCE, HOUR).await;
    let lower = add("case", AT_ONCE, HOUR).await;
    let spaced = add("Case ", AT_ONCE, HOUR).await;
    until(async || due("Case", 10).await == [exact]).await;
    until(async || due("case", 10).await == [lower]).await;
    until(async || due("Case ", 10).await == [spaced]).await;
    assert!(due("CASE", 10).await.is_empty());
    assert!(claim(exact, "owner").await);
    for other in ["OWNER", "Owner", "owner "] {
        assert!(!store.renew(exact, other, HOUR).await.unwrap(), "{other:?}");
    }
    assert!(store.renew(exact, "owner", HOUR).await.unwrap());
}

#[tokio::test]
async fn the_store_in_memory_keeps_the_contract() {
    keeps_the_contract(&MemoryStore::default()).await;
}

#[tokio::test]
async fn the_store_in_memory_holds_a_bounded_number_of_jobs_and_bytes() {
    let store = MemoryStore::new(Cap {
        jobs: 2,
        bytes: 100,
    });
    let store: &dyn DynJobStore = &store;
    let add = async |payload: usize, expires| {
        let mut job = new_job("X", AT_ONCE, seconds(expires));
        job.payload = "1".repeat(payload);
        store.add(job.clone()).await.map(|()| job.id)
    };
    let full = |error: ApiError| assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE);
    let finish = async |id, result: usize| {
        assert!(store.claim(id, "o", seconds(1)).await.unwrap());
        assert!(store.finish(id, "o", "1".repeat(result)).await.unwrap());
    };
    let kept = async |id| store.get(id).await.unwrap().is_some();

    full(add(101, 10).await.unwrap_err());
    let first = add(60, 10).await.unwrap();
    full(add(60, 10).await.unwrap_err());
    let second = add(10, 20).await.unwrap();
    full(add(10, 30).await.unwrap_err());

    // A finished job makes room for new ones.
    finish(first, 10).await;
    let third = add(10, 30).await.unwrap();
    // Of the finished ones too, only so many are kept: the next to expire goes first.
    finish(second, 1).await;
    finish(third, 1).await;
    assert!(!kept(first).await);
    assert!(kept(second).await && kept(third).await);
    // By bytes too, and here two have to go for the one.
    let large = add(10, 40).await.unwrap();
    finish(large, 85).await;
    assert!(!kept(second).await && !kept(third).await && kept(large).await);
}

// Built by hand, because `#[endpoint]` would register them for the whole test program.
pub struct QueueOne(Jobs);
pub struct TellOthers(Bus);

#[command]
pub struct Queued;

#[event]
pub struct Told;

#[command_handler]
pub struct QueuedHandler;

impl CommandHandler for QueuedHandler {
    type Command = Queued;

    async fn handle(&self, _: Queued) -> Result<()> {
        Ok(())
    }
}

// In a task of its own, as every handler of an event.
#[event_handler]
pub struct QueueWhenTold {
    jobs: Jobs,
}

impl EventHandler for QueueWhenTold {
    type Event = Told;

    async fn handle(&self, _: &Told) -> Result<()> {
        self.jobs.enqueue(Queued).await.map(drop)
    }
}

impl Inject for QueueOne {
    const KIND: Kind = Kind::Endpoint;

    fn dependencies() -> Vec<Dependency> {
        vec![Dependency::registered::<Jobs>("jobs")]
    }

    fn inject(scope: &Scope) -> Result<Self> {
        scope.required().map(Self)
    }
}

impl Endpoint for QueueOne {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/queue").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        self.0.enqueue(Queued).await?;
        Ok(NoContent)
    }
}

impl Inject for TellOthers {
    const KIND: Kind = Kind::Endpoint;

    fn dependencies() -> Vec<Dependency> {
        vec![Dependency::registered::<Bus>("bus")]
    }

    fn inject(scope: &Scope) -> Result<Self> {
        scope.required().map(Self)
    }
}

impl Endpoint for TellOthers {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/tell").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        self.0.publish(Told).await?;
        Ok(NoContent)
    }
}

#[tokio::test]
async fn the_requests_of_one_caller_leave_room_in_the_queue_for_another() {
    captured::start();
    let store = MemoryStore::new(Cap {
        jobs: 100,
        bytes: 10_000,
    });
    let app = App::new()
        .without_discovery()
        .jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"))
        .jobs(JobSettings::new().store(store))
        .command_handler::<QueuedHandler>()
        .event_handler::<QueueWhenTold>()
        .endpoint::<QueueOne>()
        .endpoint::<TellOthers>();
    let app = TestApp::new(app).await;
    // How many jobs a caller can queue before one is refused.
    let queued = async |caller: &TestApp, path: &str| {
        for count in 0.. {
            let sent = caller.request(Method::POST, path).send().await;
            match sent.status().as_u16() {
                204 => {}
                503 | 500 => return count,
                status => panic!("{status}"),
            }
        }
        0
    };
    let ann = app.as_user(Principal::new("ann"));
    assert_eq!(queued(&ann, "/queue").await, 50);
    assert_eq!(queued(&ann, "/tell").await, 0);
    let bob = app.as_user(Principal::new("bob"));
    assert_eq!(queued(&bob, "/tell").await, 25);
    assert_eq!(queued(&bob, "/queue").await, 0);
    // By address, where nobody is signed in.
    let from = |last| app.from_address([192, 0, 2, last].into());
    assert_eq!(queued(&from(1), "/queue").await, 13);
    assert_eq!(queued(&from(1), "/queue").await, 0);
    assert_eq!(queued(&from(2), "/queue").await, 6);
    let lines = captured::lines().into_iter();
    let full = lines.filter(|(_, line)| line.contains("the job queue in memory"));
    assert_eq!(full.count(), 1, "{:?}", captured::lines());

    // The application itself may take all that is left.
    let jobs = app.jobs();
    for _ in 0..6 {
        jobs.enqueue(Queued).await.unwrap();
    }
    assert_eq!(jobs.enqueue(Queued).await.unwrap_err().status(), 503);

    // What has run no longer counts.
    app.run_jobs().await;
    assert_eq!(queued(&ann, "/queue").await, 50);
}

#[command(result = u64)]
pub struct Elsewhere {
    pub number: u64,
}

// Stands in for another service.
struct Doubles;

impl CommandSender for Doubles {
    fn send(&self, _: &'static str, payload: JsonText) -> BoxFuture<'static, Result<JsonText>> {
        Box::pin(async move {
            Ok(serde_json::json!(payload.value()["number"].as_u64().unwrap_or(0) * 2).into())
        })
    }

    fn stream(
        &self,
        name: &'static str,
        _: JsonText,
    ) -> BoxFuture<'static, Result<CommandStream<JsonText>>> {
        Box::pin(async move { Err(ApiError::internal(format!("`{name}` has no stream"))) })
    }
}

#[tokio::test]
async fn a_job_for_a_command_handled_elsewhere_goes_to_its_sender() {
    let app = App::new()
        .without_discovery()
        .jobs(JobSettings::new().limits_for::<Elsewhere>(1, seconds(5)))
        // As the remote feature will: before the check that something handles the command.
        .service_with(|services| async move {
            services.get::<Bus>()?.set_sender::<Elsewhere>(Doubles)?;
            Ok(())
        });
    let app = TestApp::new(app).await;
    let jobs = app.jobs();
    let id = jobs.enqueue(Elsewhere { number: 21 }).await.unwrap();
    app.run_jobs().await;
    assert_eq!(jobs.result::<Elsewhere>(id).await.unwrap(), Some(42));
}

fn started(background: bool) -> StartOptions {
    StartOptions {
        background,
        testing: false,
    }
}

async fn serve(app: App) -> Running {
    app.assemble().start(started(true)).await.unwrap()
}

fn jobs_of(running: &Running) -> Jobs {
    running.services().get().unwrap()
}

async fn until(mut done: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(seconds(20), async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("it did not happen in time");
}

// Which instance a job reached, and how often its handler was dropped unfinished.
#[derive(Clone, Default)]
pub struct Runs {
    started: Arc<Mutex<Vec<&'static str>>>,
    finished: Arc<Mutex<Vec<&'static str>>>,
    dropped: Arc<AtomicUsize>,
}

impl Runs {
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    fn started(&self) -> Vec<&'static str> {
        self.started.lock().unwrap().clone()
    }

    fn finished(&self) -> Vec<&'static str> {
        self.finished.lock().unwrap().clone()
    }
}

#[derive(Clone)]
pub struct Instance(&'static str);

#[command]
pub struct Lengthy {
    pub millis: u64,
}

#[command_handler]
pub struct LengthyHandler {
    runs: Runs,
    instance: Instance,
}

impl CommandHandler for LengthyHandler {
    type Command = Lengthy;

    async fn handle(&self, command: Lengthy) -> Result<()> {
        struct Dropped(Arc<AtomicUsize>, bool);
        impl Drop for Dropped {
            fn drop(&mut self) {
                if !self.1 {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        let mut dropped = Dropped(self.runs.dropped.clone(), false);
        self.runs.started.lock().unwrap().push(self.instance.0);
        // The instance named "doomed" never gets done.
        if self.instance.0 == "doomed" {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(Duration::from_millis(command.millis)).await;
        self.runs.finished.lock().unwrap().push(self.instance.0);
        dropped.1 = true;
        Ok(())
    }
}

fn instance(name: &'static str, runs: &Runs, settings: JobSettings) -> App {
    App::new()
        .without_discovery()
        .service(Instance(name))
        .service(runs.clone())
        .command_handler::<LengthyHandler>()
        .jobs(settings)
}

fn quick(poll: u64, lease: u64) -> JobSettings {
    JobSettings::new().timing(
        Duration::from_millis(poll),
        Duration::from_millis(lease),
        seconds(3600),
    )
}

#[tokio::test]
async fn a_job_queued_here_and_a_freed_slot_wake_the_worker_at_once() {
    let runs = Runs::default();
    let settings = quick(60_000, 30_000).max_concurrency(1);
    let running = serve(instance("only", &runs, settings)).await;
    // So that the worker is waiting.
    tokio::time::sleep(Duration::from_millis(100)).await;
    for _ in 0..3 {
        let jobs = jobs_of(&running);
        jobs.enqueue(Lengthy { millis: 20 }).await.unwrap();
    }
    until(async || runs.finished().len() == 3).await;
    running.shutdown().await;
}

#[tokio::test]
async fn a_worker_finds_what_nothing_announced_at_its_next_look() {
    let runs = Runs::default();
    let running = serve(instance("only", &runs, quick(50, 30_000))).await;
    let later = JobOptions::new().run_after(Duration::from_millis(300));
    let before = Instant::now();
    jobs_of(&running)
        .enqueue_with(Lengthy { millis: 1 }, later)
        .await
        .unwrap();
    until(async || runs.finished().len() == 1).await;
    assert!(before.elapsed() >= Duration::from_millis(299));
    running.shutdown().await;
}

#[tokio::test]
async fn finished_jobs_are_removed_after_they_expire_and_not_before() {
    let runs = Runs::default();
    let settings = JobSettings::new().timing(
        Duration::from_millis(10),
        seconds(30),
        Duration::from_millis(100),
    );
    let running = serve(instance("only", &runs, settings)).await;
    let jobs = jobs_of(&running);
    let options = JobOptions::new().expire_after(seconds(1));
    let before = Instant::now();
    let id = jobs
        .enqueue_with(Lengthy { millis: 1 }, options)
        .await
        .unwrap();
    until(async || jobs.result::<Lengthy>(id).await.unwrap().is_some()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(jobs.result::<Lengthy>(id).await.unwrap().is_some());
    until(async || jobs.core.store.get(id).await.unwrap().is_none()).await;
    assert!(before.elapsed() >= Duration::from_millis(999));
    running.shutdown().await;
}

// It runs when the workers start, and then once an hour.
#[tokio::test]
async fn with_no_setting_the_clean_up_runs_after_an_hour_and_not_before() {
    // The workers, the clean-up among them, start where there is a command to run.
    let app = || worker("only", &Trace::default(), JobSettings::new());
    cleans_up_hourly(app()).await;
    #[cfg(feature = "sqlite")]
    databases::run(databases::Engine::Sqlite, |url| async move {
        cleans_up_hourly(app().database(url).migrate_on_start()).await;
    })
    .await;
}

async fn cleans_up_hourly(app: App) {
    let running = serve(app).await;
    let store = jobs_of(&running).core.store.clone();
    // The clock the hour is counted by is moved on by hand, while the clean-up waits; its
    // statements run in real time.
    let pass = async |time| {
        tokio::time::sleep(Duration::from_millis(100)).await;
        tokio::time::pause();
        tokio::time::advance(time).await;
        tokio::time::resume();
    };
    // Every run of the clean-up marks the pending jobs that have expired.
    let expired = async || {
        let job = new_job("X", AT_ONCE, AT_ONCE);
        let id = job.id;
        store.add(job).await.unwrap();
        id
    };
    let marked = async |id| {
        let job = store.get(id).await.unwrap();
        job.is_none_or(|job| job.state == JobState::Failed)
    };

    // The first run has removed what it found by the time it marks this.
    let first = expired().await;
    until(async || marked(first).await).await;
    let job = new_job("X", AT_ONCE, Duration::from_millis(1));
    let finished = job.id;
    store.add(job).await.unwrap();
    assert!(store.cancel(finished).await.unwrap());

    pass(seconds(59 * 60)).await;
    let later = expired().await;
    pass(seconds(6)).await;
    until(async || marked(later).await).await;
    assert!(store.get(finished).await.unwrap().is_some(), "too soon");

    pass(seconds(60)).await;
    until(async || store.get(finished).await.unwrap().is_none()).await;
    running.shutdown().await;
}

// What a call of a `Faulty` store meets.
#[derive(Clone)]
enum Meets {
    Answer,
    Error,
    // As an error of a database whose pool gave no connection.
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    NoConnection,
    // No answer, ever.
    Silence,
    Panic,
    // The answer waits until the test lets it through.
    Held(Arc<Hold>),
    // Done at once, and answered this much later.
    Delayed(Duration),
}

struct Hold {
    reached: Semaphore,
    pass: Semaphore,
}

impl Default for Hold {
    fn default() -> Self {
        Self {
            reached: Semaphore::new(0),
            pass: Semaphore::new(0),
        }
    }
}

type Rule = dyn Fn(&str, usize) -> Meets + Send + Sync;

// A store that does what another does, except where the test says otherwise.
#[derive(Clone)]
struct Faulty {
    inner: Arc<dyn DynJobStore>,
    // Asked with the method and how often it was called before.
    rule: Arc<Rule>,
    calls: Arc<Mutex<Vec<(&'static str, tokio::time::Instant)>>>,
    // How long each claim was asked to last.
    lasts: Arc<Mutex<Vec<Duration>>>,
}

impl Faulty {
    fn new(
        inner: Arc<dyn DynJobStore>,
        rule: impl Fn(&str, usize) -> Meets + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner,
            rule: Arc::new(rule),
            calls: Arc::default(),
            lasts: Arc::default(),
        }
    }

    fn in_memory(rule: impl Fn(&str, usize) -> Meets + Send + Sync + 'static) -> Self {
        Self::new(Arc::new(MemoryStore::default()), rule)
    }

    // When each call of the method was made.
    fn called(&self, method: &str) -> Vec<tokio::time::Instant> {
        let calls = self.calls.lock().unwrap();
        let of_method = calls.iter().filter(|(name, _)| *name == method);
        of_method.map(|(_, at)| *at).collect()
    }

    async fn meet<T>(
        &self,
        method: &'static str,
        call: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let before = self.called(method).len();
        let now = tokio::time::Instant::now();
        self.calls.lock().unwrap().push((method, now));
        let meets = (self.rule)(method, before);
        match meets {
            Meets::Error => return Err(ApiError::internal("the store is away")),
            #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
            Meets::NoConnection => {
                let timeout = sea_orm::ConnAcquireErr::Timeout;
                return Err(sea_orm::DbErr::ConnectionAcquire(timeout).into());
            }
            Meets::Silence => pending().await,
            Meets::Panic => panic!("the store broke"),
            Meets::Answer | Meets::Held(_) | Meets::Delayed(_) => {}
        }
        let answer = call.await;
        match meets {
            Meets::Held(hold) => {
                hold.reached.add_permits(1);
                hold.pass.acquire().await.unwrap().forget();
            }
            Meets::Delayed(time) => tokio::time::sleep(time).await,
            _ => {}
        }
        answer
    }
}

impl JobStore for Faulty {
    async fn add(&self, job: NewJob) -> Result<()> {
        self.meet("add", self.inner.add(job)).await
    }

    async fn get(&self, id: JobId) -> Result<Option<Job>> {
        self.meet("get", self.inner.get(id)).await
    }

    async fn due(&self, name: &str, limit: usize) -> Result<Vec<Job>> {
        self.meet("due", self.inner.due(name, limit)).await
    }

    async fn claim(&self, id: JobId, owner: &str, lease: Duration) -> Result<bool> {
        self.lasts.lock().unwrap().push(lease);
        self.meet("claim", self.inner.claim(id, owner, lease)).await
    }

    async fn renew(&self, id: JobId, owner: &str, lease: Duration) -> Result<bool> {
        self.meet("renew", self.inner.renew(id, owner, lease)).await
    }

    async fn take_over(&self, id: JobId, from: &str, to: &str, lease: Duration) -> Result<bool> {
        self.meet("take_over", self.inner.take_over(id, from, to, lease))
            .await
    }

    async fn finish(&self, id: JobId, owner: &str, result: String) -> Result<bool> {
        self.meet("finish", self.inner.finish(id, owner, result))
            .await
    }

    async fn release(&self, id: JobId, owner: &str, delay: Duration) -> Result<bool> {
        self.meet("release", self.inner.release(id, owner, delay))
            .await
    }

    async fn fail(&self, id: JobId, owner: &str, why: Option<String>) -> Result<bool> {
        self.meet("fail", self.inner.fail(id, owner, why)).await
    }

    async fn fail_expiring(&self, id: JobId, owner: &str, within: Duration) -> Result<bool> {
        self.meet("fail_expiring", self.inner.fail_expiring(id, owner, within))
            .await
    }

    async fn cancel(&self, id: JobId) -> Result<bool> {
        self.meet("cancel", self.inner.cancel(id)).await
    }

    async fn overdue(&self, limit: usize) -> Result<Vec<Job>> {
        self.meet("overdue", self.inner.overdue(limit)).await
    }

    async fn expire(&self, id: JobId) -> Result<bool> {
        self.meet("expire", self.inner.expire(id)).await
    }

    async fn remove(&self) -> Result<u64> {
        self.meet("remove", self.inner.remove()).await
    }
}

// The instance, whether its handler started or ended, and the job's number.
type Event = (&'static str, &'static str, u32);

// What the handlers did, in order: "first starts 1", "first ends 1".
#[derive(Clone, Default)]
pub struct Trace {
    events: Arc<Mutex<Vec<Event>>>,
}

pub struct Inside(Trace, &'static str, u32);

impl Trace {
    fn enter(&self, instance: &'static str, number: u32) -> Inside {
        let event = (instance, "starts", number);
        self.events.lock().unwrap().push(event);
        Inside(self.clone(), instance, number)
    }

    fn events(&self) -> Vec<String> {
        let events = self.events.lock().unwrap();
        events
            .iter()
            .map(|(instance, what, number)| format!("{instance} {what} {number}"))
            .collect()
    }

    fn position(&self, event: &str) -> Option<usize> {
        self.events().iter().position(|e| e == event)
    }

    fn has(&self, event: &str) -> bool {
        self.position(event).is_some()
    }

    // Both happened, `first` earlier.
    fn before(&self, first: &str, then: &str) -> bool {
        let (first, then) = (self.position(first), self.position(then));
        matches!((first, then), (Some(first), Some(then)) if first < then)
    }

    // How often a job started while it was already running somewhere.
    fn overlaps(&self) -> usize {
        let mut running = Vec::new();
        let mut overlaps = 0;
        for (_, what, number) in self.events.lock().unwrap().iter() {
            if *what == "starts" {
                overlaps += usize::from(running.contains(number));
                running.push(*number);
            } else if let Some(at) = running.iter().position(|n| n == number) {
                running.swap_remove(at);
            }
        }
        overlaps
    }
}

impl Drop for Inside {
    fn drop(&mut self) {
        let event = (self.1, "ends", self.2);
        self.0.events.lock().unwrap().push(event);
    }
}

#[command]
pub struct Work {
    pub number: u32,
    pub millis: u64,
    // The first run holds its thread, as code that never awaits does.
    pub blocks: bool,
}

#[derive(Clone, Default)]
pub struct Seen(Arc<Mutex<HashSet<u32>>>);

impl Seen {
    fn first(&self, number: u32) -> bool {
        self.0.lock().unwrap().insert(number)
    }
}

#[command_handler]
pub struct WorkHandler {
    trace: Trace,
    instance: Instance,
    seen: Seen,
}

impl CommandHandler for WorkHandler {
    type Command = Work;

    async fn handle(&self, work: Work) -> Result<()> {
        let _inside = self.trace.enter(self.instance.0, work.number);
        let time = Duration::from_millis(work.millis);
        if work.blocks && self.seen.first(work.number) {
            std::thread::sleep(time);
        } else {
            tokio::time::sleep(time).await;
        }
        Ok(())
    }
}

fn work(number: u32, millis: u64) -> Work {
    Work {
        number,
        millis,
        blocks: false,
    }
}

fn blocking(number: u32, millis: u64) -> Work {
    Work {
        blocks: true,
        ..work(number, millis)
    }
}

fn worker(name: &'static str, trace: &Trace, settings: JobSettings) -> App {
    App::new()
        .without_discovery()
        .service(Instance(name))
        .service(trace.clone())
        .service(Seen::default())
        .command_handler::<WorkHandler>()
        .jobs(settings)
        // What a test leaves hanging is not waited for.
        .shutdown_grace(Duration::from_millis(200))
}

// What is logged on this thread, which in a `#[tokio::test]` is every task's.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl Lines {
    fn capture() -> (Self, DefaultGuard) {
        let lines = Self::default();
        let guard = lines.listen();
        (lines, guard)
    }

    // Takes what is logged on this thread from here on.
    fn listen(&self) -> DefaultGuard {
        // With only one subscriber anywhere, tracing lets a thread that has none mark a log
        // line unwanted for all.
        static SECOND: OnceLock<tracing::Dispatch> = OnceLock::new();
        SECOND.get_or_init(|| tracing::Dispatch::new(NoSubscriber::default()));
        let writer = self.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::set_default(subscriber)
    }

    // Runs `test` on a runtime of several threads, and hears all of them.
    fn heard_by_all(test: impl AsyncFnOnce(Self)) {
        let lines = Self::default();
        let heard = lines.clone();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .on_thread_start(move || std::mem::forget(heard.listen()))
            .build()
            .unwrap();
        let _guard = lines.listen();
        runtime.block_on(test(lines.clone()));
    }

    fn with(&self, part: &str) -> Vec<String> {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        let lines = text.lines().filter(|line| line.contains(part));
        lines.map(str::to_owned).collect()
    }
}

impl std::io::Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// The instance whose store goes away stops the job before the claim ends, so the instance that
// takes it over never runs it beside it.
#[tokio::test]
async fn an_instance_that_loses_its_store_stops_its_job_before_another_runs_it() {
    for lost in [Meets::Error, Meets::Silence] {
        let (lines, _guard) = Lines::capture();
        let shared: Arc<dyn DynJobStore> = Arc::new(MemoryStore::default());
        let down = Arc::new(AtomicBool::new(false));
        let cut = {
            let down = down.clone();
            Faulty::new(shared.clone(), move |_, _| {
                match down.load(Ordering::SeqCst) {
                    true => lost.clone(),
                    false => Meets::Answer,
                }
            })
        };
        let trace = Trace::default();
        let settings = |store: Faulty| quick(50, 1000).store(store);
        let first = serve(worker("first", &trace, settings(cut.clone()))).await;
        let id = jobs_of(&first).enqueue(work(1, 3000)).await.unwrap();
        until(async || trace.has("first starts 1")).await;
        down.store(true, Ordering::SeqCst);
        let whole = Faulty::new(shared.clone(), |_, _| Meets::Answer);
        let second = serve(worker("second", &trace, settings(whole))).await;
        let jobs = jobs_of(&second);
        until(async || trace.has("second starts 1")).await;
        let again = tokio::time::Instant::now();
        until(async || jobs.result::<Work>(id).await.unwrap().is_some()).await;

        assert_eq!(trace.overlaps(), 0, "{:?}", trace.events());
        assert!(trace.before("first ends 1", "second starts 1"));
        // What it tried to store, it tried while the claim was still its own.
        let outcomes = ["finish", "release", "fail", "fail_expiring"];
        let late = outcomes.iter().flat_map(|method| cut.called(method));
        assert_eq!(late.filter(|at| *at >= again).count(), 0);
        down.store(false, Ordering::SeqCst);
        let warnings = lines.with(&format!("WARN hworks: job {id}"));
        for part in ["could not be renewed", "ended without an outcome"] {
            let found = warnings.iter().filter(|line| line.contains(part)).count();
            assert_eq!(found, 1, "{part}: {warnings:?}");
        }
        first.shutdown().await;
        second.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_claim_lasts_five_minutes_and_is_renewed_every_thirty_seconds() {
    let (lasts, renewed) = claimed_with(JobSettings::new(), 90).await;
    assert_eq!(lasts, seconds(5 * 60));
    assert_eq!(renewed, [30, 60, 65, 70]);
}

#[tokio::test(start_paused = true)]
async fn a_claim_lasts_as_long_as_the_wait_after_a_crash() {
    for (wait, runs, expected) in [
        (60, 20, [6, 12, 15, 18]),
        (5 * 60, 90, [30, 60, 65, 70]),
        (60 * 60, 90, [30, 60, 65, 70]),
    ] {
        let settings = JobSettings::new().retry_after_crash(seconds(wait));
        let (lasts, renewed) = claimed_with(settings, runs).await;
        assert_eq!(lasts, seconds(wait));
        assert_eq!(renewed, expected, "{wait}");
    }
}

async fn claimed_with(settings: JobSettings, runs: u32) -> (Duration, Vec<u64>) {
    let store = Faulty::in_memory(|method, before| match (method, before) {
        ("renew", 1 | 2) => Meets::Error,
        _ => Meets::Answer,
    });
    let trace = Trace::default();
    let running = serve(worker("only", &trace, settings.store(store.clone()))).await;
    let job = work(1, u64::from(runs) * 1000);
    jobs_of(&running).enqueue(job).await.unwrap();
    tokio::time::sleep(seconds(120)).await;

    let lasts = store.lasts.lock().unwrap().clone();
    assert_eq!(lasts.len(), 1);
    assert_eq!(store.called("finish").len(), 1);
    let claimed = store.called("claim")[0];
    let renewed = store.called("renew");
    let renewed = renewed
        .iter()
        .map(|at| (*at - claimed).as_secs_f64().round() as u64)
        .collect();
    running.shutdown().await;
    (lasts[0], renewed)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stuck_job_hides_no_newer_one_and_is_not_started_again() {
    let trace = Trace::default();
    let settings = quick(50, 30_000)
        .max_concurrency(2)
        .time_limit(Duration::from_millis(200));
    let running = serve(worker("only", &trace, settings)).await;
    let jobs = jobs_of(&running);
    jobs.enqueue(blocking(0, 3000)).await.unwrap();
    until(async || trace.has("only starts 0")).await;
    // Past its limit, and it runs on: still claimed.
    tokio::time::sleep(Duration::from_millis(1600)).await;
    for number in 1..=5 {
        jobs.enqueue(work(number, 0)).await.unwrap();
    }
    until(async || (1..=5).all(|n| trace.has(&format!("only ends {n}")))).await;
    assert!(!trace.has("only ends 0"), "{:?}", trace.events());
    until(async || trace.has("only ends 0")).await;
    assert_eq!(trace.overlaps(), 0, "{:?}", trace.events());
    running.shutdown().await;
}

#[tokio::test]
async fn a_slot_is_free_once_the_handler_is_gone_however_long_the_store_takes() {
    let store = Faulty::in_memory(|method, _| match method {
        "release" => Meets::Silence,
        _ => Meets::Answer,
    });
    let trace = Trace::default();
    let settings = quick(50, 30_000)
        .max_concurrency(1)
        .time_limit(Duration::from_millis(200))
        .store(store);
    let running = serve(worker("only", &trace, settings)).await;
    let jobs = jobs_of(&running);
    jobs.enqueue(work(0, 60_000)).await.unwrap();
    jobs.enqueue(work(1, 0)).await.unwrap();
    until(async || trace.has("only ends 1")).await;
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slot_is_not_free_before_the_handler_is_gone() {
    let trace = Trace::default();
    let settings = quick(50, 30_000)
        .max_concurrency(1)
        .time_limit(Duration::from_millis(100));
    let running = serve(worker("only", &trace, settings)).await;
    let jobs = jobs_of(&running);
    jobs.enqueue(blocking(0, 1000)).await.unwrap();
    jobs.enqueue(work(1, 0)).await.unwrap();
    until(async || trace.has("only ends 1")).await;
    assert!(trace.before("only ends 0", "only starts 1"));
    running.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn an_outcome_that_cannot_be_stored_is_written_again_after_growing_delays() {
    let store = Faulty::in_memory(|method, before| match method {
        "finish" if before < 3 => Meets::Error,
        _ => Meets::Answer,
    });
    let trace = Trace::default();
    let settings = JobSettings::new().store(store.clone());
    let running = serve(worker("only", &trace, settings)).await;
    let jobs = jobs_of(&running);
    let id = jobs.enqueue(work(1, 0)).await.unwrap();
    tokio::time::sleep(seconds(60)).await;

    let tries = store.called("finish");
    let gaps: Vec<u64> = tries
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).as_secs_f64().round() as u64)
        .collect();
    assert_eq!(gaps, [1, 2, 4]);
    assert!(jobs.result::<Work>(id).await.unwrap().is_some());
    assert_eq!(trace.events(), ["only starts 1", "only ends 1"]);
    running.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn nothing_is_stored_after_the_claim_has_ended() {
    let store = Faulty::in_memory(|method, _| match method {
        "finish" | "renew" | "take_over" => Meets::Error,
        _ => Meets::Answer,
    });
    let settings = JobSettings::new().store(store.clone());
    let running = serve(worker("only", &Trace::default(), settings)).await;
    jobs_of(&running).enqueue(work(1, 0)).await.unwrap();
    tokio::time::sleep(seconds(3600)).await;

    let claimed = store.called("claim")[0];
    let tries = store.called("finish");
    assert!(tries.len() > 5, "{tries:?}");
    let last = *tries.last().unwrap() - claimed;
    assert!(last < seconds(5 * 60), "{last:?}");
    running.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn outcomes_that_cannot_be_stored_do_not_pile_up() {
    let store = Faulty::in_memory(|method, _| match method {
        "finish" | "renew" => Meets::Error,
        _ => Meets::Answer,
    });
    let settings = JobSettings::new().max_concurrency(1).store(store.clone());
    let running = serve(worker("only", &Trace::default(), settings)).await;
    let jobs = jobs_of(&running);
    for number in 0..120 {
        jobs.enqueue(work(number, 0)).await.unwrap();
    }
    tokio::time::sleep(seconds(60)).await;
    // A hundred and the one slot.
    assert_eq!(store.called("claim").len(), 101);
    running.shutdown().await;
}

#[tokio::test]
async fn a_served_worker_marks_a_job_that_expired_while_it_waited() {
    let trace = Trace::default();
    let settings = quick(50, 30_000).max_concurrency(1);
    let running = serve(worker("only", &trace, settings)).await;
    let jobs = jobs_of(&running);
    jobs.enqueue(work(0, 3000)).await.unwrap();
    let soon = JobOptions::new().expire_after(Duration::from_millis(300));
    let id = jobs.enqueue_with(work(1, 0), soon).await.unwrap();
    let store = jobs.core.store.clone();
    until(async || store.get(id).await.unwrap().unwrap().state == JobState::Failed).await;
    assert!(!trace.has("only starts 1"));
    running.shutdown().await;
}

#[tokio::test]
async fn every_overdue_job_is_marked_in_one_look() {
    let app = TestApp::new(worker("only", &Trace::default(), JobSettings::new())).await;
    let store = app.jobs().core.store.clone();
    let mut ids = Vec::new();
    for _ in 0..250 {
        // Expired as soon as it is there.
        let job = new_job("Work", AT_ONCE, AT_ONCE);
        ids.push(job.id);
        store.add(job).await.unwrap();
    }
    app.jobs().expire().await.unwrap();
    for id in ids {
        let job = store.get(id).await.unwrap().unwrap();
        assert_eq!(job.state, JobState::Failed);
    }
}

#[tokio::test]
async fn a_job_cancelled_between_its_claim_and_its_start_never_starts() {
    let (lines, _guard) = Lines::capture();
    let hold = Arc::new(Hold::default());
    let store = {
        let hold = hold.clone();
        Faulty::in_memory(move |method, _| match method {
            "claim" => Meets::Held(hold.clone()),
            _ => Meets::Answer,
        })
    };
    let trace = Trace::default();
    let settings = JobSettings::new().store(store);
    let running = serve(worker("only", &trace, settings)).await;
    let jobs = jobs_of(&running);
    let id = jobs.enqueue(work(1, 0)).await.unwrap();
    hold.reached.acquire().await.unwrap().forget();
    jobs.cancel(id).await.unwrap();
    hold.pass.add_permits(1);
    until(async || !lines.with(&id.to_string()).is_empty()).await;
    assert!(trace.events().is_empty());
    let logged = lines.with(&id.to_string());
    assert!(
        logged[0].contains("cancelled before it started"),
        "{logged:?}"
    );
    running.shutdown().await;
}

#[tokio::test]
async fn a_shutdown_stops_the_claiming_at_once() {
    let hold = Arc::new(Hold::default());
    let store = {
        let hold = hold.clone();
        Faulty::in_memory(move |method, before| match (method, before) {
            ("claim", 0) => Meets::Held(hold.clone()),
            _ => Meets::Answer,
        })
    };
    let settings = quick(50, 30_000).max_concurrency(3).store(store.clone());
    let running = serve(worker("only", &Trace::default(), settings)).await;
    let jobs = jobs_of(&running);
    // All three before the worker gets to look: nothing here gives up the thread.
    for number in 0..3 {
        jobs.enqueue(work(number, 0)).await.unwrap();
    }
    hold.reached.acquire().await.unwrap().forget();
    let tasks = running.tasks().clone();
    let stopping = tokio::spawn(async move {
        running.shutdown().await;
    });
    until(async || tasks.is_stopping()).await;
    hold.pass.add_permits(1);
    stopping.await.unwrap();
    assert_eq!(store.called("claim").len(), 1);
}

#[tokio::test]
async fn a_store_that_panics_once_leaves_the_queue_running() {
    let store = Faulty::in_memory(|method, before| match (method, before) {
        ("due", 0) => Meets::Panic,
        _ => Meets::Answer,
    });
    let trace = Trace::default();
    let settings = quick(50, 30_000).store(store);
    let running = serve(worker("only", &trace, settings)).await;
    jobs_of(&running).enqueue(work(1, 0)).await.unwrap();
    until(async || trace.has("only ends 1")).await;
    running.shutdown().await;
}

// Code that never reaches an `await` cannot be stopped. Its claim is renewed while it runs on, so
// that no other instance starts the job beside it.
#[test]
fn a_handler_past_its_limit_that_cannot_be_stopped_keeps_its_claim() {
    Lines::heard_by_all(async |lines| {
        let shared: Arc<dyn DynJobStore> = Arc::new(MemoryStore::default());
        let trace = Trace::default();
        let settings = || {
            let store = Faulty::new(shared.clone(), |_, _| Meets::Answer);
            quick(50, 1000)
                .time_limit(Duration::from_millis(200))
                .store(store)
        };
        let first = serve(worker("first", &trace, settings())).await;
        jobs_of(&first).enqueue(blocking(1, 4000)).await.unwrap();
        until(async || trace.has("first starts 1")).await;
        let second = serve(worker("second", &trace, settings())).await;
        until(async || trace.has("first ends 1")).await;
        assert_eq!(trace.overlaps(), 0, "{:?}", trace.events());
        // Then it is a try that failed, like any other.
        until(async || trace.events().len() > 2).await;
        assert_eq!(trace.overlaps(), 0, "{:?}", trace.events());
        let said = lines.with("does not reach an `await`");
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("ERROR"), "{said:?}");
        first.shutdown().await;
        second.shutdown().await;
    });
}

#[test]
fn a_cancelled_handler_that_cannot_be_stopped_keeps_its_place() {
    Lines::heard_by_all(async |lines| {
        let trace = Trace::default();
        let settings = quick(50, 30_000).max_concurrency(1);
        let running = serve(worker("only", &trace, settings)).await;
        let jobs = jobs_of(&running);
        let id = jobs.enqueue(blocking(0, 2500)).await.unwrap();
        until(async || trace.has("only starts 0")).await;
        jobs.cancel(id).await.unwrap();
        jobs.enqueue(work(1, 0)).await.unwrap();
        until(async || trace.has("only ends 1")).await;
        assert!(
            trace.before("only ends 0", "only starts 1"),
            "{:?}",
            trace.events()
        );
        let said = lines.with("does not reach an `await`");
        assert_eq!(said.len(), 1, "{said:?}");
        running.shutdown().await;
    });
}

#[test]
fn a_shutdown_waits_for_a_handler_that_cannot_be_stopped_no_longer_than_it_has() {
    Lines::heard_by_all(async |lines| {
        let trace = Trace::default();
        let settings = quick(50, 30_000).time_limit(Duration::from_millis(100));
        let running = serve(worker("only", &trace, settings)).await;
        let jobs = jobs_of(&running);
        let id = jobs.enqueue(blocking(0, 6000)).await.unwrap();
        until(async || !lines.with("does not reach an `await`").is_empty()).await;
        let store = jobs.core.store.clone();
        let before = Instant::now();
        running.shutdown().await;
        assert!(before.elapsed() < seconds(3), "{:?}", before.elapsed());
        assert!(!trace.has("only ends 0"));
        // Its claim is not given up.
        let job = store.get(id).await.unwrap().unwrap();
        assert_eq!(job.state, JobState::Pending);
        assert!(job.owner.is_some());
        let said = lines.with("still running as the time given for shutdown ends");
        assert_eq!(said.len(), 1, "{said:?}");
    });
}

// A handler that blocks does not keep claims from being renewed: neither one that is found by a
// timed look, which left to itself would leave tokio's timers unserved, nor more of them than the
// runtime has threads.
#[test]
fn handlers_that_block_leave_their_claims_renewed() {
    for jobs in [1, 6] {
        Lines::heard_by_all(async |_| {
            let store = Faulty::in_memory(|_, _| Meets::Answer);
            let trace = Trace::default();
            let settings = quick(500, 1000).max_concurrency(jobs).store(store.clone());
            let running = serve(worker("only", &trace, settings)).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            // Straight into the store, so that nothing wakes the worker but its own timer.
            for number in 0..jobs {
                let mut job = new_job("Work", AT_ONCE, HOUR);
                job.payload = format!(r#"{{"number":{number},"millis":8000,"blocks":true}}"#);
                store.inner.add(job).await.unwrap();
            }
            // This is no thread of the runtime, which is left to itself.
            let renewed =
                || store.called("claim").len() == jobs && store.called("renew").len() >= 5 * jobs;
            let before = Instant::now();
            while !renewed() && before.elapsed() < seconds(6) {
                std::thread::sleep(Duration::from_millis(20));
            }
            let renewals = store.called("renew").len();
            assert!(renewed(), "{renewals} renewals of {jobs} claims");
            let ended = trace.events().iter().filter(|e| e.contains("ends")).count();
            assert_eq!(ended, 0, "renewed only once a handler had ended");
            running.shutdown().await;
        });
    }
}

// Claims the job and gives it up again, `times` over: each is an attempt, and with many of them
// the delay after the next is five minutes.
async fn tried(store: &dyn DynJobStore, id: JobId, times: usize) {
    for _ in 0..times {
        assert!(store.claim(id, "earlier", HOUR).await.unwrap());
        assert!(store.release(id, "earlier", AT_ONCE).await.unwrap());
    }
}

#[command]
pub struct Eager {
    // How often the handler asks tokio whether to yield; for ever if none.
    pub times: Option<u32>,
}

#[command_handler]
pub struct EagerHandler {
    runs: Runs,
}

impl CommandHandler for EagerHandler {
    type Command = Eager;

    // Never waits for anything, and yields only when tokio's budget says so.
    async fn handle(&self, command: Eager) -> Result<()> {
        struct Dropped(Arc<AtomicUsize>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let _dropped = Dropped(self.runs.dropped.clone());
        let mut left = command.times;
        while left != Some(0) {
            tokio::task::consume_budget().await;
            left = left.map(|times| times - 1);
        }
        // Its own way of blocking still works.
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(async {}));
        Ok(())
    }
}

#[test]
fn a_handler_that_never_has_to_wait_yields_and_is_woken_again() {
    Lines::heard_by_all(async |lines| {
        let runs = Runs::default();
        let app = App::new()
            .without_discovery()
            .service(runs.clone())
            .command_handler::<EagerHandler>()
            .jobs(quick(50, 30_000).time_limit(seconds(2)));
        let running = serve(app).await;
        let jobs = jobs_of(&running);
        // Many times what a task may do before it has to yield: it is woken each time.
        let many = Eager { times: Some(2000) };
        let done = jobs.enqueue(many).await.unwrap();
        until(async || runs.dropped.load(Ordering::SeqCst) == 1).await;
        until(async || {
            let job = jobs.core.store.get(done).await.unwrap();
            job.unwrap().state == JobState::Succeeded
        })
        .await;
        // And one that never ends yields too, so it can be stopped at its limit.
        jobs.enqueue(Eager { times: None }).await.unwrap();
        until(async || runs.dropped.load(Ordering::SeqCst) >= 2).await;
        assert!(lines.with("does not reach an `await`").is_empty());
        running.shutdown().await;
    });
}

// A claim that ended with nothing stored was a try that came to nothing: the job waits as after
// any that failed, and is not run at once.
#[tokio::test]
async fn a_job_whose_claim_ended_is_tried_again_after_its_delay_and_not_at_once() {
    let (lines, _guard) = Lines::capture();
    let store: Arc<dyn DynJobStore> = Arc::new(MemoryStore::default());
    let mut job = new_job("Work", AT_ONCE, HOUR);
    job.payload = r#"{"number":1,"millis":0,"blocks":false}"#.to_owned();
    let mut late = job.clone();
    late.id = JobId::random().unwrap();
    // It expires before the delay after its tenth try is over.
    late.expire_after = seconds(200);
    for (job, earlier) in [(job.clone(), 0), (late.clone(), 9)] {
        let id = job.id;
        store.add(job).await.unwrap();
        tried(&*store, id, earlier).await;
        // By an instance that is no more.
        assert!(store.claim(id, "gone", AT_ONCE).await.unwrap());
    }
    let trace = Trace::default();
    let settings = quick(50, 30_000).store(Faulty::new(store.clone(), |_, _| Meets::Answer));
    let before = Instant::now();
    let running = serve(worker("only", &trace, settings)).await;
    until(async || trace.has("only ends 1")).await;
    assert!(before.elapsed() >= seconds(1), "{:?}", before.elapsed());
    until(async || store.get(job.id).await.unwrap().unwrap().state == JobState::Succeeded).await;
    assert_eq!(store.get(job.id).await.unwrap().unwrap().attempts, 2);
    let late = store.get(late.id).await.unwrap().unwrap();
    assert_eq!((late.state, late.attempts), (JobState::Failed, 10));
    assert_eq!(trace.events(), ["only starts 1", "only ends 1"]);
    assert_eq!(lines.with("ended without an outcome").len(), 2);
    running.shutdown().await;
}

// The same for a job stopped here because its claim could not be renewed.
#[tokio::test]
async fn a_job_stopped_for_want_of_its_claim_is_not_run_again_at_once() {
    let down = Arc::new(AtomicBool::new(false));
    let store = {
        let down = down.clone();
        Faulty::in_memory(move |method, _| {
            if method == "renew" && down.load(Ordering::SeqCst) {
                Meets::Error
            } else {
                Meets::Answer
            }
        })
    };
    let trace = Trace::default();
    let settings = quick(50, 1000).store(store);
    let running = serve(worker("only", &trace, settings)).await;
    jobs_of(&running).enqueue(work(1, 3000)).await.unwrap();
    until(async || trace.has("only starts 1")).await;
    down.store(true, Ordering::SeqCst);
    until(async || trace.has("only ends 1")).await;
    down.store(false, Ordering::SeqCst);
    let stopped = Instant::now();
    until(async || trace.events().len() > 2).await;
    let waited = stopped.elapsed();
    assert!(waited >= Duration::from_millis(900), "{waited:?}");
    running.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_result_the_store_refuses_is_replaced_by_a_failure_record() {
    let (lines, _guard) = Lines::capture();
    let store = Faulty::in_memory(|method, _| match method {
        "finish" => Meets::Error,
        _ => Meets::Answer,
    });
    let trace = Trace::default();
    let settings = JobSettings::new().store(store.clone());
    let running = serve(worker("only", &trace, settings)).await;
    let jobs = jobs_of(&running);
    let id = jobs.enqueue(work(1, 0)).await.unwrap();
    tokio::time::sleep(seconds(900)).await;

    assert_eq!(store.called("finish").len(), 4);
    let job = store.inner.get(id).await.unwrap().unwrap();
    assert_eq!((job.state, job.attempts), (JobState::Failed, 1));
    assert_eq!(
        job.result.as_deref(),
        Some(r#""the result could not be stored""#)
    );
    assert_eq!(trace.events(), ["only starts 1", "only ends 1"]);
    let said = lines.with("its result cannot be stored");
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("ERROR"), "{said:?}");
    running.shutdown().await;
}

// However often a write gets no connection, the outcome is kept and written in the end.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
#[tokio::test(start_paused = true)]
async fn a_result_that_got_no_connection_is_not_taken_for_refused() {
    let store = Faulty::in_memory(|method, before| match method {
        "finish" if before < 7 => Meets::NoConnection,
        _ => Meets::Answer,
    });
    let settings = JobSettings::new().store(store.clone());
    let running = serve(worker("only", &Trace::default(), settings)).await;
    let jobs = jobs_of(&running);
    let id = jobs.enqueue(work(1, 0)).await.unwrap();
    tokio::time::sleep(seconds(600)).await;
    assert_eq!(store.called("finish").len(), 8);
    assert!(jobs.result::<Work>(id).await.unwrap().is_some());
    running.shutdown().await;
}

#[command]
pub struct Broken;

#[command_handler]
pub struct BrokenHandler;

impl CommandHandler for BrokenHandler {
    type Command = Broken;

    async fn handle(&self, _: Broken) -> Result<()> {
        Err(ApiError::internal("it is broken"))
    }
}

// A `TestApp` does not wait for the delay before the next try, and still gives a job up where
// production would.
#[tokio::test]
async fn run_jobs_fails_a_job_that_expires_before_its_delay_is_over() {
    let app = App::new()
        .without_discovery()
        .command_handler::<BrokenHandler>();
    let app = TestApp::new(app).await;
    let jobs = app.jobs();
    // Its tenth try, which is followed by a delay of five minutes, is one it expires before.
    let soon = JobOptions::new().expire_after(seconds(200));
    let short = jobs.enqueue_with(Broken, soon).await.unwrap();
    tried(&*jobs.core.store, short, 9).await;
    let long = jobs.enqueue(Broken).await.unwrap();
    let get = async |id| jobs.core.store.get(id).await.unwrap().unwrap();
    // One whose claim by another instance has ended: a try that came to nothing there too.
    let lapsed = jobs.enqueue(Broken).await.unwrap();
    let store = &jobs.core.store;
    assert!(store.claim(lapsed, "gone", AT_ONCE).await.unwrap());
    app.run_jobs().await;
    assert_eq!(get(short).await.state, JobState::Failed);
    let lapsed_job = get(lapsed).await;
    assert_eq!((lapsed_job.attempts, lapsed_job.owner), (1, None));
    app.run_jobs().await;
    assert_eq!(get(short).await.attempts, 10);
    let long = get(long).await;
    assert_eq!((long.state, long.attempts), (JobState::Pending, 2));
    assert_eq!(get(lapsed).await.attempts, 2);
}

const MARKER: &str = "SECRET-7f3a";

thread_local! {
    // While set, the marked type cannot be written, or read, and serde's error quotes it.
    static UNWRITABLE: Cell<bool> = const { Cell::new(false) };
    static UNREADABLE: Cell<bool> = const { Cell::new(false) };
}

fn written<S: serde::Serializer>(
    text: &str,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    if UNWRITABLE.get() {
        return Err(serde::ser::Error::custom(format!("cannot write {text}")));
    }
    serializer.serialize_str(text)
}

fn read<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<String, D::Error> {
    let text = <String as serde::Deserialize>::deserialize(deserializer)?;
    if UNREADABLE.get() {
        return Err(serde::de::Error::custom(format!("cannot read {text}")));
    }
    Ok(text)
}

#[dto]
pub struct Marked {
    #[serde(serialize_with = "written", deserialize_with = "read")]
    pub text: String,
}

#[command(result = Marked)]
pub struct Sensitive {
    pub secret: Marked,
    pub deep: Value,
    // The handler makes its result unwritable.
    pub spoils: bool,
}

#[command_handler]
pub struct SensitiveHandler;

impl CommandHandler for SensitiveHandler {
    type Command = Sensitive;

    async fn handle(&self, command: Sensitive) -> Result<Marked> {
        UNWRITABLE.set(command.spoils);
        Ok(command.secret)
    }
}

fn sensitive() -> Sensitive {
    Sensitive {
        secret: Marked {
            text: MARKER.to_owned(),
        },
        deep: Value::Null,
        spoils: false,
    }
}

// An error about a payload or a result says of what kind it is and where, never what serde says
// of it, which can quote it.
#[tokio::test]
async fn no_error_about_a_payload_or_a_result_quotes_it() {
    let (lines, _guard) = Lines::capture();
    let app = App::new()
        .without_discovery()
        .command_handler::<SensitiveHandler>();
    let app = TestApp::new(app).await;
    let jobs = app.jobs();
    let told = |error: ApiError, part: &str| {
        let cause = error.cause().unwrap().to_string();
        assert!(cause.contains("`Sensitive`"), "{cause}");
        assert!(cause.contains(part), "{cause}");
        let shown = format!("{cause} {error} {error:?}");
        assert!(!shown.contains(MARKER), "{shown}");
    };

    // Written.
    UNWRITABLE.set(true);
    let error = jobs.enqueue(sensitive()).await.unwrap_err();
    told(error, "cannot be written as JSON: a data error");
    UNWRITABLE.set(false);

    // Read back: nested past the parser's limit, and not the command's.
    let mut nested = sensitive();
    nested.deep = (0..200).fold(Value::from(MARKER), |inside, _| Value::Array(vec![inside]));
    let error = jobs.enqueue(nested).await.unwrap_err();
    told(
        error,
        "could not be read back: a syntax error at line 1 column",
    );
    UNREADABLE.set(true);
    let error = jobs.enqueue(sensitive()).await.unwrap_err();
    told(error, "does not read back as `Sensitive`: a data error");
    UNREADABLE.set(false);

    // A stored result.
    let id = jobs.enqueue(sensitive()).await.unwrap();
    let store = &jobs.core.store;
    assert!(store.claim(id, "o", HOUR).await.unwrap());
    let result = format!(r#""{MARKER}""#);
    assert!(store.finish(id, "o", result).await.unwrap());
    let error = jobs.result::<Sensitive>(id).await.err().unwrap();
    told(error, "cannot be read: a data error at line 1 column");

    // What a `TestApp` has seen queued.
    UNREADABLE.set(true);
    let queued = AssertUnwindSafe(app.queued::<Sensitive>());
    let panic = queued.catch_unwind().await.err().unwrap();
    let said = panic.downcast_ref::<String>().unwrap();
    assert!(said.contains("cannot be read back: a data error"), "{said}");
    assert!(!said.contains(MARKER), "{said}");
    UNREADABLE.set(false);

    // The result of a handler, which the worker logs as the job's failure.
    let mut spoiling = sensitive();
    spoiling.spoils = true;
    let spoiled = jobs.enqueue(spoiling).await.unwrap();
    app.run_jobs().await;
    UNWRITABLE.set(false);
    let failed = lines.with(&spoiled.to_string());
    assert_eq!(failed.len(), 1, "{failed:?}");
    // The bus words this one, as it writes the result.
    let said = "the result of `Sensitive` cannot be written as JSON: data error";
    assert!(failed[0].contains(said), "{failed:?}");

    // A payload in the store that is no longer the command's.
    let mut stored = new_job("Sensitive", AT_ONCE, HOUR);
    stored.payload = format!(r#"{{"secret":"{MARKER}"}}"#);
    let id = stored.id;
    store.add(stored).await.unwrap();
    app.run_jobs().await;
    assert_eq!(lines.with(&id.to_string()).len(), 1);

    let quoted = lines.with(MARKER);
    assert!(quoted.is_empty(), "{quoted:?}");
}

// When the handler, run on a paused clock, was told to stop: in seconds after `from`.
async fn stopped_after(trace: &Trace, from: tokio::time::Instant) -> u64 {
    while !trace.has("only ends 1") {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    from.elapsed().as_secs_f64().round() as u64
}

// Thirty seconds before the claim ends: time for the handler to be gone when it does.
#[tokio::test(start_paused = true)]
async fn a_job_stops_thirty_seconds_before_its_claim_ends() {
    let store = Faulty::in_memory(|method, _| match method {
        "renew" => Meets::Error,
        _ => Meets::Answer,
    });
    let trace = Trace::default();
    let settings = JobSettings::new().store(store.clone());
    let running = serve(worker("only", &trace, settings)).await;
    jobs_of(&running).enqueue(work(1, 3_600_000)).await.unwrap();
    until(async || trace.has("only starts 1")).await;
    let claimed = store.called("claim")[0];
    assert_eq!(stopped_after(&trace, claimed).await, 270);
    running.shutdown().await;
}

// A claim, and a renewal, last from when they were asked for, not from when the answer came.
#[tokio::test(start_paused = true)]
async fn a_claim_and_a_renewal_count_from_when_they_were_asked_for() {
    // The claim is answered 100 s late, and no renewal succeeds.
    let late_claim = Faulty::in_memory(|method, _| match method {
        "claim" => Meets::Delayed(seconds(100)),
        "renew" => Meets::Error,
        _ => Meets::Answer,
    });
    // One renewal succeeds, 8 s after it was asked for.
    let late_renewal = Faulty::in_memory(|method, before| match (method, before) {
        ("renew", 0) => Meets::Delayed(seconds(8)),
        ("renew", _) => Meets::Error,
        _ => Meets::Answer,
    });
    for (store, asked) in [(late_claim, "claim"), (late_renewal, "renew")] {
        let trace = Trace::default();
        // An answer this late would otherwise be none at all.
        let settings = JobSettings::new()
            .answer_within(seconds(120))
            .store(store.clone());
        let running = serve(worker("only", &trace, settings)).await;
        jobs_of(&running).enqueue(work(1, 3_600_000)).await.unwrap();
        while store.called(asked).is_empty() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let asked = store.called(asked)[0];
        assert_eq!(stopped_after(&trace, asked).await, 270);
        running.shutdown().await;
    }
}

// The claim of a finished handler is renewed no more: an outcome that is not stored while it lasts
// is given up, and the claim is left to end.
#[tokio::test(start_paused = true)]
async fn a_finished_handler_stops_renewing_and_storing_when_its_claim_ends() {
    let (lines, _guard) = Lines::capture();
    let store = Faulty::in_memory(|method, _| match method {
        "finish" => Meets::Silence,
        _ => Meets::Answer,
    });
    let settings = JobSettings::new().store(store.clone());
    let running = serve(worker("only", &Trace::default(), settings)).await;
    jobs_of(&running).enqueue(work(1, 1000)).await.unwrap();
    tokio::time::sleep(seconds(900)).await;
    let claimed = store.called("claim")[0];
    assert!(store.called("renew").is_empty());
    let tries = store.called("finish");
    assert!(tries.len() > 3, "{tries:?}");
    assert!(tries.iter().all(|at| *at - claimed <= seconds(300)));
    let said = lines.with("the job runs again");
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains(" ERROR hworks: "), "{said:?}");
    running.shutdown().await;
}

// And it is then run again.
#[tokio::test]
async fn a_job_whose_outcome_got_no_answer_runs_again_once_its_claim_has_ended() {
    let (lines, _guard) = Lines::capture();
    let store = Faulty::in_memory(|method, before| match (method, before) {
        ("finish", 0) => Meets::Silence,
        _ => Meets::Answer,
    });
    let trace = Trace::default();
    let settings = quick(50, 1000)
        .answer_within(Duration::from_millis(200))
        .store(store);
    let running = serve(worker("only", &trace, settings)).await;
    let jobs = jobs_of(&running);
    let id = jobs.enqueue(work(1, 0)).await.unwrap();
    until(async || jobs.result::<Work>(id).await.unwrap().is_some()).await;
    let starts = trace.events();
    let starts = starts.iter().filter(|event| event.contains("starts 1"));
    assert_eq!(starts.count(), 2);
    assert_eq!(lines.with("the job runs again").len(), 1);
    running.shutdown().await;
}

// The first look for due jobs, claim, renewal, outcome and each call of the clean-up get no
// answer. Each is given up and tried again, and no job waits for one that could not be claimed.
#[tokio::test]
async fn a_statement_that_gets_no_answer_is_given_up_and_tried_again() {
    let (lines, _guard) = Lines::capture();
    let inner = Arc::new(MemoryStore::default());
    let mut ids = Vec::new();
    for number in [1, 2] {
        let mut job = new_job("Work", AT_ONCE, HOUR);
        job.payload = format!(r#"{{"number":{number},"millis":600,"blocks":false}}"#);
        ids.push(job.id);
        JobStore::add(&*inner, job).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let store = Faulty::new(inner, |method, before| match (method, before) {
        ("due" | "claim" | "renew" | "finish" | "overdue" | "remove", 0) => Meets::Silence,
        _ => Meets::Answer,
    });
    let trace = Trace::default();
    let settings = quick(50, 4000)
        .answer_within(Duration::from_millis(200))
        .store(store.clone());
    let began = Instant::now();
    let running = serve(worker("only", &trace, settings)).await;
    let jobs = jobs_of(&running);
    for id in ids {
        until(async || jobs.result::<Work>(id).await.unwrap().is_some()).await;
    }
    for method in ["due", "claim", "renew", "finish", "overdue", "remove"] {
        until(async || store.called(method).len() >= 2).await;
    }
    // The one whose claim got no answer is passed over, not waited behind.
    assert!(trace.before("only starts 2", "only starts 1"));
    // Six statements and more got none, and it is said at most once a second.
    let said = lines.with("gave no answer");
    let most = 1 + began.elapsed().as_secs() as usize;
    assert!((1..=most).contains(&said.len()), "{said:?}");
    running.shutdown().await;
}

// However long the store gives no answer, the queue goes on looking, after growing delays.
#[tokio::test(start_paused = true)]
async fn a_queue_whose_looks_get_no_answer_looks_again_after_growing_delays() {
    let store = Faulty::in_memory(|method, _| match method {
        "due" => Meets::Silence,
        _ => Meets::Answer,
    });
    let settings = JobSettings::new().store(store.clone());
    let running = serve(worker("only", &Trace::default(), settings)).await;
    tokio::time::sleep(seconds(150)).await;
    let looks = store.called("due");
    let apart = looks.windows(2);
    let apart: Vec<u64> = apart.map(|two| (two[1] - two[0]).as_secs()).collect();
    // Each gets 5 s, and then the pause.
    assert_eq!(apart, [7, 9, 13, 21, 35, 35]);
    running.shutdown().await;
}

// As after a machine has slept: the delay before the next write and the claim are both over, and
// the write is not made.
#[tokio::test(start_paused = true)]
async fn an_outcome_is_not_written_once_the_claim_has_ended() {
    let store = Faulty::in_memory(|method, before| match (method, before) {
        ("finish", 0) | ("renew", _) => Meets::Error,
        _ => Meets::Answer,
    });
    let settings = JobSettings::new().store(store.clone());
    let running = serve(worker("only", &Trace::default(), settings)).await;
    jobs_of(&running).enqueue(work(1, 0)).await.unwrap();
    while store.called("finish").is_empty() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::advance(seconds(400)).await;
    tokio::time::sleep(seconds(10)).await;
    assert_eq!(store.called("finish").len(), 1);
    running.shutdown().await;
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod on_databases {
    use std::sync::mpsc;

    use futures_util::StreamExt;
    use sea_orm::sea_query::{Alias, Expr, ExprTrait, Query};
    use sea_orm::{
        ColumnTrait, ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend,
        EntityTrait, QueryFilter, Set, Statement, TransactionTrait,
    };

    use super::super::database::{DatabaseStore, Entity, transient};
    use crate::database::Db;
    use crate::database::clock::now_millis;
    use crate::database::tables::ExactText;

    use super::*;

    use super::databases;
    use super::databases::on_every_database;

    fn on(url: &str, app: App) -> App {
        app.database(url).migrate_on_start()
    }

    async fn test_app(url: &str) -> TestApp {
        let app = App::new()
            .without_discovery()
            .database(url)
            .jobs(JobSettings::new());
        TestApp::new(app).await
    }

    async fn the_database_store_keeps_the_contract(url: String) {
        let app = test_app(&url).await;
        keeps_the_contract(&*app.jobs().core.store).await;
    }
    on_every_database!(the_database_store_keeps_the_contract);

    async fn of_claims_made_at_once_one_wins(url: String) {
        let app = test_app(&url).await;
        let store = app.jobs().core.store.clone();
        for _ in 0..20 {
            let job = new_job("X", AT_ONCE, HOUR);
            let id = job.id;
            store.add(job).await.unwrap();
            let claims = (0..8).map(|n| {
                let store = store.clone();
                tokio::spawn(async move {
                    let owner = n.to_string();
                    store.claim(id, &owner, seconds(30)).await.unwrap()
                })
            });
            let won = futures_util::future::join_all(claims).await;
            let won = won.into_iter().filter(|won| *won.as_ref().unwrap());
            assert_eq!(won.count(), 1);
        }
    }
    on_every_database!(of_claims_made_at_once_one_wins);

    // MySQL and MariaDB deadlock single statements against each other, and a SQLite file can
    // be busy: none of that may reach the caller.
    async fn every_step_made_at_once_by_two_instances_succeeds(url: String) {
        let apps = [test_app(&url).await, test_app(&url).await];
        // A pool gives up after 5 s, which opening its connections and a queue of 100 tasks for
        // them can take on a busy machine: the password exchange of a debug build is slow, and
        // here it is all on one thread. So the connections are opened first, each on its own,
        // and no more tasks are let in than there are.
        const CONNECTIONS: usize = 10;
        for app in &apps {
            let db = app.services().get::<Db>().unwrap();
            let mut open = Vec::new();
            for _ in 0..CONNECTIONS {
                open.push(db.begin().await.unwrap());
            }
            for one in open {
                one.rollback().await.unwrap();
            }
        }
        let free = [0, 1].map(|_| Arc::new(Semaphore::new(CONNECTIONS)));
        for round in 0..2 {
            let work = (0..200).map(|n| {
                let store = apps[n % 2].jobs().core.store.clone();
                let free = free[n % 2].clone();
                tokio::spawn(async move {
                    let _connection = free.acquire_owned().await.unwrap();
                    let job = new_job("X", AT_ONCE, HOUR);
                    let id = job.id;
                    store.add(job).await?;
                    store.due("X", 20).await?;
                    // Ready from the millisecond it was added in.
                    assert!(store.claim(id, "o", seconds(30)).await?);
                    assert!(store.renew(id, "o", seconds(31 + round)).await?);
                    let closed = match n % 4 {
                        0 => store.finish(id, "o", "1".to_owned()).await?,
                        1 => store.release(id, "o", seconds(30)).await?,
                        2 => store.fail(id, "o", None).await?,
                        _ => store.cancel(id).await?,
                    };
                    assert!(closed);
                    if n % 50 == 0 {
                        store.remove().await?;
                    }
                    Ok::<_, ApiError>(())
                })
            });
            for done in futures_util::future::join_all(work).await {
                if let Err(error) = done.unwrap() {
                    panic!("round {round}: {:?}", error.cause());
                }
            }
        }
    }
    on_every_database!(every_step_made_at_once_by_two_instances_succeeds);

    // The clean-up locks the first finished job and waits for the second, which another
    // transaction holds while it asks for the first. On a server that is a deadlock, which
    // ends the statement that did less; SQLite makes one of the two wait its turn.
    async fn a_statement_that_ends_a_deadlock_is_run_again(url: String) {
        let app = test_app(&url).await;
        let store = app.jobs().core.store.clone();
        let ids: Vec<JobId> = (1..=40)
            .map(|n| format!("{n:032x}").parse().unwrap())
            .collect();
        for (number, &id) in ids.iter().enumerate() {
            // The first two are to be cleaned up: finished, and expired.
            let expire_after = if number < 2 {
                Duration::from_millis(1)
            } else {
                HOUR
            };
            let mut job = new_job("X", AT_ONCE, expire_after);
            job.id = id;
            store.add(job).await.unwrap();
            // The first two are finished, the rest give the other transaction its weight.
            if number < 2 {
                assert!(store.cancel(id).await.unwrap());
            }
        }
        let db = app.services().get::<Db>().unwrap();
        // One row at a time, by its key, so that no other row is locked.
        let touch = |id: JobId| {
            type Column = <Entity as EntityTrait>::Column;
            Entity::update_many()
                .col_expr(Column::Attempts, Expr::col(Column::Attempts).add(1))
                .filter(Column::Id.eq(ExactText::from(id.to_string())))
        };
        let other = db.begin().await.unwrap();
        for &id in &ids[1..] {
            touch(id).exec(&other).await.unwrap();
        }

        let cleaning = {
            let store = store.clone();
            tokio::spawn(async move { store.remove().await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        touch(ids[0]).exec(&other).await.unwrap();
        other.commit().await.unwrap();

        let removed = cleaning.await.unwrap();
        assert_eq!(removed.map_err(|e| format!("{:?}", e.cause())), Ok(2));
    }
    on_every_database!(a_statement_that_ends_a_deadlock_is_run_again);

    async fn a_dead_instance_loses_its_job_once_the_lease_has_run_out(url: String) {
        let runs = Runs::default();
        // On a runtime of its own, so that it can die without giving anything up.
        let (queue, queued) = mpsc::channel();
        let (kill, killed) = mpsc::channel::<()>();
        let doomed = {
            let (url, runs) = (url.clone(), runs.clone());
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .unwrap();
                let running = runtime.block_on(async {
                    let running = serve(on(&url, instance("doomed", &runs, quick(50, 2000)))).await;
                    let id = jobs_of(&running).enqueue(Lengthy { millis: 1 }).await;
                    queue.send(id.unwrap()).unwrap();
                    running
                });
                let _ = killed.recv();
                runtime.shutdown_background();
                // Nothing of it is run or cleared up any more.
                std::mem::forget(running);
            })
        };
        let id = queued.recv_timeout(seconds(20)).unwrap();
        until(async || runs.started() == ["doomed"]).await;
        let other = serve(on(&url, instance("other", &runs, quick(50, 2000)))).await;
        // Longer than the lease: it is renewed while the instance lives.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(runs.started(), ["doomed"]);

        let died = Instant::now();
        kill.send(()).unwrap();
        doomed.join().unwrap();
        until(async || runs.finished() == ["other"]).await;
        assert!(
            died.elapsed() >= Duration::from_millis(1000),
            "before the lease ran out: {:?}",
            died.elapsed()
        );
        let jobs = jobs_of(&other);
        until(async || jobs.result::<Lengthy>(id).await.unwrap().is_some()).await;
        assert_eq!(jobs.core.store.get(id).await.unwrap().unwrap().attempts, 2);
        other.shutdown().await;
    }
    on_every_database!(a_dead_instance_loses_its_job_once_the_lease_has_run_out);

    async fn a_job_longer_than_the_lease_stays_with_its_instance(url: String) {
        let runs = Runs::default();
        let first = serve(on(&url, instance("first", &runs, quick(50, 1200)))).await;
        let jobs = jobs_of(&first);
        let id = jobs.enqueue(Lengthy { millis: 3000 }).await.unwrap();
        until(async || runs.started() == ["first"]).await;
        let second = serve(on(&url, instance("second", &runs, quick(50, 1200)))).await;
        until(async || jobs.result::<Lengthy>(id).await.unwrap().is_some()).await;
        assert_eq!(runs.started(), ["first"]);
        assert_eq!(runs.finished(), ["first"]);
        first.shutdown().await;
        second.shutdown().await;
    }
    on_every_database!(a_job_longer_than_the_lease_stays_with_its_instance);

    async fn a_job_cancelled_on_another_instance_is_stopped(url: String) {
        let runs = Runs::default();
        let first = serve(on(&url, instance("first", &runs, quick(50, 30_000)))).await;
        let jobs = jobs_of(&first);
        let id = jobs.enqueue(Lengthy { millis: 60_000 }).await.unwrap();
        until(async || runs.started() == ["first"]).await;
        let second = serve(on(&url, instance("second", &runs, quick(50, 30_000)))).await;
        jobs_of(&second).cancel(id).await.unwrap();
        // Noticed when the claim is next renewed, long before it would end.
        until(async || runs.dropped.load(Ordering::SeqCst) == 1).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(runs.started(), ["first"]);
        assert!(runs.finished().is_empty());
        assert!(jobs.result::<Lengthy>(id).await.unwrap().is_none());
        first.shutdown().await;
        second.shutdown().await;
    }
    on_every_database!(a_job_cancelled_on_another_instance_is_stopped);

    #[command]
    pub struct Held {
        pub number: u32,
    }

    #[command_handler]
    pub struct HeldHandler {
        db: Db,
        trace: Trace,
        instance: Instance,
        seen: Seen,
    }

    impl CommandHandler for HeldHandler {
        type Command = Held;

        async fn handle(&self, held: Held) -> Result<()> {
            let _inside = self.trace.enter(self.instance.0, held.number);
            // Only the first run takes a connection, so that a later one can end well.
            if self.seen.first(held.number) {
                let _open = self.db.begin().await?;
                tokio::time::sleep(seconds(3)).await;
            } else {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Ok(())
        }
    }

    // Jobs that hold every connection of their instance's pool keep it from renewing their
    // claims: it has to stop them before another instance takes them.
    async fn handlers_that_use_up_the_pool_never_make_a_job_run_twice_at_once(url: String) {
        let (lines, _guard) = Lines::capture();
        let trace = Trace::default();
        let seen = Seen::default();
        let instance = |name| {
            let mut options = ConnectOptions::new(url.clone());
            options.max_connections(2);
            App::new()
                .without_discovery()
                .service(Instance(name))
                .service(trace.clone())
                .service(seen.clone())
                .command_handler::<HeldHandler>()
                .database(options)
                .migrate_on_start()
                .jobs(quick(50, 2000).max_concurrency(2))
                .shutdown_grace(Duration::from_millis(200))
        };
        let first = serve(instance("first")).await;
        let jobs = jobs_of(&first);
        let ids = [
            jobs.enqueue(Held { number: 1 }).await.unwrap(),
            jobs.enqueue(Held { number: 2 }).await.unwrap(),
        ];
        until(async || trace.has("first starts 1") && trace.has("first starts 2")).await;
        let second = serve(instance("second")).await;
        let jobs = jobs_of(&second);
        for id in ids {
            until(async || jobs.result::<Held>(id).await.unwrap().is_some()).await;
        }
        assert_eq!(trace.overlaps(), 0, "{:?}", trace.events());
        // Said in the open, and once by each instance that found it so, not at every try.
        let said = lines.with("the job store got no database connection");
        assert!((1..=2).contains(&said.len()), "{said:?}");
        assert!(said[0].contains("ERROR"), "{said:?}");
        assert!(
            said[0].contains("the pool has 2 connections, and 2 jobs are running here"),
            "{said:?}"
        );
        first.shutdown().await;
        second.shutdown().await;
    }
    on_every_database!(handlers_that_use_up_the_pool_never_make_a_job_run_twice_at_once);

    async fn finished_jobs_are_deleted_a_few_at_a_time(url: String) {
        let app = test_app(&url).await;
        let store = app.jobs().core.store.clone();
        let finished = futures_util::stream::iter(0..1100).map(|_| {
            let store = store.clone();
            async move {
                let job = new_job("X", AT_ONCE, Duration::from_millis(1));
                let id = job.id;
                store.add(job).await.unwrap();
                assert!(store.cancel(id).await.unwrap());
            }
        });
        finished.buffer_unordered(8).collect::<Vec<()>>().await;

        let statements = Arc::new(Mutex::new(Vec::new()));
        let mut db = Database::connect(url).await.unwrap();
        let seen = statements.clone();
        db.set_metric_callback(move |info| {
            seen.lock().unwrap().push(info.statement.clone());
        });
        let watched: &dyn DynJobStore = &DatabaseStore::new(db.clone());
        // Long past the expiry of the last one.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut removed = 0;
        loop {
            match watched.remove().await.unwrap() {
                0 => break,
                some => removed += some,
            }
        }
        assert_eq!(removed, 1100);

        let statements = statements.lock().unwrap().clone();
        let values = |statement: &sea_orm::Statement| {
            statement.values.as_ref().map_or(0, |values| values.0.len())
        };
        let deletes: Vec<usize> = statements
            .iter()
            .filter(|statement| statement.sql.starts_with("DELETE"))
            .map(values)
            .collect();
        assert_eq!(deletes, [500, 500, 100]);
        // What is to be deleted is found by an index.
        if db.get_database_backend() == sea_orm::DbBackend::Sqlite {
            let mut explain = statements[0].clone();
            explain.sql = format!("EXPLAIN QUERY PLAN {}", explain.sql);
            let plan = db.query_all_raw(explain).await.unwrap();
            let plan: Vec<String> = plan
                .iter()
                .map(|row| row.try_get("", "detail").unwrap())
                .collect();
            assert!(plan.iter().any(|step| step.contains("INDEX")), "{plan:?}");
            assert!(plan.iter().all(|step| !step.contains("SCAN")), "{plan:?}");
        }
    }
    on_every_database!(finished_jobs_are_deleted_a_few_at_a_time);

    // A connection pool of one, so that every statement is in one session, and what it ran.
    async fn watched(url: &str) -> (DatabaseConnection, Arc<Mutex<Vec<Statement>>>) {
        let statements = Arc::new(Mutex::new(Vec::new()));
        let mut options = ConnectOptions::new(url.to_owned());
        options.max_connections(1);
        let mut db = Database::connect(options).await.unwrap();
        let seen = statements.clone();
        db.set_metric_callback(move |info| {
            seen.lock().unwrap().push(info.statement.clone());
        });
        (db, statements)
    }

    // A write that got no connection is one that may work later, not one the database refused.
    async fn a_write_that_got_no_connection_is_told_from_one_refused(url: String) {
        let _tables = test_app(&url).await;
        let mut options = ConnectOptions::new(url.clone());
        // Long enough to open the connection on a busy machine; the write that is to get none
        // waits this long for it.
        options.max_connections(1).acquire_timeout(seconds(5));
        let db = Database::connect(options).await.unwrap();
        let store = DatabaseStore::new(db.clone());
        let renew = async || {
            let id = JobId::random().unwrap();
            DynJobStore::renew(&store, id, "o", HOUR).await
        };
        assert!(!renew().await.unwrap());
        // Once the pool has the connection back.
        until(async || store.starved(None).is_none()).await;

        let held = db.begin().await.unwrap();
        assert_eq!(store.starved(None), Some(1));
        let error = renew().await.unwrap_err();
        assert_eq!(store.starved(Some(&error)), Some(1));
        assert!(transient(&error));
        held.rollback().await.unwrap();

        db.execute_unprepared("DROP TABLE hworks_jobs")
            .await
            .unwrap();
        let error = renew().await.unwrap_err();
        assert_eq!(store.starved(Some(&error)), None);
        assert!(!transient(&error));
    }
    on_every_database!(a_write_that_got_no_connection_is_told_from_one_refused);

    // The server's time in milliseconds since 1970, whatever the time zone of the session.
    async fn the_time_of_the_database_is_utc_in_milliseconds(url: String) {
        let (db, _) = watched(&url).await;
        let backend = db.get_database_backend();
        let zone = match backend {
            DbBackend::Postgres => Some("SET TIME ZONE 'Asia/Kolkata'"),
            DbBackend::MySql => Some("SET time_zone = '+05:30'"),
            _ => None,
        };
        if let Some(zone) = zone {
            db.execute_unprepared(zone).await.unwrap();
        }
        let select = Query::select()
            .expr_as(now_millis(backend), Alias::new("now"))
            .to_owned();
        let row = db.query_one(&select).await.unwrap().unwrap();
        let now: i64 = row.try_get("", "now").unwrap();
        let here = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let apart = (now - here.as_millis() as i64).abs();
        assert!(apart < 10 * 60 * 1000, "{apart} ms apart");
    }
    on_every_database!(the_time_of_the_database_is_utc_in_milliseconds);

    // What is compared with "now" or written from it is worked out by the server: the store sends
    // it lengths of time, and no time of this instance's own.
    async fn the_database_store_sends_no_time_of_its_own(url: String) {
        let _tables = test_app(&url).await;
        let (db, statements) = watched(&url).await;
        let clock = match db.get_database_backend() {
            DbBackend::Postgres => "statement_timestamp()",
            DbBackend::MySql => "UTC_TIMESTAMP(6)",
            _ => "julianday('now')",
        };
        let store: &dyn DynJobStore = &DatabaseStore::new(db);
        // The statements since the last look: each asks the server for the time.
        let asked = |method: &str| {
            let ran = std::mem::take(&mut *statements.lock().unwrap());
            assert!(!ran.is_empty(), "{method}");
            assert!(
                ran.iter().any(|statement| statement.sql.contains(clock)),
                "{method}: {ran:?}"
            );
            for statement in ran {
                for value in statement.values.iter().flat_map(|values| &values.0) {
                    // No time of the years 2001 to 2286, in milliseconds.
                    if let sea_orm::Value::BigInt(Some(number)) = value {
                        assert!(
                            !(1_000_000_000_000..10_000_000_000_000).contains(number),
                            "{method} sends {number}: {}",
                            statement.sql
                        );
                    }
                }
            }
        };
        let job = new_job("X", AT_ONCE, HOUR);
        let id = job.id;
        store.add(job).await.unwrap();
        asked("add");
        store.due("X", 10).await.unwrap();
        asked("due");
        assert!(store.claim(id, "one", AT_ONCE).await.unwrap());
        asked("claim");
        assert!(store.take_over(id, "one", "two", HOUR).await.unwrap());
        asked("take_over");
        assert!(store.renew(id, "two", HOUR).await.unwrap());
        asked("renew");
        assert!(!store.fail_expiring(id, "two", AT_ONCE).await.unwrap());
        asked("fail_expiring");
        assert!(store.release(id, "two", HOUR).await.unwrap());
        asked("release");
        store.overdue(10).await.unwrap();
        asked("overdue");
        assert!(!store.expire(id).await.unwrap());
        asked("expire");
        store.remove().await.unwrap();
        asked("remove");
    }
    on_every_database!(the_database_store_sends_no_time_of_its_own);

    #[command(result = String)]
    pub struct Big {
        pub bytes: usize,
    }

    #[command_handler]
    pub struct BigHandler;

    impl CommandHandler for BigHandler {
        type Command = Big;

        async fn handle(&self, command: Big) -> Result<String> {
            Ok("x".repeat(command.bytes))
        }
    }

    // Another holds the job table, as a long statement of an administrator's may: the worker's
    // statements get no answer. The one that stores the outcome is given up, said so and tried
    // again, and once the table is free it is stored and the queue goes on.
    async fn statements_that_the_database_does_not_answer_are_given_up(url: String) {
        let (lines, _guard) = Lines::capture();
        let trace = Trace::default();
        let settings = quick(50, 20_000).answer_within(Duration::from_millis(500));
        let running = serve(on(&url, worker("only", &trace, settings))).await;
        let jobs = jobs_of(&running);
        let id = jobs.enqueue(work(1, 300)).await.unwrap();
        until(async || trace.has("only starts 1")).await;

        let mut one = ConnectOptions::new(url.clone());
        one.max_connections(1);
        let other = Database::connect(one).await.unwrap();
        let (hold, free): (&[&str], &str) = match other.get_database_backend() {
            DbBackend::Postgres => (
                &["BEGIN", "LOCK TABLE hworks_jobs IN ACCESS EXCLUSIVE MODE"],
                "COMMIT",
            ),
            DbBackend::MySql => (&["LOCK TABLES hworks_jobs WRITE"], "UNLOCK TABLES"),
            _ => (&["BEGIN EXCLUSIVE"], "COMMIT"),
        };
        for statement in hold {
            other.execute_unprepared(statement).await.unwrap();
        }
        let given_up = || {
            let said = lines.with("the outcome could not be stored");
            said.iter().any(|line| line.contains("gave no answer"))
        };
        until(async || given_up()).await;
        other.execute_unprepared(free).await.unwrap();

        until(async || jobs.result::<Work>(id).await.unwrap().is_some()).await;
        let next = jobs.enqueue(work(2, 0)).await.unwrap();
        until(async || jobs.result::<Work>(next).await.unwrap().is_some()).await;
        assert_eq!(trace.overlaps(), 0, "{:?}", trace.events());
        running.shutdown().await;
        other.close().await.unwrap();
    }
    on_every_database!(statements_that_the_database_does_not_answer_are_given_up);

    // MySQL and MariaDB take no statement larger than their `max_allowed_packet`, which a
    // `size_limit` may be raised past.
    async fn a_result_the_database_refuses_ends_the_job(url: String) {
        let (db, _) = watched(&url).await;
        let largest: Option<usize> = match db.get_database_backend() {
            DbBackend::MySql => {
                let select = "SELECT CAST(@@max_allowed_packet AS SIGNED) AS n";
                let select = Statement::from_string(DbBackend::MySql, select);
                let row = db.query_one_raw(select).await.unwrap().unwrap();
                Some(row.try_get::<i64>("", "n").unwrap() as usize)
            }
            _ => None,
        };
        let bytes = largest.unwrap_or(16 << 20) + (1 << 20);
        let app = App::new()
            .without_discovery()
            .command_handler::<BigHandler>()
            .database(&url)
            .migrate_on_start()
            .jobs(quick(50, 30_000).size_limit(bytes + 100));
        let running = serve(app).await;
        let jobs = jobs_of(&running);
        let id = jobs.enqueue(Big { bytes }).await.unwrap();
        let store = jobs.core.store.clone();
        let get = async || store.get(id).await.unwrap().unwrap();
        // Sending that much, several times over, is slow in a debug build.
        tokio::time::timeout(seconds(300), async {
            while get().await.state == JobState::Pending {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the job ended");
        let job = get().await;
        assert_eq!(job.attempts, 1);
        if largest.is_some() {
            assert_eq!(job.state, JobState::Failed);
            assert_eq!(
                job.result.as_deref(),
                Some(r#""the result could not be stored""#)
            );
        } else {
            assert_eq!(job.state, JobState::Succeeded);
        }
        running.shutdown().await;
    }
    on_every_database!(a_result_the_database_refuses_ends_the_job);

    // The same without a server, with each refusal slower to arrive than the limit for an answer,
    // and all of them together slower than a claim lasts.
    #[tokio::test(start_paused = true)]
    async fn a_refusal_that_is_slow_to_arrive_ends_the_job_without_another_run() {
        let refusing = Faulty::in_memory(|method, _| match method {
            "finish" => Meets::Error,
            _ => Meets::Answer,
        });
        let store = Faulty::new(Arc::new(refusing), |method, _| match method {
            "finish" => Meets::Delayed(seconds(7)),
            _ => Meets::Answer,
        });
        let bytes = 3 << 20;
        let settings = quick(50, 30_000).size_limit(bytes + 100);
        let app = App::new()
            .without_discovery()
            .command_handler::<BigHandler>()
            .jobs(settings.store(store.clone()));
        let running = serve(app).await;
        let id = jobs_of(&running).enqueue(Big { bytes }).await.unwrap();
        tokio::time::sleep(seconds(100)).await;
        assert_eq!(store.called("finish").len(), 4);
        let job = store.inner.get(id).await.unwrap().unwrap();
        assert_eq!((job.state, job.attempts), (JobState::Failed, 1));
        running.shutdown().await;
    }

    // Jobs that are ready: `count` pending ones that expire at `expiry`, in milliseconds.
    async fn fill(db: &DatabaseConnection, count: usize, expiry: i64) {
        type Row = <Entity as EntityTrait>::ActiveModel;
        let row = || Row {
            id: Set(JobId::random().unwrap().to_string().as_str().into()),
            name: Set("X".into()),
            state: Set("pending".into()),
            attempts: Set(0),
            ready_at: Set(1),
            expires_at: Set(expiry),
            pending_expiry: Set(Some(expiry)),
            owner: Set(None),
            payload: Set(Value::from(1)),
            result: Set(None),
        };
        let mut left = count;
        while left > 0 {
            let batch = left.min(1000);
            left -= batch;
            let rows = (0..batch).map(|_| row());
            Entity::insert_many(rows).exec(db).await.unwrap();
        }
    }

    // The rows a plan of PostgreSQL went through, the ones it kept and the ones it did not.
    fn rows_of(plan: &Value) -> f64 {
        let count = |key| plan[key].as_f64().unwrap_or(0.0);
        let below = plan["Plans"].as_array().into_iter().flatten();
        let scans = plan["Node Type"]
            .as_str()
            .is_some_and(|n| n.ends_with("Scan"));
        let here = if scans {
            (count("Actual Rows")
                + count("Rows Removed by Filter")
                + count("Rows Removed by Index Recheck"))
                * count("Actual Loops")
        } else {
            0.0
        };
        here + below.map(rows_of).sum::<f64>()
    }

    // How many rows the server goes through to find what has expired, or with `due` the ten at
    // the front of the queue.
    async fn cost_of(url: &str, due: bool) -> f64 {
        let (db, statements) = watched(url).await;
        let store: &dyn DynJobStore = &DatabaseStore::new(db.clone());
        let backend = db.get_database_backend();
        // What this session has read, as MySQL counts it.
        let read = async || -> f64 {
            let status = "SHOW SESSION STATUS LIKE 'Handler_read%'";
            let status = Statement::from_string(backend, status);
            let rows = db.query_all_raw(status).await.unwrap();
            let values = rows.iter().map(|row| {
                let value: String = row.try_get("", "Value").unwrap();
                value.parse::<f64>().unwrap()
            });
            values.sum()
        };
        // Looking at the counters moves them too.
        let looking = match backend {
            DbBackend::MySql => {
                let before = read().await;
                read().await - before
            }
            _ => 0.0,
        };
        let before = match backend {
            DbBackend::MySql => read().await,
            _ => 0.0,
        };
        statements.lock().unwrap().clear();
        // What the plan of SQLite, which counts no rows, must say it looks up by.
        let (found, by) = match due {
            true => (store.due("X", 10).await, "name=?"),
            false => (store.overdue(100).await, "pending_expiry"),
        };
        assert_eq!(found.unwrap().len(), 10);
        let select = statements.lock().unwrap().remove(0);
        match backend {
            DbBackend::MySql => read().await - before - looking,
            DbBackend::Postgres => {
                let mut explain = select;
                explain.sql = format!("EXPLAIN (ANALYZE, FORMAT JSON) {}", explain.sql);
                let row = db.query_one_raw(explain).await.unwrap().unwrap();
                let plan: Value = row.try_get("", "QUERY PLAN").unwrap();
                rows_of(&plan[0]["Plan"])
            }
            _ => {
                let mut explain = select;
                explain.sql = format!("EXPLAIN QUERY PLAN {}", explain.sql);
                let plan = db.query_all_raw(explain).await.unwrap();
                let plan: Vec<String> = plan
                    .iter()
                    .map(|row| row.try_get("", "detail").unwrap())
                    .collect();
                assert!(
                    plan.iter()
                        .any(|step| step.contains("INDEX") && step.contains(by)),
                    "{plan:?}"
                );
                let walks = |step: &String| step.contains("SCAN") || step.contains("TEMP B-TREE");
                assert!(!plan.iter().any(walks), "{plan:?}");
                0.0
            }
        }
    }

    async fn looking_for_expired_jobs_costs_the_same_however_many_are_due(url: String) {
        let _tables = test_app(&url).await;
        let db = Database::connect(url.as_str()).await.unwrap();
        let analyze = match db.get_database_backend() {
            DbBackend::MySql => "ANALYZE TABLE hworks_jobs",
            _ => "ANALYZE",
        };
        // Ten that have expired, and ten more that are due.
        fill(&db, 10, 1).await;
        fill(&db, 10, 4_000_000_000_000).await;
        db.execute_unprepared(analyze).await.unwrap();
        let ten = cost_of(&url, false).await;
        fill(&db, 100_000, 4_000_000_000_000).await;
        db.execute_unprepared(analyze).await.unwrap();
        let many = cost_of(&url, false).await;
        assert!(ten <= 40.0 && many <= 40.0, "{ten} rows, then {many}");
    }
    on_every_database!(looking_for_expired_jobs_costs_the_same_however_many_are_due);

    async fn looking_for_due_jobs_costs_the_same_however_many_have_expired(url: String) {
        let _tables = test_app(&url).await;
        let db = Database::connect(url.as_str()).await.unwrap();
        let analyze = match db.get_database_backend() {
            DbBackend::MySql => "ANALYZE TABLE hworks_jobs",
            _ => "ANALYZE",
        };
        // Twenty that are due, and in front of them ten that have expired.
        fill(&db, 20, 4_000_000_000_000).await;
        let behind = "UPDATE hworks_jobs SET ready_at = 2";
        db.execute_unprepared(behind).await.unwrap();
        fill(&db, 10, 1).await;
        db.execute_unprepared(analyze).await.unwrap();
        let ten = cost_of(&url, true).await;
        fill(&db, 100_000, 1).await;
        db.execute_unprepared(analyze).await.unwrap();
        let many = cost_of(&url, true).await;
        assert!(ten <= 40.0 && many <= 40.0, "{ten} rows, then {many}");
    }
    on_every_database!(looking_for_due_jobs_costs_the_same_however_many_have_expired);

    // Expired jobs in front of a queue hide none behind them, and each is marked and said,
    // though the clean-up gets to none.
    async fn expired_jobs_in_front_of_a_queue_are_marked_by_the_look(url: String) {
        let (lines, _guard) = Lines::capture();
        let _tables = test_app(&url).await;
        let db = Database::connect(url.as_str()).await.unwrap();
        let inner = Arc::new(DatabaseStore::new(db));
        let mut expired = Vec::new();
        for _ in 0..150 {
            let job = new_job("Work", AT_ONCE, AT_ONCE);
            expired.push(job.id);
            JobStore::add(&*inner, job).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        let mut job = new_job("Work", AT_ONCE, HOUR);
        job.payload = r#"{"number":1,"millis":0,"blocks":false}"#.to_owned();
        let last = job.id;
        JobStore::add(&*inner, job).await.unwrap();

        let store = Faulty::new(inner, |method, _| match method {
            // A clean-up that starts late would delete those that are marked by then.
            "remove" | "overdue" => Meets::Silence,
            _ => Meets::Answer,
        });
        let settings = quick(50, 30_000).store(store);
        let running = serve(worker("only", &Trace::default(), settings)).await;
        let jobs = jobs_of(&running);
        until(async || jobs.result::<Work>(last).await.unwrap().is_some()).await;
        // The worker goes on marking them until it stops.
        running.shutdown().await;
        // Those a whole front of the queue held. The clean-up would get the few left beside the
        // one that ran.
        let mut marked = 0;
        for id in expired {
            let job = jobs.core.store.get(id).await.unwrap().unwrap();
            marked += usize::from(job.state == JobState::Failed);
        }
        assert!(marked >= 100, "{marked}");
        let said = lines.with("expired after 0 attempts: kept as failed");
        assert_eq!(said.len(), marked);
    }
    on_every_database!(expired_jobs_in_front_of_a_queue_are_marked_by_the_look);

    // Two instances whose own clocks are an hour apart. This process is the one behind; the one
    // ahead is this test binary again, run with a library that moves its clock.
    #[cfg(all(target_os = "linux", any(feature = "postgres", feature = "mysql")))]
    mod two_instances_with_clocks_an_hour_apart {
        use std::path::{Path, PathBuf};
        use std::process::Command;

        use super::*;

        // Set for the second process: the URL of the database, and when the first started it.
        const DATABASE: &str = "HWORKS_TEST_SKEW_DATABASE";
        const STARTED: &str = "HWORKS_TEST_SKEW_STARTED";

        const CLOCK: &str = r#"
    #define _GNU_SOURCE
    #include <dlfcn.h>
    #include <time.h>

    int clock_gettime(clockid_t clock, struct timespec *time) {
        static int (*real)(clockid_t, struct timespec *);
        if (!real) real = dlsym(RTLD_NEXT, "clock_gettime");
        int result = real(clock, time);
        if (result == 0 && (clock == CLOCK_REALTIME || clock == CLOCK_REALTIME_COARSE))
            time->tv_sec += 3600;
        return result;
    }
    "#;

        // What the handlers of both processes did: the job's number and who ran it.
        #[command]
        pub struct Step {
            pub number: i32,
        }

        #[command_handler]
        pub struct StepHandler {
            db: Db,
            instance: Instance,
        }

        impl CommandHandler for StepHandler {
            type Command = Step;

            async fn handle(&self, step: Step) -> Result<()> {
                let entry = Query::insert()
                    .into_table(Alias::new("ledger"))
                    .columns([Alias::new("number"), Alias::new("instance")])
                    .values_panic([step.number.into(), self.instance.0.into()])
                    .to_owned();
                self.db.execute(&entry).await?;
                // The first job runs until the gate is opened.
                while step.number == 0 && count(&self.db, "gate").await == 0 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Ok(())
            }
        }

        async fn count(db: &DatabaseConnection, table: &str) -> i64 {
            let select = format!("SELECT COUNT(*) AS n FROM {table}");
            let select = Statement::from_string(db.get_database_backend(), select);
            let row = db.query_one_raw(select).await.unwrap().unwrap();
            row.try_get("", "n").unwrap()
        }

        async fn ledger(db: &DatabaseConnection) -> Vec<(i32, String)> {
            let select = "SELECT number, instance FROM ledger ORDER BY number, instance";
            let select = Statement::from_string(db.get_database_backend(), select);
            let rows = db.query_all_raw(select).await.unwrap();
            rows.iter()
                .map(|row| {
                    let number = row.try_get("", "number").unwrap();
                    (number, row.try_get("", "instance").unwrap())
                })
                .collect()
        }

        async fn ran(db: &DatabaseConnection, number: i32, instance: &str) {
            let entry = (number, instance.to_owned());
            until(async || ledger(db).await.contains(&entry)).await;
        }

        fn app(url: &str, instance: &'static str, concurrency: usize) -> App {
            App::new()
                .without_discovery()
                .service(Instance(instance))
                .command_handler::<StepHandler>()
                .database(url)
                .migrate_on_start()
                .jobs(quick(50, 30_000).max_concurrency(concurrency))
        }

        fn seconds_since_1970() -> u64 {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
        }

        // Builds the library that puts a process's clock an hour ahead.
        fn moved_clock(folder: &Path) -> PathBuf {
            let (source, library) = (folder.join("clock.c"), folder.join("clock.so"));
            std::fs::write(&source, CLOCK).unwrap();
            let built = Command::new("cc")
                .args(["-shared", "-fPIC", "-o"])
                .args([&library, &source])
                .arg("-ldl")
                .status()
                .expect("a C compiler named `cc`");
            assert!(built.success());
            library
        }

        async fn behind(url: String) {
            let db = Database::connect(url.as_str()).await.unwrap();
            for table in [
                "ledger (number INT NOT NULL, instance VARCHAR(8) NOT NULL)",
                "gate (open INT NOT NULL)",
            ] {
                let create = format!("CREATE TABLE {table}");
                db.execute_unprepared(&create).await.unwrap();
            }
            // One job at a time, so that while it holds the first, the other instance runs.
            let here = serve(app(&url, "behind", 1)).await;
            let jobs = jobs_of(&here);
            let first = jobs.enqueue(Step { number: 0 }).await.unwrap();
            ran(&db, 0, "behind").await;

            let folder = format!("hworks-clock-{}", JobId::random().unwrap());
            let folder = std::env::temp_dir().join(folder);
            std::fs::create_dir(&folder).unwrap();
            let mut ahead = Command::new(std::env::current_exe().unwrap());
            // The same test, which finds that it is the second process.
            let test = std::thread::current().name().unwrap().to_owned();
            ahead
                .args(["--exact", &test, "--include-ignored", "--nocapture"])
                .env(DATABASE, &url)
                .env(STARTED, seconds_since_1970().to_string())
                .env("LD_PRELOAD", moved_clock(&folder));
            // On a thread of its own: this instance has to go on renewing its claim.
            let ended = tokio::task::spawn_blocking(move || ahead.output());
            let ended = ended.await.unwrap().unwrap();
            std::fs::remove_dir_all(&folder).unwrap();
            let said = String::from_utf8_lossy(&ended.stdout);
            let errors = String::from_utf8_lossy(&ended.stderr);
            assert!(ended.status.success(), "{said}\n{errors}");
            // It took nothing that this one holds, although by its clock the claim is long over.
            let so_far = [(0, "behind".to_owned()), (1, "ahead".to_owned())];
            assert_eq!(ledger(&db).await, so_far);

            // What the other one queued with no delay runs as soon as there is room for it.
            db.execute_unprepared("INSERT INTO gate VALUES (1)")
                .await
                .unwrap();
            ran(&db, 2, "behind").await;
            until(async || jobs.result::<Step>(first).await.unwrap().is_some()).await;
            let each = [(0, "behind"), (1, "ahead"), (2, "behind")];
            let each = each.map(|(number, instance)| (number, instance.to_owned()));
            assert_eq!(ledger(&db).await, each);
            let store = jobs.core.store.clone();
            assert_eq!(store.get(first).await.unwrap().unwrap().attempts, 1);
            here.shutdown().await;
            db.close().await.unwrap();
        }

        async fn ahead(url: String) {
            let started: u64 = std::env::var(STARTED).unwrap().parse().unwrap();
            let moved = seconds_since_1970() - started;
            assert!(moved >= 3600, "the clock was moved by {moved} s");
            let db = Database::connect(url.as_str()).await.unwrap();
            let there = serve(app(&url, "ahead", 2)).await;
            jobs_of(&there).enqueue(Step { number: 1 }).await.unwrap();
            // It has looked for work, and has found the other's first job held.
            ran(&db, 1, "ahead").await;
            there.shutdown().await;
            // Queued with no delay, and left to the other instance.
            let app = TestApp::new(app(&url, "ahead", 1)).await;
            app.jobs().enqueue(Step { number: 2 }).await.unwrap();
        }

        async fn run(engine: databases::Engine) {
            match std::env::var(DATABASE) {
                Ok(url) => ahead(url).await,
                Err(_) => databases::run(engine, behind).await,
            }
        }

        #[cfg(feature = "postgres")]
        #[tokio::test]
        #[ignore = "needs a C compiler and a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
        async fn postgres() {
            run(databases::Engine::Postgres).await;
        }

        #[cfg(feature = "mysql")]
        #[tokio::test]
        #[ignore = "needs a C compiler and a MySQL server: set HWORKS_TEST_MYSQL_URL"]
        async fn mysql() {
            run(databases::Engine::Mysql).await;
        }

        #[cfg(feature = "mysql")]
        #[tokio::test]
        #[ignore = "needs a C compiler and a MariaDB server: set HWORKS_TEST_MARIADB_URL"]
        async fn mariadb() {
            run(databases::Engine::MariaDb).await;
        }
    }

    #[cfg(feature = "sqlite")]
    async fn due_jobs_come_longest_ready_first_without_luck(url: String) {
        let _tables = test_app(&url).await;
        let mut options = ConnectOptions::new(url);
        // SQLite then walks backwards through what a query does not put in order.
        options.map_sqlx_sqlite_opts(|sqlite| sqlite.pragma("reverse_unordered_selects", "on"));
        let db = Database::connect(options).await.unwrap();
        let store: &dyn DynJobStore = &DatabaseStore::new(db.clone());
        let mut ids = [None; 3];
        for ready in [2, 0, 1] {
            let job = new_job("X", AT_ONCE, HOUR);
            ids[ready as usize] = Some(job.id);
            let id = ExactText::from(job.id.to_string());
            store.add(job).await.unwrap();
            type Column = <Entity as EntityTrait>::Column;
            let ready_at = Entity::update_many()
                .col_expr(Column::ReadyAt, Expr::value(ready))
                .filter(Column::Id.eq(id));
            ready_at.exec(&db).await.unwrap();
        }
        let due = store.due("X", 10).await.unwrap();
        let due: Vec<Option<JobId>> = due.iter().map(|job| Some(job.id)).collect();
        assert_eq!(due, ids);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn due_jobs_come_longest_ready_first() {
        let test = due_jobs_come_longest_ready_first_without_luck;
        databases::run(databases::Engine::Sqlite, test).await;
    }
}
