mod compare;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod database;
mod seal;
mod store;
#[cfg(test)]
mod tests;

use std::any::TypeId;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::panic::resume_unwind;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use futures_util::future::BoxFuture;
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::{Instant, sleep_until};
use tracing::Instrument;

use crate::app::{App, Model, Phase};
use crate::auth::{Principal, RequestHead};
use crate::binding::FieldKind;
use crate::database::has_database;
use crate::endpoint::{Config, Endpoint, EndpointMeta};
use crate::errors::{ApiError, BoxError, ErrorFormat, Problem, StartupError};
use crate::log;
use crate::openapi::RequiredHeaders;
use crate::pipeline::{Around, Call, Caller, Next, Progress, Runtime};
use crate::rate_limit::Limits;
use crate::response::{REPLAYED, Reply, Unread, kept_headers, read_whole};
use crate::services::walk::short_name;
use crate::services::{Startup, Tasks};

use compare::Digest;
pub(crate) use compare::same;
use seal::{Outcome, Seal};
use store::{CLAIMED_FOR, Limited, Silences, unanswered};
pub(crate) use store::{Claim, IdempotencyStore, MemoryStore, Store, Ticket};

const KEY: &str = "idempotency-key";
const LONGEST_KEY: usize = 256;
const DEFAULT_KEEP: Duration = Duration::from_secs(24 * 60 * 60);
const SHORTEST_KEEP: Duration = Duration::from_secs(1);
const LONGEST_KEEP: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);
const LARGEST_KEPT: usize = 1024 * 1024;
const SWEEP_EVERY: Duration = Duration::from_secs(60);
// How often the claim of a running request is renewed.
const RENEW_EVERY: Duration = Duration::from_secs(30);
// The pause before a renewal that failed is sent again.
const RENEW_AGAIN: Duration = Duration::from_secs(5);
// How long a claim that got no answer is still looked for once nothing was there to free.
const LOOK_FOR: Duration = Duration::from_secs(60);
// The pause before an outcome is stored, or a key freed, another time. It doubles up to the
// longest one.
const FIRST_PAUSE: Duration = Duration::from_millis(100);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

// Set on an idempotent endpoint: how long its records are kept.
#[derive(Clone, Copy)]
pub(crate) struct Idempotent(pub(crate) Duration);

impl<E: Endpoint> Config<E> {
    /// Asks for an `Idempotency-Key` and answers a repeat with the first answer, for a day.
    ///
    /// A repeat that differs from the first request is refused with a 422, and so is one whose
    /// caller has other roles, permissions or claims by then. The claims `exp`, `iat`, `nbf` and
    /// `jti`, which change with each token, count only when a field of the request takes them.
    ///
    /// A request goes on when its client has left, so that the repeat finds its answer, and does
    /// not count against the connection limits then: put `throttle` on the endpoint too. Without
    /// a database the answers are kept in memory, in each instance, and lost on restart.
    pub fn idempotent(&mut self) -> &mut Self {
        self.idempotent_for(DEFAULT_KEEP)
    }

    pub fn idempotent_for(&mut self, duration: Duration) -> &mut Self {
        let keep = Idempotent(duration.min(LONGEST_KEEP));
        if self.extensions_mut().insert(keep).is_none() {
            // The document lists the header that every request then has to send.
            self.extensions_mut()
                .get_or_default::<RequiredHeaders>()
                .add("Idempotency-Key", LONGEST_KEY);
            self.responds(409, "A request with this Idempotency-Key is still running");
            self.responds(422, "The Idempotency-Key was used for a different request");
        }
        self
    }
}

