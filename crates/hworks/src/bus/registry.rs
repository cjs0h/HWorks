use std::any::{Any, TypeId, type_name};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::Value;

use super::seams::{send_json, stream_json};
use super::{
    AnyCommand, Command, CommandHandler, CommandMiddleware, CommandNext, CommandOutcome,
    CommandStream, Core, Event, EventHandler, Sender, StreamCommand, StreamHandler,
};
use crate::app::{App, Model};
use crate::discovery::{self, Discovered};
use crate::errors::ApiError;
use crate::log;
use crate::services::inject::{Dependency, Inject, Kind, Scope};
use crate::services::walk::{Walk, short_name};

// What the functions below answer with.
type Answer<T> = BoxFuture<'static, Result<T, ApiError>>;

type AnyEvent = Arc<dyn Any + Send + Sync>;

pub(super) type Run<C> = fn(Scope, C) -> Answer<<C as Command>::Output>;

pub(super) type RunStream<C> = fn(
    Scope,
    C,
    Sender<<C as StreamCommand>::Item>,
    tokio::sync::oneshot::Sender<()>,
) -> Answer<()>;

#[derive(Clone, Copy)]
pub(super) enum ByName {
    Send(fn(Arc<Core>, Value) -> Answer<Value>),
    Stream(fn(Arc<Core>, Value) -> Answer<CommandStream<Value>>),
}

pub struct CommandDef {
    pub(super) name: &'static str,
    pub(super) command: TypeId,
    pub(super) command_type: &'static str,
    pub(super) handler: TypeId,
    pub(super) handler_type: &'static str,
    pub(super) dependencies: fn() -> Vec<Dependency>,
    // A `Run<C>` or a `RunStream<C>` for the command type `C`.
    pub(super) run: Box<dyn Any + Send + Sync>,
    pub(super) by_name: ByName,
}

impl CommandDef {
    fn new<H: Inject, C: AnyCommand>(run: Box<dyn Any + Send + Sync>, by_name: ByName) -> Self {
        Self {
            name: C::NAME,
            command: TypeId::of::<C>(),
            command_type: type_name::<C>(),
            handler: TypeId::of::<H>(),
            handler_type: type_name::<H>(),
            dependencies: H::dependencies,
            run,
            by_name,
        }
    }
}

pub(super) struct EventDef {
    pub(super) name: &'static str,
    pub(super) event: TypeId,
    pub(super) event_type: &'static str,
    pub(super) handler: TypeId,
    pub(super) handler_type: &'static str,
    pub(super) dependencies: fn() -> Vec<Dependency>,
    pub(super) run: fn(Scope, AnyEvent) -> Answer<()>,
    pub(super) decode: fn(Value) -> serde_json::Result<AnyEvent>,
}

pub(super) struct Middleware {
    pub(super) type_name: &'static str,
    dependencies: fn() -> Vec<Dependency>,
    pub(super) run: fn(Scope, &'static str, CommandNext) -> Answer<CommandOutcome>,
}

pub struct Single;
pub struct Streaming;

// `K` tells the two handler traits apart, so that one attribute serves both.
#[diagnostic::on_unimplemented(
    message = "`{Self}` has #[command_handler] but handles no command",
    note = "implement `CommandHandler` for it, or `StreamHandler` for a #[command(stream = T)]"
)]
pub trait HandlerKind<K> {
    fn define() -> CommandDef;
}

impl<H: CommandHandler> HandlerKind<Single> for H {
    fn define() -> CommandDef {
        let run: Run<H::Command> = run_command::<H>;
        CommandDef::new::<H, H::Command>(Box::new(run), ByName::Send(send_json::<H::Command>))
    }
}

impl<H: StreamHandler> HandlerKind<Streaming> for H {
    fn define() -> CommandDef {
        let run: RunStream<H::Command> = run_stream::<H>;
        CommandDef::new::<H, H::Command>(Box::new(run), ByName::Stream(stream_json::<H::Command>))
    }
}

pub fn command_def<H: HandlerKind<K>, K>() -> CommandDef {
    H::define()
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a command handler",
    note = "put #[command_handler] on it"
)]
pub trait DeclaredCommandHandler {
    fn define() -> CommandDef;
}

fn run_command<H: CommandHandler>(
    scope: Scope,
    command: H::Command,
) -> Answer<<H::Command as Command>::Output> {
    Box::pin(async move { scope.build::<H>()?.handle(command).await })
}

fn run_stream<H: StreamHandler>(
    scope: Scope,
    command: H::Command,
    out: Sender<<H::Command as StreamCommand>::Item>,
    ready: tokio::sync::oneshot::Sender<()>,
) -> Answer<()> {
    Box::pin(async move {
        let handler = scope.build::<H>()?;
        let _ = ready.send(());
        handler.handle(command, out).await
    })
}

