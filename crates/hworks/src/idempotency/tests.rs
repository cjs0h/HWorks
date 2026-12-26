// What cannot be reached from outside the crate: the store contract, the caps of the store in
// memory, stores that fail or are shared, and what is hashed. The endpoints are built by hand,
// because `#[endpoint]` would register them for the whole test program.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, RandomizedNonceKey};
use aws_lc_rs::hkdf;
use axum::body::Bytes;
use axum::extract::OriginalUri;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use futures_util::future::{BoxFuture, join_all};
use serde_json::Value;
use tokio::sync::Notify;
use tower::ServiceExt;

use super::compare::{self, Digest};
use super::seal::{Outcome, Seal, fingerprint};
use super::store::{CLAIMED_FOR, Cap, Found};
use super::{Claim, IdempotencyStore, MemoryStore, Store, Ticket};
use crate::errors::BoxError;
use crate::log::captured;
use crate::prelude::*;
use crate::services::inject::{Dependency, Inject, Kind, Scope};
use crate::{Phase, RequestHead, StartOptions, TestResponse};

const HOUR: Duration = Duration::from_secs(3600);
const MINUTE: Duration = Duration::from_secs(60);
const SECOND: Duration = Duration::from_secs(1);

// A store whose clock a test can move on. The store contract below is run against every one.
pub(super) trait Timed: Store {
    fn advance(&self, duration: Duration) -> impl Future<Output = ()>;
}

impl Timed for MemoryStore {
    async fn advance(&self, duration: Duration) {
        tokio::time::advance(duration).await;
    }
}

pub(super) fn id(n: u8) -> Digest {
    [n; 32]
}

// A sealed outcome, which a store only keeps.
pub(super) fn outcome(length: usize) -> Bytes {
    Bytes::from(vec![b'a'; length])
}

pub(super) fn ticket(caller: u8, key: u8, request: u8) -> Ticket {
    Ticket {
        id: id(key),
        caller: id(caller),
        site: None,
        request: id(request),
        owner: [0; 16],
        keep: HOUR,
    }
}

// A store with this much room for one caller, and more than enough for the others.
fn roomy(records: usize, bytes: usize) -> MemoryStore {
    let total = Cap {
        records: 100 * records,
        bytes: 100 * bytes,
    };
    MemoryStore::new(total, Cap { records, bytes })
}

pub(super) async fn claim_of(store: &impl Store, caller: u8, key: u8, request: u8) -> Claim {
    store.claim(ticket(caller, key, request)).await.unwrap()
}

pub(super) async fn claim(store: &impl Store, key: u8, request: u8) -> Claim {
    claim_of(store, 0, key, request).await
}

pub(super) async fn find(store: &impl Store, key: u8) -> Option<Found> {
    store.find(id(key)).await.unwrap()
}

async fn release(store: &impl Store, key: u8) -> bool {
    store.release(ticket(0, key, key)).await.unwrap()
}

async fn finish_of(store: &impl Store, caller: u8, key: u8, outcome: Bytes) -> bool {
    let ticket = ticket(caller, key, key);
    store.finish(ticket, outcome).await.unwrap()
}

async fn finish(store: &impl Store, key: u8, outcome: Bytes) -> bool {
    finish_of(store, 0, key, outcome).await
}

// The length of the outcome held.
async fn finished(store: &impl Store, key: u8) -> Option<usize> {
    let outcome = find(store, key).await.and_then(|found| found.outcome);
    Some(outcome.expect("an outcome is stored").len())
}

pub(super) async fn holds_a_claim_left_behind_for_five_minutes(store: &impl Timed) {
    // However long its outcome would be kept.
    for (key, keep) in [(1, SECOND), (2, 24 * HOUR)] {
        let claim = |request| {
            let ticket = ticket(0, key, request);
            store.claim(Ticket { keep, ..ticket })
        };
        assert!(matches!(claim(1).await.unwrap(), Claim::Started));
        store.advance(CLAIMED_FOR - MINUTE).await;
        assert!(matches!(claim(2).await.unwrap(), Claim::Taken));
        let found = find(store, key).await.expect("the claim is held");
        assert_eq!(found.request, id(1));
        assert!(found.outcome.is_none());
        store.advance(MINUTE).await;
        assert!(find(store, key).await.is_none(), "its time has passed");
        assert!(matches!(claim(2).await.unwrap(), Claim::Started));
        assert_eq!(find(store, key).await.unwrap().request, id(2));
    }

    // The retention is that of the outcome alone.
    let short = Ticket {
        keep: MINUTE,
        ..ticket(0, 3, 3)
    };
    store.claim(short).await.unwrap();
    assert!(store.finish(short, outcome(1)).await.unwrap());
    assert!(find(store, 3).await.is_some());
    store.advance(MINUTE).await;
    assert!(find(store, 3).await.is_none());
}

pub(super) async fn keeps_an_outcome_from_when_it_is_stored(store: &impl Timed) {
    claim(store, 1, 1).await;
    store.advance(CLAIMED_FOR - MINUTE).await;
    assert!(finish(store, 1, outcome(3)).await);
    store.advance(HOUR - MINUTE).await;
    assert_eq!(finished(store, 1).await, Some(3));
    assert!(matches!(claim(store, 1, 9).await, Claim::Taken));
    store.advance(MINUTE).await;
    assert!(matches!(claim(store, 1, 1).await, Claim::Started));
    // What was stored for the claim before is not found under this one.
    assert!(find(store, 1).await.unwrap().outcome.is_none());
    assert!(release(store, 1).await);
    assert!(find(store, 1).await.is_none());
    assert!(matches!(claim(store, 1, 1).await, Claim::Started));
}

pub(super) async fn holds_a_renewed_claim_from_the_renewal(store: &impl Timed) {
    claim(store, 1, 1).await;
    for _ in 0..3 {
        store.advance(CLAIMED_FOR - MINUTE).await;
        assert!(store.renew(ticket(0, 1, 1)).await.unwrap());
    }
    store.advance(CLAIMED_FOR - MINUTE).await;
    assert!(matches!(claim(store, 1, 1).await, Claim::Taken));
    store.advance(MINUTE).await;
    assert!(matches!(claim(store, 1, 1).await, Claim::Started));

    // A finished record is not held any longer than its outcome.
    finish(store, 1, outcome(1)).await;
    assert!(!store.renew(ticket(0, 1, 1)).await.unwrap());
    store.advance(HOUR).await;
    assert!(find(store, 1).await.is_none());
}

pub(super) async fn lets_only_the_owner_change_a_claim(store: &impl Timed) {
    let first = ticket(0, 1, 1);
    let second = Ticket {
        owner: [2; 16],
        ..first
    };
    store.claim(first).await.unwrap();
    store.advance(HOUR).await;
    assert!(matches!(store.claim(second).await.unwrap(), Claim::Started));

    // The first one, late.
    assert!(!store.release(first).await.unwrap());
    assert!(!store.renew(first).await.unwrap());
    assert!(!store.finish(first, outcome(1)).await.unwrap());
    assert!(matches!(store.claim(first).await.unwrap(), Claim::Taken));
    assert!(find(store, 1).await.unwrap().outcome.is_none());

    assert!(store.finish(second, outcome(2)).await.unwrap());
    assert_eq!(finished(store, 1).await, Some(2));
}

// `store` holds 100 bytes for a caller.
pub(super) async fn caps_the_bytes_held(store: &impl Timed) {
    claim(store, 1, 1).await;
    claim(store, 2, 2).await;
    finish(store, 1, outcome(100)).await;
    assert_eq!(finished(store, 1).await, Some(100));
    assert!(matches!(claim(store, 3, 3).await, Claim::Full));

    // A request that was already running keeps its outcome too.
    assert!(finish(store, 2, outcome(100)).await);
    assert_eq!(finished(store, 2).await, Some(100));
    assert!(matches!(claim(store, 4, 4).await, Claim::Full));

    store.advance(HOUR).await;
    claim(store, 3, 3).await;
    finish(store, 3, outcome(100)).await;
    assert_eq!(finished(store, 3).await, Some(100));
}