pub(crate) fn install(mut app: App) -> App {
    // Shared with the rate limiter, so that both tell clients apart alike.
    let limits = app.extensions_mut().get_or_default::<Limits>().clone();
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    let app = app.own_table_with_mysql::<database::table::Entity, database::mysql::Entity>(used);
    let running = Arc::default();
    let silences = Arc::<Silences>::default();
    let gate = Idempotency {
        limits,
        running,
        silences: silences.clone(),
        refusals: Arc::default(),
    };
    app.around(gate)
        .check(check)
        .on_start(Phase::AfterServices, |startup| async move {
            if used(startup.model()) && !startup.contains(TypeId::of::<IdempotencyStore>()) {
                startup.insert(IdempotencyStore(store(&startup)?));
            }
            if startup.is_testing() {
                startup.insert(KeptProblems::default());
            }
            Ok(())
        })
        .background(|startup| async move {
            let Ok(IdempotencyStore(store)) = startup.get::<IdempotencyStore>() else {
                return;
            };
            let store = Limited { store, silences };
            while tokio::time::timeout(SWEEP_EVERY, startup.tasks().stopping())
                .await
                .is_err()
            {
                if let Err(error) = store.sweep().await
                    && !unanswered(&error)
                {
                    log::error(&format!(
                        "expired idempotency records could not be removed: {error}"
                    ));
                }
            }
        })
}

// In the database when there is one.
fn store(startup: &Startup) -> Result<Arc<dyn Store>, StartupError> {
    let in_database = has_database(startup, "idempotency records");
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    if in_database {
        return Ok(Arc::new(database::DatabaseStore::new(startup.get()?)));
    }
    let _ = in_database;
    Ok(Arc::new(MemoryStore::default()))
}

fn used(model: &Model) -> bool {
    model.endpoints().iter().any(|e| idempotent(e))
}

pub(crate) fn idempotent(endpoint: &EndpointMeta) -> bool {
    endpoint.extensions.get::<Idempotent>().is_some()
}

fn check(model: &Model, problems: &mut Vec<String>) {
    for endpoint in model.endpoints() {
        let Some(Idempotent(keep)) = endpoint.extensions.get::<Idempotent>() else {
            continue;
        };
        let name = &endpoint.name;
        if *keep < SHORTEST_KEEP {
            problems.push(format!(
                "`{name}` keeps its idempotency records for less than a second: give \
                 idempotent_for one second or more"
            ));
        }
        if !endpoint.response.doc.storable {
            let response = short_name(endpoint.response.type_name);
            problems.push(format!(
                "`{name}` is idempotent, but its response `{response}` cannot be stored and sent \
                 again: remove idempotent() or use another response type"
            ));
        }
        for field in &endpoint.request.fields {
            let (streamed, instead) = match field.kind {
                FieldKind::Upload => ("upload", "file as an `UploadedFile`"),
                FieldKind::Raw => ("body", "body as the `UploadedFile` of a form"),
                _ => continue,
            };
            let request = short_name(endpoint.request.type_name);
            problems.push(format!(
                "`{name}` is idempotent, but the field `{}` of `{request}` streams its \
                 {streamed}, so a repeat cannot be compared: remove idempotent() or take the \
                 {instead}",
                field.name
            ));
        }
    }
}

#[derive(Clone, Default)]
struct KeptProblems(Arc<Mutex<HashMap<Digest, Box<Problem>>>>);

impl KeptProblems {
    fn keep(&self, id: Digest, problem: Option<Box<Problem>>) {
        let mut kept = locked(&self.0);
        match problem {
            Some(problem) => kept.insert(id, problem),
            None => kept.remove(&id),
        };
    }

    fn of(&self, id: Digest) -> Option<Box<Problem>> {
        locked(&self.0).get(&id).cloned()
    }
}

struct Idempotency {
    limits: Limits,
    running: Arc<Running>,
    silences: Arc<Silences>,
    // Of keys for which there was no room.
    refusals: Arc<log::Minutely>,
}

impl Around for Idempotency {
    fn applies(&self, endpoint: &EndpointMeta) -> bool {
        idempotent(endpoint)
    }