fn run_event<H: EventHandler>(scope: Scope, event: AnyEvent) -> Answer<()> {
    Box::pin(async move {
        let event = event
            .downcast::<H::Event>()
            .map_err(|_| ApiError::internal("an event reached a handler of another type"))?;
        scope.build::<H>()?.handle(&event).await
    })
}

fn decode<E: Event>(payload: Value) -> serde_json::Result<AnyEvent> {
    let event: E = serde_json::from_value(payload)?;
    Ok(Arc::new(event))
}

fn event_def<H: EventHandler>() -> EventDef {
    EventDef {
        name: <H::Event as Event>::NAME,
        event: TypeId::of::<H::Event>(),
        event_type: type_name::<H::Event>(),
        handler: TypeId::of::<H>(),
        handler_type: type_name::<H>(),
        dependencies: H::dependencies,
        run: run_event::<H>,
        decode: decode::<H::Event>,
    }
}

fn middleware<M: CommandMiddleware>() -> Middleware {
    Middleware {
        type_name: type_name::<M>(),
        dependencies: M::dependencies,
        run: |scope, command, next| {
            Box::pin(async move { scope.build::<M>()?.run(command, next).await })
        },
    }
}

pub struct CommandHandlerEntry {
    module: &'static str,
    define: fn() -> CommandDef,
}

impl CommandHandlerEntry {
    pub const fn new<H: DeclaredCommandHandler>(module: &'static str) -> Self {
        Self {
            module,
            define: H::define,
        }
    }
}

impl Discovered for CommandHandlerEntry {
    fn module(&self) -> &'static str {
        self.module
    }
}

inventory::collect!(CommandHandlerEntry);

pub struct EventHandlerEntry {
    module: &'static str,
    define: fn() -> EventDef,
}

impl EventHandlerEntry {
    pub const fn new<H: EventHandler>(module: &'static str) -> Self {
        Self {
            module,
            define: event_def::<H>,
        }
    }
}

impl Discovered for EventHandlerEntry {
    fn module(&self) -> &'static str {
        self.module
    }
}

inventory::collect!(EventHandlerEntry);

// The most event-handler runs in flight at once.
pub(super) struct MostRuns(pub(super) usize);

impl Default for MostRuns {
    fn default() -> Self {
        Self(100_000)
    }
}

pub(super) fn most_runs(model: &Model) -> usize {
    let set = model.extensions().get::<MostRuns>();
    set.unwrap_or(&MostRuns::default()).0
}

// What was registered by hand.
#[derive(Default)]
struct ByHand {
    commands: Vec<fn() -> CommandDef>,
    events: Vec<fn() -> EventDef>,
    middleware: Vec<fn() -> Middleware>,
}

impl App {
    pub fn command_handler<H: DeclaredCommandHandler>(mut self) -> Self {
        let by_hand = self.extensions_mut().get_or_default::<ByHand>();
        by_hand.commands.push(H::define);
        self
    }

    pub fn event_handler<H: EventHandler>(mut self) -> Self {
        let by_hand = self.extensions_mut().get_or_default::<ByHand>();
        by_hand.events.push(event_def::<H>);
        self
    }

    // Event-handler runs in flight at once, awaited or not: 100,000 unless set here. A publish
    // that would pass the limit runs none of its handlers and fails.
    pub fn max_running_event_handlers(mut self, max: usize) -> Self {
        self.extensions_mut().get_or_default::<MostRuns>().0 = max;
        self
    }

    // Wraps every command, in the order added.
    pub fn command_middleware<M: CommandMiddleware>(mut self) -> Self {
        let by_hand = self.extensions_mut().get_or_default::<ByHand>();
        by_hand.middleware.push(middleware::<M>);
        self
    }
}

pub(super) struct Registered {
    pub(super) commands: Vec<CommandDef>,
    pub(super) events: Vec<EventDef>,
    pub(super) middleware: Vec<Middleware>,
}

pub(super) fn registered(model: &Model) -> Registered {
    let by_hand = model.extensions().get::<ByHand>();

    let mut commands: Vec<CommandDef> = model
        .linked::<CommandHandlerEntry>()
        .into_iter()
        .map(|entry| (entry.define)())
        .chain(
            by_hand
                .iter()
                .flat_map(|h| &h.commands)
                .map(|define| define()),
        )
        .collect();
    let mut seen = HashSet::new();
    commands.retain(|def| seen.insert(def.handler));
    commands.sort_by_key(|def| def.handler_type);

    let mut events: Vec<EventDef> = model
        .linked::<EventHandlerEntry>()
        .into_iter()
        .map(|entry| (entry.define)())
        .chain(
            by_hand
                .iter()
                .flat_map(|h| &h.events)
                .map(|define| define()),
        )
        .collect();
    seen.clear();
    events.retain(|def| seen.insert(def.handler));
    events.sort_by_key(|def| def.handler_type);

    let middleware = by_hand
        .iter()
        .flat_map(|h| &h.middleware)
        .map(|define| define())
        .collect();

    Registered {
        commands,
        events,
        middleware,
    }
}

