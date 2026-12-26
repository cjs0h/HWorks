// The queues on their own, in memory and in every database. Time moves for a test through the
// runtime's paused clock, which the store in memory reads, or in a database by setting back
// every time that is stored, which is as if its clock had gone on.

use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::{BoxFuture, join_all};
use serde_json::json;
use tokio::sync::Semaphore;
use tracing::span;

use super::client::Links;
use super::server::Server;
use super::store::{Claimed, Memory, NAMES, Noted, Reason, Store, next_delay, token_ok};
use super::subscriber::{Group, receive};
use super::wire::{Frame, line};
use super::{Remote, RemoteServer, remote_commands};
use crate::app::{App, Phase, StartOptions};
use crate::bus::seams::CommandSender;
use crate::bus::{Bus, CommandStream, JsonText};
use crate::errors::{ApiError, BoxError, Result};
use crate::services::Tasks;
use crate::testing::TestApp;

const LEASE: Duration = Duration::from_secs(100);
// Longer than a test moves time.
const LIFE: Duration = Duration::from_secs(100_000);

const fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|name| (*name).to_owned()).collect()
}

fn known(list: &[&str]) -> BTreeSet<String> {
    names(list).into_iter().collect()
}

// Moves the time of a store on.
trait Passes {
    async fn passes(&self, by: Duration);
}

// The runtime's paused clock.
struct Paused;

impl Passes for Paused {
    async fn passes(&self, by: Duration) {
        tokio::time::advance(by).await;
    }
}

async fn push_for(store: &dyn Store, subscribers: &[&str], event: &str, id: u32, life: Duration) {
    let payload = json!({"id": id}).to_string();
    store
        .push(&names(subscribers), event, &payload, 0, life)
        .await
        .unwrap();
}

async fn push(store: &dyn Store, subscribers: &[&str], event: &str, id: u32) {
    push_for(store, subscribers, event, id, LIFE).await;
}

// `name`, which is not known, connects and asks for `events`.
async fn remember(store: &dyn Store, name: &str, events: &[&str], cap: usize) -> Noted {
    let none = BTreeSet::new();
    let events = names(events);
    let noted = store.remember(name, &events, secs(10), &none, cap);
    noted.await.unwrap()
}

// Who has asked for `event`, of those that are there.
async fn of(store: &dyn Store, event: &str) -> Vec<String> {
    let all = store.subscribers().await.unwrap();
    let asking = all.into_iter().filter(|(_, events)| events.contains(event));
    let mut found: Vec<String> = asking.map(|(name, _)| name).collect();
    found.sort();
    found
}

// What `subscriber` gets, held for `LEASE`.
async fn claim(store: &dyn Store, subscriber: &str, events: &[&str], max: usize) -> Vec<Claimed> {
    store
        .claim(subscriber, &names(events), LEASE, max)
        .await
        .unwrap()
}

fn ids(claimed: &[Claimed]) -> Vec<u64> {
    claimed
        .iter()
        .map(|one| one.payload.value()["id"].as_u64().unwrap())
        .collect()
}

#[test]
fn a_line_ends_only_where_it_should() {
    let item: JsonText = serde_json::from_str("{\"a\":\n[1,\r\n\"\\n\"]}").unwrap();
    let written = line(&Frame::Item(item));
    let text = std::str::from_utf8(&written).unwrap();
    assert_eq!(text, "{\"item\":{\"a\": [1,\r \"\\n\"]}}\n");
}

// What was removed without being confirmed since this was last asked.
fn removed(store: &dyn Store) -> BTreeMap<(Reason, String), u64> {
    let mut all = BTreeMap::new();
    for (reason, of) in store.removals().due(true) {
        for (subscriber, events) in of {
            all.insert((reason, subscriber), events);
        }
    }
    all
}

fn removal(reason: Reason, subscriber: &str, events: u64) -> ((Reason, String), u64) {
    ((reason, subscriber.to_owned()), events)
}

async fn keeps_what_it_was_given(store: &dyn Store) {
    let mut deep = json!({"list": [null, true, {}]});
    for _ in 0..60 {
        deep = json!([deep]);
    }
    let payload = json!({
        "text": "\"'\\ \n\t\u{0}\u{1F600}; DROP TABLE hworks_remote_events --",
        "large": u64::MAX,
        "small": i64::MIN,
        "ratio": 0.1,
        "deep": deep,
    });
    let subscriber = names(&["kept"]);
    store
        .push(&subscriber, "E", &payload.to_string(), 31, LIFE)
        .await
        .unwrap();
    let got = claim(store, "kept", &["E"], 1).await.remove(0);
    assert_eq!(got.payload, payload);
    assert_eq!(got.depth, 31);
}

async fn waits_longer_each_time(store: &dyn Store, time: &impl Passes) {
    push(store, &["delays"], "E", 1).await;
    for wait in [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300] {
        let got = claim(store, "delays", &["E"], 16).await;
        assert_eq!(ids(&got), [1], "before a wait of {wait} s");
        // It is held for the lease, and then waits.
        time.passes(LEASE + secs(wait) - Duration::from_millis(800))
            .await;
        let early = claim(store, "delays", &["E"], 16).await;
        assert!(early.is_empty(), "before the {wait} s were over");
        time.passes(Duration::from_millis(800)).await;
    }
}

async fn holds_for_one_owner(store: &dyn Store, time: &impl Passes) {
    push(store, &["owner", "other"], "E", 1).await;
    let first = claim(store, "owner", &["E"], 16).await.remove(0);
    assert!(token_ok(&first.claim));
    assert!(claim(store, "owner", &["E"], 16).await.is_empty());
    let forged = "0".repeat(32);
    let confirm = |subscriber, claim| store.confirm(subscriber, first.id, claim);
    let renew = |claim| store.renew("owner", first.id, claim, LEASE);
    assert!(!confirm("owner", forged.as_str()).await.unwrap());
    assert!(!renew(forged.as_str()).await.unwrap());
    assert!(!confirm("other", &first.claim).await.unwrap());
    // Held for as long as it is renewed.
    for _ in 0..2 {
        time.passes(secs(99)).await;
        assert!(renew(&first.claim).await.unwrap());
    }
    time.passes(LEASE + Duration::from_millis(500)).await;
    // The lease is over, and the claim is worth nothing.
    assert!(!renew(&first.claim).await.unwrap());
    assert!(!confirm("owner", &first.claim).await.unwrap());
    assert!(claim(store, "owner", &["E"], 16).await.is_empty());
    time.passes(secs(1)).await;
    let second = claim(store, "owner", &["E"], 16).await.remove(0);
    assert_eq!(second.id, first.id);
    assert_ne!(second.claim, first.claim);
    assert!(!confirm("owner", &first.claim).await.unwrap());
    assert!(confirm("owner", &second.claim).await.unwrap());
    assert!(!confirm("owner", &second.claim).await.unwrap());
    // The other subscriber has its own copy.
    assert_eq!(ids(&claim(store, "other", &["E"], 16).await), [1]);
}