    async fn around(&self, call: Call, next: Next) -> Reply {
        let store = call.services.get::<IdempotencyStore>();
        let (Some(IdempotencyStore(store)), Some(tasks)) = (store, call.services.get::<Tasks>())
        else {
            return call.error(ApiError::internal("idempotency was not set up at start"));
        };
        let gate = Gate {
            store: Arc::new(Limited {
                store,
                silences: self.silences.clone(),
            }),
            tasks: tasks.clone(),
            problems: call.services.get(),
            running: self.running.clone(),
            refusals: self.refusals.clone(),
            limits: self.limits.clone(),
            endpoint: call.endpoint.clone(),
            head: call.head.clone(),
            principal: call.principal.clone(),
            body: call.body.clone(),
            runtime: call.runtime.clone(),
        };
        call.innermost(move |progress, pipeline| Box::pin(gate.enter(progress, pipeline)));
        let progress = call.progress.clone();
        let runtime = call.runtime.clone();
        // A task of its own: a client that goes away does not stop the request, and shutdown
        // waits for it.
        let work = async move {
            let reply = next.run().await;
            // A hook may have answered without waiting, so `handle` must not start now.
            progress.give_up();
            reply
        };
        joined(tasks.spawn(work.in_current_span()), &runtime.error_format).await
    }
}

async fn joined(task: JoinHandle<Option<Reply>>, format: &ErrorFormat) -> Reply {
    match task.await {
        Ok(Some(reply)) => reply,
        Ok(None) => Reply::error(
            format,
            &ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "the server is shutting down",
            ),
        ),
        Err(error) => resume_unwind(error.into_panic()),
    }
}

// Stands where the endpoint's own pipeline would start, inside every hook: what a hook or a
// finisher saw of a request, it sees of its replay.
struct Gate {
    store: Arc<dyn Store>,
    tasks: Tasks,
    problems: Option<KeptProblems>,
    running: Arc<Running>,
    refusals: Arc<log::Minutely>,
    limits: Limits,
    endpoint: Arc<EndpointMeta>,
    head: Arc<RequestHead>,
    principal: Option<Arc<Principal>>,
    body: Option<Bytes>,
    runtime: Arc<Runtime>,
}

impl Gate {
    async fn enter(self, progress: Arc<Progress>, pipeline: BoxFuture<'static, Reply>) -> Reply {
        let tasks = self.tasks.clone();
        let runtime = self.runtime.clone();
        // A hook that gives up on the request drops this.
        let _abandoned = Abandoned(progress.clone());
        // A task of its own, so that nothing stops `handle` once it has started.
        let work = self.run(progress, pipeline);
        joined(tasks.spawn(work.in_current_span()), &runtime.error_format).await
    }