// Whether the named crate holds a handler.
pub(crate) fn handles_in(name: &str) -> bool {
    let only = [name.to_owned()];
    !discovery::linked::<CommandHandlerEntry>(Some(&only)).is_empty()
        || !discovery::linked::<EventHandlerEntry>(Some(&only)).is_empty()
}

pub(super) fn log_handlers(model: &Model) {
    let Registered {
        commands, events, ..
    } = registered(model);
    let named = namer(
        commands
            .iter()
            .map(|d| d.handler_type)
            .chain(events.iter().map(|d| d.handler_type)),
    );
    for def in &commands {
        let handler = named(def.handler_type);
        log::info(&format!("command {} -> {handler}", def.name));
    }
    for def in &events {
        let handler = named(def.handler_type);
        log::info(&format!("event {} -> {handler}", def.name));
    }
}

// The short name, unless two of the types share it.
pub(super) fn namer<'a>(types: impl Iterator<Item = &'a str>) -> impl Fn(&str) -> String {
    let mut full: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for name in types {
        full.entry(short_name(name))
            .or_default()
            .insert(name.to_owned());
    }
    move |name| {
        let short = short_name(name);
        if full.get(&short).is_some_and(|names| names.len() > 1) {
            name.to_owned()
        } else {
            short
        }
    }
}

// Startup checks 14 and 21, and 6 and 10 for handlers and middleware.
pub(super) fn check(model: &Model, problems: &mut Vec<String>) {
    let Registered {
        commands,
        events,
        middleware,
    } = registered(model);
    let named = namer(
        commands
            .iter()
            .flat_map(|d| [d.command_type, d.handler_type])
            .chain(events.iter().flat_map(|d| [d.event_type, d.handler_type]))
            .chain(middleware.iter().map(|m| m.type_name)),
    );

    let mut handlers: BTreeMap<(&str, TypeId), Vec<String>> = BTreeMap::new();
    for def in &commands {
        handlers
            .entry((def.name, def.command))
            .or_default()
            .push(format!("`{}`", named(def.handler_type)));
    }
    for ((name, _), handlers) in &handlers {
        if handlers.len() > 1 {
            problems.push(format!(
                "{} handle the same command `{name}`: keep one handler per command",
                handlers.join(" and ")
            ));
        }
    }

    let most = most_runs(model);
    let mut runs: BTreeMap<(&str, TypeId), usize> = BTreeMap::new();
    for def in &events {
        *runs.entry((def.name, def.event)).or_default() += 1;
    }
    for ((name, _), handlers) in runs {
        if handlers > most {
            problems.push(format!(
                "the event `{name}` has {handlers} handlers and \
                 `max_running_event_handlers` is {most}, so no publish of it could run them: \
                 raise the limit to {handlers} or more"
            ));
        }
    }

    let commands_by_name = commands
        .iter()
        .map(|d| (d.name, (d.command_type, d.command)));
    check_names("command", commands_by_name, &named, problems);
    let events_by_name = events.iter().map(|d| (d.name, (d.event_type, d.event)));
    check_names("event", events_by_name, &named, problems);

    let provided = |id| model.provides(id);
    let mut walk = Walk {
        provided: &provided,
        anonymous: None,
        problems,
    };
    for def in &commands {
        let owner = named(def.handler_type);
        walk.check(&owner, Kind::CommandHandler, (def.dependencies)());
    }
    for def in &events {
        let owner = named(def.handler_type);
        walk.check(&owner, Kind::EventHandler, (def.dependencies)());
    }
    for step in &middleware {
        let owner = named(step.type_name);
        walk.check(&owner, Kind::CommandMiddleware, (step.dependencies)());
    }
}

fn check_names<'a>(
    what: &str,
    types: impl Iterator<Item = (&'a str, (&'a str, TypeId))>,
    named: &impl Fn(&str) -> String,
    problems: &mut Vec<String>,
) {
    let mut by_name: BTreeMap<&str, BTreeSet<(&str, TypeId)>> = BTreeMap::new();
    for (name, which) in types {
        by_name.entry(name).or_default().insert(which);
    }
    for (name, types) in by_name {
        if types.len() > 1 {
            let types: Vec<String> = types
                .iter()
                .map(|(full, _)| format!("`{}`", named(full)))
                .collect();
            problems.push(format!(
                "{} are both {what}s named `{name}`: give one of them another name with \
                 #[{what}(name = \"..\")]",
                types.join(" and ")
            ));
        }
    }
}
