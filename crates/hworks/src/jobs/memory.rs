use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use axum::http::StatusCode;

use super::{Job, JobId, JobState, JobStore, NewJob};
use crate::digest::Digest;
use crate::errors::{ApiError, Result};
use crate::log;
use crate::pipeline::Caller;

// What may be waiting to run, and separately what may be kept of finished jobs: a number of
// jobs, and the bytes of their payloads and results.
#[derive(Clone, Copy)]
pub(super) struct Cap {
    pub(super) jobs: usize,
    pub(super) bytes: usize,
}

const CAP: Cap = Cap {
    jobs: 100_000,
    bytes: 64 * 1024 * 1024,
};

pub(super) struct MemoryStore {
    cap: Cap,
    held: Mutex<Held>,
}

#[derive(Default)]
struct Held {
    jobs: HashMap<JobId, Job>,
    // The pending jobs of each command, by `ready_at`.
    queues: HashMap<String, BTreeSet<(SystemTime, JobId)>>,
    pending: Group,
    done: Group,
    dropping: bool,
    // Whose request queued each pending job, for those that a request queued, and what each of
    // these callers has pending.
    queued_by: HashMap<JobId, Digest>,
    callers: HashMap<Digest, Usage>,
    refusals: log::Minutely,
}

#[derive(Clone, Copy, Default)]
struct Usage {
    jobs: usize,
    bytes: usize,
}

#[derive(Default)]
struct Group {
    by_expiry: BTreeSet<(SystemTime, JobId)>,
    bytes: usize,
}

fn size(job: &Job) -> usize {
    job.payload.len() + job.result.as_ref().map_or(0, String::len)
}

impl Held {
    fn put(&mut self, job: Job) {
        let group = if job.state == JobState::Pending {
            let queue = self.queues.entry(job.name.clone()).or_default();
            queue.insert((job.ready_at, job.id));
            if let Some(caller) = self.queued_by.get(&job.id) {
                let usage = self.callers.entry(*caller).or_default();
                usage.jobs += 1;
                usage.bytes += size(&job);
            }
            &mut self.pending
        } else {
            self.queued_by.remove(&job.id);
            &mut self.done
        };
        group.by_expiry.insert((job.expires_at, job.id));
        group.bytes += size(&job);
        self.jobs.insert(job.id, job);
    }

    fn take(&mut self, id: JobId) -> Option<Job> {
        let job = self.jobs.remove(&id)?;
        let group = if job.state == JobState::Pending {
            if let Some(queue) = self.queues.get_mut(&job.name) {
                queue.remove(&(job.ready_at, id));
            }
            if let Some(caller) = self.queued_by.get(&id)
                && let Some(usage) = self.callers.get_mut(caller)
            {
                usage.jobs -= 1;
                usage.bytes -= size(&job);
                if usage.jobs == 0 {
                    self.callers.remove(caller);
                }
            }
            &mut self.pending
        } else {
            &mut self.done
        };
        group.by_expiry.remove(&(job.expires_at, id));
        group.bytes -= size(&job);
        Some(job)
    }

    // Changes a pending job for which `holds`, and says whether it did.
    fn change(
        &mut self,
        id: JobId,
        holds: impl FnOnce(&Job) -> bool,
        change: impl FnOnce(&mut Job),
    ) -> bool {
        let applies = self
            .jobs
            .get(&id)
            .is_some_and(|job| job.state == JobState::Pending && holds(job));
        if applies && let Some(mut job) = self.take(id) {
            change(&mut job);
            self.put(job);
        }
        applies
    }

    // Whether a job of `bytes` fits. What the requests of one caller queue may take half of the
    // room that the rest leaves, so that there is always some for another caller.
    fn has_room(&self, cap: Cap, caller: Option<&Digest>, bytes: usize) -> bool {
        let jobs = self.pending.by_expiry.len() + 1;
        let all = self.pending.bytes.saturating_add(bytes);
        if jobs > cap.jobs || all > cap.bytes {
            return false;
        }
        let Some(caller) = caller else {
            return true;
        };
        let own = self.callers.get(caller).copied().unwrap_or_default();
        // As much as stays free once the job is queued.
        own.jobs <= cap.jobs - jobs && own.bytes <= cap.bytes - all
    }

    // Finished jobs are dropped early rather than refusing new ones.
    fn trim(&mut self, cap: Cap) {
        while self.done.by_expiry.len() > cap.jobs || self.done.bytes > cap.bytes {
            let Some(&(_, id)) = self.done.by_expiry.first() else {
                return;
            };
            self.take(id);
            if !self.dropping {
                self.dropping = true;
                log::warn(
                    "too many finished jobs are held in memory: the oldest are dropped, and \
                     their results with them",
                );
            }
        }
    }
}

// A time `delay` from `now`, or one far enough away to be never.
fn after(now: SystemTime, delay: Duration) -> SystemTime {
    now.checked_add(delay)
        .unwrap_or_else(|| now + Duration::from_secs(100 * 365 * 24 * 60 * 60))
}

fn owned(owner: &str) -> impl FnOnce(&Job) -> bool {
    move |job| job.owner.as_deref() == Some(owner)
}

fn close(state: JobState) -> impl FnOnce(&mut Job) {
    move |job| {
        job.state = state;
        job.owner = None;
    }
}

impl Default for MemoryStore {
    fn default() -> Self {
        Self::new(CAP)
    }
}