    async fn run(self, progress: Arc<Progress>, pipeline: BoxFuture<'static, Reply>) -> Reply {
        let (ticket, seal) = match self.ticket().await {
            Ok(ticket) => ticket,
            Err(error) => return self.error(error),
        };
        // While a request of this process has the key, no other claims it, whatever a clock
        // says.
        let held = match self.running.hold(ticket.id, ticket.request) {
            Ok(held) => held,
            Err(holder) => return self.repeat(ticket, &seal, Some(holder), &progress).await,
        };
        // Read before the claim is sent, so that it lasts at least until then, and from a clock
        // that nobody sets.
        let until = Instant::now() + CLAIMED_FOR;
        match self.store.claim(ticket).await {
            Ok(Claim::Started) => {}
            Ok(Claim::Taken) => return self.repeat(ticket, &seal, None, &progress).await,
            Ok(Claim::Full) => {
                let error = ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "there is no room for another Idempotency-Key, try again later",
                );
                return self.error(match self.refusals.due() {
                    true => error,
                    false => error.already_logged(),
                });
            }
            Err(error) if unanswered(&error) => {
                // The claim may have been made, or may yet be: giving up on it does not stop
                // its statement.
                let pending = Pending {
                    store: self.store.clone(),
                    ticket,
                    outcome: None,
                    endpoint: self.endpoint.name.clone(),
                    held: Some(held),
                    unsure: true,
                };
                pending.keep_trying(until, &self.tasks);
                return no_answer(&self.runtime.error_format);
            }
            Err(error) => return self.error(ApiError::internal(error)),
        }
        let name = self.endpoint.name.clone();
        let claim = Claimed::new(self.store.clone(), ticket, seal, name, until);
        // Asked immediately before `handle`: by then the key may be another request's.
        let ends = claim.until.clone();
        progress.require(move || match Instant::now() < *locked(&ends) {
            true => Ok(()),
            false => Err(unavailable(
                "the claim on this Idempotency-Key ended before the request could run",
            )),
        });
        let mut reply = tokio::select! {
            reply = pipeline => reply,
            () = progress.given_up() => self.error(ApiError::conflict(
                "the request was given up before it reached `handle`",
            )),
        };
        // Only a replay carries this.
        reply.headers_mut().remove(REPLAYED);
        if !progress.started() {
            claim.release(held, &self.tasks).await;
            return reply;
        }
        let format = &self.runtime.error_format;
        let (reply, outcome) = outcome(&self.endpoint.name, reply, format).await;
        if let Some(problems) = &self.problems {
            problems.keep(ticket.id, reply.problem.clone());
        }
        claim.finish(reply, outcome, held, &self.tasks).await
    }

    fn error(&self, error: ApiError) -> Reply {
        self.runtime.error(error)
    }

    async fn ticket(&self) -> Result<(Ticket, Seal), ApiError> {
        let Some(Idempotent(keep)) = self.endpoint.extensions.get::<Idempotent>() else {
            return Err(ApiError::internal("the endpoint is not idempotent"));
        };
        let key = self
            .head
            .headers
            .get(KEY)
            .and_then(|value| value.to_str().ok())
            .filter(|key| !key.is_empty() && key.len() <= LONGEST_KEY)
            .ok_or_else(|| {
                ApiError::bad_request(format!(
                    "send an Idempotency-Key header of 1 to {LONGEST_KEY} ASCII characters"
                ))
            })?;
        let user = self.principal.as_deref().map(|user| user.id().as_bytes());
        let signed_in = [u8::from(user.is_some())];
        let caller = compare::digest([&signed_in[..], user.unwrap_or_default()]);
        let fields = &self.endpoint.request.fields;
        // What `handle` answers may depend on all that is known of the caller, so a repeat has to
        // come from the same one. Only the id is part of the key and counts for the caps: a
        // retry after a change of role is refused, and does not run `handle` a second time.
        let known = self.principal.as_deref();
        let known = match known.and_then(|user| compare::standing(user, fields)) {
            Some(standing) => compare::digest([&caller[..], &standing]),
            None => caller,
        };
        // Where anyone may call, a key stands alone and the caller is compared with the rest of
        // the request. Elsewhere a key belongs to one caller.
        let scope: &[u8] = match self.endpoint.access.is_anonymous() {
            true => &[],
            false => &caller,
        };
        let endpoint = format!("{} {}", self.endpoint.method, self.endpoint.path);
        let id = compare::digest([endpoint.as_bytes(), scope, key.as_bytes()]);
        let body = self
            .body
            .as_ref()
            .ok_or_else(|| ApiError::internal("the body of an idempotent request was not read"))?;
        let sent = compare::request(&self.head, fields, body).await;
        let counted = Caller::of(self.principal.as_ref(), &self.head, &self.limits);
        let mut owner = [0; 16];
        aws_lc_rs::rand::fill(&mut owner)
            .map_err(|_| ApiError::internal("the system has no randomness"))?;
        let request = seal::fingerprint(key, &sent, &known);
        let seal = Seal::new(key, id, request, known)
            .map_err(|_| ApiError::internal("no key for the stored outcome could be derived"))?;
        let ticket = Ticket {
            id,
            caller: counted.digest(),
            site: user.is_none().then(|| counted.sharing().digest()),
            request,
            owner,
            keep: *keep,
        };
        Ok((ticket, seal))
    }

    // The answer to a request whose key is taken. `holder` is what a request of this process
    // that has the key sent, which counts where the store shows no record.
    async fn repeat(
        &self,
        ticket: Ticket,
        seal: &Seal,
        holder: Option<Digest>,
        progress: &Progress,
    ) -> Reply {
        let found = match self.store.find(ticket.id).await {
            Ok(found) => found,
            Err(error) if unanswered(&error) => return no_answer(&self.runtime.error_format),
            Err(error) => return self.error(ApiError::internal(error)),
        };
        let sent = found.as_ref().map(|found| found.request).or(holder);
        if sent.is_some_and(|sent| !same(&sent, &ticket.request)) {
            return self.error(different());
        }
        let Some(outcome) = found.and_then(|found| found.outcome) else {
            return self.error(still_running());
        };
        // The store had no room for it.
        let outcome = match outcome.is_empty() {
            true => Some(Outcome::NotKept),
            false => seal.open(&outcome),
        };
        if outcome.is_none() {
            let endpoint = &self.endpoint.name;
            log::error(&format!(
                "a stored outcome of {endpoint} does not open, so it cannot be replayed"
            ));
        }
        // What is replayed is of a request that was handled.
        progress.start();
        let mut reply = replay(outcome, &self.runtime.error_format);
        if let (None, Some(problems)) = (&reply.problem, &self.problems) {
            reply.problem = problems.of(ticket.id);
        }
        reply.handled = true;
        reply
    }
}

