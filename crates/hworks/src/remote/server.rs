// The answering side: the routes of a `RemoteServer`, and the queues of the events it lists.
// The routes are added with `App::route`, so nothing but the key protects them: it is looked at
// before anything else is done with a request.

use std::any::type_name;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::convert::Infallible;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use axum::RequestExt;
use axum::body::{Body, Bytes};
use axum::extract::{RawPathParams, Request};
use axum::http::header::{AUTHORIZATION, CONNECTION, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::{MethodRouter, post};
use futures_util::{Stream, stream};
use serde::de::DeserializeOwned;
use subtle::ConstantTimeEq;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, timeout};

use super::store::{Claimed, Memory, NAMES, Noted, Reason, Store, token_ok};
use super::wire::{
    BATCH, CLAIM, COMMANDS, CONFIRM, Claim, DEPTH, Delivery, Done, Frame, KEEP_ALIVE, MARK,
    MAX_WAIT, NDJSON, QUEUED, REFUSED, RENEW, STREAMS, Ticket, bounded, cut, line, name_ok,
    subscriber_ok, unreadable,
};
use super::{RemoteServer, Served, Throttles, shared_key, step};
use crate::app::{App, Phase};
use crate::binding::{Unfit, within};
use crate::bus::seams::{at_depth, depth};
use crate::bus::{Bus, CommandStream, Event, JsonText, refused};
use crate::database::has_database;
use crate::errors::{ApiError, BoxError, ErrorFormat, StartupError};
use crate::log;
use crate::pipeline::{Arriving, read_remote};
use crate::response::Reply;
use crate::services::walk::short_name;
use crate::services::{Startup, Tasks};

// How often it is noted again that a subscriber connects: not with every claim.
const REFRESH: Duration = Duration::from_secs(10);
// How often a waiting claim looks for events that another instance queued.
const POLL: Duration = Duration::from_millis(500);
// Expired events are dropped this often, or as often as an event may live when that is less.
const SWEEP: Duration = Duration::from_secs(60);
const SOONEST_SWEEP: Duration = Duration::from_millis(100);
// The bus gives the queueing of an event 30 seconds: whatever the database does, it gets less.
const QUEUE_LIMIT: Duration = Duration::from_secs(5);
// Longer than any handler runs, or any event is kept, and short enough to add to the time.
const LONGEST_LEASE: Duration = Duration::from_secs(365 * 24 * 60 * 60);
const LONGEST_LIFE: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);
// What was removed without being confirmed is said this soon after it happened, at most.
const TELL: Duration = Duration::from_secs(1);

pub(super) struct Server {
    key: Vec<u8>,
    commands: HashMap<&'static str, Served>,
    events: BTreeSet<&'static str>,
    known: BTreeSet<String>,
    lease: Duration,
    event_life: Duration,
    unlisted: usize,
    event_size_limit: usize,
    max_body: usize,
    store: Arc<dyn Store>,
    published: Notify,
    tasks: Tasks,
    said: Throttles,
    // The failed commands, by name: those that are the server's fault, and the others.
    failing: Throttles,
    declined: Throttles,
}

pub(super) fn install(app: App, server: &Arc<RemoteServer>) -> App {
    let app = app.require_setting("RemoteServer::new (the key)", server.key.clone());
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    let app = app
        .own_table::<super::database::payloads::Entity>(publishes)
        .own_table::<super::database::events::Entity>(publishes)
        .own_table::<super::database::subscribers::Entity>(publishes);
    let declared = server.clone();
    app.provide(Phase::BeforeServices, |startup| async move {
        open(&startup, &declared).map(|()| step::RemoteServer)
    })
    .route(Method::POST, format!("{COMMANDS}{{name}}"), route(command))
    .route(
        Method::POST,
        format!("{STREAMS}{{name}}"),
        route(command_stream),
    )
    .route(
        Method::POST,
        format!("{QUEUED}{{name}}"),
        route(queued_command),
    )
    .route(Method::POST, CLAIM, route(claim))
    .route(Method::POST, RENEW, route(renew))
    .route(Method::POST, CONFIRM, route(confirm))
    .background(sweep)
}