impl MemoryStore {
    pub(super) fn new(cap: Cap) -> Self {
        Self {
            cap,
            held: Mutex::default(),
        }
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

// Its clock is this process's own, which no other instance sees.
impl JobStore for MemoryStore {
    async fn add(&self, job: NewJob) -> Result<()> {
        let now = SystemTime::now();
        let job = Job {
            id: job.id,
            name: job.name,
            payload: job.payload,
            state: JobState::Pending,
            attempts: 0,
            ready_at: after(now, job.run_after),
            expires_at: after(now, job.expire_after),
            owner: None,
            result: None,
        };
        let caller = Caller::current().map(|caller| caller.sharing().digest());
        let mut held = self.held();
        if !held.has_room(self.cap, caller.as_ref(), size(&job)) {
            if held.refusals.due() {
                log::error(
                    "the job queue in memory is full, or one caller's jobs take half of the room \
                     that the others leave: set App::database(..) to keep the jobs there",
                );
            }
            return Err(
                ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "the job queue is full")
                    .already_logged(),
            );
        }
        if let Some(caller) = caller {
            held.queued_by.insert(job.id, caller);
        }
        held.put(job);
        Ok(())
    }

    async fn get(&self, id: JobId) -> Result<Option<Job>> {
        Ok(self.held().jobs.get(&id).cloned())
    }

    async fn due(&self, name: &str, limit: usize) -> Result<Vec<Job>> {
        let now = SystemTime::now();
        let held = self.held();
        let queue = held.queues.get(name).into_iter().flatten();
        Ok(queue
            .take_while(|(ready_at, _)| *ready_at <= now)
            .filter_map(|(_, id)| held.jobs.get(id))
            .filter(|job| job.expires_at > now)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn claim(&self, id: JobId, owner: &str, lease: Duration) -> Result<bool> {
        let now = SystemTime::now();
        Ok(self.held().change(
            id,
            |job| job.owner.is_none() && job.ready_at <= now && job.expires_at > now,
            |job| {
                job.owner = Some(owner.to_owned());
                job.ready_at = after(now, lease);
                job.attempts = job.attempts.saturating_add(1);
            },
        ))
    }

    async fn renew(&self, id: JobId, owner: &str, lease: Duration) -> Result<bool> {
        let until = after(SystemTime::now(), lease);
        Ok(self
            .held()
            .change(id, owned(owner), |job| job.ready_at = until))
    }

    async fn take_over(&self, id: JobId, from: &str, to: &str, lease: Duration) -> Result<bool> {
        let now = SystemTime::now();
        Ok(self.held().change(
            id,
            |job| job.owner.as_deref() == Some(from) && job.ready_at <= now,
            |job| {
                job.owner = Some(to.to_owned());
                job.ready_at = after(now, lease);
            },
        ))
    }

    async fn finish(&self, id: JobId, owner: &str, result: String) -> Result<bool> {
        let mut held = self.held();
        let changed = held.change(id, owned(owner), |job| {
            job.result = Some(result);
            close(JobState::Succeeded)(job);
        });
        held.trim(self.cap);
        Ok(changed)
    }

    async fn release(&self, id: JobId, owner: &str, delay: Duration) -> Result<bool> {
        let ready_at = after(SystemTime::now(), delay);
        Ok(self.held().change(id, owned(owner), |job| {
            job.owner = None;
            job.ready_at = ready_at;
        }))
    }

    async fn fail(&self, id: JobId, owner: &str, why: Option<String>) -> Result<bool> {
        let mut held = self.held();
        let changed = held.change(id, owned(owner), |job| {
            job.result = why;
            close(JobState::Failed)(job);
        });
        held.trim(self.cap);
        Ok(changed)
    }

    async fn fail_expiring(&self, id: JobId, owner: &str, within: Duration) -> Result<bool> {
        let until = after(SystemTime::now(), within);
        let mut held = self.held();
        let changed = held.change(
            id,
            |job| job.owner.as_deref() == Some(owner) && job.expires_at <= until,
            close(JobState::Failed),
        );
        held.trim(self.cap);
        Ok(changed)
    }

    async fn cancel(&self, id: JobId) -> Result<bool> {
        let mut held = self.held();
        let changed = held.change(id, |_| true, close(JobState::Cancelled));
        held.trim(self.cap);
        Ok(changed)
    }

    async fn overdue(&self, limit: usize) -> Result<Vec<Job>> {
        let now = SystemTime::now();
        let held = self.held();
        Ok(held
            .pending
            .by_expiry
            .iter()
            .take_while(|(expires_at, _)| *expires_at <= now)
            .filter_map(|(_, id)| held.jobs.get(id))
            .filter(|job| job.ready_at <= now)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn expire(&self, id: JobId) -> Result<bool> {
        let now = SystemTime::now();
        let mut held = self.held();
        let changed = held.change(
            id,
            |job| job.ready_at <= now && job.expires_at <= now,
            close(JobState::Failed),
        );
        held.trim(self.cap);
        Ok(changed)
    }

    async fn remove(&self) -> Result<u64> {
        let now = SystemTime::now();
        let mut held = self.held();
        let mut removed = 0;
        while let Some(&(expires_at, id)) = held.done.by_expiry.first()
            && expires_at <= now
        {
            held.take(id);
            removed += 1;
        }
        held.queues.retain(|_, queue| !queue.is_empty());
        Ok(removed)
    }
}