// Dropped with the future a hook waits on: `handle` must not start after that.
struct Abandoned(Arc<Progress>);

impl Drop for Abandoned {
    fn drop(&mut self) {
        self.0.give_up();
    }
}

// The keys whose requests this process is running, and what each of them sent.
#[derive(Default)]
struct Running(Mutex<HashMap<Digest, Digest>>);

impl Running {
    fn keys(&self) -> MutexGuard<'_, HashMap<Digest, Digest>> {
        locked(&self.0)
    }

    // `Err` holds what the request that has the key sent.
    fn hold(self: &Arc<Self>, id: Digest, request: Digest) -> Result<Held, Digest> {
        match self.keys().entry(id) {
            Entry::Occupied(holder) => Err(*holder.get()),
            Entry::Vacant(free) => {
                free.insert(request);
                Ok(Held(self.clone(), id))
            }
        }
    }
}

struct Held(Arc<Running>, Digest);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.keys().remove(&self.1);
    }
}

// The claim of a running request, renewed for as long as this is held.
struct Claimed {
    store: Arc<dyn Store>,
    ticket: Ticket,
    seal: Seal,
    endpoint: String,
    // When the claim ends if it is not renewed again.
    until: Arc<Mutex<Instant>>,
    renewal: AbortHandle,
}

impl Claimed {
    fn new(
        store: Arc<dyn Store>,
        ticket: Ticket,
        seal: Seal,
        endpoint: String,
        until: Instant,
    ) -> Self {
        let until = Arc::new(Mutex::new(until));
        let renewing = renew(store.clone(), ticket, endpoint.clone(), until.clone());
        Self {
            renewal: tokio::spawn(renewing.in_current_span()).abort_handle(),
            store,
            ticket,
            seal,
            endpoint,
            until,
        }
    }

    // Frees the key of a request that did not reach `handle`.
    async fn release(&self, held: Held, tasks: &Tasks) {
        // A claim that has ended may be the store's doing: the client is not made to wait for it.
        if Instant::now() >= *locked(&self.until) {
            self.renewal.abort();
            let until = Instant::now() + LONGEST_PAUSE;
            return self.pending(None, held).keep_trying(until, tasks);
        }
        self.settle(None, held, tasks).await;
    }

    async fn finish(&self, mut reply: Reply, outcome: Outcome, held: Held, tasks: &Tasks) -> Reply {
        reply.handled = true;
        let sealed = self.sealed(outcome);
        // `handle` has run: from here on the key is not freed for a second run.
        self.settle(Some(sealed), held, tasks).await;
        reply
    }

    // Stores the outcome, or with none frees the key. The client does not wait for more than one
    // attempt: after a failure it has its answer while the others are made.
    async fn settle(&self, outcome: Option<Bytes>, held: Held, tasks: &Tasks) {
        // From here on the claim ends by itself, whatever becomes of the attempts.
        self.renewal.abort();
        let mut pending = self.pending(outcome, held);
        let Err(error) = pending.attempt().await else {
            return;
        };
        if !unanswered(&error) {
            log::warn(&format!("{}, trying again: {error}", pending.failure()));
        }
        pending.keep_trying(*locked(&self.until), tasks);
    }