// Whether there is anything to queue.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
fn publishes(model: &crate::app::Model) -> bool {
    super::configured(model)
        .and_then(|configured| configured.server.as_ref())
        .is_some_and(|server| !server.events.is_empty())
}

fn open(startup: &Startup, declared: &RemoteServer) -> Result<(), BoxError> {
    let key = shared_key(startup, &declared.key, "RemoteServer::new")?;
    let commands = declared.commands.iter();
    let events = declared.events.iter();
    let known: BTreeSet<String> = declared.known_subscribers.iter().cloned().collect();
    let event_life = declared.event_life.min(LONGEST_LIFE);
    let store = store(
        startup,
        !declared.events.is_empty(),
        event_life,
        declared.memory_queue_limit,
        &known,
    )?;
    let server = Arc::new(Server {
        key: key.into_bytes(),
        commands: commands
            .map(|served| (served.command.name, *served))
            .collect(),
        events: events.map(|published| published.event.name).collect(),
        known,
        lease: declared.lease.min(LONGEST_LEASE),
        event_life,
        unlisted: declared.unlisted_subscribers,
        event_size_limit: declared.event_size_limit,
        max_body: declared.max_body,
        store,
        published: Notify::new(),
        tasks: startup.tasks().clone(),
        said: Throttles::default(),
        failing: Throttles::default(),
        declined: Throttles::default(),
    });
    let bus: Bus = startup.get()?;
    for published in &declared.events {
        (published.set_tap)(&bus, server.clone())?;
    }
    startup.insert(server);
    Ok(())
}

// Every published `E` is queued from now on.
pub(super) fn queue<E: Event>(bus: &Bus, server: Arc<Server>) -> Result<(), StartupError> {
    bus.set_tap::<E>(move |payload| {
        let server = server.clone();
        // The bus runs a tap one call deeper than where the event was published.
        let depth = depth().saturating_sub(1);
        Box::pin(async move { server.publish(E::NAME, payload, depth).await })
    })
}

fn store(
    startup: &Startup,
    queues: bool,
    _life: Duration,
    memory_limit: usize,
    known: &BTreeSet<String>,
) -> Result<Arc<dyn Store>, StartupError> {
    // Asked only when there is something to queue: the answer "no" is logged.
    let _database = queues && has_database(startup, "remote event queues");
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    if _database {
        let database = super::database::Database::new(startup.get()?, _life);
        return Ok(Arc::new(database));
    }
    Ok(Arc::new(Memory::new(memory_limit, known.clone())))
}

impl Server {
    #[cfg(test)]
    pub(super) fn store(&self) -> &Arc<dyn Store> {
        &self.store
    }

    fn admit(&self, request: &Request) -> Result<(), ApiError> {
        let given = request
            .headers()
            .get(AUTHORIZATION)
            .and_then(|value| value.as_bytes().strip_prefix(b"Bearer "));
        match given.is_some_and(|given| given.ct_eq(&self.key).into()) {
            true => Ok(()),
            false => Err(ApiError::unauthorized()),
        }
    }

    // The listed command that the path names. Any other name is not found, whether or not this
    // application handles it.
    async fn served(&self, request: &mut Request) -> Result<Served, ApiError> {
        let params = request.extract_parts::<RawPathParams>().await;
        let params = params.map_err(|_| ApiError::not_found())?;
        let name = params.iter().next().map(|(_, name)| name);
        name.filter(|name| name_ok(name))
            .and_then(|name| self.commands.get(name).copied())
            .ok_or_else(ApiError::not_found)
    }

    // The events a claim asks for, each of them listed here.
    fn listed(&self, names: &[String]) -> Result<Vec<String>, ApiError> {
        let mut events = BTreeSet::new();
        for name in names {
            let listed = name_ok(name).then(|| self.events.get(name.as_str()));
            let Some(listed) = listed.flatten() else {
                let why = format!("no event `{}` is published here", cut(name));
                return Err(ApiError::new(StatusCode::NOT_FOUND, why));
            };
            events.insert(*listed);
        }
        if events.is_empty() {
            return Err(ApiError::bad_request("name at least one event"));
        }
        Ok(events.into_iter().map(str::to_owned).collect())
    }

