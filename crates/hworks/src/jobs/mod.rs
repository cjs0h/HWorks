#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod database;
mod id;
mod memory;
mod settings;
mod store;
mod testing;
#[cfg(test)]
mod tests;
mod worker;

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
use std::any::Any;
use std::any::TypeId;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::http::StatusCode;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
use sea_orm::DatabaseTransaction;
use serde_json::error::Category;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::app::{App, Model, Phase};
use crate::bus::seams::catalog;
use crate::bus::{Bus, Command};
use crate::database::{database_is_set, has_database};
use crate::errors::{ApiError, BoxError, Result, StartupError};
use crate::log;
use crate::services::Startup;
use crate::services::walk::short_name;

pub use id::JobId;
pub use settings::{JobOptions, JobSettings};
use settings::{Limits, Waits};
use store::DynJobStore;
pub use store::{Job, JobState, JobStore, NewJob};

const EXPIRY: Duration = Duration::from_secs(4 * 60 * 60);

// The most bytes of a payload or a result, unless `JobSettings::size_limit` says otherwise.
const SIZE_LIMIT: usize = 1024 * 1024;

const SHORTEST_CRASH_WAIT: Duration = Duration::from_secs(30);
const LONGEST_CRASH_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone)]
pub struct Jobs {
    core: Arc<Core>,
    bus: Bus,
}

struct Core {
    store: Arc<dyn DynJobStore>,
    settings: JobSettings,
    processors: usize,
    // To wake the worker of a queue, by the command's name.
    wakes: Mutex<HashMap<&'static str, Arc<Notify>>>,
    // The jobs this instance is running, by the token of each claim.
    running: Mutex<HashMap<String, worker::Claimed>>,
    // When it was last said that the store got no database connection.
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    said_starved: Mutex<Option<Instant>>,
    // And that it gave a statement no answer.
    said_unanswered: Mutex<Option<Instant>>,
    // What was queued; only in a `TestApp`, as in a served application it would grow without end.
    queued: Option<Mutex<Vec<Queued>>>,
}

struct Queued {
    command: TypeId,
    payload: String,
    // Set when it was queued in a transaction, which may never commit.
    in_transaction: Option<JobId>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Core {
    fn limits(&self, name: &str) -> Option<&Limits> {
        let mut all = self.settings.limits.iter();
        all.find(|limits| limits.command.name == name)
    }

    fn waits(&self, name: &str) -> Option<&Waits> {
        let mut all = self.settings.waits.iter();
        all.find(|waits| waits.command.name == name)
    }

    fn concurrency(&self, name: &str) -> usize {
        self.limits(name)
            .map(|limits| limits.concurrency)
            .or(self.settings.max_concurrency)
            .unwrap_or(self.processors)
    }

    fn time_limit(&self, name: &str) -> Option<Duration> {
        self.limits(name)
            .map(|limits| limits.time_limit)
            .or(self.settings.time_limit)
    }

    // The store, if jobs are kept in the database.
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    fn database(&self) -> Option<&database::DatabaseStore> {
        let store: &dyn Any = &*self.store;
        store.downcast_ref()
    }

    fn size_limit(&self) -> usize {
        self.settings.size_limit.unwrap_or(SIZE_LIMIT)
    }

    // How long a job of this command lasts when nobody says: long enough for every wait it has.
    fn expiry(&self, name: &str) -> Duration {
        let waits = self.waits(name).map(Waits::total);
        EXPIRY.saturating_add(waits.unwrap_or_default())
    }

    // What production waits before a job that failed is due again.
    fn backoff(&self, job: &Job) -> Duration {
        match self.waits(&job.name) {
            Some(waits) => waits.after(job.attempts),
            None => worker::retry_delay(job.attempts),
        }
    }

    // Before a failed job is due again: at once in a `TestApp`, so that no test has to sleep.
    fn delay(&self, job: &Job) -> Duration {
        match self.queued {
            Some(_) => Duration::ZERO,
            None => self.backoff(job),
        }
    }

    fn wake(&self, name: &str) {
        if let Some(wake) = lock(&self.wakes).get(name) {
            wake.notify_one();
        }
    }
}

impl Jobs {
    pub async fn enqueue<C: Command>(&self, command: C) -> Result<JobId> {
        self.enqueue_with(command, JobOptions::new()).await
    }

    pub async fn enqueue_with<C: Command>(&self, command: C, options: JobOptions) -> Result<JobId> {
        let job = self.checked(command, options)?;
        let (id, record) = (job.id, self.record::<C>(&job, None));
        self.core.store.add(job).await?;
        self.note(record);
        self.core.wake(C::NAME);
        Ok(id)
    }

    /// Queues the job through the caller's transaction, so that it exists exactly when that
    /// commits. A worker finds it at its next look after the commit.
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    pub async fn enqueue_in<C: Command>(
        &self,
        transaction: &DatabaseTransaction,
        command: C,
    ) -> Result<JobId> {
        self.enqueue_in_with(transaction, command, JobOptions::new())
            .await
    }

