// What job queues and remote calls are built on.
#![cfg_attr(not(test), allow(dead_code))]

use std::any::TypeId;
use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::future::{BoxFuture, join_all};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use super::registry::{ByName, registered};
use super::{
    AnyCommand, Bus, Command, CommandStream, Core, DEEPEST, DEPTH, Event, JsonText, Limit,
    PANICKED, Refused, Remote, Sender, StreamCommand, carried, fault, json, lock, no_handler, read,
    settle, write,
};
use crate::app::Model;
use crate::errors::{ApiError, Result, StartupError};
use crate::log;
use crate::services::walk::short_name;

// Takes over `send` and `stream` for one command, such as a call to another service.
pub(crate) trait CommandSender: Send + Sync + 'static {
    fn send(&self, name: &'static str, payload: JsonText) -> BoxFuture<'static, Result<JsonText>>;

    // A command that waited in a job queue, whose own time limit bounds it.
    fn send_queued(
        &self,
        name: &'static str,
        payload: JsonText,
    ) -> BoxFuture<'static, Result<JsonText>> {
        self.send(name, payload)
    }

    fn stream(
        &self,
        name: &'static str,
        payload: JsonText,
    ) -> BoxFuture<'static, Result<CommandStream<JsonText>>>;
}

// Receives every published event of one name, next to the local handlers.
pub(crate) type Tap = Arc<dyn Fn(JsonText) -> BoxFuture<'static, Result<()>> + Send + Sync>;

// How long a chain of calls and events led to this task: 0 outside every handler. A call that
// leaves the process takes it along.
pub(crate) fn depth() -> u32 {
    DEPTH.try_with(|depth| *depth).unwrap_or(0)
}

// Runs `work` as at the end of a chain that long, for a call that came from another process.
// The number is the caller's word, so no more of it is taken than a chain may have.
pub(crate) fn at_depth<F: Future>(depth: u32, work: F) -> impl Future<Output = F::Output> {
    DEPTH.scope(depth.min(DEEPEST), work)
}

// The error of a call that another process refused: logged here at most once a second, and like
// the bus's own refusals by nothing else.
#[allow(dead_code)] // for remote calls
pub(crate) fn refused_elsewhere(why: String) -> ApiError {
    // When the last such line was, and how many calls have been refused since.
    static ELSEWHERE: Mutex<(Option<Instant>, u64)> = Mutex::new((None, 0));
    let due = {
        let (said, unsaid) = &mut *lock(&ELSEWHERE);
        *unsaid += 1;
        let due = said.is_none_or(|said| said.elapsed() >= Duration::from_secs(1));
        due.then(|| {
            *said = Some(Instant::now());
            std::mem::take(unsaid)
        })
    };
    if let Some(refused) = due {
        log::error(&format!(
            "{why} ({refused} refused since the last such line)"
        ));
    }
    ApiError::internal(Refused(why))
}

// A command or event that this application handles.
pub(crate) struct Handled {
    pub(crate) name: &'static str,
    pub(crate) type_id: TypeId,
    pub(crate) type_name: &'static str,
    // Whether it is a streaming command.
    pub(crate) streams: bool,
}

pub(crate) struct Catalog {
    pub(crate) commands: Vec<Handled>,
    pub(crate) events: Vec<Handled>,
}

impl Catalog {
    pub(crate) fn has_handler(&self, command: TypeId) -> bool {
        self.commands.iter().any(|c| c.type_id == command)
    }
}

// Stops the handlers of a delivery that is given up.
struct Stopping(Vec<AbortHandle>);

impl Drop for Stopping {
    fn drop(&mut self) {
        for handler in &self.0 {
            handler.abort();
        }
    }
}

// Usable in startup checks as well as at start.
pub(crate) fn catalog(model: &Model) -> Catalog {
    let registered = registered(model);
    let commands = registered
        .commands
        .iter()
        .map(|def| Handled {
            name: def.name,
            type_id: def.command,
            type_name: def.command_type,
            streams: matches!(def.by_name, ByName::Stream(_)),
        })
        .collect();
    let mut events: Vec<Handled> = Vec::new();
    for def in &registered.events {
        if !events.iter().any(|e| e.type_id == def.event) {
            events.push(Handled {
                name: def.name,
                type_id: def.event,
                type_name: def.event_type,
                streams: false,
            });
        }
    }
    Catalog { commands, events }
}

fn gone() -> StartupError {
    StartupError::new("the application of this bus is gone")
}

