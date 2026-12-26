// Where published events wait for their subscribers: in the database when one is set
// (`database`), and otherwise in memory. An event that is queued is removed for three reasons
// only: it was delivered and confirmed, it expired, or its subscriber was forgotten. In memory,
// which is bounded, the oldest of the subscribers that are not known also make room.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::future::BoxFuture;
use subtle::ConstantTimeEq;
use tokio::time::Instant;

use super::Throttles;
use super::wire::unreadable;
use crate::bus::JsonText;
use crate::errors::BoxError;
use crate::log;

// The pause after which an event that was not confirmed goes out again, at first and at most.
const FIRST_DELAY: i64 = 1_000;
const LAST_DELAY: i64 = 5 * 60 * 1_000;
// The most event names that are remembered of a subscriber.
pub(super) const NAMES: usize = 256;
// What a queued copy takes in memory beside its payload.
const COPY: usize = 200;

pub(super) struct Claimed {
    pub(super) id: i64,
    pub(super) claim: String,
    pub(super) event: String,
    pub(super) payload: JsonText,
    // How deep the call that published it was nested.
    pub(super) depth: u32,
}

// A subscriber's name, and every event it has ever asked for.
pub(super) type Asking = (String, BTreeSet<String>);

// How it went to note that a subscriber connects and what it asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Noted {
    Yes,
    // It is new, not known, and every place for such a one is taken.
    NoPlace,
    // More names than are remembered of one.
    TooMany,
}

// Why an event that was not confirmed is removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Reason {
    Expired,
    Forgotten,
    // For room in memory.
    NoRoom,
}

// What was removed and is still to be said: for each reason, how many events of whom.
#[derive(Default)]
pub(super) struct Removals(Mutex<BTreeMap<Reason, Removed>>);

#[derive(Default)]
struct Removed {
    said: Option<Instant>,
    of: BTreeMap<String, u64>,
}

impl Removals {
    pub(super) fn add(&self, reason: Reason, subscriber: &str, events: u64) {
        let mut removals = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let of = &mut removals.entry(reason).or_default().of;
        *of.entry(subscriber.to_owned()).or_default() += events;
    }

    // Takes what is to be said now: each reason at most once a second, unless `all`.
    pub(super) fn due(&self, all: bool) -> Vec<(Reason, BTreeMap<String, u64>)> {
        let mut removals = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        removals
            .iter_mut()
            .filter(|(_, removed)| {
                let second = |said: Instant| now.duration_since(said) >= Duration::from_secs(1);
                !removed.of.is_empty() && (all || removed.said.is_none_or(second))
            })
            .map(|(&reason, removed)| {
                removed.said = Some(now);
                (reason, std::mem::take(&mut removed.of))
            })
            .collect()
    }
}

// The pause that follows the hold of the next claim, after `delay` for the last one.
pub(super) fn next_delay(delay: i64) -> i64 {
    delay.saturating_mul(2).clamp(FIRST_DELAY, LAST_DELAY)
}

