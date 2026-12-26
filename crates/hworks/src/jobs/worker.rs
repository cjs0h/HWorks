use std::collections::HashSet;
use std::fmt;
use std::future::{pending, poll_fn};
use std::panic::AssertUnwindSafe;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{Either, select};
use serde_json::Value;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::Notify;
use tokio::task::{JoinHandle, block_in_place};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
use super::database::transient;
use super::{Core, Job, JobId, JobState, Jobs, lock};
use crate::bus::JsonText;
use crate::errors::{ApiError, Result};
use crate::log;
use crate::services::Tasks;

// The most expired jobs marked in one look, and the most jobs started in one.
const BATCH: usize = 100;

// A store that takes a claim's other writes and refuses its result this many times over will not
// take it.
const REFUSALS: u32 = 4;

// How long a handler that was told to stop has before it is said that it cannot be, and how often
// that is said.
const STOPS_WITHIN: Duration = Duration::from_secs(1);
const SAID_EVERY: Duration = Duration::from_secs(60);

#[cfg(not(any(feature = "sqlite", feature = "postgres", feature = "mysql")))]
fn transient(_: &ApiError) -> bool {
    false
}

// What a statement fails with when no answer came in time.
#[derive(Debug)]
struct Unanswered(Duration);

impl fmt::Display for Unanswered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the job store gave no answer within {:?}", self.0)
    }
}

impl std::error::Error for Unanswered {}

fn unanswered(error: &ApiError) -> bool {
    error.cause().is_some_and(|cause| cause.is::<Unanswered>())
}

fn say_expired(job: &Job) {
    log::error(&format!(
        "job {} (`{}`) expired after {} attempts: kept as failed",
        job.id, job.name, job.attempts
    ));
}

// The pause after the failure numbered `failures` in a row: `first`, doubling to at most `most`.
fn growing(failures: u32, first: Duration, most: Duration) -> Duration {
    (first * (1 << failures.saturating_sub(1).min(9))).min(most)
}

// The delay after the attempt numbered `attempts`: 1 second, doubling to at most 5 minutes.
pub(super) fn retry_delay(attempts: u32) -> Duration {
    let doubled = 1 << attempts.saturating_sub(1).min(9);
    Duration::from_secs(doubled).min(Duration::from_secs(5 * 60))
}

pub(super) struct Claimed {
    id: JobId,
    queue: String,
    stop: CancellationToken,
    // Its handler is gone, and only its outcome is still to be stored.
    ran: bool,
}

// A job's place among those claimed here, from just before its claim until its outcome is
// stored. It takes a slot of its queue only until its handler is gone.
struct Slot {
    core: Arc<Core>,
    token: String,
    queue: String,
    stop: CancellationToken,
}

impl Slot {
    fn hold(core: &Arc<Core>, token: String, id: JobId, queue: &str) -> Self {
        let stop = CancellationToken::new();
        let claimed = Claimed {
            id,
            queue: queue.to_owned(),
            stop: stop.clone(),
            ran: false,
        };
        lock(&core.running).insert(token.clone(), claimed);
        Self {
            core: core.clone(),
            token,
            queue: queue.to_owned(),
            stop,
        }
    }

    // Only a job that ran wakes its queue: after a claim that came to nothing, that would have
    // the queue look again and again.
    fn free(&self) {
        if let Some(claimed) = lock(&self.core.running).get_mut(&self.token) {
            claimed.ran = true;
        }
        self.core.wake(&self.queue);
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        lock(&self.core.running).remove(&self.token);
    }
}

impl Core {
    // Stops the job here, if this instance is running it.
    pub(super) fn stop(&self, id: JobId) {
        for claimed in lock(&self.running).values() {
            if claimed.id == id {
                claimed.stop.cancel();
            }
        }
    }

    // No statement of a worker's is waited for longer than the limit: one that gets no answer has
    // failed, and what is tried next takes another connection.
    async fn ask<T>(&self, statement: impl Future<Output = Result<T>>) -> Result<T> {
        self.ask_sending(0, statement).await
    }

    // As `ask`, for a statement that sends `bytes` of a job's result. The time that takes is not
    // the store's silence, so each MiB of them adds a second.
    async fn ask_sending<T>(
        &self,
        bytes: usize,
        statement: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let limit = self.settings.timing.answer + Duration::from_secs(bytes as u64 >> 20);
        match timeout(limit, guarded(statement)).await {
            Ok(answer) => answer,
            Err(_) => Err(ApiError::internal(Unanswered(limit))),
        }
    }