    // Puts the event in the queue of every subscriber, or says that it could not.
    async fn publish(&self, event: &str, payload: JsonText, depth: u32) -> Result<(), ApiError> {
        let payload = payload.text();
        let (size, limit) = (payload.len(), self.event_size_limit);
        if size > limit {
            if let Some(count) = self.said.due("too large") {
                log::warn(&format!(
                    "an event `{event}` was not queued: it is {size} bytes, and \
                     RemoteServer::event_size_limit allows {limit} ({count} since the last such \
                     line)"
                ));
            }
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "the event is too large to be queued",
            ));
        }
        let queued = timeout(QUEUE_LIMIT, self.queue_for_all(event, payload, depth)).await;
        queued.unwrap_or_else(|_| {
            Err(ApiError::internal(format!(
                "`{event}` was not queued within {QUEUE_LIMIT:?}: it may still arrive"
            )))
        })
    }

    async fn queue_for_all(&self, event: &str, payload: &str, depth: u32) -> Result<(), ApiError> {
        let connected = self.store.subscribers().await;
        let mut subscribers = self.known.clone();
        for (name, asked) in connected.map_err(ApiError::internal)? {
            let asks = asked.contains(event);
            if self.known.contains(&name) {
                // From its first connection on it gets what it has ever asked for.
                if !asks {
                    subscribers.remove(&name);
                }
            } else if asks && self.unlisted > 0 {
                subscribers.insert(name);
            }
        }
        if subscribers.is_empty() {
            return Ok(());
        }
        let subscribers: Vec<String> = subscribers.into_iter().collect();
        let pushed = self
            .store
            .push(&subscribers, event, payload, depth, self.event_life)
            .await;
        self.tell(false);
        pushed.map_err(ApiError::internal)?;
        self.published.notify_waiters();
        Ok(())
    }

    fn refresh(&self) -> Duration {
        REFRESH.min(self.event_life / 4)
    }

    // Notes that `subscriber` connects and what it asks for.
    async fn note(&self, subscriber: &str, events: &[String]) -> Result<(), ApiError> {
        let refuse = |why: String| Err(ApiError::new(StatusCode::FORBIDDEN, why));
        if self.unlisted == 0 && !self.known.contains(subscriber) {
            return refuse(format!(
                "RemoteServer::max_unlisted_subscribers is 0, so `{subscriber}` is refused: add \
                 it to RemoteServer::known_subscribers"
            ));
        }
        let noted = self
            .store
            .remember(
                subscriber,
                events,
                self.refresh(),
                &self.known,
                self.unlisted,
            )
            .await
            .map_err(ApiError::internal)?;
        match noted {
            Noted::Yes => Ok(()),
            Noted::NoPlace => refuse(format!(
                "every place for a subscriber that is not known is taken (there are {}), so \
                 `{subscriber}` is refused: add it to RemoteServer::known_subscribers, or raise \
                 RemoteServer::max_unlisted_subscribers",
                self.unlisted
            )),
            Noted::TooMany => refuse(format!(
                "`{subscriber}` would have asked for more than {NAMES} event names, which is all \
                 that is remembered of a subscriber: it is refused"
            )),
        }
    }

    // Logs what was removed without being confirmed: each reason at most once a second, unless
    // `all`.
    fn tell(&self, all: bool) {
        for (reason, of) in self.store.removals().due(all) {
            log::warn(&self.removed(reason, &of));
        }
    }

    fn removed(&self, reason: Reason, of: &BTreeMap<String, u64>) -> String {
        let events: u64 = of.values().sum();
        let of = of.iter();
        let of: Vec<String> = of
            .map(|(name, count)| format!("`{}` {count}", cut(name)))
            .collect();
        let of = of.join(", ");
        match reason {
            Reason::Expired => {
                format!("removed {events} events that expired before they were confirmed: {of}")
            }
            Reason::Forgotten => format!(
                "forgot subscribers that have not connected for {:?}, and removed the {events} \
                 events that waited for them: {of}",
                self.event_life
            ),
            Reason::NoRoom => format!(
                "removed {events} of the oldest events of subscribers that are not known, which \
                 may hold half of RemoteServer::memory_queue_limit between them: {of}"
            ),
        }
    }

    // Claims events, waiting up to `wait` for the first one.
    async fn next_events(
        &self,
        subscriber: &str,
        events: &[String],
        max: usize,
        wait: Duration,
    ) -> Result<Vec<Claimed>, ApiError> {
        let deadline = Instant::now() + wait;
        loop {
            // Listening before looking, so that nothing published in between is missed.
            let mut published = std::pin::pin!(self.published.notified());
            published.as_mut().enable();
            let claimed = self.store.claim(subscriber, events, self.lease, max).await;
            self.tell(false);
            let claimed = claimed.map_err(ApiError::internal)?;
            let left = deadline.saturating_duration_since(Instant::now());
            if !claimed.is_empty() || left.is_zero() || self.tasks.is_stopping() {
                return Ok(claimed);
            }
            tokio::select! {
                () = published => {}
                () = sleep(left.min(POLL)) => {}
                () = self.tasks.stopping() => {}
            }
        }
    }
}