// Two callers never both get an event. Every time is the store's own: of the database server, or
// of a steady clock in memory, so that no instance's wall clock counts.
pub(super) trait Store: Send + Sync + 'static {
    // The event whose JSON is `payload`, kept once, and a place for it in the queue of each of
    // the subscribers: all of them or none. It expires `life` from now.
    fn push<'a>(
        &'a self,
        subscribers: &'a [String],
        event: &'a str,
        payload: &'a str,
        depth: u32,
        life: Duration,
    ) -> BoxFuture<'a, Result<(), BoxError>>;

    // Up to `max` events that are neither held nor still waiting to go out again, those that
    // have been ready longest first, held for `lease` under new claims. Each claim of an event
    // lengthens its wait.
    fn claim<'a>(
        &'a self,
        subscriber: &'a str,
        events: &'a [String],
        lease: Duration,
        max: usize,
    ) -> BoxFuture<'a, Result<Vec<Claimed>, BoxError>>;

    // Holds the event for `lease` from now. False when the claim no longer holds it.
    fn renew<'a>(
        &'a self,
        subscriber: &'a str,
        id: i64,
        claim: &'a str,
        lease: Duration,
    ) -> BoxFuture<'a, Result<bool, BoxError>>;

    fn confirm<'a>(
        &'a self,
        subscriber: &'a str,
        id: i64,
        claim: &'a str,
    ) -> BoxFuture<'a, Result<bool, BoxError>>;

    // Every subscriber that has connected, with every event it has ever asked for.
    fn subscribers(&self) -> BoxFuture<'_, Result<Vec<Asking>, BoxError>>;

    // Notes that `name` connects now and asks for `events`, which are remembered from now on.
    // Not noted again within `refresh` when it brings nothing new. A name that is neither
    // `known` nor noted yet needs one of `cap` places.
    fn remember<'a>(
        &'a self,
        name: &'a str,
        events: &'a [String],
        refresh: Duration,
        known: &'a BTreeSet<String>,
        cap: usize,
    ) -> BoxFuture<'a, Result<Noted, BoxError>>;

    // Forgets each subscriber that is not `known` and has not connected for `quiet`, with what
    // is queued for it.
    fn forget<'a>(
        &'a self,
        quiet: Duration,
        known: &'a BTreeSet<String>,
    ) -> BoxFuture<'a, Result<(), BoxError>>;

    // Removes what has expired.
    fn sweep(&self) -> BoxFuture<'_, Result<(), BoxError>>;

    // What was removed without being confirmed, to be logged.
    fn removals(&self) -> &Removals;
}

// A new claim, which nobody can guess.
pub(super) fn token() -> Result<String, BoxError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(super) fn token_ok(token: &str) -> bool {
    token.len() == 32 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) struct Memory {
    queues: Mutex<Queues>,
    // The most bytes that the events may take, of which the subscribers that are not known may
    // hold half.
    limit: usize,
    known: BTreeSet<String>,
    removals: Removals,
    said: Throttles,
}

#[derive(Default)]
struct Queues {
    // The last number given to a queued event, and to a payload.
    last_id: i64,
    last_payload: u64,
    // What all take, and how much of it would be free without the subscribers that are not known.
    bytes: usize,
    unlisted_bytes: usize,
    // By subscriber and event, so that a claim never walks over what it did not ask for, and by
    // when each may be claimed, so that it never walks over what is held.
    ready: HashMap<(String, String), BTreeSet<(Instant, i64)>>,
    // By when each expires, so that what has is removed without looking at the rest.
    expiry: BTreeSet<(Instant, i64)>,
    waiting: HashMap<i64, Waiting>,
    payloads: HashMap<u64, Payload>,
    // What waits for each subscriber.
    holding: BTreeMap<String, Holding>,
    subscribers: BTreeMap<String, Noting>,
}

struct Waiting {
    queue: (String, String),
    // Whether the subscriber is a known one.
    known: bool,
    payload: u64,
    depth: u32,
    expires_at: Instant,
    held_until: Instant,
    retry_delay: i64,
    ready_at: Instant,
    claim: String,
}

// The JSON of an event, which its copies share.
struct Payload {
    json: Box<str>,
    copies: usize,
    // How many of them are for known subscribers.
    known: usize,
}

impl Payload {
    // Whether it takes room only for subscribers that are not known.
    fn unlisted(&self) -> bool {
        self.known == 0 && self.copies > 0
    }
}

#[derive(Default)]
struct Holding {
    // The oldest first.
    ids: BTreeSet<i64>,
    // What they take, each payload counted in full.
    bytes: usize,
}

struct Noting {
    events: BTreeSet<String>,
    seen_at: Instant,
}