async fn gives_the_oldest_first(store: &dyn Store) {
    for (id, event) in [(1, "E"), (2, "F"), (3, "E"), (4, "G")] {
        push(store, &["order"], event, id).await;
    }
    let got = claim(store, "order", &["E", "F"], 2).await;
    assert_eq!(ids(&got), [1, 2]);
    let got = claim(store, "order", &["E", "F"], 16).await;
    assert_eq!(ids(&got), [3]);
    assert_eq!(got[0].event, "E");
    assert_eq!(ids(&claim(store, "order", &["G"], 16).await), [4]);
}

// Those ready longest go out first: those never claimed since they were published, the others
// since their wait ended.
async fn gives_those_ready_longest_first(store: &dyn Store, time: &impl Passes) {
    push(store, &["ready"], "R", 1).await;
    time.passes(secs(1)).await;
    push(store, &["ready"], "R", 2).await;
    time.passes(secs(1)).await;
    push(store, &["ready"], "R", 3).await;
    assert_eq!(ids(&claim(store, "ready", &["R"], 1).await), [1]);
    // The first is ready again after the others, which have waited since they came.
    time.passes(LEASE + secs(2)).await;
    assert_eq!(ids(&claim(store, "ready", &["R"], 2).await), [2, 3]);
    push(store, &["ready"], "R", 4).await;
    // The first has been ready since before the fourth came.
    assert_eq!(ids(&claim(store, "ready", &["R"], 1).await), [1]);
    assert_eq!(ids(&claim(store, "ready", &["R"], 16).await), [4]);
}

async fn drops_what_expired(store: &dyn Store, time: &impl Passes) {
    push_for(store, &["expiry", "expiry2"], "E", 1, secs(1_000)).await;
    push_for(store, &["expiry"], "E", 2, secs(1_000)).await;
    push_for(store, &["expiry"], "E", 3, secs(5_000)).await;
    time.passes(secs(999)).await;
    store.sweep().await.unwrap();
    assert!(removed(store).is_empty());
    let held = claim(store, "expiry", &["E"], 1).await.remove(0);
    assert_eq!(held.payload.value()["id"], 1);
    time.passes(secs(2)).await;
    // What has expired goes out no more, swept or not.
    assert_eq!(ids(&claim(store, "expiry", &["E"], 16).await), [3]);
    store.sweep().await.unwrap();
    let expected = [
        removal(Reason::Expired, "expiry", 2),
        removal(Reason::Expired, "expiry2", 1),
    ];
    assert_eq!(removed(store), BTreeMap::from(expected));
    store.sweep().await.unwrap();
    assert!(removed(store).is_empty());
    let confirmed = store.confirm("expiry", held.id, &held.claim).await;
    assert!(!confirmed.unwrap());
}