    fn pending(&self, outcome: Option<Bytes>, held: Held) -> Pending {
        Pending {
            store: self.store.clone(),
            ticket: self.ticket,
            outcome,
            endpoint: self.endpoint.clone(),
            held: Some(held),
            unsure: false,
        }
    }

    // What the store is given, which is what the size limits count.
    fn sealed(&self, outcome: Outcome) -> Bytes {
        let endpoint = &self.endpoint;
        let mut sealed = self.seal.seal(&outcome);
        if let Ok(bytes) = &sealed
            && bytes.len() > LARGEST_KEPT
        {
            sealed = self.seal.seal(&too_large(endpoint, bytes.len() as u64));
        }
        // With nothing stored a retry is told only that the request was completed.
        sealed.unwrap_or_else(|_| {
            log::error(&format!("an outcome of {endpoint} could not be sealed"));
            Bytes::new()
        })
    }
}

impl Drop for Claimed {
    fn drop(&mut self) {
        self.renewal.abort();
    }
}

// What is left to do with a claim: of a request that has ended, or one that got no answer.
struct Pending {
    store: Arc<dyn Store>,
    ticket: Ticket,
    // The sealed outcome to store. With none the key is to be freed.
    outcome: Option<Bytes>,
    endpoint: String,
    // No other request of this process takes the key before this is done with it.
    held: Option<Held>,
    // Of a claim that got no answer: its statement may still run, so finding nothing to free is
    // not the end of it.
    unsure: bool,
}

impl Pending {
    // `false`: nothing was there to free, but the claim may yet be made.
    async fn attempt(&mut self) -> Result<bool, BoxError> {
        let Some(outcome) = &self.outcome else {
            if !self.store.release(self.ticket).await? && self.unsure {
                // The key is not kept from this process's own requests any longer.
                self.held = None;
                return Ok(false);
            }
            return Ok(true);
        };
        if !self.store.finish(self.ticket, outcome.clone()).await? {
            let endpoint = &self.endpoint;
            log::error(&format!(
                "a claim of {endpoint} was lost, so the outcome of its request is not stored"
            ));
        }
        Ok(true)
    }

    // Tries until it is done, in a task that the server waits for.
    fn keep_trying(mut self, until: Instant, tasks: &Tasks) {
        let cut_off = tasks.aborted();
        let retries = async move {
            let why = tokio::select! {
                last = self.retry(until) => match last {
                    Ok(()) => return,
                    Err(error) => error.to_string(),
                },
                () = cut_off => "the server stopped".to_owned(),
            };
            // Without it, nothing was found to hold the key.
            if self.held.is_some() {
                let failure = self.failure();
                log::error(&format!("{failure} while it was claimed: {why}"));
            }
        };
        // Not cut off silently: a key left claimed has to be logged.
        tasks.spawn_to_end(retries.in_current_span());
    }

    // Until the claim ends. The error is that of the last attempt.
    async fn retry(&mut self, until: Instant) -> Result<(), BoxError> {
        let mut pause = FIRST_PAUSE;
        let mut nothing_since = None;
        loop {
            sleep_until(until.min(Instant::now() + pause)).await;
            pause = (pause * 2).min(LONGEST_PAUSE);
            match self.attempt().await {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    let since = *nothing_since.get_or_insert_with(Instant::now);
                    if Instant::now() >= until.min(since + LOOK_FOR) {
                        return Ok(());
                    }
                }
                Err(error) if Instant::now() >= until => return Err(error),
                Err(_) => {}
            }
        }
    }

    fn failure(&self) -> String {
        let endpoint = &self.endpoint;
        match self.outcome {
            Some(_) => format!("an outcome of {endpoint} could not be stored"),
            None => format!("a key of {endpoint} could not be freed"),
        }
    }
}