impl Queues {
    // Takes an event away, wherever it is, and says for which subscriber it was.
    fn remove(&mut self, id: i64) -> Option<String> {
        let one = self.waiting.remove(&id)?;
        self.expiry.remove(&(one.expires_at, id));
        if let Some(queue) = self.ready.get_mut(&one.queue) {
            queue.remove(&(one.ready_at, id));
            if queue.is_empty() {
                self.ready.remove(&one.queue);
            }
        }
        self.bytes -= COPY;
        if !one.known {
            self.unlisted_bytes -= COPY;
        }
        let mut size = 0;
        if let Some(payload) = self.payloads.get_mut(&one.payload) {
            size = payload.json.len();
            let before = payload.unlisted();
            payload.copies -= 1;
            payload.known -= usize::from(one.known);
            match (before, payload.unlisted()) {
                (false, true) => self.unlisted_bytes += size,
                (true, false) => self.unlisted_bytes -= size,
                _ => {}
            }
            // The payload goes with its last copy.
            if payload.copies == 0 {
                self.bytes -= size;
                self.payloads.remove(&one.payload);
            }
        }
        let subscriber = one.queue.0;
        if let Some(holding) = self.holding.get_mut(&subscriber) {
            holding.ids.remove(&id);
            holding.bytes -= COPY + size;
            if holding.ids.is_empty() {
                self.holding.remove(&subscriber);
            }
        }
        Some(subscriber)
    }

    fn expire(&mut self, now: Instant, removals: &Removals) {
        while let Some(&(at, id)) = self.expiry.first()
            && at <= now
        {
            self.expiry.pop_first();
            if let Some(subscriber) = self.remove(id) {
                removals.add(Reason::Expired, &subscriber, 1);
            }
        }
    }

    // Removes the oldest events of subscribers that are not known, of the one that holds the most
    // first, until those hold no more than half of `limit`, and all no more than it.
    fn make_room(&mut self, limit: usize, known: &BTreeSet<String>, removals: &Removals) {
        while self.unlisted_bytes > limit / 2 || self.bytes > limit {
            let unlisted = self.holding.iter();
            let unlisted = unlisted.filter(|(name, _)| !known.contains(*name));
            let most = unlisted.max_by_key(|(_, holding)| holding.bytes);
            let Some(id) = most.and_then(|(_, holding)| holding.ids.first().copied()) else {
                return;
            };
            if let Some(subscriber) = self.remove(id) {
                removals.add(Reason::NoRoom, &subscriber, 1);
            }
        }
    }

    // The event, while the claim holds it.
    fn held(
        &mut self,
        subscriber: &str,
        id: i64,
        claim: &str,
        now: Instant,
    ) -> Option<&mut Waiting> {
        let one = self.waiting.get_mut(&id)?;
        // The claim is a secret, so it is compared in constant time.
        let owned = bool::from(one.claim.as_bytes().ct_eq(claim.as_bytes()));
        (one.queue.0 == subscriber && owned && one.held_until > now).then_some(one)
    }

    fn set_ready_at(&mut self, id: i64, ready_at: Instant) {
        let Some(one) = self.waiting.get_mut(&id) else {
            return;
        };
        if let Some(queue) = self.ready.get_mut(&one.queue) {
            queue.remove(&(one.ready_at, id));
            queue.insert((ready_at, id));
        }
        one.ready_at = ready_at;
    }
}