// A command from its JSON.
fn decoded<C: AnyCommand>(payload: JsonText) -> Result<C> {
    json(
        format_args!("the payload is not a valid `{}`", C::NAME),
        ApiError::bad_request,
        || payload.read(),
    )
}

pub(super) fn send_json<C: Command>(
    core: Arc<Core>,
    payload: JsonText,
) -> BoxFuture<'static, Result<JsonText>> {
    Box::pin(async move {
        let command: C = decoded(payload)?;
        let result = core.execute(command).await?;
        json(
            format_args!("the result of `{}` cannot be written as JSON", C::NAME),
            ApiError::internal,
            || JsonText::of(&result),
        )
    })
}

pub(super) fn stream_json<C: StreamCommand>(
    core: Arc<Core>,
    payload: JsonText,
) -> BoxFuture<'static, Result<CommandStream<JsonText>>> {
    Box::pin(async move {
        let command: C = decoded(payload)?;
        let items = core.open(command).await?;
        Ok(CommandStream::new(items.map(|item| {
            let item = item?;
            json(
                format_args!("an item of `{}` cannot be written as JSON", C::NAME),
                ApiError::internal,
                || JsonText::of(&item),
            )
        })))
    })
}

// Copies the stream a sender answers with into a local one. Nothing of the sender runs before
// `answer` is polled, inside the middleware.
pub(super) fn relay<T: Send + 'static>(
    name: &'static str,
    answer: impl Future<Output = Result<CommandStream<JsonText>>> + Send + 'static,
    convert: fn(JsonText) -> Result<T>,
) -> impl FnOnce(Sender<T>, oneshot::Sender<()>) -> BoxFuture<'static, Result<()>> {
    move |out, ready| {
        Box::pin(carried("the remote sender", name, async move {
            let mut items = answer.await?;
            let _ = ready.send(());
            while let Some(item) = items.next().await {
                out.send(convert(item?)?).await?;
            }
            Ok(())
        }))
    }
}

impl Core {
    fn by_name(&self, name: &str) -> Option<ByName> {
        if let Some(id) = self.command_names.get(name) {
            return Some(self.commands[id].by_name);
        }
        let fakes = read(&self.fakes);
        fakes.values().find(|f| f.name == name).map(|f| f.by_name)
    }

    fn sender_named(&self, name: &str) -> Option<Remote> {
        let senders = read(&self.senders);
        senders.values().find(|(n, _)| *n == name).cloned()
    }
}

impl Bus {
    // Whether `send` or `stream` of `C` would reach a handler, a fake or a sender.
    pub(crate) fn can_send<C: AnyCommand>(&self) -> bool {
        self.core().is_ok_and(|core| {
            let id = TypeId::of::<C>();
            core.commands.contains_key(&id)
                || read(&core.fakes).contains_key(&id)
                || core.sender(id).is_some()
        })
    }