// So that no other instance takes over a key while its request still runs.
async fn renew(
    store: Arc<dyn Store>,
    ticket: Ticket,
    endpoint: String,
    until: Arc<Mutex<Instant>>,
) {
    let mut pause = RENEW_EVERY;
    loop {
        tokio::time::sleep(pause).await;
        let renewed_until = Instant::now() + CLAIMED_FOR;
        match store.renew(ticket).await {
            Ok(true) => {
                *locked(&until) = renewed_until;
                pause = RENEW_EVERY;
            }
            Ok(false) => return,
            Err(error) => {
                if !unanswered(&error) {
                    log::error(&format!(
                        "a claim of {endpoint} could not be renewed: {error}"
                    ));
                }
                // Soon while the claim lives. After that at the usual pace, which still holds a
                // key that no other request has taken.
                pause = match Instant::now() < *locked(&until) {
                    true => RENEW_AGAIN,
                    false => RENEW_EVERY,
                };
            }
        }
    }
}

// What these locks guard is whole after every change, so a panic elsewhere spoils nothing.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn still_running() -> ApiError {
    ApiError::conflict("a request with this Idempotency-Key is still running")
        .with_header(RETRY_AFTER, HeaderValue::from_static("1"))
}

fn unavailable(why: &str) -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, why)
        .with_header(RETRY_AFTER, HeaderValue::from_static("1"))
}

// Not by way of `Gate::error`, which would log what the time limit has logged.
fn no_answer(format: &ErrorFormat) -> Reply {
    let error = unavailable("the Idempotency-Key could not be checked in time, try again");
    Reply::error(format, &error)
}

fn different() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "this Idempotency-Key was used for a different request",
    )
}

// The reply to send, and what a retry gets. A body not known to be too large is read here: a
// stream, or one that says less than it holds.
async fn outcome(endpoint: &str, reply: Reply, format: &ErrorFormat) -> (Reply, Outcome) {
    if let Some(length) = reply.length()
        && length > LARGEST_KEPT as u64
    {
        return (reply, too_large(endpoint, length));
    }
    let reply = match read_whole(reply.into_response(), LARGEST_KEPT).await {
        Ok(reply) => reply,
        Err(Unread::NotKept(why)) => {
            log::error(&format!(
                "the response of {endpoint} cannot be stored, so a retry is told only that the \
                 request was completed: {why}"
            ));
            let reply = Reply::error(format, &ApiError::internal(why));
            return (reply, Outcome::NotKept);
        }
        // `handle` has run: a body that cannot be read makes the outcome a 500, which is stored.
        Err(Unread::Broken(why)) => {
            log::error(&format!(
                "the response of {endpoint} cannot be stored, which an idempotent endpoint \
                 needs: {why}"
            ));
            Reply::error(format, &ApiError::internal(why))
        }
    };
    let outcome = Outcome::Response {
        status: reply.status(),
        headers: kept_headers(reply.headers()),
        body: reply.body().cloned().unwrap_or_default(),
    };
    (reply, outcome)
}

fn too_large(endpoint: &str, size: u64) -> Outcome {
    log::warn(&format!(
        "a response of {endpoint} is {size} bytes, over the {LARGEST_KEPT} kept: a retry is told \
         that the request was completed"
    ));
    Outcome::NotKept
}

// `None`: the record does not open, which makes a failure of its own.
fn replay(outcome: Option<Outcome>, format: &ErrorFormat) -> Reply {
    let mut reply = match outcome {
        Some(Outcome::Response {
            status,
            headers,
            body,
        }) => Reply::new(status, headers, body),
        Some(Outcome::NotKept) => completed_but_not_kept(format),
        None => {
            let error = ApiError::internal("the stored outcome does not open");
            Reply::error(format, &error)
        }
    };
    reply.headers_mut().insert(
        HeaderName::from_static(REPLAYED),
        HeaderValue::from_static("true"),
    );
    reply
}

// `ApiError` leaves the detail out of a 500, and this one is written for the client.
fn completed_but_not_kept(format: &ErrorFormat) -> Reply {
    let error = ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "");
    let mut problem = error.problem();
    problem.detail = Some(
        "the request was completed, but its response was not kept and cannot be replayed".into(),
    );
    Reply::problem(format, &error, problem)
}
