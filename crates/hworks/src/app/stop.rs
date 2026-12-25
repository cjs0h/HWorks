use std::any::type_name;
use std::panic::AssertUnwindSafe;
use std::sync::PoisonError;

use futures_util::FutureExt;

use super::start::{chain, written_in};
use super::{App, Running, StartStep};
use crate::errors::BoxError;
use crate::log;
use crate::services::Startup;

impl App {
    // Runs once when `serve` is ending, after the requests and the tracked work.
    pub fn on_stop<F, Fut>(mut self, step: F) -> Self
    where
        F: FnOnce(Startup) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), BoxError>> + Send + 'static,
    {
        let run: StartStep = Box::new(move |startup| Box::pin(step(startup)));
        self.stops.push((type_name::<F>(), run));
        self
    }
}

impl Running {
    // The first call takes the steps, so they run once.
    pub(super) async fn run_stop_steps(&self) {
        let steps = std::mem::take(&mut *self.stops.lock().unwrap_or_else(PoisonError::into_inner));
        let all = async {
            for (origin, step) in steps {
                let startup = self.startup.clone();
                let run = AssertUnwindSafe(async move { step(startup).await });
                let why = match run.catch_unwind().await {
                    Ok(Ok(())) => continue,
                    Ok(Err(error)) => match crate::bus::json_fault_in(&*error) {
                        Some(fault) => format!("JSON {fault}"),
                        None => chain(&*error),
                    },
                    Err(_) => "it panicked".to_owned(),
                };
                let from = written_in(origin);
                log::error(&format!("the stop step from `{from}` failed: {why}"));
            }
        };
        if tokio::time::timeout(self.grace, all).await.is_err() {
            log::warn("cutting off the stop steps still running after the grace period");
        }
    }
}