    // Whether to log this failure. Those for want of an answer are logged at most once a second,
    // however many statements wait for one.
    fn may_say(&self, error: &ApiError) -> bool {
        if !unanswered(error) {
            return true;
        }
        let mut said = lock(&self.said_unanswered);
        if said.is_some_and(|at| at.elapsed() < Duration::from_secs(1)) {
            return false;
        }
        *said = Some(Instant::now());
        true
    }

    // A renewal or an outcome that failed, `None` for one that got no answer in time. If that
    // was for want of a database connection, this is said, at most once a minute.
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    fn say_if_starved(&self, error: Option<&ApiError>) {
        let Some(most) = self.database().and_then(|store| store.starved(error)) else {
            return;
        };
        let mut said = lock(&self.said_starved);
        if said.is_some_and(|at| at.elapsed() < SAID_EVERY) {
            return;
        }
        *said = Some(Instant::now());
        drop(said);
        let running = lock(&self.running);
        let running = running.values().filter(|claimed| !claimed.ran).count();
        log::error(&format!(
            "the job store got no database connection: the pool has {most} connections, and \
             {running} jobs are running here. The pool has to be larger than the number of jobs \
             that hold a connection at once"
        ));
    }

    #[cfg(not(any(feature = "sqlite", feature = "postgres", feature = "mysql")))]
    fn say_if_starved(&self, _: Option<&ApiError>) {}

    // The jobs of one queue whose handlers are here, and how many outcomes are still to be
    // stored.
    fn running_in(&self, queue: &str) -> (Vec<JobId>, usize) {
        let running = lock(&self.running);
        let here = running.values().filter(|claimed| claimed.queue == queue);
        let (ran, running): (Vec<_>, Vec<_>) = here.partition(|claimed| claimed.ran);
        (
            running.iter().map(|claimed| claimed.id).collect(),
            ran.len(),
        )
    }
}

fn cause(error: &ApiError) -> String {
    let status = error.status();
    let Some(cause) = error.cause() else {
        return status.to_string();
    };
    match crate::bus::json_fault(error) {
        Some(fault) => format!("{status}: JSON {fault}"),
        None => format!("{status}: {cause}"),
    }
}

// What the bus says of a payload that is not the command's. It goes on to say what kind of
// mistake it is, and quotes nothing either.
fn unreadable(name: &str) -> String {
    format!("the payload is not a valid `{name}`")
}

fn is_unreadable(name: &str, error: &ApiError) -> bool {
    let unreadable = unreadable(name);
    let said = error.detail().filter(|_| error.cause().is_none());
    said.is_some_and(|said| said.starts_with(&unreadable))
}

// A store of the application's own may panic.
async fn guarded<T>(step: impl Future<Output = Result<T>>) -> Result<T> {
    let step = AssertUnwindSafe(step).catch_unwind().await;
    step.unwrap_or_else(|_| Err(ApiError::internal("the job store panicked")))
}

// The workers of a served application: one for each command, and one for the clean-up.
pub(super) async fn work(jobs: Jobs, tasks: Tasks) {
    let names = jobs.bus.sendable();
    if names.is_empty() {
        return;
    }
    for name in names {
        let wake = Arc::new(Notify::new());
        lock(&jobs.core.wakes).insert(name, wake.clone());
        tasks.spawn(queue(jobs.clone(), name, wake, tasks.clone()));
    }
    clean_up(jobs, tasks).await;
}

async fn queue(jobs: Jobs, name: &'static str, wake: Arc<Notify>, tasks: Tasks) {
    let poll = jobs.core.settings.timing.poll;
    let mut stopping = pin!(tasks.stopping());
    let mut failures = 0;
    while !tasks.is_stopping() {
        let taken = AssertUnwindSafe(jobs.take(name, &tasks));
        match taken.catch_unwind().await {
            Ok(Ok(())) => failures = 0,
            Ok(Err(error)) => {
                failures += 1;
                if jobs.core.may_say(&error) {
                    let why = cause(&error);
                    log::error(&format!("the job queue `{name}` could not be read: {why}"));
                }
            }
            Err(_) => {
                failures += 1;
                log::error(&format!("the job store panicked in the queue `{name}`"));
            }
        }
        // After a failure nothing wakes it early, or every job queued would have it try again.
        if failures > 0 {
            let pause = pin!(sleep(growing(failures, poll * 2, poll * 30)));
            select(pause, stopping.as_mut()).await;
        } else {
            let woken = pin!(wake.notified());
            let rested = pin!(sleep(poll));
            select(select(woken, rested), stopping.as_mut()).await;
        }
    }
}