// `store` holds two keys and 100 bytes for a caller.
pub(super) async fn leaves_room_for_other_callers(store: &impl Timed) {
    claim_of(store, 1, 1, 1).await;
    claim_of(store, 1, 2, 2).await;
    assert!(matches!(claim_of(store, 1, 3, 3).await, Claim::Full));
    assert!(matches!(claim_of(store, 1, 1, 1).await, Claim::Taken));
    assert!(matches!(claim_of(store, 2, 3, 3).await, Claim::Started));
    assert!(release(store, 2).await);

    // Its bytes are capped too.
    finish_of(store, 1, 1, outcome(100)).await;
    assert!(matches!(claim_of(store, 1, 4, 4).await, Claim::Full));
    assert!(matches!(claim_of(store, 2, 4, 4).await, Claim::Started));
    finish_of(store, 2, 3, outcome(100)).await;
    assert_eq!(finished(store, 3).await, Some(100));
    finish_of(store, 2, 4, outcome(100)).await;
    assert_eq!(finished(store, 4).await, Some(100));

    store.advance(HOUR).await;
    assert!(matches!(claim_of(store, 1, 5, 5).await, Claim::Started));
    assert!(matches!(claim_of(store, 1, 6, 6).await, Claim::Started));
    assert!(matches!(claim_of(store, 1, 7, 7).await, Claim::Full));
}

// `store` holds two keys of each caller. A key whose claim has ended is taken over.
pub(super) async fn charges_a_taken_over_key_to_who_took_it(store: &impl Timed) {
    claim_of(store, 1, 1, 1).await;
    store.advance(CLAIMED_FOR).await;
    assert!(matches!(claim_of(store, 2, 1, 1).await, Claim::Started));
    assert!(matches!(claim_of(store, 2, 2, 2).await, Claim::Started));
    assert!(matches!(claim_of(store, 2, 3, 3).await, Claim::Full));
    assert!(matches!(claim_of(store, 1, 4, 4).await, Claim::Started));
    assert!(matches!(claim_of(store, 1, 5, 5).await, Claim::Started));
}

#[tokio::test(start_paused = true)]
async fn a_key_taken_over_counts_against_who_took_it() {
    let total = Cap {
        records: 10,
        bytes: 100,
    };
    let two = Cap {
        records: 2,
        bytes: 100,
    };
    charges_a_taken_over_key_to_who_took_it(&MemoryStore::new(total, two)).await;
}

#[tokio::test(start_paused = true)]
async fn a_claim_left_behind_is_held_for_five_minutes() {
    holds_a_claim_left_behind_for_five_minutes(&MemoryStore::default()).await;
}

#[tokio::test(start_paused = true)]
async fn an_outcome_is_kept_from_when_it_is_stored() {
    keeps_an_outcome_from_when_it_is_stored(&MemoryStore::default()).await;
}

#[tokio::test(start_paused = true)]
async fn a_renewed_claim_is_held_from_the_renewal() {
    holds_a_renewed_claim_from_the_renewal(&MemoryStore::default()).await;
}

#[tokio::test(start_paused = true)]
async fn only_the_owner_of_a_claim_changes_it() {
    lets_only_the_owner_change_a_claim(&MemoryStore::default()).await;
}

#[tokio::test(start_paused = true)]
async fn a_full_store_refuses_new_keys_and_drops_none_it_holds() {
    let two = Cap {
        records: 2,
        bytes: 1000,
    };
    let store = MemoryStore::new(two, two);
    claim_of(&store, 1, 1, 1).await;
    claim_of(&store, 2, 2, 2).await;
    assert!(matches!(claim_of(&store, 3, 3, 3).await, Claim::Full));
    assert!(matches!(claim_of(&store, 1, 1, 1).await, Claim::Taken));
    assert!(release(&store, 1).await);
    assert!(matches!(claim_of(&store, 3, 3, 3).await, Claim::Started));
    assert!(matches!(claim_of(&store, 4, 4, 4).await, Claim::Full));
    tokio::time::advance(HOUR).await;
    assert!(matches!(claim_of(&store, 4, 4, 4).await, Claim::Started));
}

#[tokio::test(start_paused = true)]
async fn the_bytes_held_are_capped_too() {
    caps_the_bytes_held(&roomy(10, 100)).await;
}

// Its time passes while the request runs, so that the record is gone when it finishes.
pub(super) async fn keeps_the_outcome_of_a_claim_that_was_removed(store: &impl Timed) {
    claim(store, 1, 1).await;
    store.advance(HOUR).await;
    store.sweep().await.unwrap();
    assert!(finish(store, 1, outcome(3)).await);
    assert_eq!(finished(store, 1).await, Some(3));
    assert_eq!(find(store, 1).await.unwrap().request, id(1));
    assert!(matches!(claim(store, 1, 1).await, Claim::Taken));
}

#[tokio::test(start_paused = true)]
async fn the_outcome_of_a_claim_that_was_removed_is_kept() {
    keeps_the_outcome_of_a_claim_that_was_removed(&MemoryStore::default()).await;
}

#[tokio::test]
async fn storing_again_for_a_key_does_not_count_its_bytes_twice() {
    let store = roomy(10, 200);
    claim(&store, 1, 1).await;
    finish(&store, 1, outcome(100)).await;
    finish(&store, 1, outcome(100)).await;
    assert!(matches!(claim(&store, 2, 2).await, Claim::Started));
}

