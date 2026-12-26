use std::any::{TypeId, type_name};
use std::sync::Arc;
use std::time::Duration;

use super::store::{DynJobStore, JobStore};
use crate::app::App;
use crate::bus::{AnyCommand, Bus};

#[derive(Clone, Default)]
pub struct JobSettings {
    pub(super) max_concurrency: Option<usize>,
    pub(super) time_limit: Option<Duration>,
    pub(super) size_limit: Option<usize>,
    pub(super) limits: Vec<Limits>,
    pub(super) store: Option<Arc<dyn DynJobStore>>,
    pub(super) crash_wait: Option<Duration>,
    pub(super) timing: Timing,
}

// What `limits_for` set for one command.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub(super) command: TypeId,
    pub(super) command_type: &'static str,
    pub(super) name: &'static str,
    pub(super) handled: fn(&Bus) -> bool,
    pub(super) concurrency: usize,
    pub(super) time_limit: Duration,
}

#[derive(Clone, Copy)]
pub(super) struct Timing {
    // How often an idle queue looks for work that nothing in this process announced.
    pub(super) poll: Duration,
    // How long a claim lasts without being renewed. It outlasts a short outage of the store,
    // and clocks of two instances that differ by less than it does.
    pub(super) lease: Duration,
    // How often it is renewed, and how soon a renewal that failed is tried again.
    pub(super) renew: Duration,
    pub(super) retry: Duration,
    pub(super) cleanup: Duration,
    // How long a statement of a worker's is waited for.
    pub(super) answer: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(1),
            lease: Duration::from_secs(5 * 60),
            renew: Duration::from_secs(30),
            retry: Duration::from_secs(5),
            cleanup: Duration::from_secs(60 * 60),
            answer: Duration::from_secs(5),
        }
    }
}

impl Timing {
    fn claims_last(&mut self, lease: Duration) {
        let most = Self::default();
        self.lease = lease;
        self.renew = most.renew.min(lease / 10);
        self.retry = most.retry.min(lease / 20);
    }
}

impl JobSettings {
    pub fn new() -> Self {
        Self::default()
    }

    // How many jobs of one command this instance runs at once.
    pub fn max_concurrency(mut self, jobs: usize) -> Self {
        self.max_concurrency = Some(jobs);
        self
    }

    pub fn time_limit(mut self, limit: Duration) -> Self {
        self.time_limit = Some(limit);
        self
    }

    pub fn retry_after_crash(mut self, wait: Duration) -> Self {
        self.crash_wait = Some(wait);
        self.timing.claims_last(wait);
        self
    }

    // The most bytes that a job's payload, and its result, may be as JSON. 1 MiB unless set.
    pub fn size_limit(mut self, bytes: usize) -> Self {
        self.size_limit = Some(bytes);
        self
    }

    pub fn limits_for<C: AnyCommand>(mut self, concurrency: usize, time_limit: Duration) -> Self {
        let command = TypeId::of::<C>();
        self.limits.retain(|limits| limits.command != command);
        self.limits.push(Limits {
            command,
            command_type: type_name::<C>(),
            name: C::NAME,
            handled: Bus::can_send::<C>,
            concurrency,
            time_limit,
        });
        self
    }

    pub fn store(mut self, store: impl JobStore) -> Self {
        self.store = Some(Arc::new(store));
        self
    }

    #[cfg(test)]
    pub(crate) fn timing(mut self, poll: Duration, lease: Duration, cleanup: Duration) -> Self {
        self.timing = Timing {
            poll,
            lease,
            renew: lease / 10,
            retry: lease / 20,
            cleanup,
            answer: self.timing.answer,
        };
        self
    }

    #[cfg(test)]
    pub(crate) fn answer_within(mut self, limit: Duration) -> Self {
        self.timing.answer = limit;
        self
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct JobOptions {
    pub(super) run_after: Option<Duration>,
    pub(super) expire_after: Option<Duration>,
}

impl JobOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn run_after(mut self, delay: Duration) -> Self {
        self.run_after = Some(delay);
        self
    }

    // Counted from when the job is queued.
    pub fn expire_after(mut self, lifetime: Duration) -> Self {
        self.expire_after = Some(lifetime);
        self
    }
}

impl App {
    pub fn jobs(mut self, settings: JobSettings) -> Self {
        self.extensions_mut().insert(settings);
        self
    }
}
