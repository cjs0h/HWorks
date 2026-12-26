mod failures;
mod registry;
pub(crate) mod seams;
mod stream;
mod testing;
#[cfg(test)]
mod tests;
mod text;
mod traits;

use std::any::{Any, TypeId, type_name};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fmt;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;
use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak,
};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Either, join_all, select, select_all};
use serde_json::error::Category;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::app::{App, Phase};
use crate::errors::{ApiError, ErrorMaps, Result};
use crate::log;
use crate::pipeline::passed_on;
use crate::services::inject::{Dependency, Provide, Scope};
use crate::services::walk::short_name;
use crate::services::{Services, Startup, Tasks, WeakStartup};

pub(crate) use registry::handles_in;
use registry::{ByName, EventDef, Middleware, Registered, Run, RunStream, most_runs};
pub use registry::{
    CommandDef, CommandHandlerEntry, DeclaredCommandHandler, EventHandlerEntry, command_def,
};
use seams::{CommandSender, Tap};
use stream::{CAPACITY, Message, cut_off};
pub use stream::{CommandStream, Sender};
use testing::{FakeFn, FakeStreamFn, Records};
pub(crate) use text::JsonText;
pub use traits::{
    AnyCommand, Command, CommandHandler, CommandMiddleware, CommandNext, CommandOutcome, Event,
    EventHandler, StreamCommand, StreamHandler,
};

// What `publish_with` waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    Any,
    None,
}

// A handler that calls or publishes in a circle would never end: within one task it
// overflows the stack and takes the process with it. The depth is the length of that chain of
// causes, and every task the bus starts carries it on.
const DEEPEST: u32 = 32;

// How long a tap may take to pass an event on.
const TAP_TIME: Duration = Duration::from_secs(30);

tokio::task_local! {
    static DEPTH: u32;
}

// What a call, a publish or a delivery is refused for.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Limit {
    Depth,
    Room,
    // A received event whose payload cannot be read.
    Unreadable,
}