    // The times in the options are counted from this call, not from the commit.
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    pub async fn enqueue_in_with<C: Command>(
        &self,
        transaction: &DatabaseTransaction,
        command: C,
        options: JobOptions,
    ) -> Result<JobId> {
        let name = C::NAME;
        let job = self.checked(command, options)?;
        let Some(store) = self.core.database() else {
            return Err(refuse(format!(
                "a `{name}` job cannot be queued in a transaction, which needs the jobs to be \
                 kept in a database: set App::database(..), and no JobSettings::store"
            )));
        };
        let (id, record) = (job.id, self.record::<C>(&job, Some(job.id)));
        if !store.add_in(transaction, job).await? {
            return Err(refuse(format!(
                "a `{name}` job was not queued: the transaction is of another database than the \
                 job store's"
            )));
        }
        self.note(record);
        Ok(id)
    }

    // The job for a command, once it has passed what every job has to.
    fn checked<C: Command>(&self, command: C, options: JobOptions) -> Result<NewJob> {
        let name = C::NAME;
        if !self.bus.can_send::<C>() {
            return Err(refuse(format!(
                "no handler for the command `{name}`: add a #[command_handler] for it"
            )));
        }
        let run_after = options.run_after.unwrap_or_default();
        let expire_after = options
            .expire_after
            .unwrap_or_else(|| self.core.expiry(name));
        if expire_after <= run_after {
            return Err(refuse(format!(
                "a `{name}` job would expire before it may run: give JobOptions::expire_after \
                 more than run_after"
            )));
        }
        let unqueued = |why: &str, error: serde_json::Error| {
            refuse(format!(
                "a `{name}` command cannot be queued, as {why}: {}",
                json_error(&error)
            ))
        };
        let payload = serde_json::to_value(&command)
            .map_err(|error| unqueued("it cannot be written as JSON", error))?
            .to_string();
        let (size, limit) = (payload.len(), self.core.size_limit());
        if size > limit {
            log::warn(&format!(
                "a `{name}` job was not queued: its payload is {size} bytes, and \
                 JobSettings::size_limit allows {limit}"
            ));
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "the job is too large to be queued",
            ));
        }
        // Read back as a worker will: what it could not send, what is nested past the parser's
        // limit, and what is no longer the command, such as a NaN stored as null, is refused.
        let read = serde_json::from_str(&payload)
            .map_err(|error| unqueued("it could not be read back", error))?;
        if let Err(error) = serde_json::from_value::<C>(read) {
            let why = format!("its JSON does not read back as `{name}`");
            return Err(unqueued(&why, error));
        }
        Ok(NewJob {
            id: JobId::random()?,
            name: name.to_owned(),
            payload,
            run_after,
            expire_after,
        })
    }

    // For `queued`, which only a `TestApp` has.
    fn record<C: Command>(&self, job: &NewJob, in_transaction: Option<JobId>) -> Option<Queued> {
        self.core.queued.as_ref().map(|_| Queued {
            command: TypeId::of::<C>(),
            payload: job.payload.clone(),
            in_transaction,
        })
    }

    fn note(&self, record: Option<Queued>) {
        if let (Some(all), Some(record)) = (&self.core.queued, record) {
            lock(all).push(record);
        }
    }

    // A job that has not started never runs; a running one is stopped at an `await`.
    pub async fn cancel(&self, id: JobId) -> Result<()> {
        if self.core.store.cancel(id).await? {
            self.core.stop(id);
        }
        Ok(())
    }

    // `None` until the job has succeeded, and also for a job that was cancelled or has failed,
    // one of another command, and one that is no longer kept.
    pub async fn result<C: Command>(&self, id: JobId) -> Result<Option<C::Output>> {
        let job = self.core.store.get(id).await?;
        let result = job
            .filter(|job| job.name == C::NAME && job.state == JobState::Succeeded)
            .and_then(|job| job.result);
        let Some(result) = result else {
            return Ok(None);
        };
        serde_json::from_str(&result).map(Some).map_err(|error| {
            ApiError::internal(format!(
                "the stored result of the `{}` job {id} cannot be read: {}",
                C::NAME,
                json_error(&error)
            ))
        })
    }
}

// What serde says can quote a payload or a result, so of an error about one only the kind is said,
// and where it is, if it is anywhere.
fn json_error(error: &serde_json::Error) -> String {
    let kind = match error.classify() {
        Category::Io => "an input or output",
        Category::Syntax => "a syntax",
        Category::Data => "a data",
        Category::Eof => "an end of input",
    };
    match error.line() {
        0 => format!("{kind} error"),
        line => format!("{kind} error at line {line} column {}", error.column()),
    }
}

fn refuse(why: String) -> ApiError {
    log::error(&why);
    ApiError::internal(why)
}

impl fmt::Debug for Jobs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Jobs")
    }
}