impl Memory {
    pub(super) fn new(limit: usize, known: BTreeSet<String>) -> Self {
        Self {
            queues: Mutex::default(),
            limit,
            known,
            removals: Removals::default(),
            said: Throttles::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Queues> {
        self.queues.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Store for Memory {
    fn push<'a>(
        &'a self,
        subscribers: &'a [String],
        event: &'a str,
        payload: &'a str,
        depth: u32,
        life: Duration,
    ) -> BoxFuture<'a, Result<(), BoxError>> {
        Box::pin(async move {
            if subscribers.is_empty() {
                return Ok(());
            }
            let now = Instant::now();
            let queues = &mut *self.lock();
            queues.expire(now, &self.removals);
            // Only what known subscribers cannot do without decides: the others make room.
            let known = subscribers.iter().filter(|name| self.known.contains(*name));
            let known = known.count();
            let staying = queues.bytes - queues.unlisted_bytes;
            let needed = known.saturating_mul(COPY).saturating_add(payload.len());
            if known > 0 && needed > self.limit.saturating_sub(staying) {
                return Err(format!(
                    "the events waiting in memory would take more than {} bytes: raise \
                     RemoteServer::memory_queue_limit, or set a database",
                    self.limit
                )
                .into());
            }
            queues.last_payload += 1;
            let number = queues.last_payload;
            let size = payload.len();
            let copies = Payload {
                json: payload.into(),
                copies: subscribers.len(),
                known,
            };
            queues.bytes += size;
            if copies.unlisted() {
                queues.unlisted_bytes += size;
            }
            queues.payloads.insert(number, copies);
            let expires_at = now + life;
            for subscriber in subscribers {
                queues.last_id += 1;
                let id = queues.last_id;
                let listed = self.known.contains(subscriber);
                queues.bytes += COPY;
                if !listed {
                    queues.unlisted_bytes += COPY;
                }
                let holding = queues.holding.entry(subscriber.clone()).or_default();
                holding.ids.insert(id);
                holding.bytes += COPY + size;
                let queue = (subscriber.clone(), event.to_owned());
                queues
                    .ready
                    .entry(queue.clone())
                    .or_default()
                    .insert((now, id));
                queues.expiry.insert((expires_at, id));
                let waiting = Waiting {
                    queue,
                    known: listed,
                    payload: number,
                    depth,
                    expires_at,
                    held_until: now,
                    retry_delay: 0,
                    ready_at: now,
                    claim: String::new(),
                };
                queues.waiting.insert(id, waiting);
            }
            queues.make_room(self.limit, &self.known, &self.removals);
            Ok(())
        })
    }

    fn claim<'a>(
        &'a self,
        subscriber: &'a str,
        events: &'a [String],
        lease: Duration,
        max: usize,
    ) -> BoxFuture<'a, Result<Vec<Claimed>, BoxError>> {
        Box::pin(async move {
            let now = Instant::now();
            let queues = &mut *self.lock();
            queues.expire(now, &self.removals);
            let mut free = Vec::new();
            for event in events {
                let queue = (subscriber.to_owned(), event.clone());
                if let Some(ids) = queues.ready.get(&queue) {
                    free.extend(ids.range(..=(now, i64::MAX)).take(max).copied());
                }
            }
            free.sort_unstable();
            free.truncate(max);
            let mut claimed = Vec::with_capacity(free.len());
            for (_, id) in free {
                let claim = token()?;
                let Some(one) = queues.waiting.get_mut(&id) else {
                    continue;
                };
                one.held_until = now + lease;
                one.retry_delay = next_delay(one.retry_delay);
                one.claim.clone_from(&claim);
                let wait = Duration::from_millis(one.retry_delay.unsigned_abs());
                let ready_at = one.held_until + wait;
                let (event, depth, number) = (one.queue.1.clone(), one.depth, one.payload);
                queues.set_ready_at(id, ready_at);
                let Some(payload) = queues.payloads.get(&number) else {
                    continue;
                };
                match serde_json::from_str(&payload.json) {
                    Ok(payload) => claimed.push(Claimed {
                        id,
                        claim,
                        event,
                        payload,
                        depth,
                    }),
                    Err(error) => {
                        if let Some(count) = self.said.due("unreadable") {
                            let what = format!("a queued event `{event}`");
                            let why = unreadable(&what, &error);
                            log::error(&format!("{why} ({count} since the last such line)"));
                        }
                    }
                }
            }
            Ok(claimed)
        })
    }