async fn clean_up(jobs: Jobs, tasks: Tasks) {
    let timing = jobs.core.settings.timing;
    let mut cleaned: Option<Instant> = None;
    let mut stopping = pin!(tasks.stopping());
    let mut failures = 0;
    while !tasks.is_stopping() {
        let pass = async {
            if cleaned.is_none_or(|at| at.elapsed() >= timing.cleanup) {
                let mut removed = 0;
                loop {
                    match jobs.core.ask(jobs.core.store.remove()).await? {
                        0 => break,
                        some => removed += some,
                    }
                    // So that a writer waiting for a SQLite file gets its turn.
                    sleep(Duration::from_millis(10)).await;
                }
                if removed > 0 {
                    log::info(&format!("removed {removed} finished and expired jobs"));
                }
                cleaned = Some(Instant::now());
            }
            jobs.expire().await
        };
        // A long clean-up does not hold up a shutdown.
        let pass = pin!(AssertUnwindSafe(pass).catch_unwind());
        match select(pass, stopping.as_mut()).await {
            Either::Left((Ok(Ok(())), _)) => failures = 0,
            Either::Left((Ok(Err(error)), _)) => {
                failures += 1;
                if jobs.core.may_say(&error) {
                    let why = cause(&error);
                    log::error(&format!("the jobs could not be cleaned up: {why}"));
                }
            }
            Either::Left((Err(_), _)) => {
                failures += 1;
                log::error("the job store panicked while the jobs were cleaned up");
            }
            Either::Right(_) => return,
        }
        let pause = growing(failures.max(1), timing.poll * 5, timing.poll * 60);
        select(pin!(sleep(pause)), stopping.as_mut()).await;
    }
}

impl Jobs {
    // Marks the jobs that expired before they succeeded.
    pub(super) async fn expire(&self) -> Result<()> {
        let (core, store) = (&self.core, &self.core.store);
        // One job that cannot be marked does not keep the others waiting; a second one ends it.
        let mut failed = None;
        loop {
            let overdue = core.ask(store.overdue(BATCH)).await?;
            let mut expired = 0;
            for job in &overdue {
                match core.ask(store.expire(job.id)).await {
                    Ok(true) => {
                        expired += 1;
                        say_expired(job);
                    }
                    Ok(false) => {}
                    Err(error) if failed.is_none() => failed = Some(error),
                    Err(error) => return Err(error),
                }
            }
            if overdue.len() < BATCH || expired == 0 {
                return failed.map_or(Ok(()), Err);
            }
        }
    }

