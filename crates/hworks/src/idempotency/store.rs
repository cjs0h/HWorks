use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::body::Bytes;
use futures_util::future::BoxFuture;
use tokio::time::{Instant, timeout};

use super::compare::Digest;
use crate::errors::BoxError;
use crate::log;

// How long a claim lasts without being renewed. It has nothing to do with how long the outcome
// is kept: a request that runs must not lose its key to a short retention, a slow clock or a
// stalled thread.
pub(super) const CLAIMED_FOR: Duration = Duration::from_secs(5 * 60);
// The longest a call of a store may take.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
// The least time between two lines that say a store gave no answer, or had no room for one.
const LOGGED_EVERY: Duration = Duration::from_secs(1);

// What one request claims. `id` stands for the endpoint, the caller and the client's key,
// `caller` for who is asking, and `request` for what was sent. A store is given neither the key
// nor anything it can read without it.
#[derive(Clone, Copy)]
pub(crate) struct Ticket {
    pub(crate) id: Digest,
    pub(crate) caller: Digest,
    // Of a caller who is not signed in: which site they call from.
    pub(crate) site: Option<Digest>,
    pub(crate) request: Digest,
    // Made up for this claim: only its holder may change the record.
    pub(crate) owner: [u8; 16],
    pub(crate) keep: Duration,
}

pub(crate) enum Claim {
    // The key was free and now belongs to this request.
    Started,
    // A record holds the key.
    Taken,
    // There is no room for another key of this caller.
    Full,
}

// The record that holds a key. Without an outcome its request has not finished.
pub(crate) struct Found {
    pub(crate) request: Digest,
    // Sealed: the store cannot read it.
    pub(crate) outcome: Option<Bytes>,
}

// Kept in memory or in the database. A record whose time has passed counts as absent. A store is
// given lengths of time and keeps the time itself: on the database server's clock, or on this
// process's monotonic one.
pub(crate) trait Store: Send + Sync + 'static {
    // Inserts the record, or takes over one whose time has passed, to be held for `CLAIMED_FOR`.
    fn claim(&self, ticket: Ticket) -> BoxFuture<'_, Result<Claim, BoxError>>;

    fn find(&self, id: Digest) -> BoxFuture<'_, Result<Option<Found>, BoxError>>;

    // Holds the unfinished claim of `ticket.owner` for `CLAIMED_FOR` from now. `false`: it is
    // gone.
    fn renew(&self, ticket: Ticket) -> BoxFuture<'_, Result<bool, BoxError>>;

    // Keeps the outcome for `keep` from now in the claim of `ticket.owner`, or in its place when
    // the claim was removed after its time passed. `false`: the key is another's now. A store that
    // has no room for the outcome keeps an empty one, which says that the request was completed.
    fn finish(&self, ticket: Ticket, outcome: Bytes) -> BoxFuture<'_, Result<bool, BoxError>>;

    // Removes the claim of `ticket.owner`, whose request never reached `handle`.
    fn release(&self, ticket: Ticket) -> BoxFuture<'_, Result<bool, BoxError>>;

    // Removes the records whose time has passed.
    fn sweep(&self) -> BoxFuture<'_, Result<(), BoxError>>;
}

// The store in use. A `Phase::BeforeServices` start step that inserts one replaces the store in
// memory.
#[derive(Clone)]
pub(crate) struct IdempotencyStore(pub(crate) Arc<dyn Store>);

// The error of a call that was given up for want of an answer.
#[derive(Debug)]
struct NoAnswer;

impl fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "no answer within {} seconds", ANSWER_WITHIN.as_secs())
    }
}

impl std::error::Error for NoAnswer {}

// Whether a call failed so, which has been logged by then.
pub(super) fn unanswered(error: &BoxError) -> bool {
    error.is::<NoAnswer>()
}

// When a missing answer was last logged, for all the calls of one application.
#[derive(Default)]
pub(super) struct Silences(Mutex<Option<Instant>>);

// A store whose every call has a time limit. A call given up leaves its connection waiting for the
// answer, out of the pool, so that the next one goes over another.
pub(super) struct Limited {
    pub(super) store: Arc<dyn Store>,
    pub(super) silences: Arc<Silences>,
}

impl Limited {
    async fn within<T>(
        &self,
        call: &str,
        answer: BoxFuture<'_, Result<T, BoxError>>,
    ) -> Result<T, BoxError> {
        if let Ok(answer) = timeout(ANSWER_WITHIN, answer).await {
            return answer;
        }
        let mut logged = self
            .silences
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if logged.is_none_or(|at| at.elapsed() >= LOGGED_EVERY) {
            *logged = Some(Instant::now());
            let seconds = ANSWER_WITHIN.as_secs();
            log::error(&format!(
                "the idempotency store did not answer a {call} within {seconds} seconds"
            ));
        }
        Err(NoAnswer.into())
    }
}