// Removes expired events now and then, and forgets subscribers that are gone. A claim never
// hands an expired event out, swept or not.
async fn sweep(startup: Startup) {
    let Ok(server) = startup.get::<Arc<Server>>() else {
        return;
    };
    drop(startup);
    if server.events.is_empty() {
        return;
    }
    let pause = (server.event_life / 4).clamp(SOONEST_SWEEP, SWEEP);
    let mut due = Instant::now() + pause;
    loop {
        tokio::select! {
            () = server.tasks.stopping() => return server.tell(true),
            () = sleep(pause.min(TELL)) => {}
        }
        if Instant::now() >= due {
            due = Instant::now() + pause;
            if let Err(error) = server.store.sweep().await {
                log::error(&format!("cannot remove expired events: {error}"));
            }
            // That it connects is noted no more often than this, which is allowed for.
            let quiet = server.event_life.saturating_add(server.refresh());
            if let Err(error) = server.store.forget(quiet, &server.known).await {
                log::error(&format!("cannot forget subscribers: {error}"));
            }
        }
        server.tell(false);
    }
}

// A request to one of the routes, and where the memory of its body is counted.
struct Call {
    request: Request,
    arriving: Arc<Arriving>,
}

// A POST route. Nothing of a request is read, parsed or kept before its key has been seen.
fn route<F, Fut>(handler: F) -> impl FnOnce(&Startup) -> MethodRouter + Send + 'static
where
    F: Fn(Arc<Server>, Bus, Call) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Result<Response, ApiError>> + Send + 'static,
{
    move |startup| {
        let server: Arc<Server> = startup.get().expect("the start step for remote calls ran");
        let bus: Bus = startup.get().expect("every application has a bus");
        let arriving: Arc<Arriving> = startup.get().expect("every application counts its bodies");
        post(move |request: Request| {
            let (server, bus, handler) = (server.clone(), bus.clone(), handler.clone());
            let arriving = arriving.clone();
            async move {
                if let Err(error) = server.admit(&request) {
                    return rejected(&server, request.uri(), &error);
                }
                let uri = request.uri().clone();
                let call = Call { request, arriving };
                let answer = handler(server.clone(), bus, call).await;
                answer.unwrap_or_else(|error| rejected(&server, &uri, &error))
            }
        })
    }
}

// What a route turns away gets no mark: the caller does not take it for the answer of a
// command. Anyone can cause these as often as they like, so one line a second of each kind is
// logged.
fn rejected(server: &Server, uri: &Uri, error: &ApiError) -> Response {
    let status = error.status();
    let kind = status.canonical_reason().unwrap_or("refused");
    if !refused(error)
        && let Some(count) = server.said.due(kind)
    {
        let name = uri.path().rsplit('/').next().unwrap_or_default();
        let line = failure_line(name, error);
        say(
            status,
            &format!("{line} ({count} refused since the last such line)"),
        );
    }
    let mut response = Reply::error(&ErrorFormat::default(), error).into_response();
    // The connection ends with this answer when the body was not read to its end. A caller that
    // is not told sends its next call over it, which is then lost.
    response
        .headers_mut()
        .insert(CONNECTION, HeaderValue::from_static("close"));
    response
}