    // Claims what is due in one queue, no more than it has free slots for, and starts it.
    pub(super) async fn take(&self, name: &str, tasks: &Tasks) -> Result<()> {
        let limit = self.core.concurrency(name);
        // Jobs that `due` offers and that cannot be started here now.
        let mut passed = HashSet::new();
        // One job whose statement failed hides none behind it; a second one ends the look.
        let (mut failed, mut any) = (None, false);
        // Expired jobs were in the way: they are cleared many at a time.
        let mut clearing = false;
        while !tasks.is_stopping() {
            let (running, unstored) = self.core.running_in(name);
            // Outcomes that cannot be stored must not pile up without end.
            let free = if unstored < limit.saturating_add(BATCH) {
                limit.saturating_sub(running.len()).min(BATCH)
            } else {
                0
            };
            if free == 0 {
                break;
            }
            // More than the free slots only by what is passed over, so that it hides no job
            // behind it.
            let asked = if clearing { BATCH } else { free } + passed.len();
            let due = self.core.ask(self.core.store.due(name, asked)).await?;
            let full = due.len() >= asked;
            // Those the store found expired, and has marked.
            let (expired, due): (Vec<_>, Vec<_>) = due
                .into_iter()
                .partition(|job| job.state == JobState::Failed);
            expired.iter().for_each(say_expired);
            clearing |= !expired.is_empty();
            any |= !expired.is_empty();
            let before = passed.len();
            let mut started = 0;
            for job in due {
                let id = job.id;
                if passed.contains(&id) {
                    continue;
                }
                if running.contains(&id) {
                    passed.insert(id);
                    continue;
                }
                // Nothing holds a job that is due, so this claim ended with nothing stored.
                let done = if let Some(owner) = job.owner.clone() {
                    self.lapsed(&job, &owner, tasks).await.map(|()| false)
                } else if started == free || tasks.is_stopping() {
                    break;
                } else {
                    let start = self.start(name, job, tasks).await;
                    start.map(|run| run.is_some())
                };
                match done {
                    Ok(true) => {
                        started += 1;
                        any = true;
                    }
                    // Another instance has it, or it was one to give back.
                    Ok(false) => {
                        passed.insert(id);
                    }
                    Err(error) if failed.is_none() => {
                        failed = Some(error);
                        passed.insert(id);
                    }
                    Err(error) => return Err(error),
                }
            }
            // Ask again only while there may be more behind what was offered, and this look got
            // somewhere.
            let stuck = started == 0 && expired.is_empty() && passed.len() == before;
            if !full || stuck || passed.len() >= BATCH {
                break;
            }
        }
        match failed {
            None => Ok(()),
            // Nothing came of this look.
            Some(error) if !any => Err(error),
            Some(error) => {
                if self.core.may_say(&error) {
                    let why = cause(&error);
                    log::error(&format!("a job of `{name}` could not be taken: {why}"));
                }
                Ok(())
            }
        }
    }

    // A claim that ended with nothing stored, as of an instance that died or lost its store: a
    // try that came to nothing, so the job waits like any that failed.
    pub(super) async fn lapsed(&self, job: &Job, owner: &str, tasks: &Tasks) -> Result<()> {
        let token = JobId::random()?.to_string();
        let lease = self.core.settings.timing.lease;
        let claimed = Instant::now();
        let take_over = self.core.store.take_over(job.id, owner, &token, lease);
        if self.core.ask(take_over).await? {
            let run = Run::new(&self.core, job, &token, tasks, claimed);
            run.failed_try("ended without an outcome, as its claim ran out")
                .await?;
        }
        Ok(())
    }

    // Claims a job that was due and runs it in a task of its own; `None` if it could not be
    // claimed.
    pub(super) async fn start(
        &self,
        queue: &str,
        mut job: Job,
        tasks: &Tasks,
    ) -> Result<Option<JoinHandle<()>>> {
        let token = JobId::random()?.to_string();
        let slot = Slot::hold(&self.core, token.clone(), job.id, queue);
        // Taken before the claim is made: the claim cannot end before this moment and its length
        // have passed, whatever any clock says.
        let claimed = Instant::now();
        let lease = self.core.settings.timing.lease;
        let claim = self.core.store.claim(job.id, &token, lease);
        if !self.core.ask(claim).await? {
            return Ok(None);
        }
        job.attempts = job.attempts.saturating_add(1);
        let run = run(self.clone(), job, slot, tasks.clone(), claimed);
        Ok(Some(tasks.spawn_to_end(run)))
    }
}

enum Ended {
    Ran(Result<JsonText>),
    // By `Jobs::cancel` here.
    Cancelled,
    Lost(Lost),
    TimedOut(Duration),
    // The grace period of a shutdown ran out.
    CutOff,
}

// Why a claim is no longer this instance's.
enum Lost {
    // Cancelled elsewhere, or claimed by another instance.
    Taken,
    // It is about to end, and could not be renewed.
    Unrenewed,
}

// One run of a claimed job.
struct Run<'a> {
    core: &'a Core,
    job: &'a Job,
    token: &'a str,
    tasks: &'a Tasks,
    what: String,
    // When the claim ends by this instance's monotonic clock, which nothing sets back or forward.
    ends: Mutex<Instant>,
}

impl<'a> Run<'a> {
    // `claimed` is from before the claim was asked for.
    fn new(
        core: &'a Core,
        job: &'a Job,
        token: &'a str,
        tasks: &'a Tasks,
        claimed: Instant,
    ) -> Self {
        Self {
            core,
            job,
            token,
            tasks,
            what: format!("job {} (`{}`), attempt {}", job.id, job.name, job.attempts),
            ends: Mutex::new(claimed + core.settings.timing.lease),
        }
    }

