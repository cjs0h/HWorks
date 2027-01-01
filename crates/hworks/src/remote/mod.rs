// Calls between two applications: commands whose handler, and events whose publisher, live in
// another one (design 10.4). `server` answers them, `client` and `subscriber` make them.

mod check;
mod client;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod database;
mod server;
mod store;
mod subscriber;
mod testing;
#[cfg(test)]
mod tests;
mod wire;

use std::any::{TypeId, type_name};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::app::{App, Model};
use crate::binding::{Unfit, within};
use crate::bus::{AnyCommand, Bus, Event};
use crate::errors::{ApiError, BoxError, StartupError};
use crate::pipeline::DEFAULT_BODY_LIMIT;
use crate::services::Startup;
use crate::setting::Setting;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TIMEOUT: Duration = Duration::from_secs(30);
const EVENT_LEASE: Duration = Duration::from_secs(30);
const EVENT_LIFE: Duration = Duration::from_secs(4 * 60 * 60);
const HANDLER_TIME_LIMIT: Duration = Duration::from_secs(5 * 60);
// As the largest job payload.
const EVENT_SIZE_LIMIT: usize = 1024 * 1024;
const MEMORY_QUEUE_LIMIT: usize = 64 * 1024 * 1024;
const UNLISTED_SUBSCRIBERS: usize = 64;

// A command or event named on a `Remote` or a `RemoteServer`.
#[derive(Clone, Copy, Debug)]
struct Listed {
    name: &'static str,
    id: TypeId,
    type_name: &'static str,
}

impl Listed {
    fn of<T: 'static>(name: &'static str) -> Self {
        Self {
            name,
            id: TypeId::of::<T>(),
            type_name: type_name::<T>(),
        }
    }
}

// A command that goes to another application.
#[derive(Clone, Copy, Debug)]
struct Called {
    command: Listed,
    streams: bool,
    // Tells the bus where to send it, which takes its type.
    set_sender: fn(&Bus, Arc<client::Target>) -> Result<(), StartupError>,
}

// An event that is queued for subscribers.
#[derive(Clone, Copy, Debug)]
struct Published {
    event: Listed,
    // Tells the bus to hand it on, which takes its type.
    set_tap: fn(&Bus, Arc<server::Server>) -> Result<(), StartupError>,
}

#[derive(Clone, Copy, Debug)]
struct Served {
    command: Listed,
    // Whether a call with this body, of up to so many bytes, can be read as this command, and if
    // not why: `None` for a decoder that panicked.
    accepts: fn(&[u8], usize) -> Result<(), Option<Unfit>>,
}

fn accepts<C: AnyCommand>(json: &[u8], max_body: usize) -> Result<(), Option<Unfit>> {
    // A decoder of the application's own may panic.
    let read = || within::<C>(json, C::NAME, max_body).map(drop).map_err(Some);
    catch_unwind(AssertUnwindSafe(read)).unwrap_or(Err(None))
}

#[derive(Clone, Debug)]
struct Subscription {
    event: Listed,
    subscriber: String,
}

impl Subscription {
    fn is(&self, other: &Subscription) -> bool {
        self.event.id == other.event.id && self.subscriber == other.subscriber
    }
}

// What a peer can cause as often as it likes is logged at most once a second for each kind of
// line, with how often it happened since the last one. The kinds are ours, so they are few.
#[derive(Debug, Default)]
struct Throttles(Mutex<HashMap<&'static str, (Option<Instant>, u64)>>);

impl Throttles {
    // How many this one stands for, when it is to be logged.
    fn due(&self, kind: &'static str) -> Option<u64> {
        let mut kinds = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (said, unsaid) = kinds.entry(kind).or_default();
        *unsaid += 1;
        let due = said.is_none_or(|said| said.elapsed() >= Duration::from_secs(1));
        due.then(|| {
            *said = Some(Instant::now());
            std::mem::take(unsaid)
        })
    }
}

// What the start steps provide, so that a step that fails is named after a public type. One
// added with `on_start` is named after the function inside HWorks that added it.
mod step {
    #[derive(Clone)]
    pub(super) struct RemoteServer;
    #[derive(Clone)]
    pub(super) struct Remote;
}

/// Why a call to another application brought no answer back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteFailure {
    /// The command never left: no connection could be made, retries included. It did not run,
    /// so it can be sent again, or queued.
    NotSent,
    /// The command was sent and no usable answer came back. It may have run.
    NoAnswer,
}