// Events pushed and claimed from many sides at once: each is claimed exactly once.
async fn shares_out(store: Arc<dyn Store>) {
    const EVENTS: u32 = 120;
    let pushers = (0..6).map(|side| {
        let store = store.clone();
        tokio::spawn(async move {
            for number in 0..EVENTS / 6 {
                let id = side * EVENTS / 6 + number;
                push(&*store, &["shared"], "E", id).await;
            }
        })
    });
    let taken = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let takers = (0..6).map(|_| {
        let (store, taken) = (store.clone(), taken.clone());
        tokio::spawn(async move {
            use std::sync::atomic::Ordering::SeqCst;
            let mut mine = Vec::new();
            let started = std::time::Instant::now();
            while taken.load(SeqCst) < EVENTS && started.elapsed().as_secs() < 30 {
                for one in claim(&*store, "shared", &["E"], 16).await {
                    mine.push(one.payload.value()["id"].as_u64().unwrap());
                    let confirmed = store.confirm("shared", one.id, &one.claim).await;
                    assert!(confirmed.unwrap(), "a claim of one's own holds");
                    taken.fetch_add(1, SeqCst);
                }
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
            mine
        })
    });
    let takers: Vec<_> = takers.collect();
    for pusher in join_all(pushers).await {
        pusher.unwrap();
    }
    let mut all = Vec::new();
    for taker in join_all(takers).await {
        all.extend(taker.unwrap());
    }
    all.sort_unstable();
    assert_eq!(all, (0..u64::from(EVENTS)).collect::<Vec<_>>());
}

// More than one batch of expired events.
async fn drops_every_expired_event(store: &dyn Store, time: &impl Passes) {
    let subscribers: Vec<String> = (0..1100).map(|number| format!("many{number}")).collect();
    let payload = json!({"id": 1}).to_string();
    store
        .push(&subscribers, "Many", &payload, 0, secs(100))
        .await
        .unwrap();
    time.passes(secs(101)).await;
    store.sweep().await.unwrap();
    let many = removed(store);
    let many = many.iter().filter(|((reason, subscriber), _)| {
        *reason == Reason::Expired && subscriber.starts_with("many")
    });
    assert_eq!(many.map(|(_, events)| events).sum::<u64>(), 1100);
    store.sweep().await.unwrap();
    assert!(removed(store).is_empty());
}

// MySQL and MariaDB take names that differ only in case, or in a space at the end, for one
// unless their column compares bytes.
async fn keeps_names_apart(store: &dyn Store) {
    let subscribers = ["apart", "Apart", "apart "];
    let events = ["Part", "part", "Part "];
    for (id, event) in (0u32..).zip(events) {
        push(store, &subscribers, event, id).await;
    }
    for subscriber in subscribers {
        for (id, event) in (0u32..).zip(events) {
            let got = claim(store, subscriber, &[event], 16).await;
            assert_eq!(ids(&got), [u64::from(id)], "{subscriber:?} {event:?}");
            assert_eq!(got[0].event, event);
        }
    }

    // A claim is one owner's, byte for byte.
    push(store, &["holder"], "Part", 7).await;
    let got = claim(store, "holder", &["Part"], 16).await.remove(0);
    let others = [
        ("Holder", got.claim.clone()),
        ("holder ", got.claim.clone()),
        ("holder", got.claim.to_ascii_uppercase()),
        ("holder", format!("{} ", got.claim)),
    ];
    for (subscriber, claim) in others {
        let confirmed = store.confirm(subscriber, got.id, &claim).await;
        assert!(!confirmed.unwrap(), "{subscriber:?} {claim:?}");
    }
    let confirmed = store.confirm("holder", got.id, &got.claim).await;
    assert!(confirmed.unwrap());

    // And every subscriber is remembered on its own.
    for (name, event) in [("kept", "Kept"), ("Kept", "kept"), ("kept ", "Kept ")] {
        assert_eq!(
            remember(store, name, &[event], 64).await,
            Noted::Yes,
            "{name:?}"
        );
    }
    for (event, name) in [("Kept", "kept"), ("kept", "Kept"), ("Kept ", "kept ")] {
        assert_eq!(of(store, event).await, [name], "{event:?}");
    }
}

async fn queue_rules(store: Arc<dyn Store>, time: &impl Passes) {
    keeps_what_it_was_given(&*store).await;
    waits_longer_each_time(&*store, time).await;
    holds_for_one_owner(&*store, time).await;
    gives_the_oldest_first(&*store).await;
    gives_those_ready_longest_first(&*store, time).await;
    drops_what_expired(&*store, time).await;
    drops_every_expired_event(&*store, time).await;
    keeps_names_apart(&*store).await;
    shares_out(store).await;
}

async fn subscriber_rules(store: &dyn Store) {
    let added = async |name: &str, events: &[&str], cap| {
        remember(store, name, events, cap).await == Noted::Yes
    };
    assert!(added("b", &["E"], 2).await);
    assert!(added("a", &["F"], 2).await);
    assert_eq!(remember(store, "c", &["E"], 2).await, Noted::NoPlace);
    // One that is there needs no room, and keeps what it had.
    assert!(added("a", &["E"], 1).await);
    assert!(added("a", &["E"], 1).await);
    assert_eq!(of(store, "E").await, ["a", "b"]);
    assert_eq!(of(store, "F").await, ["a"]);
    assert!(of(store, "G").await.is_empty());

    // Many at once: no more than the cap, and nobody's events are lost.
    let new: Vec<String> = (0..20).map(|number| format!("s{number}")).collect();
    let many = join_all(new.iter().map(|name| added(name, &["H"], 12))).await;
    assert_eq!(many.iter().filter(|&&added| added).count(), 10);
    assert_eq!(of(store, "H").await.len(), 10);
    let events: Vec<String> = (0..20).map(|number| format!("I{number}")).collect();
    let each: Vec<[&str; 1]> = events.iter().map(|event| [event.as_str()]).collect();
    let many = join_all(each.iter().map(|one| added("a", one, 12))).await;
    assert!(many.iter().all(|&added| added));
    for event in &events {
        assert_eq!(of(store, event).await, ["a"], "{event}");
    }

    // The known ones take no place, however many they are.
    let ours = known(&["k1", "k2"]);
    for name in ["k1", "k2"] {
        let events = names(&["K"]);
        let noted = store.remember(name, &events, secs(10), &ours, 0).await;
        assert_eq!(noted.unwrap(), Noted::Yes, "{name}");
    }
    assert_eq!(of(store, "K").await, ["k1", "k2"]);
}

// What is asked for is remembered for as long as the subscriber is, and is bounded.
async fn remembers_every_name_ever_asked_for(store: &dyn Store, time: &impl Passes) {
    assert_eq!(remember(store, "asking", &["A"], 100).await, Noted::Yes);
    time.passes(secs(3600)).await;
    assert_eq!(remember(store, "asking", &["B"], 100).await, Noted::Yes);
    assert_eq!(of(store, "A").await, ["asking"]);
    assert_eq!(of(store, "B").await, ["asking"]);

    // With those two, as many as are remembered.
    let more: Vec<String> = (2..NAMES).map(|number| format!("N{number}")).collect();
    let more: Vec<&str> = more.iter().map(String::as_str).collect();
    assert_eq!(remember(store, "asking", &more, 100).await, Noted::Yes);
    let beyond = remember(store, "asking", &["A", "one-more"], 100).await;
    assert_eq!(beyond, Noted::TooMany);
    assert!(of(store, "one-more").await.is_empty());
    assert_eq!(remember(store, "asking", &["A"], 100).await, Noted::Yes);
    let too_many: Vec<String> = (0..=NAMES).map(|number| format!("M{number}")).collect();
    let too_many: Vec<&str> = too_many.iter().map(String::as_str).collect();
    let refused = remember(store, "greedy", &too_many, 100).await;
    assert_eq!(refused, Noted::TooMany);
    assert!(of(store, "M0").await.is_empty());
}

async fn forgets_who_is_gone(store: &dyn Store, time: &impl Passes) {
    let ours = known(&["stays-known"]);
    let events = names(&["G"]);
    let connects = async |name: &str| {
        let noted = store.remember(name, &events, secs(1), &ours, 1_000);
        assert_eq!(noted.await.unwrap(), Noted::Yes);
    };
    connects("gone").await;
    connects("stays-known").await;
    time.passes(secs(60)).await;
    connects("here").await;
    push(store, &["gone", "here", "stays-known"], "G", 1).await;
    time.passes(secs(50)).await;
    // Silent for 110 s, 50 s and, the known one, 110 s.
    store.forget(secs(120), &ours).await.unwrap();
    assert!(removed(store).is_empty());
    store.forget(secs(100), &ours).await.unwrap();
    let expected = [removal(Reason::Forgotten, "gone", 1)];
    assert_eq!(removed(store), BTreeMap::from(expected));
    store.forget(secs(100), &ours).await.unwrap();
    assert!(removed(store).is_empty());
    assert_eq!(of(store, "G").await, ["here", "stays-known"]);
    // What was queued for it went with it.
    assert!(claim(store, "gone", &["G"], 16).await.is_empty());
    for name in ["here", "stays-known"] {
        assert_eq!(ids(&claim(store, name, &["G"], 16).await), [1]);
    }
    // One that connects again is new.
    connects("gone").await;
    store.forget(secs(100), &ours).await.unwrap();
    assert_eq!(of(store, "G").await, ["gone", "here", "stays-known"]);
}

#[test]
fn another_module_can_ask_which_commands_are_sent_away() {
    #[crate::command]
    pub struct Away;
    #[crate::command(stream = u32)]
    pub struct Flowing;

    let asked = |app: crate::App| {
        let assembled = app.without_discovery().assemble();
        remote_commands(assembled.model()).collect::<Vec<_>>()
    };
    assert!(asked(crate::App::new()).is_empty());
    // A streaming command cannot be queued, so it is not among them.
    let remote = Remote::new("http://away.test", "k".repeat(32))
        .command::<Away>()
        .command::<Flowing>();
    let app = crate::App::new().remote(remote);
    assert_eq!(asked(app), [TypeId::of::<Away>()]);
}

#[crate::command(name = "Taken")]
pub struct Earlier;

#[crate::command(name = "Taken")]
pub struct Later;

#[crate::event(name = "Seen")]
pub struct Glimpsed;

#[crate::event(name = "Seen")]
pub struct Marked;

struct Nowhere;

impl CommandSender for Nowhere {
    fn send(&self, _: &'static str, _: JsonText) -> BoxFuture<'static, Result<JsonText>> {
        Box::pin(async { Err(ApiError::not_found()) })
    }

    fn stream(
        &self,
        _: &'static str,
        _: JsonText,
    ) -> BoxFuture<'static, Result<CommandStream<JsonText>>> {
        Box::pin(async { Err(ApiError::not_found()) })
    }
}

// Why the application does not start.
async fn refused(app: App) -> String {
    let options = StartOptions {
        background: false,
        testing: true,
    };
    let Err(error) = app.assemble().start(options).await else {
        panic!("the application started");
    };
    error.to_string()
}

// The startup checks come first, so this takes something else that claimed a name.
#[tokio::test]
async fn a_sender_or_a_tap_the_bus_refuses_stops_the_start() {
    let key = "k".repeat(32);
    let app =
        App::new()
            .without_discovery()
            .on_start(Phase::BeforeServices, |startup| async move {
                startup.get::<Bus>()?.set_sender::<Earlier>(Nowhere)?;
                startup
                    .get::<Bus>()?
                    .set_tap::<Glimpsed>(|_| Box::pin(async { Ok(()) }))?;
                Ok::<_, BoxError>(())
            });
    let remote = Remote::new("http://away.test", key.as_str()).command::<Later>();
    let why = refused(app.remote(remote)).await;
    assert!(why.contains("are both commands named `Taken`"), "{why}");

    let app =
        App::new()
            .without_discovery()
            .on_start(Phase::BeforeServices, |startup| async move {
                startup
                    .get::<Bus>()?
                    .set_tap::<Glimpsed>(|_| Box::pin(async { Ok(()) }))?;
                Ok::<_, BoxError>(())
            });
    let why = refused(app.remote_server(RemoteServer::new(key).event::<Marked>())).await;
    assert!(why.contains("are both events named `Seen`"), "{why}");
}

fn memory() -> Memory {
    Memory::new(64 * 1024 * 1024, BTreeSet::new())
}

#[tokio::test(start_paused = true)]
async fn memory_keeps_the_queue_rules() {
    queue_rules(Arc::new(memory()), &Paused).await;
}

#[tokio::test(start_paused = true)]
async fn memory_keeps_the_subscriber_rules() {
    subscriber_rules(&memory()).await;
    remembers_every_name_ever_asked_for(&memory(), &Paused).await;
    forgets_who_is_gone(&memory(), &Paused).await;
}

// A JSON object that holds `id` and is `bytes` long.
fn sized(id: u32, bytes: usize) -> String {
    let empty = format!("{{\"id\":{id},\"pad\":\"\"}}");
    let pad = "x".repeat(bytes - empty.len());
    format!("{{\"id\":{id},\"pad\":\"{pad}\"}}")
}

async fn push_sized(
    store: &Memory,
    subscribers: &[&str],
    id: u32,
    bytes: usize,
) -> std::result::Result<(), String> {
    let (subscribers, payload) = (names(subscribers), sized(id, bytes));
    let pushed = store.push(&subscribers, "M", &payload, 0, LIFE);
    pushed.await.map_err(|error| error.to_string())
}

#[tokio::test(start_paused = true)]
async fn memory_holds_so_many_bytes_and_no_more() {
    // A payload is kept once, however many get it, and each copy takes 200 bytes.
    let store = Memory::new(1_000, known(&["a", "b", "c"]));
    push_sized(&store, &["a", "b", "c"], 1, 400).await.unwrap();
    let error = push_sized(&store, &["a"], 2, 400).await.unwrap_err();
    assert!(
        error.contains("RemoteServer::memory_queue_limit"),
        "{error}"
    );
    // The payload stays with its last copy.
    for name in ["a", "b"] {
        let got = claim(&store, name, &["M"], 1).await.remove(0);
        assert!(store.confirm(name, got.id, &got.claim).await.unwrap());
        push_sized(&store, &["a"], 2, 400).await.unwrap_err();
    }
    let got = claim(&store, "c", &["M"], 1).await.remove(0);
    assert!(store.confirm("c", got.id, &got.claim).await.unwrap());
    // And what has expired makes room.
    let expiring = sized(3, 400);
    let only = names(&["a"]);
    let pushed = store.push(&only, "M", &expiring, 0, secs(100));
    pushed.await.unwrap();
    push_sized(&store, &["b"], 4, 400).await.unwrap_err();
    Paused.passes(secs(101)).await;
    push_sized(&store, &["b"], 4, 400).await.unwrap();
    let expected = [removal(Reason::Expired, "a", 1)];
    assert_eq!(removed(&store), BTreeMap::from(expected));
}

#[tokio::test(start_paused = true)]
async fn memory_gives_those_that_are_not_known_half_at_most() {
    let store = Memory::new(4_000, known(&["k"]));
    let held = async |name: &str| ids(&claim(&store, name, &["M"], 16).await);
    for id in 1..=3 {
        push_sized(&store, &["u1"], id, 400).await.unwrap();
    }
    assert!(removed(&store).is_empty());
    // Past half, the oldest of the one that holds the most go.
    push_sized(&store, &["u2"], 4, 400).await.unwrap();
    let expected = [removal(Reason::NoRoom, "u1", 1)];
    assert_eq!(removed(&store), BTreeMap::from(expected));
    // Those of the known one take room from the others, whatever those hold, and are stored.
    push_sized(&store, &["k"], 5, 1_900).await.unwrap();
    assert!(removed(&store).is_empty());
    push_sized(&store, &["k"], 6, 1_700).await.unwrap();
    let expected = [
        removal(Reason::NoRoom, "u1", 2),
        removal(Reason::NoRoom, "u2", 1),
    ];
    assert_eq!(removed(&store), BTreeMap::from(expected));
    assert_eq!(held("k").await, [5, 6]);
    assert!(held("u1").await.is_empty());
    assert!(held("u2").await.is_empty());
    // What cannot be stored for a known one is refused.
    push_sized(&store, &["k", "u1"], 7, 100).await.unwrap_err();
    // More than half for the others alone is taken and not kept: the publisher never fails.
    let store = Memory::new(4_000, known(&["k"]));
    push_sized(&store, &["u1"], 8, 2_500).await.unwrap();
    assert!(ids(&claim(&store, "u1", &["M"], 16).await).is_empty());
    let expected = [removal(Reason::NoRoom, "u1", 1)];
    assert_eq!(removed(&store), BTreeMap::from(expected));
    // A payload that a known one holds too takes nothing of their half but their copies.
    push_sized(&store, &["k", "u1", "u2"], 9, 2_500)
        .await
        .unwrap();
    assert!(removed(&store).is_empty());
}

#[test]
fn the_wait_doubles_from_a_second_up_to_five_minutes() {
    assert_eq!(next_delay(0), 1_000);
    assert_eq!(next_delay(1_000), 2_000);
    assert_eq!(next_delay(200_000), 300_000);
    assert_eq!(next_delay(i64::MAX), 300_000);
}

// What is logged on this thread while the guard lives. A current-thread runtime runs all that a
// test spawns on it.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<String>>>);

impl Lines {
    fn count(&self, part: &str) -> usize {
        let lines = self.0.lock().unwrap();
        lines.iter().filter(|line| line.contains(part)).count()
    }
}

impl tracing::Subscriber for Lines {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Line(String);
        impl tracing::field::Visit for Line {
            fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!("{value:?}"));
            }
        }
        let mut line = Line(String::new());
        event.record(&mut line);
        self.0.lock().unwrap().push(line.0);
    }

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

