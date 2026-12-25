use std::any::Any;
use std::fmt;
use std::time::{Duration, SystemTime};

use futures_util::future::BoxFuture;

use super::JobId;
use crate::errors::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Pending,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone)]
pub struct Job {
    pub id: JobId,
    // The command's name.
    pub name: String,
    // The command, as JSON.
    pub payload: String,
    pub state: JobState,
    // How many times the job has been claimed.
    pub attempts: u32,
    // A pending job may be claimed once this has passed, by the store's clock. It is the delay
    // before the first run or before a retry, and while an instance runs the job it is the end of
    // that instance's claim.
    pub ready_at: SystemTime,
    pub expires_at: SystemTime,
    // The token of the instance that claimed the job, until it gives the claim up.
    pub owner: Option<String>,
    // The result, as JSON, once the job has succeeded; of one that has failed, why, where
    // HWorks says.
    pub result: Option<String>,
}

// A job to be stored.
#[derive(Clone)]
pub struct NewJob {
    pub id: JobId,
    // The command's name.
    pub name: String,
    // The command, as JSON.
    pub payload: String,
    // How long from now it may first be claimed, and how long from now it expires.
    pub run_after: Duration,
    pub expire_after: Duration,
}

impl fmt::Debug for NewJob {
    // Without the payload, which must not reach a log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewJob")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("run_after", &self.run_after)
            .field("expire_after", &self.expire_after)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for Job {
    // Without the payload and the result, which must not reach a log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Job")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("state", &self.state)
            .field("attempts", &self.attempts)
            .field("ready_at", &self.ready_at)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

// Where jobs are kept. The store keeps the time: it is told lengths of time, which count from its
// own now, so that the clocks of the instances that share it are never compared. Each call is one
// atomic step, so that in SQL it is one statement; the ones that answer `bool` say whether they
// changed the job. Only a pending job is ever changed.
pub trait JobStore: Send + Sync + 'static {
    // Adds a new job.
    fn add(&self, job: NewJob) -> impl Future<Output = Result<()>> + Send;

    fn get(&self, id: JobId) -> impl Future<Output = Result<Option<Job>>> + Send;

    // At most `limit` pending jobs of the command `name` that are ready and have not expired,
    // those ready longest first. One with an owner is a job whose claim has ended.
    //
    // A store that cannot pass over expired jobs cheaply may mark those in the way of others as
    // `expire` does, and return them too, with the state `Failed`.
    fn due(&self, name: &str, limit: usize) -> impl Future<Output = Result<Vec<Job>>> + Send;

    // Claims a job that is still due as `due` describes and that has no owner: sets `owner`,
    // makes it ready again once `lease` has passed, and counts an attempt. Of two claims at once,
    // one succeeds.
    fn claim(
        &self,
        id: JobId,
        owner: &str,
        lease: Duration,
    ) -> impl Future<Output = Result<bool>> + Send;

    // Makes a job claimed with `owner` ready again once `lease` has passed.
    fn renew(
        &self,
        id: JobId,
        owner: &str,
        lease: Duration,
    ) -> impl Future<Output = Result<bool>> + Send;

    // Gives a claim of `from` that has ended to `to`, for as long as `lease`, without counting an
    // attempt.
    fn take_over(
        &self,
        id: JobId,
        from: &str,
        to: &str,
        lease: Duration,
    ) -> impl Future<Output = Result<bool>> + Send;

    // A job claimed with `owner` has succeeded.
    fn finish(
        &self,
        id: JobId,
        owner: &str,
        result: String,
    ) -> impl Future<Output = Result<bool>> + Send;

    // Gives up the claim `owner` holds: the job may be claimed again once `delay` has passed.
    fn release(
        &self,
        id: JobId,
        owner: &str,
        delay: Duration,
    ) -> impl Future<Output = Result<bool>> + Send;

    // A job claimed with `owner` has failed for good. `why`, if given, is kept as its result.
    fn fail(
        &self,
        id: JobId,
        owner: &str,
        why: Option<String>,
    ) -> impl Future<Output = Result<bool>> + Send;

    // As `fail`, but only for a job that expires no later than `within` from now.
    fn fail_expiring(
        &self,
        id: JobId,
        owner: &str,
        within: Duration,
    ) -> impl Future<Output = Result<bool>> + Send;

    // Cancels a pending job, claimed or not.
    fn cancel(&self, id: JobId) -> impl Future<Output = Result<bool>> + Send;

    // At most `limit` pending jobs that have expired and that are ready, so that no claim is
    // still running.
    fn overdue(&self, limit: usize) -> impl Future<Output = Result<Vec<Job>>> + Send;

    // Marks a job as failed if it is still as `overdue` describes.
    fn expire(&self, id: JobId) -> impl Future<Output = Result<bool>> + Send;

    // Deletes jobs that are no longer pending and have expired, and says how many. It need not
    // delete all of them at once: it is called again until it says none.
    fn remove(&self) -> impl Future<Output = Result<u64>> + Send;
}

// `JobStore` in a form that can be boxed.
macro_rules! erased {
    ($(fn $method:ident($($argument:ident: $type:ty),*) -> $output:ty;)*) => {
        pub(super) trait DynJobStore: Any + Send + Sync {
            $(fn $method<'a>(&'a self, $($argument: $type),*) -> BoxFuture<'a, Result<$output>>;)*
        }

        impl<S: JobStore> DynJobStore for S {
            $(fn $method<'a>(&'a self, $($argument: $type),*) -> BoxFuture<'a, Result<$output>> {
                Box::pin(JobStore::$method(self, $($argument),*))
            })*
        }
    };
}

erased! {
    fn add(job: NewJob) -> ();
    fn get(id: JobId) -> Option<Job>;
    fn due(name: &'a str, limit: usize) -> Vec<Job>;
    fn claim(id: JobId, owner: &'a str, lease: Duration) -> bool;
    fn renew(id: JobId, owner: &'a str, lease: Duration) -> bool;
    fn take_over(id: JobId, from: &'a str, to: &'a str, lease: Duration) -> bool;
    fn finish(id: JobId, owner: &'a str, result: String) -> bool;
    fn release(id: JobId, owner: &'a str, delay: Duration) -> bool;
    fn fail(id: JobId, owner: &'a str, why: Option<String>) -> bool;
    fn fail_expiring(id: JobId, owner: &'a str, within: Duration) -> bool;
    fn cancel(id: JobId) -> bool;
    fn overdue(limit: usize) -> Vec<Job>;
    fn expire(id: JobId) -> bool;
    fn remove() -> u64;
}