/// Which transport failure `error` is, as `Bus::send` or `Bus::stream` returns it for a command
/// on a `Remote`. `None` for any other error, such as one the handler over there returned.
/// Passed on by an endpoint, the error stays a logged 500 without detail.
pub fn remote_failure(error: &ApiError) -> Option<RemoteFailure> {
    let cause = error.cause()?.downcast_ref::<client::Unanswered>()?;
    Some(cause.failure)
}

/// Another HWorks application: the commands this one sends there, and the events it gets from
/// there. Give it to `App::remote`.
#[derive(Clone, Debug)]
pub struct Remote {
    url: Setting,
    key: Setting,
    commands: Vec<Called>,
    subscriptions: Vec<Subscription>,
    connect_timeout: Option<Duration>,
    timeout: Option<Duration>,
    max_answer: Option<usize>,
    handler_time_limit: Option<Duration>,
    cnsa_only: bool,
}

impl Remote {
    /// `url` is where the other application is served, and `key` the key it shares.
    pub fn new(url: impl Into<Setting>, key: impl Into<Setting>) -> Self {
        Self {
            url: url.into(),
            key: key.into().secret(32),
            commands: Vec::new(),
            subscriptions: Vec::new(),
            connect_timeout: None,
            timeout: None,
            max_answer: None,
            handler_time_limit: None,
            cnsa_only: false,
        }
    }

    /// `Bus::send` and `Bus::stream` of `C` go to the other application.
    pub fn command<C: AnyCommand>(mut self) -> Self {
        let command = Listed::of::<C>(C::NAME);
        if !self.commands.iter().any(|c| c.command.id == command.id) {
            self.commands.push(Called {
                command,
                streams: C::STREAMS,
                set_sender: client::send_to::<C>,
            });
        }
        self
    }

    /// Runs this application's handlers for each `E` the other one publishes. Instances that
    /// give the same `subscriber` name share the events between them.
    pub fn subscribe<E: Event>(mut self, subscriber: impl Into<String>) -> Self {
        let subscription = Subscription {
            event: Listed::of::<E>(E::NAME),
            subscriber: subscriber.into(),
        };
        if !self.subscriptions.iter().any(|s| s.is(&subscription)) {
            self.subscriptions.push(subscription);
        }
        self
    }

    /// How long opening a connection may take: 5 seconds unless set.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    /// How long a whole call may take, retries included: 30 seconds unless set. A stream has
    /// this long to start, and is given up when it then stays silent this long. A command that
    /// runs from a job queue is bound by the job's own time limit only: it is given up when the
    /// other application stays silent for 30 seconds, or for this long when that is shorter.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// The largest result, stream item or event accepted: 2 MB unless set.
    pub fn max_answer(mut self, bytes: usize) -> Self {
        self.max_answer = Some(bytes);
        self
    }

    /// How long the handlers of an event from there may take: 5 minutes unless set. An event
    /// whose handlers take longer is given up and comes again, as after a failure.
    pub fn handler_time_limit(mut self, limit: Duration) -> Self {
        self.handler_time_limit = Some(limit);
        self
    }