// Handlers that run until they are let go.
static PLACES: Semaphore = Semaphore::const_new(0);
static TAKEN: AtomicUsize = AtomicUsize::new(0);

#[crate::event(name = "places.asked")]
pub struct Asked;

#[crate::event_handler]
pub struct Hangs;

impl crate::bus::EventHandler for Hangs {
    type Event = Asked;

    async fn handle(&self, _: &Asked) -> Result<()> {
        TAKEN.fetch_add(1, Ordering::SeqCst);
        // Given back at once, so the next one gets it too.
        let _place = PLACES.acquire().await;
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn a_subscriber_whose_places_are_all_taken_for_a_minute_says_so() {
    let lines = Lines::default();
    // With a second one registered, tracing asks them all what to keep of a line, and not only
    // the thread that reaches the line first, which may be another test's.
    let _second = tracing::Dispatch::new(lines.clone());
    let _guard = tracing::subscriber::set_default(lines.clone());
    let key = "k".repeat(32);
    let events = RemoteServer::new(key.as_str()).event::<Asked>();
    let publisher = App::new()
        .without_discovery()
        .remote_server(events.known_subscribers(["full"]));
    let publisher = TestApp::new(publisher).await;
    let remote = Remote::new("http://publisher.test", key.as_str()).subscribe::<Asked>("full");
    let app = App::new()
        .without_discovery()
        .event_handler::<Hangs>()
        .remote(remote);
    let app = TestApp::new(app).await;
    app.link(&publisher).await;
    for _ in 0..17 {
        publisher.bus().publish(Asked).await.unwrap();
    }
    let links = app.services().get::<Arc<Links>>().unwrap();
    let group = Group::all(&links.0[0].remote, &links.0[0].target).remove(0);
    let tasks = Tasks::default();
    let receiving = tokio::spawn(receive(group, app.bus(), tasks.clone()));
    let said = "all 16 places of the subscriber `full` have been taken for 60s";
    tokio::time::sleep(Duration::from_secs(55)).await;
    assert_eq!(TAKEN.load(Ordering::SeqCst), 16);
    assert_eq!(lines.count(said), 0);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(lines.count(said), 1);
    // The next one follows once there is a place again.
    PLACES.add_permits(1);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(TAKEN.load(Ordering::SeqCst), 17);
    tasks.stop();
    receiving.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_subscriber_whose_places_are_all_taken_keeps_saying_what_it_asks_for() {
    let key = "k".repeat(32);
    let events = RemoteServer::new(key.as_str()).event::<Waited>();
    let publisher = App::new().without_discovery().remote_server(events);
    let publisher = TestApp::new(publisher).await;
    let remote = Remote::new("http://publisher.test", key.as_str()).subscribe::<Waited>("waits");
    let app = App::new()
        .without_discovery()
        .event_handler::<Holds>()
        .remote(remote);
    let app = TestApp::new(app).await;
    app.link(&publisher).await;
    for _ in 0..17 {
        publisher.bus().publish(Waited).await.unwrap();
    }
    let links = app.services().get::<Arc<Links>>().unwrap();
    let group = Group::all(&links.0[0].remote, &links.0[0].target).remove(0);
    let tasks = Tasks::default();
    let receiving = tokio::spawn(receive(group, app.bus(), tasks.clone()));
    tokio::time::sleep(secs(60)).await;
    // It was not forgotten, as one that stopped asking would be.
    let server = publisher.services().get::<Arc<Server>>().unwrap();
    let store = server.store();
    store.forget(secs(30), &BTreeSet::new()).await.unwrap();
    assert_eq!(of(&**store, "places.waited").await, ["waits"]);
    KEPT.add_permits(17);
    tasks.stop();
    receiving.await.unwrap();
}

static KEPT: Semaphore = Semaphore::const_new(0);

#[tokio::test(start_paused = true)]
async fn an_event_expires_after_four_hours_when_no_time_is_set() {
    let key = "k".repeat(32);
    let events = RemoteServer::new(key.as_str())
        .event::<Waited>()
        .known_subscribers(["keeper"]);
    let publisher = App::new().without_discovery().remote_server(events);
    let publisher = TestApp::new(publisher).await;
    publisher.bus().publish(Waited).await.unwrap();
    publisher.bus().publish(Waited).await.unwrap();
    let server = publisher.services().get::<Arc<Server>>().unwrap();
    let store = &**server.store();
    Paused.passes(secs(4 * 60 * 60 - 1)).await;
    let one = claim(store, "keeper", &["places.waited"], 1).await;
    assert_eq!(one.len(), 1);
    // The other, which nobody took, is gone a moment later.
    Paused.passes(secs(2)).await;
    assert!(
        claim(store, "keeper", &["places.waited"], 1)
            .await
            .is_empty()
    );
}

#[crate::event(name = "places.waited")]
pub struct Waited;

#[crate::event_handler]
pub struct Holds;

impl crate::bus::EventHandler for Holds {
    type Event = Waited;

    async fn handle(&self, _: &Waited) -> Result<()> {
        // Given back at once, so the next one gets it too.
        let _place = KEPT.acquire().await;
        Ok(())
    }
}

// The database store's tests load the same file.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
#[allow(clippy::duplicate_mod)]
#[path = "../../tests/databases/mod.rs"]
mod databases;

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod on_databases {
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use sea_orm::{
        ConnectionTrait, DbBackend, DbErr, EntityTrait, PaginatorTrait, QueryTrait, Statement,
        TransactionTrait,
    };
    use serde_json::json;

    use super::super::database::{Database, deadlocked, events, free, payloads, retried};
    use super::databases::{self, on_every_database};
    use super::{
        LIFE, Noted, Passes, Reason, Store, claim, forgets_who_is_gone, ids, known, names,
        push_for, queue_rules, remember, remembers_every_name_ever_asked_for, removed, secs,
        subscriber_rules,
    };
    use crate::{App, Db, RemoteServer, TestApp};

    #[crate::event]
    pub struct Stored {}

    // The tables as an application makes them.
    async fn database(url: &str) -> (TestApp, Db) {
        let server = RemoteServer::new("k".repeat(32)).event::<Stored>();
        let app = App::new()
            .without_discovery()
            .database(url)
            .remote_server(server);
        let app = TestApp::new(app).await;
        let db = app.services().get::<Db>().unwrap();
        (app, db)
    }

    // Every time that is stored, set back.
    struct SetBack(Db);

    impl Passes for SetBack {
        async fn passes(&self, by: Duration) {
            let by = by.as_millis();
            let statements = [
                format!(
                    "UPDATE hworks_remote_events SET due = due - {by}, \
                     expires_at = expires_at - {by}, held_until = held_until - {by}"
                ),
                format!("UPDATE hworks_remote_payloads SET expires_at = expires_at - {by}"),
                format!("UPDATE hworks_remote_subscribers SET seen_at = seen_at - {by}"),
            ];
            for statement in statements {
                self.0.execute_unprepared(&statement).await.unwrap();
            }
        }
    }

    async fn queues(url: String) {
        let (_app, db) = database(&url).await;
        let time = SetBack(db.clone());
        let store = Arc::new(Database::new(db, LIFE));
        // What cannot be read back holds nothing else back.
        let mut deeper_than_is_read = json!(1);
        for _ in 0..200 {
            deeper_than_is_read = json!([deeper_than_is_read]);
        }
        let subscriber = names(&["deep"]);
        for payload in [deeper_than_is_read, json!(2)] {
            store
                .push(&subscriber, "E", &payload.to_string(), 0, LIFE)
                .await
                .unwrap();
        }
        let got = store.claim("deep", &names(&["E"]), secs(100), 1).await;
        let got: Vec<_> = got.unwrap().into_iter().map(|one| one.payload).collect();
        assert_eq!(got, [json!(2)]);
        queue_rules(store, &time).await;
    }
    on_every_database!(queues);

    async fn subscribers(url: String) {
        let (_app, db) = database(&url).await;
        let time = SetBack(db.clone());
        let store = Database::new(db, LIFE);
        subscriber_rules(&store).await;
        remembers_every_name_ever_asked_for(&store, &time).await;
    }
    on_every_database!(subscribers);

    async fn forgetting(url: String) {
        let (_app, db) = database(&url).await;
        let time = SetBack(db.clone());
        let store = Database::new(db, LIFE);
        forgets_who_is_gone(&store, &time).await;

        // What is queued while it is being forgotten is for one that is back, and stays.
        assert_eq!(remember(&store, "back", &["G"], 1_000).await, Noted::Yes);
        time.passes(secs(200)).await;
        let newest = store.newest().await.unwrap();
        push_for(&store, &["back"], "G", 1, LIFE).await;
        let ours = known(&["stays-known"]);
        store.forget_up_to(newest, secs(100), &ours).await.unwrap();
        let forgotten = removed(&store);
        let back = (Reason::Forgotten, "back".to_owned());
        assert_eq!(forgotten.get(&back), Some(&0), "{forgotten:?}");
        assert_eq!(ids(&claim(&store, "back", &["G"], 16).await), [1]);
    }
    on_every_database!(forgetting);

    // A payload is kept once, for however many it is queued, and goes with the last of them.
    async fn keeps_a_payload_once(url: String) {
        let (_app, db) = database(&url).await;
        let time = SetBack(db.clone());
        let store = Database::new(db.clone(), LIFE);
        let many: Vec<String> = (0..64).map(|number| format!("s{number}")).collect();
        let payload = format!("\"{}\"", "x".repeat(1000));
        store.push(&many, "E", &payload, 0, LIFE).await.unwrap();
        let count = async || {
            let payloads = payloads::Entity::find().count(&db).await.unwrap();
            let events = events::Entity::find().count(&db).await.unwrap();
            (payloads, events)
        };
        assert_eq!(count().await, (1, 64));
        let confirm = async |name: &str| {
            let got = claim(&store, name, &["E"], 1).await.remove(0);
            assert_eq!(got.payload, json!("x".repeat(1000)));
            assert!(store.confirm(name, got.id, &got.claim).await.unwrap());
        };
        for name in &many[1..] {
            confirm(name).await;
        }
        assert_eq!(count().await, (1, 1));
        confirm(&many[0]).await;
        assert_eq!(count().await, (0, 0));
        // The sweep takes what expires with its payload, and a forgotten queue goes so too.
        store
            .push(&many, "E", &payload, 0, secs(100))
            .await
            .unwrap();
        time.passes(secs(101)).await;
        store.sweep().await.unwrap();
        assert_eq!(count().await, (0, 0));
        assert_eq!(remember(&store, "gone", &["E"], 1_000).await, Noted::Yes);
        push_for(&store, &["gone"], "E", 1, LIFE).await;
        time.passes(secs(200)).await;
        store.forget(secs(100), &BTreeSet::new()).await.unwrap();
        assert_eq!(count().await, (0, 0));
    }
    on_every_database!(keeps_a_payload_once);

    // A queue that cannot be written does not keep the publisher waiting.
    async fn gives_up(url: String) {
        let (app, db) = database(&url).await;
        let noted = remember(&Database::new(db, LIFE), "a", &["Stored"], 64).await;
        assert_eq!(noted, Noted::Yes);
        let other = sea_orm::Database::connect(url.as_str()).await.unwrap();
        let held = other.begin().await.unwrap();
        let hold = match other.get_database_backend() {
            DbBackend::Postgres => "LOCK TABLE hworks_remote_events IN EXCLUSIVE MODE",
            DbBackend::Sqlite => "DELETE FROM hworks_remote_events",
            _ => "SELECT id FROM hworks_remote_events FOR UPDATE",
        };
        held.execute_unprepared(hold).await.unwrap();
        let started = Instant::now();
        let error = app.bus().publish(Stored {}).await.unwrap_err();
        let cause = error.cause().map(ToString::to_string).unwrap_or_default();
        assert!(cause.contains("was not queued within 5s"), "{cause}");
        assert!(started.elapsed() < Duration::from_secs(20));
        held.rollback().await.unwrap();
        app.bus().publish(Stored {}).await.unwrap();
    }
    on_every_database!(gives_up);

    // A statement takes a number of values and of bytes that the server limits.
    async fn takes_any_number_of_subscribers(url: String) {
        let (_app, db) = database(&url).await;
        let store = Database::new(db, LIFE);
        let many: Vec<String> = (0..8_000).map(|number| format!("s{number}")).collect();
        store.push(&many, "E", "{}", 0, LIFE).await.unwrap();
        let large = format!("\"{}\"", "x".repeat(1024 * 1024 - 2));
        store
            .push(&many[..100], "E", &large, 0, LIFE)
            .await
            .unwrap();
        for (subscriber, copies) in [(&many[0], 2), (&many[99], 2), (&many[7_999], 1)] {
            let got = claim(&store, subscriber, &["E"], 16).await;
            assert_eq!(got.len(), copies, "{subscriber}");
        }
    }
    on_every_database!(takes_any_number_of_subscribers);

    async fn queues_for_all_or_none(url: String) {
        let (_app, db) = database(&url).await;
        let once = "CREATE UNIQUE INDEX one_each ON hworks_remote_events (subscriber)";
        db.execute_unprepared(once).await.unwrap();
        let mut many: Vec<String> = (0..300).map(|number| format!("s{number}")).collect();
        // The last of several statements cannot be written.
        many.push("s0".to_owned());
        let store = Database::new(db.clone(), LIFE);
        store.push(&many, "E", "{}", 0, LIFE).await.unwrap_err();
        assert_eq!(events::Entity::find().count(&db).await.unwrap(), 0);
        assert_eq!(payloads::Entity::find().count(&db).await.unwrap(), 0);
    }
    on_every_database!(queues_for_all_or_none);

    // How the database says it is going to read what a claim looks at.
    async fn plan(db: &Db, tried: bool) -> String {
        let backend = db.get_database_backend();
        let query = free(backend, "big", "E", tried, 16).build(backend);
        let explain = match backend {
            DbBackend::Sqlite => "EXPLAIN QUERY PLAN",
            DbBackend::Postgres => "EXPLAIN",
            _ => "EXPLAIN FORMAT=JSON",
        };
        let sql = format!("{explain} {}", query.sql);
        let values = query.values.unwrap();
        let explain = Statement::from_sql_and_values(backend, sql, values);
        let rows = db.query_all_raw(explain).await.unwrap();
        let line = |row: &sea_orm::QueryResult| {
            let column = match backend {
                DbBackend::Sqlite => row.try_get::<String>("", "detail"),
                _ => row.try_get_by_index::<String>(0),
            };
            column.unwrap()
        };
        rows.iter().map(line).collect::<Vec<_>>().join("\n")
    }

    // A claim costs the same with a large table as with a small one, and however much of it
    // has expired: it reads along the index in the order it wants, from the first that has
    // not, and stops.
    async fn reads_a_claim_along_the_index(url: String) {
        let (_app, db) = database(&url).await;
        let store = Database::new(db.clone(), LIFE);
        let many = vec!["big".to_owned(); 500];
        // Expired and not yet removed, of a name not asked for, and of another subscriber.
        let short = Duration::from_millis(1);
        store.push(&many, "E", "{}", 0, short).await.unwrap();
        store.push(&many, "F", "{}", 0, LIFE).await.unwrap();
        let other = vec!["other".to_owned(); 500];
        store.push(&other, "E", "{}", 0, LIFE).await.unwrap();
        let columns = "subscriber, event, tried, due, payload_id, depth, expires_at, \
                       held_until, retry_delay, claim";
        let double = format!(
            "INSERT INTO hworks_remote_events ({columns}) SELECT {columns} \
             FROM hworks_remote_events"
        );
        for _ in 0..7 {
            db.execute_unprepared(&double).await.unwrap();
        }
        let ready = vec!["big".to_owned(); 10];
        store.push(&ready, "E", "{}", 0, LIFE).await.unwrap();
        assert_eq!(events::Entity::find().count(&db).await.unwrap(), 192_010);
        let analyze = match db.get_database_backend() {
            DbBackend::Sqlite => "ANALYZE",
            DbBackend::Postgres => "ANALYZE hworks_remote_events",
            _ => "ANALYZE TABLE hworks_remote_events",
        };
        db.execute_unprepared(analyze).await.unwrap();

        for tried in [false, true] {
            let plan = plan(&db, tried).await;
            assert!(plan.contains("idx-hworks_remote_events-queue"), "{plan}");
            let sorts = [
                "TEMP B-TREE",
                "Sort",
                "filesort\": {",
                "using_filesort\": true",
            ];
            assert!(!sorts.iter().any(|sort| plan.contains(sort)), "{plan}");
            // What bounds the walk along the index is part of the search, not a filter after
            // it.
            match db.get_database_backend() {
                DbBackend::Sqlite => {
                    let search = match tried {
                        true => "due<?",
                        false => "due>?",
                    };
                    assert!(plan.contains(search), "{plan}");
                }
                DbBackend::Postgres => {
                    let search = plan.lines().find(|line| line.contains("Index Cond"));
                    assert!(search.is_some_and(|line| line.contains("due")), "{plan}");
                }
                _ => {
                    let used = plan.split("\"used_key_parts\"").nth(1);
                    let used = used.and_then(|rest| rest.split(']').next());
                    assert!(
                        used.is_some_and(|parts| parts.contains("\"due\"")),
                        "{plan}"
                    );
                }
            }
        }
        assert_eq!(claim(&store, "big", &["E"], 16).await.len(), 10);
    }
    on_every_database!(reads_a_claim_along_the_index);

    // Expired events that were claimed before are out of the way of the next claims.
    async fn takes_expired_ones_out_of_the_way(url: String) {
        let (_app, db) = database(&url).await;
        let time = SetBack(db.clone());
        let store = Database::new(db, LIFE);
        for id in 0..20 {
            push_for(&store, &["slow"], "E", id, secs(1_000)).await;
        }
        push_for(&store, &["slow"], "E", 20, LIFE).await;
        assert_eq!(claim(&store, "slow", &["E"], 21).await.len(), 21);
        time.passes(secs(1_001)).await;
        assert_eq!(ids(&claim(&store, "slow", &["E"], 16).await), [20]);
        let gone = removed(&store);
        let gone: u64 = gone.values().sum();
        assert!(gone >= 16, "{gone}");
        store.sweep().await.unwrap();
        let rest: u64 = removed(&store).values().sum();
        assert_eq!(gone + rest, 20);
    }
    on_every_database!(takes_expired_ones_out_of_the_way);

    const TAKE: &str = "UPDATE hworks_remote_events SET claim = 'x' WHERE id = ";

    // Two writes that wait for each other, or that the database cannot both take, on two
    // connections of their own.
    async fn a_deadlock(url: &str) -> DbErr {
        let one = sea_orm::Database::connect(url).await.unwrap();
        let other = sea_orm::Database::connect(url).await.unwrap();
        let first = one.begin().await.unwrap();
        let second = other.begin().await.unwrap();
        if one.get_database_backend() == DbBackend::Sqlite {
            // SQLite lets one write at a time, and says so instead of waiting for ever.
            second
                .execute_unprepared("PRAGMA busy_timeout = 100")
                .await
                .unwrap();
            first.execute_unprepared(&format!("{TAKE}1")).await.unwrap();
            let refused = second.execute_unprepared(&format!("{TAKE}2")).await;
            return refused.unwrap_err();
        }
        first.execute_unprepared(&format!("{TAKE}1")).await.unwrap();
        second
            .execute_unprepared(&format!("{TAKE}2"))
            .await
            .unwrap();
        let (two, one) = (format!("{TAKE}2"), format!("{TAKE}1"));
        let (of_first, of_second) = tokio::join!(first.execute_unprepared(&two), async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            second.execute_unprepared(&one).await
        });
        match (of_first, of_second) {
            (Err(error), Ok(_)) | (Ok(_), Err(error)) => error,
            both => panic!("one of the two was to fail: {both:?}"),
        }
    }

    // What the database store runs again, and how often.
    async fn deadlocks(url: String) {
        let (_app, db) = database(&url).await;
        let store = Database::new(db.clone(), LIFE);
        let both = names(&["a", "b"]);
        store.push(&both, "Stored", "{}", 0, LIFE).await.unwrap();
        let error = a_deadlock(&url).await;
        assert!(deadlocked(&error), "{error:?}");

        let calls = AtomicU32::new(0);
        let run = |failures: u32, error: &DbErr| {
            calls.store(0, Ordering::SeqCst);
            let (calls, error) = (&calls, error.clone());
            retried(move || {
                let number = calls.fetch_add(1, Ordering::SeqCst);
                let error = error.clone();
                async move {
                    match number < failures {
                        true => Err(error),
                        false => Ok(number),
                    }
                }
            })
        };
        assert_eq!(run(3, &error).await.unwrap(), 3);
        assert!(run(u32::MAX, &error).await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 8);
        // Anything else is not run again.
        let other = db.execute_unprepared("SELECT nothing FROM nowhere").await;
        let other = other.unwrap_err();
        assert!(!deadlocked(&other));
        assert!(run(u32::MAX, &other).await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
    on_every_database!(deadlocks);
}