impl Store for Limited {
    fn claim(&self, ticket: Ticket) -> BoxFuture<'_, Result<Claim, BoxError>> {
        Box::pin(self.within("claim", self.store.claim(ticket)))
    }

    fn find(&self, id: Digest) -> BoxFuture<'_, Result<Option<Found>, BoxError>> {
        Box::pin(self.within("look-up", self.store.find(id)))
    }

    fn renew(&self, ticket: Ticket) -> BoxFuture<'_, Result<bool, BoxError>> {
        Box::pin(self.within("renewal", self.store.renew(ticket)))
    }

    fn finish(&self, ticket: Ticket, outcome: Bytes) -> BoxFuture<'_, Result<bool, BoxError>> {
        Box::pin(self.within("write", self.store.finish(ticket, outcome)))
    }

    fn release(&self, ticket: Ticket) -> BoxFuture<'_, Result<bool, BoxError>> {
        Box::pin(self.within("release", self.store.release(ticket)))
    }

    fn sweep(&self) -> BoxFuture<'_, Result<(), BoxError>> {
        Box::pin(self.within("sweep", self.store.sweep()))
    }
}

impl Ticket {
    // Who is asking, for a store that has little room for all of them.
    fn sharing(&self) -> &Digest {
        self.site.as_ref().unwrap_or(&self.caller)
    }
}

// How much may be held: by the whole store, and by one caller.
#[derive(Clone, Copy)]
pub(crate) struct Cap {
    pub(crate) records: usize,
    // Of the outcomes held.
    pub(crate) bytes: usize,
}

impl Cap {
    // Requests that overlap are all let in before any has an outcome. Theirs may take as much
    // again as the cap, and no more.
    fn ends(&self, bytes: usize) -> bool {
        bytes >= self.bytes.saturating_mul(2)
    }
}

const TOTAL: Cap = Cap {
    records: 100_000,
    bytes: 64 * 1024 * 1024,
};
pub(super) const PER_CALLER: Cap = Cap {
    records: 10_000,
    bytes: 8 * 1024 * 1024,
};

pub(crate) struct MemoryStore {
    total: Cap,
    per_caller: Cap,
    records: Mutex<Records>,
}

#[derive(Default)]
struct Records {
    by_id: HashMap<Digest, Record>,
    by_expiry: BTreeSet<(Instant, Digest)>,
    by_caller: HashMap<Digest, Usage>,
    all: Usage,
    // Of those, what callers who are not signed in hold.
    anonymous: Usage,
    scarce: log::Minutely,
    // When it was last logged that an outcome was not kept.
    ended: Option<Instant>,
}

#[derive(Clone, Copy, Default)]
struct Usage {
    records: usize,
    bytes: usize,
}

impl Usage {
    fn add(&mut self, record: &Record) {
        self.records += 1;
        self.bytes += record.size();
    }

    fn remove(&mut self, record: &Record) {
        self.records -= 1;
        self.bytes -= record.size();
    }

    fn reaches(&self, cap: Cap) -> bool {
        self.records >= cap.records || self.bytes >= cap.bytes
    }
}

struct Record {
    caller: Digest,
    anonymous: bool,
    owner: [u8; 16],
    request: Digest,
    expires: Instant,
    outcome: Option<Bytes>,
}

impl Record {
    fn size(&self) -> usize {
        self.outcome.as_ref().map_or(0, Bytes::len)
    }
}

impl Records {
    fn insert(&mut self, id: Digest, record: Record) {
        self.by_caller
            .entry(record.caller)
            .or_default()
            .add(&record);
        self.all.add(&record);
        if record.anonymous {
            self.anonymous.add(&record);
        }
        self.by_expiry.insert((record.expires, id));
        self.by_id.insert(id, record);
    }

    fn remove(&mut self, id: &Digest) -> Option<Record> {
        let record = self.by_id.remove(id)?;
        self.all.remove(&record);
        if record.anonymous {
            self.anonymous.remove(&record);
        }
        self.by_expiry.remove(&(record.expires, *id));
        if let Entry::Occupied(mut entry) = self.by_caller.entry(record.caller) {
            let usage = entry.get_mut();
            usage.remove(&record);
            if usage.records == 0 {
                entry.remove();
            }
        }
        Some(record)
    }

    fn of(&self, caller: &Digest) -> Usage {
        self.by_caller.get(caller).copied().unwrap_or_default()
    }

    // The record that `ticket` claimed, taken out to be changed or dropped.
    fn take(&mut self, ticket: &Ticket) -> Option<Record> {
        if self.by_id.get(&ticket.id)?.owner != ticket.owner {
            return None;
        }
        self.remove(&ticket.id)
    }

    fn expire(&mut self, now: Instant) {
        while let Some(&(expires, id)) = self.by_expiry.first()
            && expires <= now
        {
            self.remove(&id);
        }
    }
}

impl Default for MemoryStore {
    fn default() -> Self {
        Self::new(TOTAL, PER_CALLER)
    }
}

impl MemoryStore {
    pub(crate) fn new(total: Cap, per_caller: Cap) -> Self {
        Self {
            total,
            per_caller,
            records: Mutex::default(),
        }
    }