    /// Calls the other application with nothing but the algorithms of CNSA 2.0, as it serves them
    /// with `Tls::cnsa_only`: a key exchange of ML-KEM-1024, and certificates of ML-DSA-87. A call
    /// fails if the other side has others. Plain `http://` is refused, other than to this machine.
    ///
    /// On macOS and Windows the system checks the certificate. macOS does not accept ML-DSA-87, so
    /// there every call over `https://` fails.
    pub fn cnsa_only(mut self) -> Self {
        self.cnsa_only = true;
        self
    }

    // Makes one of two with the same address: what either lists, the settings that the later one
    // set, and `cnsa_only` if either has it.
    fn join(&mut self, later: &Remote) {
        for called in &later.commands {
            if !self
                .commands
                .iter()
                .any(|c| c.command.id == called.command.id)
            {
                self.commands.push(*called);
            }
        }
        for subscription in &later.subscriptions {
            if !self.subscriptions.iter().any(|s| s.is(subscription)) {
                self.subscriptions.push(subscription.clone());
            }
        }
        self.connect_timeout = later.connect_timeout.or(self.connect_timeout);
        self.timeout = later.timeout.or(self.timeout);
        self.max_answer = later.max_answer.or(self.max_answer);
        self.handler_time_limit = later.handler_time_limit.or(self.handler_time_limit);
        self.cnsa_only |= later.cnsa_only;
    }
}

/// What other HWorks applications may call on this one. Give it to `App::remote_server`.
#[derive(Clone, Debug)]
pub struct RemoteServer {
    key: Setting,
    commands: Vec<Served>,
    events: Vec<Published>,
    known_subscribers: Vec<String>,
    max_body: usize,
    lease: Duration,
    event_life: Duration,
    unlisted_subscribers: usize,
    event_size_limit: usize,
    memory_queue_limit: usize,
}

impl RemoteServer {
    /// `key` is what every caller must send: at least 32 bytes.
    pub fn new(key: impl Into<Setting>) -> Self {
        Self {
            key: key.into().secret(32),
            commands: Vec::new(),
            events: Vec::new(),
            known_subscribers: Vec::new(),
            max_body: DEFAULT_BODY_LIMIT,
            lease: EVENT_LEASE,
            event_life: EVENT_LIFE,
            unlisted_subscribers: UNLISTED_SUBSCRIBERS,
            event_size_limit: EVENT_SIZE_LIMIT,
            memory_queue_limit: MEMORY_QUEUE_LIMIT,
        }
    }

    /// Lets callers run `C`, which this application handles.
    pub fn command<C: AnyCommand>(mut self) -> Self {
        let command = Listed::of::<C>(C::NAME);
        if !self.commands.iter().any(|s| s.command.id == command.id) {
            self.commands.push(Served {
                command,
                accepts: accepts::<C>,
            });
        }
        self
    }

    /// Queues each published `E` for every subscriber.
    pub fn event<E: Event>(mut self) -> Self {
        let event = Listed::of::<E>(E::NAME);
        if !self.events.iter().any(|e| e.event.id == event.id) {
            self.events.push(Published {
                event,
                set_tap: server::queue::<E>,
            });
        }
        self
    }

    /// Subscribers that get events queued from the start, before they first connect. From then
    /// on a subscriber gets every event that it has ever asked for, from any of its instances:
    /// what is asked never deletes anything. A queued event goes when it is confirmed, when it
    /// expires, or when its subscriber is forgotten. At most 256 names are remembered for one.
    pub fn known_subscribers<S: Into<String>>(
        mut self,
        names: impl IntoIterator<Item = S>,
    ) -> Self {
        self.known_subscribers
            .extend(names.into_iter().map(Into::into));
        self
    }

    /// The largest request body accepted: 2 MB unless set.
    pub fn max_body(mut self, bytes: usize) -> Self {
        self.max_body = bytes;
        self
    }

    /// How long a subscriber holds an event before it goes out again: 30 seconds unless set.
    /// The subscriber renews it while its handlers run.
    pub fn event_lease(mut self, lease: Duration) -> Self {
        self.lease = lease;
        self
    }