    fn renew<'a>(
        &'a self,
        subscriber: &'a str,
        id: i64,
        claim: &'a str,
        lease: Duration,
    ) -> BoxFuture<'a, Result<bool, BoxError>> {
        Box::pin(async move {
            let now = Instant::now();
            let mut queues = self.lock();
            let Some(one) = queues.held(subscriber, id, claim, now) else {
                return Ok(false);
            };
            one.held_until = now + lease;
            let wait = Duration::from_millis(one.retry_delay.unsigned_abs());
            let ready_at = one.held_until + wait;
            queues.set_ready_at(id, ready_at);
            Ok(true)
        })
    }

    fn confirm<'a>(
        &'a self,
        subscriber: &'a str,
        id: i64,
        claim: &'a str,
    ) -> BoxFuture<'a, Result<bool, BoxError>> {
        Box::pin(async move {
            let now = Instant::now();
            let mut queues = self.lock();
            let held = queues.held(subscriber, id, claim, now).is_some();
            if held {
                queues.remove(id);
            }
            Ok(held)
        })
    }

    fn subscribers(&self) -> BoxFuture<'_, Result<Vec<Asking>, BoxError>> {
        Box::pin(async move {
            let queues = self.lock();
            let subscribers = queues.subscribers.iter();
            Ok(subscribers
                .map(|(name, noting)| (name.clone(), noting.events.clone()))
                .collect())
        })
    }

    fn remember<'a>(
        &'a self,
        name: &'a str,
        events: &'a [String],
        _refresh: Duration,
        known: &'a BTreeSet<String>,
        cap: usize,
    ) -> BoxFuture<'a, Result<Noted, BoxError>> {
        Box::pin(async move {
            let now = Instant::now();
            let mut queues = self.lock();
            let names = match queues.subscribers.get(name) {
                Some(noting) => {
                    let new = events.iter().filter(|&one| !noting.events.contains(one));
                    noting.events.len() + new.count()
                }
                None => {
                    let others = queues.subscribers.keys();
                    let others = others.filter(|name| !known.contains(*name));
                    if !known.contains(name) && others.count() >= cap {
                        return Ok(Noted::NoPlace);
                    }
                    events.len()
                }
            };
            if names > NAMES {
                return Ok(Noted::TooMany);
            }
            let noting = queues
                .subscribers
                .entry(name.to_owned())
                .or_insert_with(|| Noting {
                    events: BTreeSet::new(),
                    seen_at: now,
                });
            noting.seen_at = now;
            noting.events.extend(events.iter().cloned());
            Ok(Noted::Yes)
        })
    }

    fn forget<'a>(
        &'a self,
        quiet: Duration,
        known: &'a BTreeSet<String>,
    ) -> BoxFuture<'a, Result<(), BoxError>> {
        Box::pin(async move {
            let now = Instant::now();
            let queues = &mut *self.lock();
            let gone: Vec<String> = queues
                .subscribers
                .iter()
                .filter(|(name, noting)| {
                    now.duration_since(noting.seen_at) > quiet && !known.contains(*name)
                })
                .map(|(name, _)| name.clone())
                .collect();
            for name in gone {
                queues.subscribers.remove(&name);
                self.removals.add(Reason::Forgotten, &name, 0);
                let holding = queues.holding.get(&name);
                let ids: Vec<i64> = holding
                    .map(|holding| holding.ids.iter().copied().collect())
                    .unwrap_or_default();
                for id in ids {
                    queues.remove(id);
                    self.removals.add(Reason::Forgotten, &name, 1);
                }
            }
            Ok(())
        })
    }

    fn sweep(&self) -> BoxFuture<'_, Result<(), BoxError>> {
        Box::pin(async move {
            self.lock().expire(Instant::now(), &self.removals);
            Ok(())
        })
    }

    fn removals(&self) -> &Removals {
        &self.removals
    }
}