    // How long before its claim ends a job has to stop.
    fn margin(&self) -> Duration {
        self.core.settings.timing.lease / 10
    }

    // Renews the claim, and says whether the store still has it as this instance's.
    async fn renew(&self) -> Result<bool> {
        let lease = self.core.settings.timing.lease;
        // Counted from before it was asked for, as the claim itself is.
        let sent = Instant::now();
        let renew = self.core.store.renew(self.job.id, self.token, lease);
        let renewed = self.core.ask(renew).await?;
        if renewed {
            *lock(&self.ends) = sent + lease;
        }
        Ok(renewed)
    }

    // Keeps the claim renewed, and returns only when it is lost: `Unrenewed` once no more than
    // `margin` of it is left. Without a margin it goes on for as long as the claim may still be
    // this instance's.
    async fn keep(&self, margin: Option<Duration>) -> Lost {
        let timing = self.core.settings.timing;
        let mut next = *lock(&self.ends) - timing.lease + timing.renew;
        let (mut failing, mut silent) = (false, 0);
        loop {
            let stop = margin.map(|margin| *lock(&self.ends) - margin);
            sleep_until(stop.map_or(next, |stop| next.min(stop))).await;
            if stop.is_some_and(|stop| Instant::now() >= stop) {
                return Lost::Unrenewed;
            }
            let sent = Instant::now();
            // A store that does not answer is not waited for longer than this.
            let patience = sent + timing.retry * 2;
            let patience = stop.map_or(patience, |stop| stop.min(patience));
            let renewed = timeout_at(patience, self.renew()).await;
            let renewed =
                renewed.unwrap_or_else(|_| Err(ApiError::internal(Unanswered(patience - sent))));
            let error = match renewed {
                Ok(true) => {
                    next = sent + timing.renew;
                    (failing, silent) = (false, 0);
                    continue;
                }
                Ok(false) => return Lost::Taken,
                Err(error) => error,
            };
            let no_answer = unanswered(&error);
            self.core.say_if_starved((!no_answer).then_some(&error));
            silent = if no_answer { silent + 1 } else { 0 };
            // Said once, not at each try.
            if !failing && self.core.may_say(&error) {
                let why = cause(&error);
                log::info(&format!(
                    "job {}: its claim could not be renewed, and it is tried again: {why}",
                    self.job.id
                ));
                failing = true;
            }
            next = Instant::now() + growing(silent.max(1), timing.retry, timing.renew);
        }
    }

    // Waits for a handler that has been told to stop. It runs on until it reaches an `await`, and
    // until then its claim is renewed and its place stays taken. `false` if the time given for
    // shutdown ran out first.
    async fn wait_out<T>(&self, handler: &mut JoinHandle<T>) -> bool {
        let renewed = pin!(async {
            self.keep(None).await;
            pending::<()>().await;
        });
        let said = pin!(async {
            sleep(STOPS_WITHIN).await;
            loop {
                log::error(&format!(
                    "{}: it cannot be stopped, as its handler does not reach an `await`: it keeps \
                     its claim and its place until it ends",
                    self.what
                ));
                sleep(SAID_EVERY).await;
            }
        });
        let aborted = pin!(self.tasks.aborted());
        let ended = select(handler, aborted);
        let meanwhile = select(renewed, said);
        matches!(
            select(ended, meanwhile).await,
            Either::Left((Either::Left(_), _))
        )
    }

    // A try that came to nothing: the job is tried again after the delay for its attempts, unless
    // it expires before that. `false` if it is no longer this instance's to say.
    async fn failed_try(&self, failure: &str) -> Result<bool> {
        let (id, store, what) = (self.job.id, &self.core.store, &self.what);
        // What production would wait, in a `TestApp` too.
        let backoff = retry_delay(self.job.attempts);
        let expiring = store.fail_expiring(id, self.token, backoff);
        if self.core.ask(expiring).await? {
            log::error(&format!(
                "{what} {failure}; it expires before it can be tried again: kept as failed"
            ));
            return Ok(true);
        }
        let delay = self.core.delay(self.job.attempts);
        let released = self.core.ask(store.release(id, self.token, delay)).await?;
        if released {
            let seconds = delay.as_secs();
            log::warn(&format!(
                "{what} {failure}; it is tried again in {seconds} s"
            ));
        }
        Ok(released)
    }

