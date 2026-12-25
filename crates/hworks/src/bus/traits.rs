use futures_util::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::Sender;
use crate::errors::ApiError;
use crate::services::inject::Inject;

// Either kind of command. `NAME` identifies it outside the program.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a command",
    note = "add #[command] to it"
)]
pub trait AnyCommand: Serialize + DeserializeOwned + Send + 'static {
    const NAME: &'static str;
    // Set by `#[command(stream = T)]`, for what is known of a command without its handler.
    #[doc(hidden)]
    const STREAMS: bool = false;
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a command with one result",
    note = "add #[command] or #[command(result = T)] to it; a #[command(stream = T)] goes through \
            `Bus::stream` and `StreamHandler`"
)]
pub trait Command: AnyCommand {
    type Output: Serialize + DeserializeOwned + Send + 'static;
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a streaming command",
    note = "add #[command(stream = T)] to it"
)]
pub trait StreamCommand: AnyCommand {
    type Item: Serialize + DeserializeOwned + Send + 'static;
}

#[diagnostic::on_unimplemented(message = "`{Self}` is not an event", note = "add #[event] to it")]
pub trait Event: Serialize + DeserializeOwned + Send + Sync + 'static {
    const NAME: &'static str;
}

pub trait CommandHandler: Inject + Send + Sync + 'static {
    type Command: Command;

    fn handle(
        &self,
        command: Self::Command,
    ) -> impl Future<Output = Result<<Self::Command as Command>::Output, ApiError>> + Send;
}

pub trait StreamHandler: Inject + Send + Sync + 'static {
    type Command: StreamCommand;

    fn handle(
        &self,
        command: Self::Command,
        out: Sender<<Self::Command as StreamCommand>::Item>,
    ) -> impl Future<Output = Result<(), ApiError>> + Send;
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` is not an event handler",
    note = "put #[event_handler] on it and implement `EventHandler` for it"
)]
pub trait EventHandler: Inject + Send + Sync + 'static {
    type Event: Event;

    fn handle(&self, event: &Self::Event) -> impl Future<Output = Result<(), ApiError>> + Send;
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a command middleware",
    note = "put #[command_middleware] on it and implement `CommandMiddleware` for it"
)]
pub trait CommandMiddleware: Inject + Send + Sync + 'static {
    // Stops the command by returning an error instead of running `next`.
    fn run(
        &self,
        command: &str,
        next: CommandNext,
    ) -> impl Future<Output = Result<CommandOutcome, ApiError>> + Send;
}

pub struct CommandNext(Box<dyn FnOnce() -> BoxFuture<'static, CommandOutcome> + Send>);

impl CommandNext {
    pub(super) fn new(
        run: impl FnOnce() -> BoxFuture<'static, CommandOutcome> + Send + 'static,
    ) -> Self {
        Self(Box::new(run))
    }

    pub fn run(self) -> BoxFuture<'static, CommandOutcome> {
        (self.0)()
    }
}

// What became of a command. It carries no result: that stays with the call, so a middleware
// cannot report success for a command that did not run.
pub struct CommandOutcome(pub(super) Result<(), ApiError>);

impl CommandOutcome {
    pub fn succeeded(&self) -> bool {
        self.0.is_ok()
    }
}