#[tokio::test]
async fn a_nearly_full_store_keeps_whole_what_it_let_start() {
    let store = MemoryStore::default();
    let (mut started, mut refused) = (Vec::new(), 0);
    for number in 0..5000u32 {
        let mut key = id(0);
        key[..4].copy_from_slice(&number.to_be_bytes());
        let ticket = Ticket {
            id: key,
            caller: key,
            ..ticket(0, 0, 0)
        };
        match store.claim(ticket).await.unwrap() {
            Claim::Started => started.push(ticket),
            Claim::Full => refused += 1,
            Claim::Taken => panic!("{number}"),
        }
        // Eight requests are always running.
        if started.len() > 8 {
            let ticket = started[started.len() - 9];
            assert!(store.finish(ticket, outcome(20_000)).await.unwrap());
        }
    }
    assert!(
        started.len() > 3000 && refused > 1000,
        "{} {refused}",
        started.len()
    );
    for ticket in &started[..started.len() - 8] {
        let outcome = store.find(ticket.id).await.unwrap().unwrap().outcome;
        assert_eq!(
            outcome.map(|outcome| outcome.len()),
            Some(20_000),
            "the outcome of a request that ran is not whole"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_caller_at_its_own_cap_leaves_room_for_the_others() {
    let total = Cap {
        records: 10,
        bytes: 1000,
    };
    let per_caller = Cap {
        records: 2,
        bytes: 100,
    };
    leaves_room_for_other_callers(&MemoryStore::new(total, per_caller)).await;
}

#[tokio::test]
async fn one_caller_may_hold_ten_thousand_keys_of_the_store_in_memory() {
    let store = MemoryStore::default();
    let key = |caller: u8, number: u32| {
        let mut ticket = ticket(caller, 0, 0);
        ticket.id[..4].copy_from_slice(&number.to_be_bytes());
        ticket
    };
    for number in 0..10_000 {
        let claim = store.claim(key(1, number)).await.unwrap();
        assert!(matches!(claim, Claim::Started), "{number}");
    }
    let claim = store.claim(key(1, 10_000)).await.unwrap();
    assert!(matches!(claim, Claim::Full));
    let claim = store.claim(key(2, 10_001)).await.unwrap();
    assert!(matches!(claim, Claim::Started));
}

// A store as large as the default one, but for the zeros.
fn small() -> MemoryStore {
    let total = Cap {
        records: 1000,
        bytes: 64_000,
    };
    let per_caller = Cap {
        records: 100,
        bytes: 8000,
    };
    MemoryStore::new(total, per_caller)
}

// How many new keys this caller gets before it is refused one.
async fn keys_for(store: &MemoryStore, caller: u16, anonymous: bool) -> usize {
    for key in 0u16.. {
        let mut ticket = ticket(0, 0, 0);
        ticket.caller[..2].copy_from_slice(&caller.to_be_bytes());
        ticket.site = anonymous.then_some(ticket.caller);
        ticket.id[..2].copy_from_slice(&caller.to_be_bytes());
        ticket.id[2..4].copy_from_slice(&key.to_be_bytes());
        match store.claim(ticket).await.unwrap() {
            Claim::Started => {}
            Claim::Full => return key.into(),
            Claim::Taken => panic!("{caller} {key}"),
        }
    }
    unreachable!()
}

#[tokio::test]
async fn callers_who_take_all_they_may_leave_room_for_one_more() {
    let store = small();
    let mut got = Vec::new();
    for caller in 1..=20 {
        got.push(keys_for(&store, caller, false).await);
    }
    // The first seven get all that one caller may ever hold, and ten do not fill the store.
    assert_eq!(got[..7], [100; 7]);
    assert_eq!(got[7..11], [75, 57, 42, 32]);
    assert!(got[19] > 0, "{got:?}");
}

#[tokio::test]
async fn callers_who_are_not_signed_in_leave_half_of_the_room() {
    let store = small();
    for caller in 1..=1000 {
        keys_for(&store, caller, true).await;
    }
    assert_eq!(keys_for(&store, 1001, true).await, 0);
    for caller in 1002..=1003 {
        assert_eq!(keys_for(&store, caller, false).await, 100, "{caller}");
    }
}

// All of them are let in before any has an outcome that counts.
#[tokio::test]
async fn overlapping_requests_of_callers_who_are_not_signed_in_leave_room_too() {
    let store = small();
    let tickets = (1..=200).map(|caller| Ticket {
        site: Some(id(caller)),
        ..ticket(caller, caller, 0)
    });
    for ticket in tickets.clone() {
        assert!(matches!(store.claim(ticket).await, Ok(Claim::Started)));
    }
    for ticket in tickets {
        assert!(store.finish(ticket, outcome(1000)).await.unwrap());
    }
    // Each has an outcome of 1000 bytes and may hold 8000 in all.
    for key in 201..=208 {
        assert!(matches!(
            claim_of(&store, 201, key, key).await,
            Claim::Started
        ));
        assert!(finish_of(&store, 201, key, outcome(1000)).await);
        assert_eq!(finished(&store, key).await, Some(1000));
    }
}

#[derive(Debug)]
struct Down;

impl std::fmt::Display for Down {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the store is down")
    }
}

impl std::error::Error for Down {}

#[derive(Clone, Default)]
struct Calls(Arc<Mutex<Vec<&'static str>>>);

struct Flaky {
    inner: Arc<MemoryStore>,
    // The calls that fail, the first `times` of each.
    broken: &'static str,
    times: usize,
    // The first `.1` calls named `.0` are answered `.2` late.
    late: (&'static str, usize, Duration),
    calls: Calls,
}

impl Flaky {
    fn new(broken: &'static str, calls: &Calls) -> Self {
        Self {
            inner: Arc::default(),
            broken,
            times: usize::MAX,
            late: ("", 0, Duration::ZERO),
            calls: calls.clone(),
        }
    }

    fn late(self, call: &'static str, times: usize, by: Duration) -> Self {
        Self {
            late: (call, times, by),
            ..self
        }
    }

    fn failing(broken: &'static str, times: usize, calls: &Calls) -> Self {
        Self {
            times,
            ..Self::new(broken, calls)
        }
    }

    async fn call(&self, name: &'static str) -> Result<(), BoxError> {
        let made = {
            let mut calls = self.calls.0.lock().unwrap();
            calls.push(name);
            calls.iter().filter(|call| **call == name).count()
        };
        let (late, first, by) = self.late;
        if late == name && made <= first {
            tokio::time::sleep(by).await;
        }
        if self.broken.split(' ').any(|broken| broken == name) && made <= self.times {
            return Err(Down.into());
        }
        Ok(())
    }
}

impl Store for Flaky {
    fn claim(&self, ticket: Ticket) -> BoxFuture<'_, Result<Claim, BoxError>> {
        Box::pin(async move {
            self.call("claim").await?;
            // Every claim looks ended at once, as after a clock that jumped.
            if self.broken.contains("forget") {
                return Ok(Claim::Started);
            }
            // The first claim is made 20 s after it was sent, when it has been given up.
            let first = self.calls.0.lock().unwrap().len() == 1;
            if self.broken == "straggle" && first {
                let inner = self.inner.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(20 * SECOND).await;
                    let _ = inner.claim(ticket).await;
                });
                std::future::pending::<()>().await;
            }
            self.inner.claim(ticket).await
        })
    }

    fn find(&self, id: Digest) -> BoxFuture<'_, Result<Option<Found>, BoxError>> {
        Box::pin(async move {
            self.call("find").await?;
            self.inner.find(id).await
        })
    }

    fn renew(&self, ticket: Ticket) -> BoxFuture<'_, Result<bool, BoxError>> {
        Box::pin(async move {
            self.call("renew").await?;
            self.inner.renew(ticket).await
        })
    }

    fn finish(&self, ticket: Ticket, outcome: Bytes) -> BoxFuture<'_, Result<bool, BoxError>> {
        Box::pin(async move {
            self.call("finish").await?;
            match self.broken {
                "lose" => Ok(false),
                _ => self.inner.finish(ticket, outcome).await,
            }
        })
    }

    fn release(&self, ticket: Ticket) -> BoxFuture<'_, Result<bool, BoxError>> {
        Box::pin(async move {
            self.call("release").await?;
            self.inner.release(ticket).await
        })
    }

    fn sweep(&self) -> BoxFuture<'_, Result<(), BoxError>> {
        Box::pin(async move {
            self.call("sweep").await?;
            self.inner.sweep().await
        })
    }
}

#[derive(Clone, Default)]
pub(super) struct Runs {
    count: Arc<AtomicU32>,
    pub(super) entered: Arc<Notify>,
}

impl Runs {
    pub(super) fn count(&self) -> u32 {
        self.count.load(Ordering::SeqCst)
    }
}

#[request]
pub(super) struct WorkRequest {
    #[query]
    wait: Option<bool>,
}

struct Work(Runs);

impl Inject for Work {
    const KIND: Kind = Kind::Endpoint;

    fn dependencies() -> Vec<Dependency> {
        vec![Dependency::registered::<Runs>("runs")]
    }

    fn inject(scope: &Scope) -> Result<Self, ApiError> {
        scope.required().map(Self)
    }
}

impl Endpoint for Work {
    type Request = WorkRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/work").allow_anonymous().idempotent();
    }

    async fn handle(&self, req: WorkRequest) -> Result<String> {
        self.0.count.fetch_add(1, Ordering::SeqCst);
        if req.wait == Some(true) {
            self.0.entered.notify_one();
            std::future::pending::<()>().await;
        }
        Ok("done".into())
    }
}

pub(super) struct Receipt(Runs);

impl Inject for Receipt {
    const KIND: Kind = Kind::Endpoint;

    fn dependencies() -> Vec<Dependency> {
        vec![Dependency::registered::<Runs>("runs")]
    }

    fn inject(scope: &Scope) -> Result<Self, ApiError> {
        scope.required().map(Self)
    }
}

impl Endpoint for Receipt {
    type Request = WorkRequest;
    type Response = Created<String>;

    fn configure(c: &mut Config<Self>) {
        c.post("/receipt")
            .allow_anonymous()
            .idempotent_for(Duration::from_secs(60));
    }

    async fn handle(&self, req: WorkRequest) -> Result<Created<String>> {
        let number = self.0.count.fetch_add(1, Ordering::SeqCst) + 1;
        if req.wait == Some(true) {
            self.0.entered.notify_one();
            tokio::time::sleep(Duration::from_secs(600)).await;
        }
        let location = format!("/receipts/{number}");
        Ok(Created::at(location, "x".repeat(300)))
    }
}