// A mistake of the application, or load from clients, makes refusals by the thousand. Their
// errors are logged nowhere else; here the first of a name for a limit is, and then once a
// second how many came since. An entry is there while a task says that.
static UNSAID: Mutex<BTreeMap<(Limit, &'static str), u64>> = Mutex::new(BTreeMap::new());

struct Report {
    key: (Limit, &'static str),
    why: String,
}

impl Report {
    fn say(&self, refused: u64) {
        log::error(&format!(
            "{} ({refused} refused since the last such line)",
            self.why
        ));
    }
}

// Says what is left, and forgets the name, also when the runtime drops its task.
impl Drop for Report {
    fn drop(&mut self) {
        let left = lock(&UNSAID).remove(&self.key);
        if let Some(left @ 1..) = left {
            self.say(left);
        }
    }
}

// The cause of the error of a refusal.
#[derive(Debug)]
struct Refused(String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for Refused {}

// Whether `error` is that of a refusal, which the bus has logged as often as it does.
pub(crate) fn refused(error: &ApiError) -> bool {
    error.cause().is_some_and(|cause| cause.is::<Refused>())
}

#[derive(Clone)]
pub struct Bus(Link);

#[derive(Clone)]
enum Link {
    Held(Arc<Core>),
    // What the services hold: the core keeps them, so they must not keep it.
    Lent(Weak<Core>),
}

// What keeps the core alive for as long as the application's services are.
#[derive(Clone)]
struct Anchor(Option<Arc<Core>>);

// Where handlers and middleware are built from.
enum Source {
    Starting(WeakStartup),
    Started(Services),
}

struct Fake {
    name: &'static str,
    // A `FakeFn<C>` or a `FakeStreamFn<C>` for the command type `C`.
    call: Box<dyn Any + Send + Sync>,
    by_name: ByName,
}

// A sender and the name of the command it was set for.
type Remote = (&'static str, Arc<dyn CommandSender>);

// The type, and its path, that each name stands for, so that a name reaches one type. The key
// says first whether it is a command or an event.
type Claims = HashMap<(&'static str, &'static str), (TypeId, &'static str)>;

struct Core {
    commands: HashMap<TypeId, CommandDef>,
    command_names: HashMap<&'static str, TypeId>,
    events: HashMap<TypeId, Vec<EventDef>>,
    event_names: HashMap<&'static str, TypeId>,
    middleware: Vec<Middleware>,
    source: RwLock<Source>,
    tasks: Tasks,
    errors: ErrorMaps,
    senders: RwLock<HashMap<TypeId, Remote>>,
    taps: RwLock<HashMap<TypeId, Tap>>,
    fakes: RwLock<HashMap<TypeId, Fake>>,
    claims: Mutex<Claims>,
    // A permit for each event-handler run that may be in flight, and how many that is.
    places: Arc<Semaphore>,
    most_places: usize,
    // The one that the runs in flight share.
    cut_offs: Mutex<Weak<CutOffs>>,
    // Only in a `TestApp`; in a served application this would grow without end.
    records: Option<Mutex<Records>>,
}

fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

fn lock<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn guarded<T>(
    who: &'static str,
    name: &str,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    AssertUnwindSafe(work)
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| {
            let why = panic
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown cause");
            if let Some(since) = failures::PANICS.due(who) {
                let who = short_name(who);
                log::error(&format!(
                    "`{who}` panicked while handling `{name}`: {why}{since}"
                ));
            }
            Err(ApiError::internal(format!("panic: {why}")))
        })
}

// serde's text quotes the value it met, and a panic's message may: either can be a secret, or
// megabytes. Of a failure to read or write JSON only the kind and the place are told.
fn fault(error: &serde_json::Error) -> String {
    let kind = match error.classify() {
        Category::Io => "input/output",
        Category::Syntax => "syntax",
        Category::Data => "data",
        Category::Eof => "end of input",
    };
    match error.line() {
        // What is read from a value and not from text has no place.
        0 => format!("{kind} error"),
        line => format!("{kind} error at line {line} column {}", error.column()),
    }
}

// The same for an error that serde's text is part of, as its cause or deeper.
pub(crate) fn json_fault(error: &ApiError) -> Option<String> {
    json_fault_in(error.cause()?)
}

pub(crate) fn json_fault_in(error: &(dyn Error + 'static)) -> Option<String> {
    let mut cause = Some(error);
    while let Some(current) = cause {
        if let Some(error) = current.downcast_ref() {
            return Some(fault(error));
        }
        // SeaORM keeps serde's text alone.
        #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
        if let Some(sea_orm::DbErr::Json(_)) = current.downcast_ref() {
            return Some("data error".to_owned());
        }
        cause = held(current).or_else(|| current.source());
    }
    None
}

// What some errors hold is not among their sources, though its text is theirs.
fn held<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a (dyn Error + 'static)> {
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    if let Some(sea_orm::RuntimeErr::SqlxError(error)) = error.downcast_ref() {
        return Some(&**error);
    }
    let held = error.downcast_ref::<io::Error>()?.get_ref()?;
    Some(held)
}

// What is told when that code panics instead.
const PANICKED: &str = "the code that reads or writes it panicked";

// Reads or writes JSON, with code that may be the application's own.
fn json<T>(
    what: impl fmt::Display,
    failed: fn(String) -> ApiError,
    step: impl FnOnce() -> serde_json::Result<T>,
) -> Result<T> {
    let (failed, why): (fn(String) -> ApiError, _) = match catch_unwind(AssertUnwindSafe(step)) {
        Ok(Ok(value)) => return Ok(value),
        Ok(Err(error)) => (failed, fault(&error)),
        Err(_) => (ApiError::internal, PANICKED.to_owned()),
    };
    let why = format!("{what}: {why}");
    log::error(&why);
    Err(failed(why))
}

// A sender or a tap carries payloads, so neither what it panics with nor serde's text in its
// error is passed on.
async fn carried<T>(who: &str, name: &str, work: impl Future<Output = Result<T>>) -> Result<T> {
    let why = match AssertUnwindSafe(work).catch_unwind().await {
        Ok(Ok(value)) => return Ok(value),
        Ok(Err(error)) => match json_fault(&error) {
            Some(fault) => format!("{who} cannot carry `{name}` as JSON: {fault}"),
            None => return Err(error),
        },
        Err(_) => format!("`{who}` panicked while handling `{name}`"),
    };
    log::error(&why);
    Err(ApiError::internal(why))
}

fn no_handler(name: &str) -> ApiError {
    // A name can be a caller's word, and as long as it likes.
    let name: String = name.chars().take(100).collect();
    let why = format!("no handler for the command `{name}`: add a #[command_handler] for it");
    log::error(&why);
    ApiError::internal(why)
}

// The runs in flight share one of these, which counts by event those that are cut off. It says
// so in one line for each when the last run has gone: at the end of the grace period they all
// go at once.
#[derive(Default)]
struct CutOffs(Mutex<BTreeMap<&'static str, u64>>);

impl Drop for CutOffs {
    fn drop(&mut self) {
        for (name, runs) in &*lock(&self.0) {
            log::error(&format!(
                "`{name}`: runs cut off before they had finished: {runs}"
            ));
        }
    }
}

// Counts its run as cut off if it is dropped before the run has finished.
struct CutOff(Option<(&'static str, Arc<CutOffs>)>);

impl CutOff {
    fn finished(&mut self) {
        self.0 = None;
    }
}

impl Drop for CutOff {
    fn drop(&mut self) {
        if let Some((name, cut_offs)) = &self.0 {
            *lock(&cut_offs.0).entry(name).or_default() += 1;
        }
    }
}

type Delivery = JoinHandle<Option<Result<()>>>;

async fn settle(delivery: Delivery) -> Result<()> {
    match delivery.await {
        Ok(Some(result)) => result,
        _ => Err(cut_off()),
    }
}

async fn queued(tap: Option<Delivery>) -> Result<()> {
    match tap {
        Some(tap) => settle(tap).await,
        None => Ok(()),
    }
}

impl Core {
    fn services(&self) -> Services {
        match &*read(&self.source) {
            Source::Starting(startup) => startup
                .upgrade()
                .map(|startup| startup.services())
                .unwrap_or_default(),
            Source::Started(services) => services.clone(),
        }
    }

    fn local<F: Copy + 'static>(&self, command: TypeId) -> Option<(&'static str, F)> {
        let def = self.commands.get(&command)?;
        Some((def.handler_type, *def.run.downcast_ref()?))
    }

    fn fake<F: Clone + 'static>(&self, command: TypeId) -> Option<F> {
        read(&self.fakes)
            .get(&command)?
            .call
            .downcast_ref()
            .cloned()
    }

    fn sender(&self, command: TypeId) -> Option<Remote> {
        read(&self.senders).get(&command).cloned()
    }

    // The depth of a call made here, if it may be made.
    fn deeper(&self, name: &'static str) -> Result<u32> {
        let depth = seams::depth() + 1;
        if depth <= DEEPEST {
            return Ok(depth);
        }
        let why = format!(
            "`{name}` was called from handlers nested more than {DEEPEST} deep: does a handler \
             call itself?"
        );
        Err(self.refuse(Limit::Depth, name, why))
    }

    // The error for the caller of what is refused now.
    fn refuse(&self, limit: Limit, name: &'static str, why: String) -> ApiError {
        let key = (limit, name);
        let first = match lock(&UNSAID).entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(0);
                true
            }
            Entry::Occupied(mut entry) => {
                *entry.get_mut() += 1;
                false
            }
        };
        if first {
            let why = why.clone();
            self.report(Report { key, why });
        }
        ApiError::internal(Refused(why))
    }

    // Logs the first refusal, and then each second what came since, until a second brings none
    // or the application is told to stop.
    fn report(&self, report: Report) {
        report.say(1);
        let tasks = self.tasks.clone();
        // Waiting for the stop when it has already come would end the task at once, and each
        // refusal of a stopping application would be a first one.
        let already = tasks.is_stopping();
        self.tasks.spawn_to_end(async move {
            let reporting = async {
                loop {
                    sleep(Duration::from_secs(1)).await;
                    let since = lock(&UNSAID).get_mut(&report.key).map(std::mem::take);
                    let Some(since @ 1..) = since else {
                        break;
                    };
                    report.say(since);
                }
            };
            if already {
                reporting.await;
            } else {
                select(pin!(tasks.stopping()), pin!(reporting)).await;
            }
        });
    }

    fn cut_offs(&self) -> Arc<CutOffs> {
        let mut shared = lock(&self.cut_offs);
        shared.upgrade().unwrap_or_else(|| {
            let new = Arc::default();
            *shared = Arc::downgrade(&new);
            new
        })
    }

    // Gives `name` to `T`, unless another type of the same kind has it.
    fn claim<T: 'static>(
        &self,
        kind: &'static str,
        name: &'static str,
    ) -> std::result::Result<(), String> {
        let mine = (TypeId::of::<T>(), type_name::<T>());
        let (id, other) = *lock(&self.claims).entry((kind, name)).or_insert(mine);
        if id == mine.0 {
            return Ok(());
        }
        let named = registry::namer([other, mine.1].into_iter());
        let (other, mine) = (named(other), named(mine.1));
        Err(format!(
            "`{other}` and `{mine}` are both {kind}s named `{name}`: give one of them another \
             name with #[{kind}(name = \"..\")]"
        ))
    }

    // A place for each of the runs that one publish would start, or none at all.
    fn reserve(&self, runs: usize, name: &'static str) -> Result<OwnedSemaphorePermit> {
        let wanted = u32::try_from(runs).unwrap_or(u32::MAX);
        let places = self.places.clone().try_acquire_many_owned(wanted);
        places.map_err(|_| {
            let most = self.most_places;
            let taken = most - self.places.available_permits();
            let why = format!(
                "`{name}` was not published: {taken} event-handler runs are in flight, and \
                 {runs} more would pass the limit of {most}"
            );
            self.refuse(Limit::Room, name, why)
        })
    }

    // `work` inside the middleware. The value stays with this call, so that an outcome a
    // middleware kept from another call cannot stand for a command that did not run.
    fn chain<T: Send + 'static>(
        &self,
        who: &'static str,
        name: &'static str,
        work: impl Future<Output = Result<T>> + Send + 'static,
    ) -> BoxFuture<'static, Result<T>> {
        let value = Arc::new(Mutex::new(None));
        let kept = value.clone();
        let innermost = CommandNext::new(move || {
            Box::pin(async move {
                let result = guarded(who, name, work).await;
                CommandOutcome(result.map(|value| *lock(&kept) = Some(value)))
            })
        });
        let services = self.services();
        let chain = self.middleware.iter().rev().fold(innermost, |next, step| {
            let (who, run) = (step.type_name, step.run);
            let scope = Scope::detached(services.clone());
            CommandNext::new(move || {
                Box::pin(async move {
                    let outcome = guarded(who, name, run(scope, name, next)).await;
                    CommandOutcome(outcome.and_then(|outcome| outcome.0))
                })
            })
        });
        Box::pin(async move {
            chain.run().await.0?;
            let value = lock(&value).take();
            value.ok_or_else(|| {
                let why = format!(
                    "a command middleware reported success for `{name}` without running the \
                     command"
                );
                log::error(&why);
                ApiError::internal(why)
            })
        })
    }

    // The fake, the remote sender or the local handler, inside the middleware.
    async fn execute<C: Command>(&self, command: C) -> Result<C::Output> {
        let depth = self.deeper(C::NAME)?;
        let id = TypeId::of::<C>();
        let chain = if let Some(fake) = self.fake::<FakeFn<C>>(id) {
            self.chain("fake_handler", C::NAME, async move { fake(command) })
        } else if let Some((name, sender)) = self.sender(id) {
            let carrying = async move {
                let payload = json(
                    format_args!("the command `{name}` cannot be written as JSON"),
                    ApiError::internal,
                    || JsonText::of(&command),
                )?;
                let result = sender.send(name, payload).await?;
                json(
                    format_args!("the result of `{name}` cannot be read"),
                    ApiError::internal,
                    || result.read::<C::Output>(),
                )
            };
            self.chain(
                "the remote sender",
                name,
                carried("the remote sender", name, carrying),
            )
        } else if let Some((who, run)) = self.local::<Run<C>>(id) {
            let work = run(Scope::detached(self.services()), command);
            self.chain(who, C::NAME, work)
        } else {
            self.chain("", C::NAME, async { Err(no_handler(C::NAME)) })
        };
        DEPTH.scope(depth, chain).await
    }

    async fn open<C: StreamCommand>(
        self: &Arc<Self>,
        command: C,
    ) -> Result<CommandStream<C::Item>> {
        let depth = self.deeper(C::NAME)?;
        let id = TypeId::of::<C>();
        if let Some(fake) = self.fake::<FakeStreamFn<C>>(id) {
            let work = |out: Sender<C::Item>, ready: oneshot::Sender<()>| async move {
                let items = fake(command)?;
                let _ = ready.send(());
                for item in items {
                    out.send(item).await?;
                }
                Ok(())
            };
            self.pipe(depth, "fake_stream_handler", C::NAME, work).await
        } else if let Some((name, sender)) = self.sender(id) {
            let answer = async move {
                let payload = json(
                    format_args!("the command `{name}` cannot be written as JSON"),
                    ApiError::internal,
                    || JsonText::of(&command),
                )?;
                sender.stream(name, payload).await
            };
            let work = seams::relay(name, answer, |item| {
                json(
                    format_args!("an item of `{}` cannot be read", C::NAME),
                    ApiError::internal,
                    || item.read::<C::Item>(),
                )
            });
            self.pipe(depth, "the remote sender", name, work).await
        } else if let Some((who, run)) = self.local::<RunStream<C>>(id) {
            let scope = Scope::detached(self.services());
            let work = move |out, ready| run(scope, command, out, ready);
            self.pipe(depth, who, C::NAME, work).await
        } else {
            let nothing = |_: Sender<C::Item>, _| async { Err(no_handler(C::NAME)) };
            self.pipe(depth, "", C::NAME, nothing).await
        }
    }

    // Runs a stream in a tracked task, inside the middleware. `work` says on its second
    // argument that it has started, so that one that never does fails here.
    async fn pipe<T, F>(
        self: &Arc<Self>,
        depth: u32,
        who: &'static str,
        name: &'static str,
        work: impl FnOnce(Sender<T>, oneshot::Sender<()>) -> F,
    ) -> Result<CommandStream<T>>
    where
        T: Send + 'static,
        F: Future<Output = Result<()>> + Send + 'static,
    {
        let (items, mut receiver) = mpsc::channel(CAPACITY);
        let (ready, started) = oneshot::channel();
        let chain = self.chain(who, name, work(Sender(items.clone()), ready));
        let core = self.clone();
        self.tasks.spawn(DEPTH.scope(
            depth,
            passed_on(async move {
                // The handler may be built after the caller has let go of the bus.
                let _core = core;
                let unread = pin!(items.closed());
                // Asked first, so that a handler nobody reads is dropped, not run on.
                if let Either::Right((result, _)) = select(unread, chain).await {
                    let _ = items.send(Message::End(result)).await;
                }
            }),
        ));
        if started.await.is_ok() {
            return Ok(CommandStream::receive(receiver));
        }
        match receiver.recv().await {
            Some(Message::End(Err(error))) => Err(error),
            _ => Err(cut_off()),
        }
    }

    // Each handler in its own tracked task, which logs its own failure.
    fn run_handlers(
        self: &Arc<Self>,
        handlers: &[EventDef],
        name: &'static str,
        event: Arc<dyn Any + Send + Sync>,
        depth: u32,
        mut places: OwnedSemaphorePermit,
    ) -> Vec<Delivery> {
        let services = self.services();
        let cut_offs = self.cut_offs();
        handlers
            .iter()
            .map(|def| {
                let who = def.handler_type;
                let run = (def.run)(Scope::detached(services.clone()), event.clone());
                let mut cut = CutOff(Some((name, cut_offs.clone())));
                let held = (self.clone(), places.split(1));
                self.tasks.spawn(DEPTH.scope(
                    depth,
                    passed_on(async move {
                        // The core, and the run's place, until the handler is done.
                        let _held = held;
                        let result = guarded(who, name, run).await;
                        cut.finished();
                        result.inspect_err(|error| {
                            if refused(error) {
                                return;
                            }
                            if let Some(since) = failures::FAILED.due(who) {
                                let who = short_name(who);
                                let why = match json_fault(error) {
                                    Some(fault) => format!("JSON {fault}"),
                                    None => format!("{error:?}"),
                                };
                                log::error(&format!(
                                    "the event handler `{who}` failed on `{name}`: {why}{since}"
                                ));
                            }
                        })
                    }),
                ))
            })
            .collect()
    }
}

impl Bus {
    fn core(&self) -> Result<Arc<Core>> {
        match &self.0 {
            Link::Held(core) => Some(core.clone()),
            Link::Lent(core) => core.upgrade(),
        }
        .ok_or_else(|| ApiError::internal("the application of this bus is gone"))
    }

    pub async fn send<C: Command>(&self, command: C) -> Result<C::Output> {
        let core = self.core()?;
        core.record_sent(&command);
        core.execute(command).await
    }

    pub async fn stream<C: StreamCommand>(&self, command: C) -> Result<CommandStream<C::Item>> {
        let core = self.core()?;
        core.record_sent(&command);
        core.open(command).await
    }

    /// Runs the event's handlers and waits for them. An event cannot be tied to a transaction:
    /// publish it after the commit, or queue a job with `Jobs::enqueue_in` when it must not be
    /// lost.
    pub async fn publish<E: Event>(&self, event: E) -> Result<()> {
        let (tap, runs) = self.start_delivery(event)?;
        let queued = queued(tap).await;
        let handled = join_all(runs.into_iter().map(settle)).await;
        queued.and(handled.into_iter().collect())
    }

    pub async fn publish_with<E: Event>(&self, event: E, wait: Wait) -> Result<()> {
        let (tap, runs) = self.start_delivery(event)?;
        // Waited for in every mode, so that the event is queued once this returns.
        let queued = queued(tap).await;
        if wait == Wait::Any && !runs.is_empty() {
            let _ = select_all(runs).await;
        }
        queued
    }

    // Starts the tap and the handlers, or nothing if there is no room for the handlers.
    fn start_delivery<E: Event>(&self, event: E) -> Result<(Option<Delivery>, Vec<Delivery>)> {
        let core = self.core()?;
        let depth = core.deeper(E::NAME)?;
        let id = TypeId::of::<E>();
        let handlers = core.events.get(&id).map(Vec::as_slice).unwrap_or_default();
        let places = core.reserve(handlers.len(), E::NAME)?;
        core.record_published(&event);
        let event = Arc::new(event);
        let tap = read(&core.taps).get(&id).cloned();
        let tap = tap.map(|tap| {
            let event = event.clone();
            let mut cut = CutOff(Some((E::NAME, core.cut_offs())));
            core.tasks.spawn(DEPTH.scope(depth, async move {
                let passing = async {
                    let payload = json(
                        format_args!("the event `{}` cannot be written as JSON", E::NAME),
                        ApiError::internal,
                        || JsonText::of(&*event),
                    )?;
                    let passed = timeout(TAP_TIME, tap(payload)).await;
                    passed.unwrap_or_else(|_| {
                        let why = format!("the tap did not answer within {TAP_TIME:?}");
                        Err(ApiError::internal(why))
                    })
                };
                let result = carried("the event tap", E::NAME, passing).await;
                cut.finished();
                result.inspect_err(|error| {
                    let name = E::NAME;
                    if let Some(since) = failures::FAILED.due(name) {
                        log::error(&format!(
                            "the event `{name}` was not passed on: {error:?}{since}"
                        ));
                    }
                })
            }))
        });
        let runs = core.run_handlers(handlers, E::NAME, event, depth, places);
        Ok((tap, runs))
    }
}

impl fmt::Debug for Bus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Bus")
    }
}

