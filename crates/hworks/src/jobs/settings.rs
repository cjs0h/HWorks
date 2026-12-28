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
    pub(super) waits: Vec<Waits>,
    pub(super) store: Option<Arc<dyn DynJobStore>>,
    pub(super) crash_wait: Option<Duration>,
    pub(super) timing: Timing,
}

// The command that a setting is for.
#[derive(Clone, Copy)]
pub(super) struct Target {
    pub(super) id: TypeId,
    pub(super) type_name: &'static str,
    pub(super) name: &'static str,
    pub(super) handled: fn(&Bus) -> bool,
}

impl Target {
    fn of<C: AnyCommand>() -> Self {
        Self {
            id: TypeId::of::<C>(),
            type_name: type_name::<C>(),
            name: C::NAME,
            handled: Bus::can_send::<C>,
        }
    }
}

// What `limits_for` set for one command.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub(super) command: Target,
    pub(super) concurrency: usize,
    pub(super) time_limit: Duration,
}

// What `retry_waits_for` set for one command.
#[derive(Clone)]
pub(super) struct Waits {
    pub(super) command: Target,
    pub(super) waits: Vec<Duration>,
}

impl Waits {
    // The wait after the attempt numbered `attempts`, which is the last one from there on.
    pub(super) fn after(&self, attempts: u32) -> Duration {
        let at = usize::try_from(attempts.saturating_sub(1)).unwrap_or(usize::MAX);
        let wait = self.waits.get(at).or(self.waits.last());
        wait.copied().unwrap_or_default()
    }

    pub(super) fn total(&self) -> Duration {
        let mut waits = self.waits.iter();
        waits
            .try_fold(Duration::ZERO, |sum, wait| sum.checked_add(*wait))
            .unwrap_or(Duration::MAX)
    }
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
        let command = Target::of::<C>();
        self.limits.retain(|limits| limits.command.id != command.id);
        self.limits.push(Limits {
            command,
            concurrency,
            time_limit,
        });
        self
    }

    /// How long a job of this command waits before each new try: the first wait after its first
    /// failed try, the second after the next, and the last one again and again from there on.
    /// Without it a job waits a second, then twice as long each time, up to five minutes.
    ///
    /// Such a job expires four hours after all of these waits have passed, instead of four hours
    /// after it is queued, unless [`JobOptions::expire_after`] says when. Every instance that
    /// queues or runs the command needs the same waits.
    pub fn retry_waits_for<C: AnyCommand>(
        mut self,
        waits: impl IntoIterator<Item = Duration>,
    ) -> Self {
        let command = Target::of::<C>();
        self.waits.retain(|waits| waits.command.id != command.id);
        self.waits.push(Waits {
            command,
            waits: waits.into_iter().collect(),
        });
        self
    }

    // Each command that has a setting of its own, and the call that gave it one.
    pub(super) fn targets(&self) -> impl Iterator<Item = (Target, &'static str)> {
        let limits = self.limits.iter().map(|own| (own.command, "limits_for"));
        let waits = self.waits.iter();
        limits.chain(waits.map(|own| (own.command, "retry_waits_for")))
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