// The store is registered as the database layer will register its own.
fn app_of<E: Endpoint>(runs: &Runs, store: IdempotencyStore) -> App {
    App::new()
        .without_discovery()
        .endpoint::<E>()
        .service(runs.clone())
        .on_start(Phase::BeforeServices, |startup| async move {
            startup.insert(store);
            Ok(())
        })
}

fn app(runs: &Runs, store: impl Store) -> App {
    app_of::<Work>(runs, IdempotencyStore(Arc::new(store)))
}

pub(super) async fn send(app: &TestApp, path: &str, key: &str) -> TestResponse<Value> {
    app.request(Method::POST, path)
        .header("idempotency-key", key)
        .send()
        .await
}

// A test calls this first.
fn listen() {
    captured::start();
}

// The lines logged on this test's thread that hold `text`, as `LEVEL message`.
fn logged(text: &str) -> usize {
    let lines = captured::lines();
    let shown = lines.iter().map(|(level, line)| format!("{level} {line}"));
    shown.filter(|line| line.contains(text)).count()
}

#[tokio::test(start_paused = true)]
async fn a_nearly_full_store_refuses_new_keys_and_keeps_whole_what_ran() {
    let runs = Runs::default();
    let store = IdempotencyStore(Arc::new(roomy(100, 1000)));
    let app = TestApp::new(app_of::<Receipt>(&runs, store)).await;
    let keys = ["0", "1", "2", "3", "4"];
    // All are claimed before any has a response of its 300 bytes.
    let all = join_all(keys.map(|key| send(&app, "/receipt?wait=true", key))).await;
    assert!(all.iter().all(|res| res.status() == 201));
    let more = send(&app, "/receipt?wait=true", "5").await;
    assert_eq!(more.status(), 503);
    for key in keys {
        let res = send(&app, "/receipt?wait=true", key).await;
        assert_eq!(res.header("idempotent-replayed"), Some("true"));
        assert_eq!(res.status(), 201);
        assert!(res.header("location").is_some());
        assert_eq!(res.bytes().len(), 302);
    }
    assert_eq!(runs.count(), 5);
}

// All of them are let in before any has an outcome that counts.
#[tokio::test]
async fn overlapping_requests_of_one_caller_leave_room_for_the_others() {
    const LARGEST: usize = 1024 * 1024;
    let store = MemoryStore::default();
    for key in 1..=80 {
        assert!(matches!(
            claim_of(&store, 1, key, key).await,
            Claim::Started
        ));
    }
    for key in 1..=80 {
        assert!(finish_of(&store, 1, key, outcome(LARGEST)).await);
    }
    let mut held = 0;
    for key in 1..=80 {
        // Each key stays taken, whether its outcome was kept or not.
        assert!(matches!(claim_of(&store, 1, key, key).await, Claim::Taken));
        held += finished(&store, key).await.unwrap();
    }
    assert_eq!(held, 16 * LARGEST);
    assert!(matches!(claim_of(&store, 1, 81, 81).await, Claim::Full));
    assert!(matches!(claim_of(&store, 2, 82, 82).await, Claim::Started));
    assert!(finish_of(&store, 2, 82, outcome(LARGEST)).await);
    assert_eq!(finished(&store, 82).await, Some(LARGEST));
}

#[tokio::test]
async fn overlapping_requests_of_many_callers_take_only_so_much_memory() {
    let store = MemoryStore::new(
        Cap {
            records: 100,
            bytes: 1000,
        },
        Cap {
            records: 10,
            bytes: 1000,
        },
    );
    for key in 1..=50 {
        claim_of(&store, key, key, key).await;
    }
    let mut held = 0;
    for key in 1..=50 {
        finish_of(&store, key, key, outcome(100)).await;
        held += finished(&store, key).await.unwrap();
    }
    assert_eq!(held, 2000);
}

#[tokio::test(start_paused = true)]
async fn a_response_there_was_no_room_for_is_not_made_again() {
    listen();
    let runs = Runs::default();
    // Three of a caller come to more than twice 600 bytes.
    let total = Cap {
        records: 100,
        bytes: 10_000,
    };
    let per_caller = Cap {
        records: 100,
        bytes: 600,
    };
    let store = IdempotencyStore(Arc::new(MemoryStore::new(total, per_caller)));
    let app = TestApp::new(app_of::<Receipt>(&runs, store)).await;
    let keys = ["0", "1", "2", "3", "4", "5"];
    let all = join_all(keys.map(|key| send(&app, "/receipt?wait=true", key))).await;
    assert!(all.iter().all(|res| res.status() == 201));
    let mut statuses = Vec::new();
    for key in keys {
        let res = send(&app, "/receipt?wait=true", key).await;
        assert_eq!(res.header("idempotent-replayed"), Some("true"));
        statuses.push(res.status().as_u16());
        if res.status() == 500 {
            let detail = res.problem().detail.unwrap_or_default();
            assert!(detail.contains("the request was completed"), "{detail}");
        }
    }
    statuses.sort_unstable();
    assert_eq!(statuses, [201, 201, 201, 500, 500, 500]);
    assert_eq!(runs.count(), 6);
    assert_eq!(logged("WARN an idempotent response was not kept"), 1);
    assert_eq!(send(&app, "/receipt", "6").await.status(), 503);
    let other = app
        .request(Method::POST, "/receipt")
        .client_address("203.0.113.9:1".parse().unwrap())
        .header("idempotency-key", "6");
    let other: TestResponse<Value> = other.send().await;
    assert_eq!(other.status(), 201);
}