impl Provide for Bus {
    fn dependency(field: &'static str) -> Dependency {
        Dependency::registered::<Self>(field)
    }

    fn provide(scope: &Scope) -> Result<Self> {
        scope
            .required::<Self>()?
            .core()
            .map(|core| Self(Link::Held(core)))
    }
}

impl Core {
    fn new(startup: &Startup, errors: ErrorMaps) -> Self {
        let Registered {
            commands,
            events,
            middleware,
        } = registry::registered(startup.model());
        let command_names = commands.iter().map(|d| (d.name, d.command)).collect();
        let event_names = events.iter().map(|d| (d.name, d.event)).collect();
        let claimed_commands = commands
            .iter()
            .map(|d| (("command", d.name), (d.command, d.command_type)));
        let claimed_events = events
            .iter()
            .map(|d| (("event", d.name), (d.event, d.event_type)));
        let claims = Mutex::new(claimed_commands.chain(claimed_events).collect());
        let most_places = most_runs(startup.model()).min(Semaphore::MAX_PERMITS);
        let mut by_event: HashMap<TypeId, Vec<EventDef>> = HashMap::new();
        for def in events {
            by_event.entry(def.event).or_default().push(def);
        }
        Self {
            commands: commands.into_iter().map(|d| (d.command, d)).collect(),
            command_names,
            events: by_event,
            event_names,
            middleware,
            source: RwLock::new(Source::Starting(startup.downgrade())),
            tasks: startup.tasks().clone(),
            errors,
            senders: RwLock::default(),
            taps: RwLock::default(),
            fakes: RwLock::default(),
            claims,
            places: Arc::new(Semaphore::new(most_places)),
            most_places,
            cut_offs: Mutex::default(),
            records: startup.is_testing().then(Mutex::default),
        }
    }
}

// Every application has a bus.
pub(crate) fn install(app: App) -> App {
    let errors = app.error_maps.clone();
    app.provide(Phase::BeforeServices, |startup| async move {
        let core = Arc::new(Core::new(&startup, errors));
        startup.insert(Anchor(Some(core.clone())));
        Ok(Bus(Link::Lent(Arc::downgrade(&core))))
    })
    .check(registry::check)
}

// Called when every start step has run: the bus keeps the services, and no longer the
// handle that started the application.
pub(crate) fn started(startup: &Startup) {
    let Ok(Anchor(Some(core))) = startup.get() else {
        return;
    };
    // The services the core keeps must not hold it.
    startup.insert(Anchor(None));
    let services = startup.services();
    *core.source.write().unwrap_or_else(PoisonError::into_inner) = Source::Started(services);
    startup.insert(Anchor(Some(core.clone())));
    // Routes and background work take their bus from the handle, and may outlive the rest.
    startup.insert(Bus(Link::Held(core)));
    registry::log_handlers(startup.model());
}