// hworks' table is for the store in use, and only an application that can queue a job or has
// set up its jobs has a use for it.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
fn needs_table(model: &Model) -> bool {
    match model.extensions().get::<JobSettings>() {
        Some(settings) => settings.store.is_none(),
        None => {
            let queueable = catalog(model).commands.iter().any(|c| !c.streams);
            // A command that another application handles is queued here all the same.
            #[cfg(feature = "remote")]
            let queueable = queueable || crate::remote::remote_commands(model).next().is_some();
            queueable
        }
    }
}

fn store_for(startup: &Startup) -> Result<Arc<dyn DynJobStore>, StartupError> {
    let database = database_is_set(startup);
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    if database {
        let db = startup.get::<crate::database::Db>()?;
        return Ok(Arc::new(database::DatabaseStore::new(db)));
    }
    let _ = database;
    Ok(Arc::new(memory::MemoryStore::default()))
}

fn check(model: &Model, problems: &mut Vec<String>) {
    let Some(settings) = model.extensions().get::<JobSettings>() else {
        return;
    };
    if settings.max_concurrency == Some(0) {
        problems.push(
            "App::jobs: JobSettings::max_concurrency(0) would never run a job: give it at \
             least 1"
                .to_owned(),
        );
    }
    if let Some(wait) = settings.crash_wait
        && !(SHORTEST_CRASH_WAIT..=LONGEST_CRASH_WAIT).contains(&wait)
    {
        problems.push(format!(
            "App::jobs: JobSettings::retry_after_crash({wait:?}) is out of range: give it from \
             30 seconds to 24 hours"
        ));
    }
    let commands = catalog(model).commands;
    for limits in &settings.limits {
        let command = short_name(limits.command.type_name);
        if limits.concurrency == 0 {
            problems.push(format!(
                "App::jobs: limits_for::<{command}> gives a concurrency of 0, which would never \
                 run `{command}`: give it at least 1"
            ));
        }
    }
    for own in &settings.waits {
        let command = short_name(own.command.type_name);
        // The last one is waited again and again.
        if own.waits.last().is_none_or(Duration::is_zero) {
            problems.push(format!(
                "App::jobs: retry_waits_for::<{command}> gives no wait to go on with: end the \
                 list with one that is longer than zero"
            ));
        }
    }
    for (target, call) in settings.targets() {
        let command = short_name(target.type_name);
        if commands.iter().any(|c| c.type_id == target.id && c.streams) {
            problems.push(format!(
                "App::jobs: {call}::<{command}>: `{command}` is a streaming command, which \
                 cannot be queued: remove this {call}"
            ));
        }
    }
}

// Run once everything has started, so that a command handled elsewhere counts.
async fn when_started(startup: Startup) -> Result<(), BoxError> {
    let bus = startup.get::<Bus>()?;
    let settings = startup.model().extensions().get::<JobSettings>();
    // Asking lists jobs as kept in memory when there is no database, which is only news where
    // something can be queued.
    if settings.is_none_or(|settings| settings.store.is_none()) && !bus.sendable().is_empty() {
        has_database(&startup, "jobs");
    }
    // Read now, so that `enqueue_in` asks the pool for no connection while its caller holds one
    // for the transaction.
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    if needs_table(startup.model())
        && let Some(store) = startup.get::<Jobs>()?.core.database()
    {
        store.token().await?;
    }
    let problems: Vec<String> = settings
        .iter()
        .flat_map(|settings| settings.targets())
        .filter(|(target, _)| !(target.handled)(&bus))
        .map(|(target, call)| {
            let command = short_name(target.type_name);
            format!(
                "App::jobs: {call}::<{command}>: nothing handles `{command}`: add a \
                 #[command_handler] for it, or remove this {call}"
            )
        })
        .collect();
    if problems.is_empty() {
        Ok(())
    } else {
        Err(StartupError::all(problems).into())
    }
}

// Every application has jobs.
pub(crate) fn install(app: App) -> App {
    let app = app.check(check);
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    let app = app
        .own_table::<database::Entity>(needs_table)
        .own_table_filled::<database::StoreEntity>(needs_table, database::first_row);
    app.provide(Phase::BeforeServices, |startup| async move {
        let settings = startup.model().extensions().get::<JobSettings>();
        let settings = settings.cloned().unwrap_or_default();
        let store = match &settings.store {
            Some(store) => store.clone(),
            None => store_for(&startup)?,
        };
        let processors = std::thread::available_parallelism().map_or(1, |n| n.get());
        Ok(Jobs {
            core: Arc::new(Core {
                store,
                settings,
                processors,
                wakes: Mutex::default(),
                running: Mutex::default(),
                #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
                said_starved: Mutex::default(),
                said_unanswered: Mutex::default(),
                queued: startup.is_testing().then(Mutex::default),
            }),
            bus: startup.get::<Bus>()?,
        })
    })
    .on_start(Phase::AfterServices, when_started)
    .background(|startup| async move {
        // The bus from the handle keeps what it needs, unlike the one services hold.
        if let (Ok(jobs), Ok(bus)) = (startup.get::<Jobs>(), startup.get::<Bus>()) {
            worker::work(Jobs { bus, ..jobs }, startup.tasks().clone()).await;
        }
    })
}