// Failed calls are logged, with their name and the cause, and never what they carried: once a
// second for each command, apart for failures of this server and others, with how many there
// were. Not one the bus refused: it logs those itself.
fn report(server: &Server, name: &'static str, error: &ApiError) {
    if refused(error) {
        return;
    }
    let status = error.status();
    let said = match status.is_server_error() {
        true => &server.failing,
        false => &server.declined,
    };
    if let Some(count) = said.due(name) {
        let line = failure_line(name, error);
        say(
            status,
            &format!("{line} ({count} since the last such line)"),
        );
    }
}

// What the line says of a call that failed: with the causes, but never with what serde says of
// a payload, which quotes it. Of that, as the bus does, only the kind and the place are told.
fn failure_line(name: &str, error: &ApiError) -> String {
    let status = error.status();
    let mut message = format!("remote call `{}` failed: {status}", cut(name));
    if let Some(fault) = crate::bus::json_fault(error) {
        return bounded(format!("{message}: JSON {fault}"));
    }
    if let Some(detail) = error.detail() {
        message = format!("{message}: {detail}");
    }
    let invalid: Vec<String> = error.problem().errors.into_keys().collect();
    if !invalid.is_empty() {
        message = format!("{message}: invalid {}", invalid.join(", "));
    }
    let mut cause = error.cause().map(|cause| cause as &dyn Error);
    while let Some(current) = cause {
        message = format!("{message}: {current}");
        cause = current.source();
    }
    bounded(message)
}

fn say(status: StatusCode, line: &str) {
    match status.is_server_error() {
        true => log::error(line),
        false => log::warn(line),
    }
}

// Says so when what runs a handler is dropped before it has finished: its caller has gone.
struct Watched {
    server: Arc<Server>,
    name: Option<&'static str>,
}

impl Watched {
    fn new(server: &Arc<Server>, name: &'static str) -> Self {
        Self {
            server: server.clone(),
            name: Some(name),
        }
    }

    fn finished(&mut self) {
        self.name = None;
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        let Some(name) = self.name else {
            return;
        };
        // At a shutdown the server cuts off what is left itself.
        if !self.server.tasks.is_stopping()
            && let Some(count) = self.server.said.due(name)
        {
            log::warn(&format!(
                "the caller of `{name}` went away, so its handler was cut off ({count} since \
                 the last such line)"
            ));
        }
    }
}

fn marked(reply: Reply) -> Response {
    let mut response = reply.into_response();
    response
        .headers_mut()
        .insert(MARK, HeaderValue::from_static("1"));
    response
}

// An error must not look like a result, whatever status a handler gave it.
fn as_error(error: ApiError) -> ApiError {
    let status = error.status();
    if status.is_client_error() || status.is_server_error() {
        return error;
    }
    ApiError::internal(format!(
        "a handler answered with an error of status {status}"
    ))
}

// The answer for a command that failed, which the caller takes for the command's own.
fn failed(error: &ApiError) -> Response {
    let mut response = marked(Reply::error(&ErrorFormat::default(), error));
    if refused(error) {
        response
            .headers_mut()
            .insert(REFUSED, HeaderValue::from_static("1"));
    }
    response
}

impl Call {
    async fn body(self, server: &Server) -> Result<Bytes, ApiError> {
        read_remote(self.request, server.max_body, &self.arriving).await
    }
}

fn too_much(what: &str) -> ApiError {
    let why = format!("{what} takes too much memory or time to read: raise RemoteServer::max_body");
    ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, why)
}

async fn read<T: DeserializeOwned>(server: &Server, call: Call) -> Result<T, ApiError> {
    let what = format!("a `{}`", short_name(type_name::<T>()));
    let body = call.body(server).await?;
    within(&body, &what, server.max_body).map_err(|unfit| match unfit {
        Unfit::TooMuch => too_much(&what),
        Unfit::Invalid(error) => {
            let why = unreadable(&what, &error);
            ApiError::bad_request(format!("the body is not what this route takes: {why}"))
        }
    })
}