    // What the caller may hold: a quarter of the room that the others leave, so that a few who
    // take all they may leave some for the next one. Callers who are not signed in have half of
    // the room between them, and cannot take the rest from those who are.
    fn share(&self, records: &Records, ticket: &Ticket) -> Cap {
        let own = records.of(ticket.sharing());
        let share = |total: usize, all: usize, anonymous: usize, own: usize| {
            let half = total.div_ceil(2);
            let signed_in = all - anonymous;
            let left = if ticket.site.is_some() {
                half.min(total.saturating_sub(signed_in))
                    .saturating_sub(anonymous - own)
            } else {
                (total - anonymous.min(half)).saturating_sub(signed_in - own)
            };
            left.div_ceil(4)
        };
        let (total, all, anonymous) = (self.total, records.all, records.anonymous);
        let of_records = share(total.records, all.records, anonymous.records, own.records);
        let of_bytes = share(total.bytes, all.bytes, anonymous.bytes, own.bytes);
        Cap {
            records: of_records.min(self.per_caller.records),
            bytes: of_bytes.min(self.per_caller.bytes),
        }
    }

    // Whether another outcome of this caller would be more than overlapping requests may add.
    fn ends(&self, records: &Records, ticket: &Ticket) -> bool {
        let half = Cap {
            bytes: self.total.bytes.div_ceil(2),
            ..self.total
        };
        self.per_caller.ends(records.of(ticket.sharing()).bytes)
            || self.total.ends(records.all.bytes)
            || ticket.site.is_some() && half.ends(records.anonymous.bytes)
    }

    fn records<T>(&self, work: impl FnOnce(&mut Records) -> T) -> T {
        work(&mut self.records.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl Store for MemoryStore {
    fn claim(&self, ticket: Ticket) -> BoxFuture<'_, Result<Claim, BoxError>> {
        let claim = self.records(|records| {
            let now = Instant::now();
            records.expire(now);
            if records.by_id.contains_key(&ticket.id) {
                return Claim::Taken;
            }
            // A record is never dropped early to make room: its request could then run twice.
            let own = records.of(ticket.sharing());
            if own.reaches(self.share(records, &ticket)) {
                if !own.reaches(self.per_caller) && records.scarce.due() {
                    log::warn(
                        "the room for idempotency records in memory runs out: callers who hold \
                         their share of it get 503 for a new key until records expire",
                    );
                }
                return Claim::Full;
            }
            let record = Record {
                caller: *ticket.sharing(),
                anonymous: ticket.site.is_some(),
                owner: ticket.owner,
                request: ticket.request,
                expires: now + CLAIMED_FOR,
                outcome: None,
            };
            records.insert(ticket.id, record);
            Claim::Started
        });
        Box::pin(async move { Ok(claim) })
    }

    fn find(&self, id: Digest) -> BoxFuture<'_, Result<Option<Found>, BoxError>> {
        let found = self.records(|records| {
            let record = records.by_id.get(&id)?;
            (record.expires > Instant::now()).then(|| Found {
                request: record.request,
                outcome: record.outcome.clone(),
            })
        });
        Box::pin(async move { Ok(found) })
    }

    fn renew(&self, ticket: Ticket) -> BoxFuture<'_, Result<bool, BoxError>> {
        let renewed = self.records(|records| {
            let Some(mut record) = records.take(&ticket) else {
                return false;
            };
            let unfinished = record.outcome.is_none();
            if unfinished {
                record.expires = Instant::now() + CLAIMED_FOR;
            }
            records.insert(ticket.id, record);
            unfinished
        });
        Box::pin(async move { Ok(renewed) })
    }

    // The caps were looked at when the key was claimed, so the outcome of a request that ran is
    // kept, short of twice a cap: one caller must not fill the store for all others.
    fn finish(&self, ticket: Ticket, mut outcome: Bytes) -> BoxFuture<'_, Result<bool, BoxError>> {
        let stored = self.records(|records| {
            // A claim whose time passed while its request ran may be gone, and another's there.
            let holder = records.by_id.get(&ticket.id).map(|record| record.owner);
            if holder.is_some_and(|holder| holder != ticket.owner) {
                return false;
            }
            records.remove(&ticket.id);
            if self.ends(records, &ticket) {
                outcome = Bytes::new();
                if records.ended.is_none_or(|at| at.elapsed() >= LOGGED_EVERY) {
                    records.ended = Some(Instant::now());
                    log::warn(
                        "an idempotent response was not kept, as those in memory take twice what \
                         they may: a retry is told that the request was completed",
                    );
                }
            }
            let record = Record {
                caller: *ticket.sharing(),
                anonymous: ticket.site.is_some(),
                owner: ticket.owner,
                request: ticket.request,
                expires: Instant::now() + ticket.keep,
                outcome: Some(outcome),
            };
            records.insert(ticket.id, record);
            true
        });
        Box::pin(async move { Ok(stored) })
    }

    fn release(&self, ticket: Ticket) -> BoxFuture<'_, Result<bool, BoxError>> {
        let released = self.records(|records| records.take(&ticket).is_some());
        Box::pin(async move { Ok(released) })
    }

    fn sweep(&self) -> BoxFuture<'_, Result<(), BoxError>> {
        self.records(|records| records.expire(Instant::now()));
        Box::pin(async { Ok(()) })
    }
}