    /// How long an event nobody confirms is kept: 4 hours unless set. A subscriber that is not
    /// in `known_subscribers` and has not connected for this long is forgotten, with its queue.
    pub fn expire_events_after(mut self, life: Duration) -> Self {
        self.event_life = life;
        self
    }

    /// How many subscribers that are not in `known_subscribers` may have a queue: 64 unless
    /// set, and 0 to refuse every one.
    pub fn max_unlisted_subscribers(mut self, subscribers: usize) -> Self {
        self.unlisted_subscribers = subscribers;
        self
    }

    /// The most bytes that a published event may be as JSON: 1 MiB unless set.
    pub fn event_size_limit(mut self, bytes: usize) -> Self {
        self.event_size_limit = bytes;
        self
    }

    /// Without a database events wait in memory, which holds 64 MiB of them unless set. An
    /// event that does not fit is not queued, and publishing it fails. Subscribers that are not
    /// in `known_subscribers` hold at most half of it between them, past which the oldest
    /// events of the one that holds the most are removed: they never make a publish fail.
    pub fn memory_queue_limit(mut self, bytes: usize) -> Self {
        self.memory_queue_limit = bytes;
        self
    }
}

#[derive(Default)]
struct Configured {
    server: Option<Arc<RemoteServer>>,
    remotes: Vec<Arc<Remote>>,
}

fn configured(model: &Model) -> Option<&Configured> {
    model.extensions().get()
}

// The most that the body of a call to this application may be.
pub(crate) fn max_body(model: &Model) -> Option<usize> {
    let server = configured(model)?.server.as_ref()?;
    Some(server.max_body)
}

// The commands with one result that are sent to another application, which are the ones that
// can be queued as jobs.
#[allow(dead_code)] // without a database feature the job queues have no table to ask about
pub(crate) fn remote_commands(model: &Model) -> impl Iterator<Item = TypeId> {
    let remotes = configured(model)
        .into_iter()
        .flat_map(|configured| &configured.remotes);
    let commands = remotes.flat_map(|remote| &remote.commands);
    commands
        .filter(|called| !called.streams)
        .map(|called| called.command.id)
}

impl App {
    /// Answers the remote calls of other applications, on routes under `/_hworks/remote`.
    /// Called again, the later server replaces the earlier one.
    pub fn remote_server(mut self, server: RemoteServer) -> Self {
        self.extensions_mut().get_or_default::<Configured>().server = Some(Arc::new(server));
        self
    }

    /// Sends commands to, and gets events from, another application. `Remote`s with the same
    /// address are one, and what they list is joined. With other addresses they are separate:
    /// an event subscribed at two of them comes from both, and a command is listed at one.
    pub fn remote(mut self, remote: Remote) -> Self {
        let configured = self.extensions_mut().get_or_default::<Configured>();
        configured.remotes.push(Arc::new(remote));
        self
    }
}

pub(crate) fn install(app: App) -> App {
    let Some(configured) = app.extensions().get::<Configured>() else {
        return app;
    };
    let server = configured.server.clone();
    let remotes = configured.remotes.clone();
    let mut app = app.check(check::check);
    if let Some(server) = server {
        app = server::install(app, &server);
    }
    if !remotes.is_empty() {
        app = client::install(app, &remotes);
    }
    app
}

// The key as set, refused when it is too weak to be one.
fn shared_key(startup: &Startup, setting: &Setting, owner: &str) -> Result<String, BoxError> {
    let key = startup.resolve(setting)?;
    match wire::key_problem(&key) {
        Some(why) => Err(unusable(owner, "key", setting, why).into()),
        None => Ok(key),
    }
}

// What is wrong with a setting, said with where its value came from and never with the value.
fn unusable(owner: &str, what: &str, setting: &Setting, why: &str) -> String {
    match setting.env_origin() {
        Some(origin) => format!("{owner}: the {what} from {origin} {why}"),
        None => format!("{owner}: the {what} {why}"),
    }
}