// The depth the caller says it made the call at. One that cannot be read is too deep.
fn depth_of(request: &Request) -> u32 {
    let Some(value) = request.headers().get(DEPTH) else {
        return 0;
    };
    let depth = value.to_str().ok().and_then(|value| value.parse().ok());
    depth.unwrap_or(u32::MAX)
}

// The command as JSON, once it is known to fit the type. The handler's own errors are passed on
// to the caller as they are, and this is not one of them.
async fn payload(server: &Server, served: Served, call: Call) -> Result<JsonText, ApiError> {
    let body = call.body(server).await?;
    let name = served.command.name;
    let invalid =
        |why: String| ApiError::bad_request(format!("the payload is not a valid `{name}`: {why}"));
    let cannot = |error: &serde_json::Error| {
        invalid(unreadable(
            &format!("a `{}`", short_name(served.command.type_name)),
            error,
        ))
    };
    (served.accepts)(&body, server.max_body).map_err(|unfit| match unfit {
        Some(Unfit::TooMuch) => too_much(&format!("this `{name}`")),
        Some(Unfit::Invalid(error)) => cannot(&error),
        None => invalid("its decoder panicked".to_owned()),
    })?;
    // It may hold more than its type has, which is not looked at.
    serde_json::from_slice(&body).map_err(|error| cannot(&error))
}

async fn command(server: Arc<Server>, bus: Bus, mut call: Call) -> Result<Response, ApiError> {
    let served = server.served(&mut call.request).await?;
    let depth = depth_of(&call.request);
    let payload = payload(&server, served, call).await?;
    let name = served.command.name;
    let mut watched = Watched::new(&server, name);
    let result = at_depth(depth, bus.send_by_name(name, payload)).await;
    watched.finished();
    match result {
        Ok(result) => Ok(marked(Reply::json(StatusCode::OK, &result)?)),
        Err(error) => {
            // The error travels to the caller: a 500 without any detail.
            let error = as_error(error);
            report(&server, name, &error);
            Ok(failed(&error))
        }
    }
}

// A command that waited in the caller's job queue. It is answered at once, in parts, so that
// the caller can wait as long as the handler takes and still know that it is running.
async fn queued_command(
    server: Arc<Server>,
    bus: Bus,
    mut call: Call,
) -> Result<Response, ApiError> {
    let served = server.served(&mut call.request).await?;
    let depth = depth_of(&call.request);
    let payload = payload(&server, served, call).await?;
    let name = served.command.name;
    let watched = Watched::new(&server, name);
    let run = async move { at_depth(depth, bus.send_by_name(name, payload)).await };
    Ok(in_parts(Body::from_stream(waiting(name, run, watched))))
}

async fn command_stream(
    server: Arc<Server>,
    bus: Bus,
    mut call: Call,
) -> Result<Response, ApiError> {
    let served = server.served(&mut call.request).await?;
    let depth = depth_of(&call.request);
    let payload = payload(&server, served, call).await?;
    let name = served.command.name;
    let mut watched = Watched::new(&server, name);
    let items = match at_depth(depth, bus.stream_by_name(name, payload)).await {
        Ok(items) => items,
        Err(error) => {
            watched.finished();
            let error = as_error(error);
            report(&server, name, &error);
            return Ok(failed(&error));
        }
    };
    Ok(in_parts(Body::from_stream(frames(name, items, watched))))
}

// An answer of one line after another.
fn in_parts(body: Body) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    // Proxies such as nginx otherwise hold lines back.
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    marked(Reply::stream(StatusCode::OK, headers, body))
}

// The line that says how a handler failed.
fn failure(server: &Server, name: &'static str, error: ApiError) -> Frame {
    let error = as_error(error);
    report(server, name, &error);
    match refused(&error) {
        true => Frame::Refused,
        false => Frame::Error(error.problem()),
    }
}