    async fn settle(&self, ended: Ended) {
        let (id, store, what) = (self.job.id, &self.core.store, &self.what);
        let fail = |why: Option<String>| store.fail(id, self.token, why);
        let failure = match ended {
            Ended::Ran(Ok(result)) => {
                let result = result.text().to_owned();
                let (size, limit) = (result.len(), self.core.size_limit());
                if size > limit {
                    log::error(&format!(
                        "{what}: result too large: {size} bytes, and JobSettings::size_limit \
                         allows {limit}; kept as failed"
                    ));
                    self.record(None, || fail(None)).await;
                    return;
                }
                // The one write that carries what the job made, so the one a store may refuse for
                // what it holds. The job ran, so it is not run again for that.
                let finish = || store.finish(id, self.token, result.clone());
                if self.record(Some(size), finish).await {
                    log::error(&format!(
                        "{what}: its result cannot be stored, though the job store takes other \
                         writes: kept as failed, and not run again"
                    ));
                    let why = Value::from("the result could not be stored").to_string();
                    self.record(None, || fail(Some(why.clone()))).await;
                }
                return;
            }
            // It would be no different another time.
            Ended::Ran(Err(error)) if is_unreadable(&self.job.name, &error) => {
                let why = error.detail().unwrap_or_default();
                log::error(&format!("{what} failed: {why}; kept as failed"));
                self.record(None, || fail(None)).await;
                return;
            }
            Ended::Ran(Err(error)) => format!("failed: {}", cause(&error)),
            Ended::TimedOut(limit) => format!("passed its time limit of {limit:?}"),
            Ended::Lost(Lost::Unrenewed) => "lost its claim".to_owned(),
            Ended::CutOff => {
                log::warn(&format!(
                    "{what}: cut off by the shutdown, and will run again"
                ));
                let release = || store.release(id, self.token, Duration::ZERO);
                self.record(None, release).await;
                return;
            }
            Ended::Cancelled | Ended::Lost(Lost::Taken) => return,
        };
        self.record(None, || self.failed_try(&failure)).await;
    }

    // The claim is renewed no more, so it ends, and the job is taken again.
    fn unstored(&self) {
        log::error(&format!(
            "{}: its outcome could not be stored before its claim ended, which is not renewed: \
             the job runs again",
            self.what
        ));
    }

    // An outcome that cannot be stored is tried again after the delays a failed job gets, while
    // the claim lasts and until a shutdown's grace period ends: or the job would run again. `true`
    // if the store refuses it, which is asked only of the one write that carries a result, of
    // `result` bytes.
    async fn record<F: Future<Output = Result<bool>>>(
        &self,
        result: Option<usize>,
        step: impl Fn() -> F,
    ) -> bool {
        let what = &self.what;
        let mut aborted = pin!(self.tasks.aborted());
        let (mut refused, mut silent) = (0, false);
        for failures in 1.. {
            if Instant::now() >= *lock(&self.ends) {
                self.unstored();
                return false;
            }
            let passing = match self.core.ask_sending(result.unwrap_or(0), step()).await {
                Ok(true) => return false,
                // A try that got no answer may have been carried out all the same.
                Ok(false) if silent => {
                    log::warn(&format!(
                        "{what}: an earlier try to store the outcome, which got no answer, did \
                         it, or the job was cancelled or claimed elsewhere"
                    ));
                    return false;
                }
                Ok(false) => {
                    log::warn(&format!(
                        "{what}: the job was cancelled or claimed elsewhere meanwhile, so this \
                         run changes nothing"
                    ));
                    return false;
                }
                Err(error) => {
                    let no_answer = unanswered(&error);
                    silent |= no_answer;
                    if self.core.may_say(&error) {
                        let why = cause(&error);
                        log::error(&format!("{what}: the outcome could not be stored: {why}"));
                    }
                    self.core.say_if_starved((!no_answer).then_some(&error));
                    no_answer || transient(&error)
                }
            };
            // A renewal is another write to the same job: while those fail too, it is the store
            // that is away, not the outcome that it will not take.
            if result.is_some() && !passing && matches!(self.renew().await, Ok(true)) {
                refused += 1;
                if refused == REFUSALS {
                    return true;
                }
            }
            let pause = pin!(sleep(retry_delay(failures)));
            if let Either::Right(_) = select(pause, aborted.as_mut()).await {
                log::error(&format!(
                    "{what}: its outcome was not stored before the shutdown"
                ));
                break;
            }
        }
        false
    }
}