    // The names that `send_by_name` can run: commands with one result that have a handler or a
    // fake, and those with a sender. A sender's may be a streaming one, which is never queued.
    pub(crate) fn sendable(&self) -> Vec<&'static str> {
        let Ok(core) = self.core() else {
            return Vec::new();
        };
        let handled = core.command_names.iter();
        let mut names: BTreeSet<&'static str> = handled
            .filter(|(_, id)| matches!(core.commands[id].by_name, ByName::Send(_)))
            .map(|(name, _)| *name)
            .collect();
        let fakes = read(&core.fakes);
        let faked = fakes.values();
        let faked = faked.filter(|f| matches!(f.by_name, ByName::Send(_)));
        names.extend(faked.map(|f| f.name));
        names.extend(read(&core.senders).values().map(|(name, _)| *name));
        names.into_iter().collect()
    }

    // Takes over `send` and `stream` of `C`. Refused for a command handled here, and for a
    // name that another command has.
    pub(crate) fn set_sender<C: AnyCommand>(
        &self,
        sender: impl CommandSender,
    ) -> std::result::Result<(), StartupError> {
        let core = self.core().map_err(|_| gone())?;
        let id = TypeId::of::<C>();
        if let Some(local) = core.commands.get(&id) {
            let handler = short_name(local.handler_type);
            return Err(StartupError::new(format!(
                "`{handler}` handles the command `{}` here, so it cannot also be sent \
                 elsewhere: keep one of the two",
                C::NAME
            )));
        }
        core.claim::<C>("command", C::NAME)
            .map_err(StartupError::new)?;
        write(&core.senders).insert(id, (C::NAME, Arc::new(sender)));
        Ok(())
    }

    // Passes on every published `E`. Refused for a name that another event has.
    pub(crate) fn set_tap<E: Event>(
        &self,
        tap: impl Fn(JsonText) -> BoxFuture<'static, Result<()>> + Send + Sync + 'static,
    ) -> std::result::Result<(), StartupError> {
        let core = self.core().map_err(|_| gone())?;
        core.claim::<E>("event", E::NAME)
            .map_err(StartupError::new)?;
        write(&core.taps).insert(TypeId::of::<E>(), Arc::new(tap));
        Ok(())
    }

    // Runs a command from its name and JSON, as `send` would.
    pub(crate) async fn send_by_name(&self, name: &str, payload: JsonText) -> Result<JsonText> {
        self.run_by_name(name, payload, false).await
    }

    // As `send_by_name`, for a command that waited in a job queue.
    pub(crate) async fn send_queued_by_name(
        &self,
        name: &str,
        payload: JsonText,
    ) -> Result<JsonText> {
        self.run_by_name(name, payload, true).await
    }

    async fn run_by_name(&self, name: &str, payload: JsonText, queued: bool) -> Result<JsonText> {
        let core = self.core()?;
        let result = match core.by_name(name) {
            Some(ByName::Send(run)) => run(core.clone(), payload).await,
            Some(ByName::Stream(_)) => Err(ApiError::internal(format!(
                "`{name}` is a streaming command"
            ))),
            None => match core.sender_named(name) {
                Some((name, sender)) => {
                    let depth = core.deeper(name)?;
                    let work = async move {
                        match queued {
                            true => sender.send_queued(name, payload).await,
                            false => sender.send(name, payload).await,
                        }
                    };
                    let work = carried("the remote sender", name, work);
                    DEPTH
                        .scope(depth, core.chain("the remote sender", name, work))
                        .await
                }
                None => Err(no_handler(name)),
            },
        };
        result.map_err(|error| core.errors.apply(error))
    }

    // Runs a streaming command from its name and JSON, as `stream` would.
    pub(crate) async fn stream_by_name(
        &self,
        name: &str,
        payload: JsonText,
    ) -> Result<CommandStream<JsonText>> {
        let core = self.core()?;
        let result = match core.by_name(name) {
            Some(ByName::Stream(run)) => run(core.clone(), payload).await,
            Some(ByName::Send(_)) => Err(ApiError::internal(format!(
                "`{name}` is not a streaming command"
            ))),
            None => match core.sender_named(name) {
                Some((name, sender)) => {
                    let answer = async move { sender.stream(name, payload).await };
                    let work = relay(name, answer, Ok);
                    core.pipe(core.deeper(name)?, "the remote sender", name, work)
                        .await
                }
                None => Err(no_handler(name)),
            },
        };
        let errors = core.errors.clone();
        match result {
            Ok(items) => {
                Ok(CommandStream::new(items.map(move |item| {
                    item.map_err(|error| errors.apply(error))
                })))
            }
            Err(error) => Err(core.errors.apply(error)),
        }
    }

    // Runs the local handlers of an event from its name and JSON, and fails unless all of
    // them succeeded, with an error that has been logged. Dropping it stops them. Taps are left
    // out, so that a received event is not passed on again.
    pub(crate) async fn deliver(&self, name: &str, payload: JsonText) -> Result<()> {
        let core = self.core()?;
        let Some((&name, id)) = core.event_names.get_key_value(name) else {
            return Ok(());
        };
        let handlers = &core.events[id];
        let decode = handlers[0].decode;
        let event = match catch_unwind(AssertUnwindSafe(|| decode(payload))) {
            Ok(read) => read.map_err(|error| fault(&error)),
            Err(_) => Err(PANICKED.to_owned()),
        };
        // Whoever sends the payloads decides how often one cannot be read, so the line is
        // counted as a refusal's is. The error is not one: the caller says for itself that the
        // event was not handled.
        let event = event.map_err(|why| {
            let why = format!("the payload of the event `{name}` cannot be read: {why}");
            let _counted = core.refuse(Limit::Unreadable, name, why.clone());
            ApiError::internal(why)
        })?;
        let depth = core.deeper(name)?;
        let places = core.reserve(handlers.len(), name)?;
        let runs = core.run_handlers(handlers, name, event, depth, places);
        let _stopping = Stopping(runs.iter().map(|run| run.abort_handle()).collect());
        let results = join_all(runs.into_iter().map(settle)).await;
        results.into_iter().collect()
    }
}
