use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

// One `Arc`: requests copy it, and to copy a token takes its lock.
#[derive(Clone, Default)]
pub struct Tasks(Arc<Shared>);

#[derive(Default)]
struct Shared {
    tracker: TaskTracker,
    stop: CancellationToken,
    abort: CancellationToken,
}

impl Tasks {
    // Outlives the caller. The handle yields `None` if the grace period ends first.
    pub fn spawn<F>(&self, future: F) -> JoinHandle<Option<F::Output>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let abort = self.0.abort.clone();
        self.0
            .tracker
            .spawn(async move { abort.run_until_cancelled(future).await })
    }

    // Waited for like `spawn`, but not cut off: for what must still happen when the grace
    // period ends.
    pub(crate) fn spawn_to_end<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.0.tracker.spawn(future)
    }

    pub fn stopping(&self) -> impl Future<Output = ()> + Send + use<> {
        self.0.stop.clone().cancelled_owned()
    }

    pub fn is_stopping(&self) -> bool {
        self.0.stop.is_cancelled()
    }

    pub(crate) fn stop(&self) {
        self.0.stop.cancel();
    }

    // Completes when the grace period has run out.
    pub(crate) fn aborted(&self) -> impl Future<Output = ()> + Send + use<> {
        self.0.abort.clone().cancelled_owned()
    }

    // Cancelled when `aborted` completes. What waits often waits on one of its own: every wait on
    // the shared token takes the same lock.
    pub(crate) fn abort_token(&self) -> CancellationToken {
        self.0.abort.child_token()
    }

    pub(crate) fn abort(&self) {
        self.0.abort.cancel();
    }

    pub(crate) async fn shutdown(&self, grace: Duration) {
        self.0.stop.cancel();
        self.0.tracker.close();
        if tokio::time::timeout(grace, self.0.tracker.wait())
            .await
            .is_err()
        {
            self.0.abort.cancel();
            let _ = tokio::time::timeout(Duration::from_secs(1), self.0.tracker.wait()).await;
        }
    }
}