// The items as lines, with an empty one while there are none, so that a caller that has gone is
// noticed and the handler stopped. The next line is asked for only when there is room for it,
// which holds the handler back.
fn frames(
    name: &'static str,
    items: CommandStream<JsonText>,
    watched: Watched,
) -> impl Stream<Item = Result<Vec<u8>, Infallible>> {
    stream::unfold(Some((items, watched)), move |state| async move {
        let (mut items, mut watched) = state?;
        let next = timeout(KEEP_ALIVE, items.next()).await;
        let (bytes, rest) = match next {
            Err(_) => (vec![b'\n'], Some((items, watched))),
            Ok(Some(Ok(item))) => (line(&Frame::Item(item)), Some((items, watched))),
            Ok(ended) => {
                watched.finished();
                let frame = match ended {
                    Some(Err(error)) => failure(&watched.server, name, error),
                    _ => Frame::End,
                };
                (line(&frame), None)
            }
        };
        Some((Ok(bytes), rest))
    })
}

// Empty lines while the handler runs, which say that it still does, and then its result.
fn waiting(
    name: &'static str,
    run: impl Future<Output = Result<JsonText, ApiError>> + Send + 'static,
    watched: Watched,
) -> impl Stream<Item = Result<Vec<u8>, Infallible>> {
    stream::unfold(Some((Box::pin(run), watched)), move |state| async move {
        let (mut run, mut watched) = state?;
        match timeout(KEEP_ALIVE, &mut run).await {
            Err(_) => Some((Ok(vec![b'\n']), Some((run, watched)))),
            Ok(result) => {
                watched.finished();
                let frame = match result {
                    Ok(result) => Frame::Item(result),
                    Err(error) => failure(&watched.server, name, error),
                };
                Some((Ok(line(&frame)), None))
            }
        }
    })
}

// Refuses what is not a subscriber name, in a claim, renewal or confirmation.
fn named(subscriber: &str) -> Result<(), ApiError> {
    if subscriber_ok(subscriber) {
        return Ok(());
    }
    Err(ApiError::bad_request(
        "a subscriber name is 1 to 64 letters, digits, `.`, `_` or `-`",
    ))
}

async fn claim(server: Arc<Server>, _: Bus, call: Call) -> Result<Response, ApiError> {
    let claim: Claim = read(&server, call).await?;
    named(&claim.subscriber)?;
    let subscriber = claim.subscriber.as_str();
    let events = server.listed(&claim.events)?;
    server.note(subscriber, &events).await?;
    let claimed = match claim.max.min(BATCH) {
        0 => Vec::new(),
        max => {
            // A short life asks for claims that are answered sooner, or one that waits would
            // be forgotten.
            let longest = MAX_WAIT.min(server.event_life / 2);
            let wait = Duration::from_millis(claim.wait_ms).min(longest);
            server.next_events(subscriber, &events, max, wait).await?
        }
    };
    let lease_ms = u64::try_from(server.lease.as_millis()).unwrap_or(u64::MAX);
    let body: Vec<u8> = claimed
        .into_iter()
        .flat_map(|one| {
            line(&Delivery {
                id: one.id,
                claim: one.claim,
                event: one.event,
                lease_ms,
                depth: one.depth,
                payload: one.payload,
            })
        })
        .collect();
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    Ok(marked(Reply::new(StatusCode::OK, headers, body)))
}

async fn ticket(server: &Server, call: Call) -> Result<Ticket, ApiError> {
    let ticket: Ticket = read(server, call).await?;
    named(&ticket.subscriber)?;
    if !token_ok(&ticket.claim) {
        return Err(ApiError::bad_request("that is not a claim"));
    }
    Ok(ticket)
}

fn done(done: bool) -> Result<Response, ApiError> {
    Ok(marked(Reply::json(StatusCode::OK, &Done { done })?))
}

async fn renew(server: Arc<Server>, _: Bus, call: Call) -> Result<Response, ApiError> {
    let ticket = ticket(&server, call).await?;
    let renewed = server
        .store
        .renew(&ticket.subscriber, ticket.id, &ticket.claim, server.lease)
        .await;
    done(renewed.map_err(ApiError::internal)?)
}

async fn confirm(server: Arc<Server>, _: Bus, call: Call) -> Result<Response, ApiError> {
    let ticket = ticket(&server, call).await?;
    let confirmed = server
        .store
        .confirm(&ticket.subscriber, ticket.id, &ticket.claim)
        .await;
    done(confirmed.map_err(ApiError::internal)?)
}
