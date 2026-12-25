use super::command::Command;
use super::{App, Running, StartOptions};
use crate::errors::StartupError;
use crate::log;

impl App {
    // `TestApp` starts the application here, and `serve` and `into_router` through
    // `launch_or_run`. It does not look at `HWORKS_COMMAND`, so applications cannot call it.
    pub(crate) async fn launch(self, options: StartOptions) -> Result<Running, StartupError> {
        self.assemble().begin(options).await
    }

    // `None` when `HWORKS_COMMAND` asked for a job instead, and it is done.
    pub(crate) async fn launch_or_run(self) -> Result<Option<Running>, StartupError> {
        log::set_up(std::io::stderr);
        match Command::requested()? {
            Some(command) => Box::pin(command.run(self)).await.map(|()| None),
            None => Box::pin(self.launch(StartOptions::default()))
                .await
                .map(Some),
        }
    }
}