#[tokio::test(start_paused = true)]
async fn a_running_key_is_given_to_no_other_request_whatever_the_clock_says() {
    let (runs, calls) = (Runs::default(), Calls::default());
    // Nothing renews the claim, so its time passes and its record is swept while it runs.
    let store = IdempotencyStore(Arc::new(Flaky::new("renew", &calls)));
    let app = TestApp::new(app_of::<Receipt>(&runs, store)).await;
    let path = "/receipt?wait=true";
    let meanwhile = async {
        runs.entered.notified().await;
        for after in [301, 150] {
            tokio::time::sleep(Duration::from_secs(after)).await;
            assert_eq!(send(&app, path, "k").await.status(), 409);
            assert_eq!(send(&app, "/receipt", "k").await.status(), 422);
        }
    };
    let (first, ()) = tokio::join!(send(&app, path, "k"), meanwhile);
    assert_eq!(first.status(), 201);
    let retry = send(&app, path, "k").await;
    assert_eq!(retry.header("idempotent-replayed"), Some("true"));
    assert_eq!(runs.count(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_request_that_has_ended_renews_nothing() {
    let (runs, calls) = (Runs::default(), Calls::default());
    let app = TestApp::new(app(&runs, Flaky::new("", &calls))).await;
    assert_eq!(send(&app, "/work", "k").await.status(), 200);
    tokio::time::sleep(2 * 24 * HOUR).await;
    assert!(!calls.0.lock().unwrap().contains(&"renew"));
}

// A second instance, with a store whose renewals fail as those of a blocked instance would.
#[tokio::test(start_paused = true)]
async fn a_claim_outlasts_a_short_retention() {
    let (runs, calls) = (Runs::default(), Calls::default());
    let store: Arc<dyn Store> = Arc::new(Flaky::new("renew", &calls));
    let mut instances = Vec::new();
    for _ in 0..2 {
        let store = IdempotencyStore(store.clone());
        instances.push(TestApp::new(app_of::<Receipt>(&runs, store)).await);
    }
    let one = instances[0].clone();
    let first = tokio::spawn(async move { send(&one, "/receipt?wait=true", "k").await });
    runs.entered.notified().await;
    // The outcome would be kept for a minute.
    for after in [61, 200] {
        tokio::time::sleep(Duration::from_secs(after)).await;
        let res = send(&instances[1], "/receipt?wait=true", "k").await;
        assert_eq!(res.status(), 409);
    }
    assert_eq!(first.await.unwrap().status(), 201);
    assert_eq!(runs.count(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_running_claim_is_renewed_every_thirty_seconds() {
    let (runs, calls) = (Runs::default(), Calls::default());
    let store = IdempotencyStore(Arc::new(Flaky::new("", &calls)));
    let app = TestApp::new(app_of::<Receipt>(&runs, store)).await;
    // It runs for ten minutes.
    let res = send(&app, "/receipt?wait=true", "k").await;
    assert_eq!(res.status(), 201);
    let calls = calls.0.lock().unwrap();
    let renewals = calls.iter().filter(|call| **call == "renew").count();
    assert!((19..=20).contains(&renewals), "{renewals}");
}

#[tokio::test(start_paused = true)]
async fn an_outcome_that_could_not_be_stored_is_stored_later() {
    listen();
    let (runs, calls) = (Runs::default(), Calls::default());
    let store = IdempotencyStore(Arc::new(Flaky::failing("finish", 3, &calls)));
    let app = TestApp::new(app_of::<Receipt>(&runs, store)).await;
    let started = tokio::time::Instant::now();
    assert_eq!(send(&app, "/receipt", "k").await.status(), 201);
    assert_eq!(started.elapsed(), Duration::ZERO, "the client waited");
    assert_eq!(send(&app, "/receipt", "k").await.status(), 409);
    tokio::time::sleep(2 * SECOND).await;
    let again = send(&app, "/receipt", "k").await;
    assert_eq!(again.header("idempotent-replayed"), Some("true"));
    assert_eq!(again.header("location"), Some("/receipts/1"));
    assert_eq!(runs.count(), 1);
    assert_eq!(logged("WARN an outcome of Receipt could not be stored"), 1);
    assert_eq!(logged("ERROR"), 0);
}

#[tokio::test(start_paused = true)]
async fn a_key_whose_outcome_is_still_unwritten_is_given_to_no_other_request() {
    let (runs, calls) = (Runs::default(), Calls::default());
    let app = TestApp::new(app(&runs, Flaky::new("finish forget", &calls))).await;
    assert_eq!(send(&app, "/work", "k").await.status(), 200);
    assert_eq!(send(&app, "/work", "k").await.status(), 409);
    assert_eq!(runs.count(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_key_that_could_not_be_freed_is_freed_later() {
    let (runs, calls) = (Runs::default(), Calls::default());
    let app = TestApp::new(app(&runs, Flaky::failing("release", 3, &calls))).await;
    assert_eq!(send(&app, "/work?wait=maybe", "k").await.status(), 400);
    assert_eq!(send(&app, "/work", "k").await.status(), 422);
    tokio::time::sleep(2 * SECOND).await;
    assert_eq!(send(&app, "/work", "k").await.status(), 200);
    assert_eq!(runs.count(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_key_that_cannot_be_written_is_free_when_its_claim_ends() {
    listen();
    // The outcomes are kept for a day, which has no say in this.
    for (broken, path, status, failure) in [
        (
            "finish",
            "/work",
            200,
            "an outcome of Work could not be stored",
        ),
        (
            "release",
            "/work?wait=maybe",
            400,
            "a key of Work could not be freed",
        ),
    ] {
        let (runs, calls) = (Runs::default(), Calls::default());
        let app = TestApp::new(app(&runs, Flaky::new(broken, &calls))).await;
        assert_eq!(send(&app, path, "k").await.status(), status);
        tokio::time::sleep(CLAIMED_FOR - SECOND).await;
        assert_eq!(send(&app, path, "k").await.status(), 409, "{broken}");
        tokio::time::sleep(2 * SECOND).await;
        let line = format!("ERROR {failure} while it was claimed: the store is down");
        assert_eq!(logged(&line), 1, "{broken}");
        let res = send(&app, path, "k").await;
        assert_eq!(res.status(), status, "{broken}");
        assert_eq!(res.header("idempotent-replayed"), None);
    }
}

// Renewals failed too, so the claim ended while the request ran: there is nothing to wait for.
#[tokio::test(start_paused = true)]
async fn an_outcome_is_not_retried_past_the_end_of_its_claim() {
    listen();
    let (runs, calls) = (Runs::default(), Calls::default());
    let store = IdempotencyStore(Arc::new(Flaky::new("renew finish", &calls)));
    let app = TestApp::new(app_of::<Receipt>(&runs, store)).await;
    let res = send(&app, "/receipt?wait=true", "k").await;
    assert_eq!(res.status(), 201);
    tokio::time::sleep(SECOND).await;
    assert_eq!(logged("ERROR an outcome of Receipt could not be stored"), 1);
}

// The instance's own deadline runs from when it sent the claim, or the renewal: the store cannot
// have started the five minutes earlier.
#[tokio::test(start_paused = true)]
async fn a_claim_is_held_from_when_it_was_sent() {
    listen();
    let (runs, calls) = (Runs::default(), Calls::default());
    let store = Flaky::new("finish", &calls).late("claim", 1, 4 * SECOND);
    let app = TestApp::new(app(&runs, store)).await;
    let sent = tokio::time::Instant::now();
    assert_eq!(send(&app, "/work", "k").await.status(), 200);
    let line = "ERROR an outcome of Work could not be stored while it was claimed";
    tokio::time::sleep_until(sent + CLAIMED_FOR - SECOND).await;
    assert_eq!(logged(line), 0);
    tokio::time::sleep(2 * SECOND).await;
    assert_eq!(logged(line), 1);
}

#[tokio::test(start_paused = true)]
async fn a_renewed_claim_is_held_from_when_the_renewal_was_sent() {
    listen();
    let (runs, calls) = (Runs::default(), Calls::default());
    // The request takes 600 s. Renewals are sent after 30 s and every 34 s from then, the last
    // one at 574 s, and each is answered 4 s later.
    let store = Flaky::new("finish", &calls).late("renew", usize::MAX, 4 * SECOND);
    let app = TestApp::new(app_of::<Receipt>(&runs, IdempotencyStore(Arc::new(store)))).await;
    let sent = tokio::time::Instant::now();
    assert_eq!(send(&app, "/receipt?wait=true", "k").await.status(), 201);
    let line = "ERROR an outcome of Receipt could not be stored while it was claimed";
    tokio::time::sleep_until(sent + 574 * SECOND + CLAIMED_FOR - SECOND).await;
    assert_eq!(logged(line), 0);
    tokio::time::sleep(2 * SECOND).await;
    assert_eq!(logged(line), 1);
}

#[tokio::test(start_paused = true)]
async fn a_renewal_with_no_answer_does_not_stop_the_next_ones() {
    listen();
    let (runs, calls) = (Runs::default(), Calls::default());
    let store = Flaky::new("", &calls).late("renew", 1, 24 * HOUR);
    let app = TestApp::new(app_of::<Receipt>(&runs, IdempotencyStore(Arc::new(store)))).await;
    assert_eq!(send(&app, "/receipt?wait=true", "k").await.status(), 201);
    let calls = calls.0.lock().unwrap();
    let renewals = calls.iter().filter(|call| **call == "renew").count();
    assert!(renewals >= 10, "{renewals}");
    let line = "ERROR the idempotency store did not answer a renewal within 5 seconds";
    assert_eq!(logged(line), 1);
}

// While the claim lives, a renewal that failed is not left for the next 30 seconds.
#[tokio::test(start_paused = true)]
async fn a_failed_renewal_is_tried_again_after_five_seconds() {
    let (runs, calls) = (Runs::default(), Calls::default());
    let store = IdempotencyStore(Arc::new(Flaky::failing("renew", 3, &calls)));
    let app = TestApp::new(app_of::<Receipt>(&runs, store)).await;
    let client = app.clone();
    let request = tokio::spawn(async move { send(&client, "/receipt?wait=true", "k").await });
    runs.entered.notified().await;
    let started = tokio::time::Instant::now();
    // Sent after 30 s, and again after 35, 40 and 45 s, which is answered. Then as usual.
    for (at, sent) in [
        (29, 0),
        (31, 1),
        (36, 2),
        (41, 3),
        (46, 4),
        (74, 4),
        (76, 5),
    ] {
        tokio::time::sleep_until(started + at * SECOND).await;
        let calls = calls.0.lock().unwrap();
        let renewals = calls.iter().filter(|call| **call == "renew").count();
        assert_eq!(renewals, sent, "after {at} s");
    }
    assert_eq!(request.await.unwrap().status(), 201);
}

// Takes longer to prepare a request than a claim lasts.
struct Dawdle;

impl Inject for Dawdle {
    const KIND: Kind = Kind::Processor;

    fn dependencies() -> Vec<Dependency> {
        Vec::new()
    }

    fn inject(_: &Scope) -> Result<Self, ApiError> {
        Ok(Self)
    }
}

impl GlobalPreProcessor for Dawdle {
    async fn run(&self, _: &mut GlobalPreContext<'_>) -> Result<(), ApiError> {
        tokio::time::sleep(2 * CLAIMED_FOR).await;
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn handle_does_not_start_once_the_claim_has_ended() {
    listen();
    // Renewed, the claim lasts however long the request is prepared. Without renewals it ends,
    // and the key may be another request's by then.
    for (broken, status, ran) in [("", 200, 1), ("renew", 503, 0)] {
        let (runs, calls) = (Runs::default(), Calls::default());
        let store = Flaky::new(broken, &calls).late("release", 1, HOUR);
        let app = app(&runs, store).global_pre_processor::<Dawdle>(Order::Before);
        let app = TestApp::new(app).await;
        let sent = tokio::time::Instant::now();
        let res = send(&app, "/work", "k").await;
        assert_eq!(res.status(), status, "{broken}");
        assert_eq!(runs.count(), ran, "{broken}");
        if status == 503 {
            assert_eq!(res.header("retry-after"), Some("1"));
            assert_eq!(sent.elapsed(), 2 * CLAIMED_FOR, "the client waited");
            let line = "ERROR 503 Service Unavailable: the claim on this Idempotency-Key ended";
            assert_eq!(logged(line), 1);
            tokio::time::sleep(SECOND).await;
            assert!(calls.0.lock().unwrap().contains(&"release"));
        }
    }
}

// Giving up on a claim does not stop its statement, so it is looked for until it shows up.
#[tokio::test(start_paused = true)]
async fn a_claim_made_after_it_was_given_up_is_freed_all_the_same() {
    let (runs, calls) = (Runs::default(), Calls::default());
    let app = TestApp::new(app(&runs, Flaky::new("straggle", &calls))).await;
    let res = send(&app, "/work", "k").await;
    assert_eq!(res.status(), 503);
    assert_eq!(res.header("retry-after"), Some("1"));
    tokio::time::sleep(40 * SECOND).await;
    assert_eq!(send(&app, "/work", "k").await.status(), 200);
    assert_eq!(runs.count(), 1);
}

#[tokio::test(start_paused = true)]
async fn what_is_still_unwritten_when_the_server_stops_is_logged() {
    listen();
    let (runs, calls) = (Runs::default(), Calls::default());
    let app = TestApp::new(app(&runs, Flaky::new("finish", &calls))).await;
    assert_eq!(send(&app, "/work", "k").await.status(), 200);
    app.running.shutdown().await;
    let line = "ERROR an outcome of Work could not be stored while it was claimed: the server \
                stopped";
    assert_eq!(logged(line), 1);
}

#[tokio::test]
async fn a_lost_claim_is_logged_as_an_error() {
    listen();
    let (runs, calls) = (Runs::default(), Calls::default());
    let app = TestApp::new(app(&runs, Flaky::new("lose", &calls))).await;
    assert_eq!(send(&app, "/work", "k").await.status(), 200);
    assert_eq!(logged("ERROR a claim of Work was lost"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_second_instance_does_not_start_a_key_whose_request_still_runs() {
    let runs = Runs::default();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::default());
    let mut instances = Vec::new();
    for _ in 0..2 {
        let store = IdempotencyStore(store.clone());
        instances.push(TestApp::new(app_of::<Receipt>(&runs, store)).await);
    }
    let one = instances[0].clone();
    let first = tokio::spawn(async move { send(&one, "/receipt?wait=true", "k").await });
    runs.entered.notified().await;
    // Longer than the retention time, which is a minute.
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_secs(100)).await;
        let res = send(&instances[1], "/receipt?wait=true", "k").await;
        assert_eq!(res.status(), 409);
    }
    assert_eq!(first.await.unwrap().status(), 201);
    let again = send(&instances[1], "/receipt?wait=true", "k").await;
    assert_eq!(again.header("idempotent-replayed"), Some("true"));
    assert_eq!(runs.count(), 1);
}

fn head(method: &str, content_type: &str) -> RequestHead {
    let request = Request::builder()
        .method(method)
        .uri("/p?q=1")
        .header("content-type", content_type)
        .body(())
        .unwrap();
    request.into_parts().0
}

// A database store keeps these hashes from one deployment to the next. Each of the method, the
// path, the query and the tag that says how the body was read is part of one.
#[tokio::test]
async fn what_is_hashed_stays_the_same() {
    let none = compare::digest(std::iter::empty());
    let of = |method: &'static str, tag: &'static str, payload: &[&[u8]]| {
        let start = [method.as_bytes(), b"/p", b"q=1", &none, tag.as_bytes()];
        compare::digest(start.into_iter().chain(payload.iter().copied()))
    };
    let hashed = async |method: &str, content_type: &str, body: &'static str| {
        let body = Bytes::from(body);
        compare::request(&head(method, content_type), &[], &body).await
    };
    let form = "--x\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n1\r\n--x--\r\n";

    let plain = hashed("POST", "text/plain", "body").await;
    assert_eq!(plain, of("POST", "bytes", &[b"body"]));
    let read = hashed("POST", "multipart/form-data; boundary=x", form).await;
    let part: &[u8] = b"form-data; name=\"a\"";
    assert_eq!(read, of("POST", "form", &[part, b"1"]));
    let typed = "--x\r\nContent-Disposition: form-data; name=\"a\"\r\n\
                 Content-Type: text/plain\r\n\r\n1\r\n--x--\r\n";
    let read = hashed("POST", "multipart/form-data; boundary=x", typed).await;
    let part: &[u8] = b"form-data; name=\"a\"\r\ntext/plain";
    assert_eq!(read, of("POST", "form", &[part, b"1"]));
    assert_ne!(plain, hashed("PUT", "text/plain", "body").await);

    let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, b"k");
    let message = [&b"hworks idempotency request"[..], &id(1), &id(2)].concat();
    let tag = aws_lc_rs::hmac::sign(&key, &message);
    assert_eq!(fingerprint("k", &id(1), &id(2)), tag.as_ref());
}

// The caps go by the id alone: another role makes no room for more keys.
#[tokio::test]
async fn a_caller_with_another_role_is_told_apart_and_counted_as_the_same() {
    let (runs, kept) = (Runs::default(), Arc::new(Kept::default()));
    let app = app_of::<Work>(&runs, IdempotencyStore(kept.clone()));
    let app = app.jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"));
    let app = TestApp::new(app).await;
    let ann = Principal::new("ann");
    for (caller, status) in [(ann.clone(), 200), (ann.role("admin"), 422)] {
        let res = send(&app.as_user(caller), "/work", "k").await;
        assert_eq!(res.status(), status);
    }
    let [plain, admin] = kept.claimed()[..] else {
        panic!("two requests claim the key");
    };
    assert_eq!(admin.caller, plain.caller);
    assert_ne!(admin.request, plain.request);
    assert_eq!(runs.count(), 1);

    // Of a caller with nothing but an id, a database store may hold records from before the rest
    // was compared.
    let mut asked = head("POST", "text/plain");
    asked.uri = "/work".parse().unwrap();
    let sent = compare::request(&asked, &[], &Bytes::new()).await;
    let id_alone = compare::digest([&[1][..], b"ann"]);
    assert_eq!(plain.request, fingerprint("k", &sent, &id_alone));
}

// Behind an outer router the client's URI is kept, and the request is bound from another.
#[tokio::test]
async fn a_path_rewritten_in_front_tells_requests_apart() {
    let bound = async |uri: &'static str| {
        let mut head = head("POST", "text/plain");
        let asked = std::mem::replace(&mut head.uri, uri.parse().unwrap());
        head.extensions.insert(OriginalUri(asked));
        compare::request(&head, &[], &Bytes::new()).await
    };
    assert_eq!(bound("/one?q=1").await, bound("/one?q=1").await);
    assert_ne!(bound("/one?q=1").await, bound("/two?q=1").await);
}

#[test]
fn parts_that_join_to_the_same_bytes_are_told_apart() {
    let of = |parts: [&str; 2]| compare::digest(parts.map(str::as_bytes));
    assert_ne!(of(["ann", "1k"]), of(["ann1", "k"]));
}

// Whether `held` holds the bytes of `plain` anywhere.
pub(super) fn holds(held: &[u8], plain: &str) -> bool {
    held.windows(plain.len())
        .any(|part| part == plain.as_bytes())
}

fn answer() -> Outcome {
    let mut headers = HeaderMap::new();
    headers.append("location", HeaderValue::from_static("/a:b?c=d"));
    headers.append("x-many", HeaderValue::from_static("one"));
    headers.append("x-many", HeaderValue::from_static(""));
    headers.append("x-many", HeaderValue::from_static(" two\twide "));
    let bytes = HeaderValue::from_bytes(&[0x80, 0xc3, 0xff]).unwrap();
    headers.append("x-bytes", bytes);
    let every_byte: Vec<u8> = (0..=255).cycle().take(1000).collect();
    Outcome::Response {
        status: StatusCode::NON_AUTHORITATIVE_INFORMATION,
        headers,
        body: [&b"the-secret-token"[..], &every_byte].concat().into(),
    }
}

#[test]
fn a_sealed_outcome_opens_only_for_its_key_and_its_record() {
    let seal = Seal::new("key", id(1), id(2), id(3)).unwrap();
    let sealed = seal.seal(&answer()).unwrap();
    assert_eq!(seal.open(&sealed), Some(answer()));
    assert!(!holds(&sealed, "the-secret-token"));
    assert!(!holds(&sealed, "location"));
    // With a nonce of its own, so that two records alike do not look alike.
    assert_ne!(seal.seal(&answer()).unwrap(), sealed);
    let not_kept = seal.seal(&Outcome::NotKept).unwrap();
    assert_eq!(seal.open(&not_kept), Some(Outcome::NotKept));

    // Another key, another record, another request or another caller.
    for (key, record, request, caller) in [
        ("kez", 1, 2, 3),
        ("key", 9, 2, 3),
        ("key", 1, 9, 3),
        ("key", 1, 2, 9),
    ] {
        let other = Seal::new(key, id(record), id(request), id(caller)).unwrap();
        assert_eq!(
            other.open(&sealed),
            None,
            "{key} {record} {request} {caller}"
        );
    }
    for at in [0, sealed.len() / 2, sealed.len() - 1] {
        let mut changed = sealed.to_vec();
        changed[at] ^= 1;
        assert_eq!(seal.open(&changed), None, "{at}");
    }
    for length in [0, 11, 28, sealed.len() - 1] {
        assert_eq!(seal.open(&sealed[..length]), None, "{length}");
    }
}

// A store in memory that shows what it was given.
#[derive(Default)]
struct Kept {
    memory: MemoryStore,
    claimed: Mutex<Vec<Ticket>>,
}

impl Kept {
    fn claimed(&self) -> Vec<Ticket> {
        self.claimed.lock().unwrap().clone()
    }

    async fn outcome(&self, id: Digest) -> Bytes {
        let found = self.memory.find(id).await.unwrap().unwrap();
        found.outcome.unwrap()
    }
}

impl Store for Kept {
    fn claim(&self, ticket: Ticket) -> BoxFuture<'_, Result<Claim, BoxError>> {
        self.claimed.lock().unwrap().push(ticket);
        self.memory.claim(ticket)
    }

    fn find(&self, id: Digest) -> BoxFuture<'_, Result<Option<Found>, BoxError>> {
        self.memory.find(id)
    }

    fn renew(&self, ticket: Ticket) -> BoxFuture<'_, Result<bool, BoxError>> {
        self.memory.renew(ticket)
    }

    fn finish(&self, ticket: Ticket, outcome: Bytes) -> BoxFuture<'_, Result<bool, BoxError>> {
        self.memory.finish(ticket, outcome)
    }

    fn release(&self, ticket: Ticket) -> BoxFuture<'_, Result<bool, BoxError>> {
        self.memory.release(ticket)
    }

    fn sweep(&self) -> BoxFuture<'_, Result<(), BoxError>> {
        self.memory.sweep()
    }
}

#[tokio::test]
async fn a_store_is_given_nothing_it_can_read_without_the_key() {
    let (runs, kept) = (Runs::default(), Arc::new(Kept::default()));
    let store = IdempotencyStore(kept.clone());
    let app = TestApp::new(app_of::<Receipt>(&runs, store)).await;
    for key in ["a", "b", "a"] {
        assert_eq!(send(&app, "/receipt", key).await.status(), 201);
    }
    let claimed = kept.claimed();
    // The same request under two keys is not seen to be the same.
    assert_ne!(claimed[0].request, claimed[1].request);
    assert_eq!(claimed[0].request, claimed[2].request);
    for ticket in &claimed[..2] {
        let held = kept.outcome(ticket.id).await;
        for plain in ["xxxxxxxx", "/receipts/", "location"] {
            assert!(!holds(&held, plain), "{plain}");
        }
    }
}

#[tokio::test]
async fn a_record_that_does_not_open_is_a_logged_failure() {
    listen();
    let (runs, kept) = (Runs::default(), Arc::new(Kept::default()));
    let store = IdempotencyStore(kept.clone());
    let app = TestApp::new(app_of::<Receipt>(&runs, store)).await;
    send(&app, "/receipt", "key-of-ann").await;
    send(&app, "/receipt", "key-of-bob").await;
    // The answer to one is put in the record of the other, as who can write the table could.
    let claimed = kept.claimed();
    let moved = kept.outcome(claimed[0].id).await;
    assert!(kept.memory.finish(claimed[1], moved).await.unwrap());

    for _ in 0..2 {
        let res = send(&app, "/receipt", "key-of-bob").await;
        assert_eq!(res.status(), 500);
        assert_eq!(res.problem().detail, None);
        assert_eq!(res.header("location"), None);
        assert_eq!(res.header("idempotent-replayed"), Some("true"));
    }
    assert_eq!(logged("ERROR a stored outcome of Receipt does not open"), 2);
    assert_eq!(logged("key-of"), 0);
    let res = send(&app, "/receipt", "key-of-ann").await;
    assert_eq!(res.header("location"), Some("/receipts/1"));
    assert_eq!(runs.count(), 2);
}

// Records outlive a deployment, so what seals them stays as it is.
#[test]
fn how_an_outcome_is_sealed_stays_the_same() {
    let seal = Seal::new("k", id(1), id(2), id(3)).unwrap();
    let sealed = seal.seal(&answer()).unwrap();

    let secret = hkdf::Salt::new(hkdf::HKDF_SHA256, &[]).extract(b"k");
    let info: &[&[u8]] = &[b"hworks idempotency outcome"];
    let mut key = [0; 32];
    let expanded = secret.expand(info, &AES_256_GCM).unwrap();
    expanded.fill(&mut key).unwrap();
    let key = RandomizedNonceKey::new(&AES_256_GCM, &key).unwrap();
    let (sealed, nonce) = sealed.split_last_chunk::<NONCE_LEN>().unwrap();
    let mut sealed = sealed.to_vec();
    let bound = [id(1), id(2), id(3)].concat();
    let plain = key.open_in_place(nonce.into(), Aad::from(&bound), &mut sealed);
    assert!(plain.unwrap().starts_with(&203u16.to_be_bytes()));
}

// The key of a record that expired is used again, and who can write the table puts the answer
// of then into the record of now.
#[tokio::test(start_paused = true)]
async fn an_older_answer_under_the_same_key_does_not_open_for_the_next_caller() {
    let (runs, kept) = (Runs::default(), Arc::new(Kept::default()));
    let store = IdempotencyStore(kept.clone());
    let app = app_of::<Receipt>(&runs, store);
    let app = app.jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"));
    let app = TestApp::new(app).await;
    let [ann, bob] = ["ann", "bob"].map(|name| app.as_user(Principal::new(name)));
    assert_eq!(send(&ann, "/receipt", "k").await.status(), 201);
    let old = kept.outcome(kept.claimed()[0].id).await;
    tokio::time::advance(2 * MINUTE).await;
    assert_eq!(send(&bob, "/receipt", "k").await.status(), 201);
    let claimed = kept.claimed();
    assert_eq!(claimed[1].id, claimed[0].id);
    assert!(kept.memory.finish(claimed[1], old).await.unwrap());

    let res = send(&bob, "/receipt", "k").await;
    assert_eq!(res.status(), 500);
    assert_eq!(res.header("location"), None);
}

#[tokio::test]
async fn a_full_store_answers_503() {
    let runs = Runs::default();
    let app = TestApp::new(app(&runs, roomy(1, 1000))).await;
    assert_eq!(send(&app, "/work", "a").await.status(), 200);
    let res = send(&app, "/work", "b").await;
    assert_eq!(res.status(), 503);
    assert_eq!(
        res.problem().detail.as_deref(),
        Some("there is no room for another Idempotency-Key, try again later")
    );
    assert_eq!(send(&app, "/work", "a").await.status(), 200);
    assert_eq!(runs.count(), 1);
}

#[tokio::test(start_paused = true)]
async fn refused_keys_are_logged_once_a_minute() {
    listen();
    let runs = Runs::default();
    let app = TestApp::new(app(&runs, roomy(1, 1000))).await;
    assert_eq!(send(&app, "/work", "a").await.status(), 200);
    for expected in 1..=2 {
        for key in ["b", "c", "d"] {
            assert_eq!(send(&app, "/work", key).await.status(), 503);
        }
        assert_eq!(logged("no room for another Idempotency-Key"), expected);
        tokio::time::advance(Duration::from_secs(60)).await;
    }
}

// A store with room for one key of each caller.
fn one_each() -> MemoryStore {
    let total = Cap {
        records: 100,
        bytes: 100_000,
    };
    let per_caller = Cap {
        records: 1,
        bytes: 1000,
    };
    MemoryStore::new(total, per_caller)
}

#[tokio::test]
async fn anonymous_callers_are_counted_by_their_address() {
    let runs = Runs::default();
    let app = app(&runs, one_each()).jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"));
    let app = TestApp::new(app).await;
    let ann = app.as_user(Principal::new("ann"));
    let bob = app.as_user(Principal::new("bob"));
    let from = async |address: &str, key: &str| {
        app.request(Method::POST, "/work")
            .client_address(address.parse().unwrap())
            .header("idempotency-key", key)
            .send()
            .await
            .status()
    };
    assert_eq!(from("10.0.0.1:1", "a").await, 200);
    assert_eq!(from("10.0.0.1:2", "b").await, 503);
    assert_eq!(from("10.0.0.2:1", "b").await, 200);
    // A mapped address is its IPv4 one, and one IPv6 site has a whole /48, unless the address is
    // of a NAT64 gateway or of the link alone.
    assert_eq!(from("[::ffff:10.0.0.1]:1", "c").await, 503);
    assert_eq!(from("[2001:db8::1]:1", "c").await, 200);
    assert_eq!(from("[2001:db8::2]:1", "d").await, 503);
    assert_eq!(from("[2001:db8:0:1::1]:1", "d").await, 503);
    assert_eq!(from("[2001:db8:1::1]:1", "d").await, 200);
    assert_eq!(from("[64:ff9b::a00:1]:1", "e").await, 503);
    assert_eq!(from("[64:ff9b::a00:3]:1", "e").await, 200);
    assert_eq!(from("[fe80::1]:1", "f").await, 200);
    assert_eq!(from("[fe80::2]:1", "g").await, 200);
    // A signed-in caller is counted by user, wherever from.
    assert_eq!(send(&ann, "/work", "h").await.status(), 200);
    assert_eq!(send(&ann, "/work", "i").await.status(), 503);
    assert_eq!(send(&bob, "/work", "i").await.status(), 200);
}

#[tokio::test]
async fn behind_a_trusted_proxy_the_address_it_added_counts() {
    let runs = Runs::default();
    let app = TestApp::new(app(&runs, one_each()).trust_forwarded_for()).await;
    let from = async |forwarded: &str, key: &str| {
        app.request(Method::POST, "/work")
            .client_address("10.0.0.1:1".parse().unwrap())
            .header("x-forwarded-for", forwarded)
            .header("idempotency-key", key)
            .send()
            .await
            .status()
    };
    assert_eq!(from("1.1.1.1, 2.2.2.2", "a").await, 200);
    assert_eq!(from("3.3.3.3, 2.2.2.2", "b").await, 503);
    assert_eq!(from("2.2.2.2, 3.3.3.3", "b").await, 200);
}

#[tokio::test]
async fn anonymous_callers_without_an_address_share_one_cap() {
    let runs = Runs::default();
    let router = app(&runs, one_each()).into_router().await.unwrap();
    let post = async |key: &str| {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/work")
            .header("idempotency-key", key)
            .body(axum::body::Body::empty())
            .unwrap();
        router.clone().oneshot(request).await.unwrap().status()
    };
    assert_eq!(post("a").await, 200);
    assert_eq!(post("b").await, 503);
    assert_eq!(runs.count(), 1);
}

#[tokio::test]
async fn a_store_that_cannot_claim_stops_the_request() {
    let (runs, calls) = (Runs::default(), Calls::default());
    let failing = TestApp::new(app(&runs, Flaky::new("claim", &calls))).await;
    let res = send(&failing, "/work", "a").await;
    assert_eq!(res.status(), 500);
    assert!(!res.text().contains("down"));
    assert_eq!(runs.count(), 0);

    let mapped = app(&runs, Flaky::new("claim", &calls))
        .map_error(|_: Down| ApiError::new(StatusCode::BAD_GATEWAY, "later"));
    let mapped = TestApp::new(mapped).await;
    assert_eq!(send(&mapped, "/work", "a").await.status(), 502);
}

#[tokio::test]
async fn a_store_that_cannot_write_does_not_change_the_response() {
    let (runs, calls) = (Runs::default(), Calls::default());
    let failing = TestApp::new(app(&runs, Flaky::new("finish", &calls))).await;
    assert_eq!(send(&failing, "/work", "a").await.status(), 200);
    // The outcome is unknown, so the key stays claimed.
    assert_eq!(send(&failing, "/work", "a").await.status(), 409);
    assert_eq!(runs.count(), 1);

    let failing = TestApp::new(app(&runs, Flaky::new("release", &calls))).await;
    assert_eq!(send(&failing, "/work?wait=maybe", "a").await.status(), 400);
}

#[tokio::test(start_paused = true)]
async fn a_request_cut_off_at_shutdown_leaves_its_claim() {
    let (runs, calls) = (Runs::default(), Calls::default());
    let app = TestApp::new(app(&runs, Flaky::new("", &calls))).await;
    let client = app.clone();
    let request = tokio::spawn(async move { send(&client, "/work?wait=true", "a").await });
    runs.entered.notified().await;
    app.running.shutdown().await;
    assert_eq!(request.await.unwrap().status(), 503);
    // Renewed while the server waited for the request, then neither finished nor freed.
    let calls = calls.0.lock().unwrap();
    assert!(calls.iter().all(|call| ["claim", "renew"].contains(call)));
}

#[tokio::test(start_paused = true)]
async fn expired_records_are_removed_while_the_application_runs() {
    let (runs, calls) = (Runs::default(), Calls::default());
    let options = StartOptions {
        background: true,
        testing: true,
    };
    let app = app(&runs, Flaky::new("sweep", &calls));
    let running = app.assemble().start(options).await.unwrap();
    tokio::time::sleep(Duration::from_secs(150)).await;
    // A failure does not end it.
    assert_eq!(*calls.0.lock().unwrap(), ["sweep", "sweep"]);
    running.shutdown().await;
}