// A handler may block, which tokio does not notice by itself: its timers can then go unserved, or
// every one of its threads be taken, and no claim is renewed. So it is polled as blocking code,
// before which tokio hands the thread's other work to another one. A runtime of one thread has no
// other.
async fn as_blocking<F: Future>(handler: F) -> F::Output {
    let runtime = Handle::current();
    if runtime.runtime_flavor() != RuntimeFlavor::MultiThread {
        return handler.await;
    }
    let mut handler = pin!(handler);
    poll_fn(|context| {
        block_in_place(|| {
            // Through `block_on`, or the handler would have no budget, and one that never has
            // to wait would never give its thread back to be stopped.
            runtime.block_on(poll_fn(|_| Poll::Ready(handler.as_mut().poll(context))))
        })
    })
    .await
}

// Runs one claimed job and records what became of it.
async fn run(jobs: Jobs, job: Job, slot: Slot, tasks: Tasks, claimed: Instant) {
    let core = &jobs.core;
    let run = Run::new(core, &job, &slot.token, &tasks, claimed);
    let what = &run.what;
    // Cancelled between the claim and here: it has not started, so it never does.
    if slot.stop.is_cancelled() {
        slot.free();
        return log::info(&format!("{what}: cancelled before it started"));
    }
    if Instant::now() >= *lock(&run.ends) - run.margin() {
        return log::warn(&format!(
            "{what}: not started, as claiming it took about as long as a claim lasts"
        ));
    }
    let (bus, name, payload) = (jobs.bus.clone(), job.name.clone(), job.payload.clone());
    // A task of its own, so that a handler that does not yield cannot stop the claim from
    // being renewed.
    let mut handler = tasks.spawn(as_blocking(async move {
        let payload: JsonText =
            serde_json::from_str(&payload).map_err(|_| ApiError::bad_request(unreadable(&name)))?;
        bus.send_queued_by_name(&name, payload).await
    }));
    let ended = {
        let stopped = pin!(slot.stop.cancelled());
        let lost = pin!(run.keep(Some(run.margin())));
        let limit = core.time_limit(&job.name);
        let late = pin!(async {
            match limit {
                Some(limit) => {
                    sleep(limit).await;
                    limit
                }
                None => pending().await,
            }
        });
        let ends_early = select(select(stopped, lost), late);
        match select(&mut handler, ends_early).await {
            Either::Left((Ok(Some(result)), _)) => Ended::Ran(result),
            Either::Left((Ok(None), _)) => Ended::CutOff,
            Either::Left((Err(_), _)) => {
                Ended::Ran(Err(ApiError::internal("the handler panicked")))
            }
            Either::Right((Either::Left((Either::Left(_), _)), _)) => Ended::Cancelled,
            Either::Right((Either::Left((Either::Right((why, _)), _)), _)) => Ended::Lost(why),
            Either::Right((Either::Right((limit, _)), _)) => Ended::TimedOut(limit),
        }
    };
    match ended {
        Ended::Cancelled | Ended::Lost(Lost::Taken) => log::info(&format!(
            "{what}: stopped, as the job was cancelled or another instance claimed it"
        )),
        Ended::Lost(Lost::Unrenewed) => {
            log::warn(&format!(
                "{what}: stopped, as its claim could not be renewed"
            ));
        }
        _ => {}
    }
    // Nothing is stored, and the claim is not given up, while the handler may still be running.
    if !matches!(ended, Ended::Ran(_) | Ended::CutOff) {
        handler.abort();
        if !run.wait_out(&mut handler).await {
            return log::error(&format!(
                "{what}: still running as the time given for shutdown ends; it is tried again \
                 once its claim has ended"
            ));
        }
    }
    slot.free();
    if matches!(ended, Ended::Cancelled | Ended::Lost(Lost::Taken)) {
        return;
    }
    // Nothing renews the claim any more, but for a result the store refuses. Until it ends it is
    // this instance's to write to, and an outcome that cannot be stored in that time is given up:
    // the job runs again.
    let mut settled = pin!(run.settle(ended));
    let mut until = *lock(&run.ends);
    while timeout_at(until, settled.as_mut()).await.is_err() {
        let ends = *lock(&run.ends);
        if ends == until {
            return run.unstored();
        }
        until = ends;
    }
}
