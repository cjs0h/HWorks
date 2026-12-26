// The store contract on every database, and what only a database store has to get right.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use futures_util::future::join_all;
use sea_orm::sea_query::{Alias, Expr, ExprTrait, Query};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DbBackend, EntityTrait, PaginatorTrait, Set,
};

use super::super::store::{CLAIMED_FOR, Cap};
use super::super::tests::{
    Receipt, Runs, Timed, caps_the_bytes_held, charges_a_taken_over_key_to_who_took_it, claim,
    claim_of, find, holds, holds_a_claim_left_behind_for_five_minutes,
    holds_a_renewed_claim_from_the_renewal, id, keeps_an_outcome_from_when_it_is_stored,
    keeps_the_outcome_of_a_claim_that_was_removed, leaves_room_for_other_callers,
    lets_only_the_owner_change_a_claim, outcome, send, ticket,
};
use super::super::{Claim, Store, Ticket};
use super::{ActiveModel, Column, DatabaseStore, Entity, retried};
use crate::app::App;
use crate::database::Db;
use crate::database::clock::now_millis;
use crate::testing::TestApp;

// The database tests of the core load it too.
#[allow(clippy::duplicate_mod)]
#[path = "../../../tests/databases/mod.rs"]
mod databases;
use databases::on_every_database;

// The other stores that keep time by the database load it for their tests too.
#[cfg(target_os = "linux")]
#[allow(clippy::duplicate_mod)]
#[path = "../../../tests/preload/mod.rs"]
mod preload;

const HOUR: Duration = Duration::from_secs(3600);
const SECOND: Duration = Duration::from_secs(1);
const ROOMY: Cap = Cap {
    records: 10_000,
    bytes: 8 * 1024 * 1024,
};

// As though `duration` had passed by the database's clock: every record is moved back by it.
impl Timed for DatabaseStore {
    async fn advance(&self, duration: Duration) {
        let by = duration.as_millis() as i64;
        let back = || {
            Entity::update_many()
                .col_expr(Column::ExpiresAt, Expr::col(Column::ExpiresAt).sub(by))
                .exec(&self.db)
        };
        retried(back).await.unwrap();
    }
}

// The table as the application would make it, and several connections, for SQLite too.
async fn database(url: &str) -> Db {
    let mut options = ConnectOptions::new(url);
    options.max_connections(8);
    database_of(options).await
}

async fn database_of(options: ConnectOptions) -> Db {
    let app = App::new()
        .without_discovery()
        .database(options)
        .own_table_with_mysql::<super::table::Entity, super::mysql::Entity>(|_| true);
    TestApp::new(app).await.services().get().unwrap()
}

// An empty store with room for `cap`.
async fn empty(db: &Db, cap: Cap) -> DatabaseStore {
    Entity::delete_many().exec(db).await.unwrap();
    DatabaseStore {
        cap,
        ..DatabaseStore::new(db.clone())
    }
}

// Through an application, so that the row is the one the framework writes.
async fn holds_nothing_readable(url: &str) {
    let app = App::new()
        .without_discovery()
        .database(url)
        .endpoint::<Receipt>()
        .service(Runs::default());
    let app = TestApp::new(app).await;
    let key = "a-key-the-table-never-sees";
    let first = send(&app, "/receipt", key).await;
    let again = send(&app, "/receipt", key).await;
    assert_eq!(again.header("idempotent-replayed"), Some("true"));
    assert_eq!(again.status(), first.status());
    for name in ["content-type", "location"] {
        assert_eq!(again.header(name), first.header(name), "{name}");
    }
    assert_eq!(again.bytes(), first.bytes());

    let db: Db = app.services().get().unwrap();
    let row = Entity::find().one(&db).await.unwrap().unwrap();
    let outcome = row.outcome.expect("the outcome is stored");
    let columns = [
        row.key_hash,
        row.caller_hash,
        row.request_hash,
        row.owner,
        outcome,
    ];
    for plain in [
        "xxxxxxxx",
        "/receipts/",
        "location",
        "application/json",
        key,
    ] {
        assert!(!columns.iter().any(|held| holds(held, plain)), "{plain}");
    }
}

async fn database_store(url: String) {
    holds_nothing_readable(&url).await;
    let db = database(&url).await;
    assert_eq!(DatabaseStore::new(db.clone()).cap.records, 10_000);
    holds_a_claim_left_behind_for_five_minutes(&empty(&db, ROOMY).await).await;
    keeps_an_outcome_from_when_it_is_stored(&empty(&db, ROOMY).await).await;
    holds_a_renewed_claim_from_the_renewal(&empty(&db, ROOMY).await).await;
    lets_only_the_owner_change_a_claim(&empty(&db, ROOMY).await).await;
    keeps_the_outcome_of_a_claim_that_was_removed(&empty(&db, ROOMY).await).await;
    let small = Cap {
        records: 10,
        bytes: 100,
    };
    caps_the_bytes_held(&empty(&db, small).await).await;
    let two = Cap {
        records: 2,
        bytes: 100,
    };
    leaves_room_for_other_callers(&empty(&db, two).await).await;
    charges_a_taken_over_key_to_who_took_it(&empty(&db, two).await).await;

    tells_records_apart_by_every_byte(&empty(&db, ROOMY).await).await;
    reads_a_response_back_as_it_was(&empty(&db, ROOMY).await).await;
    gives_a_key_to_one_of_many(&empty(&db, ROOMY).await).await;
    survives_statements_that_cross(&empty(&db, ROOMY).await).await;
    removes_expired_records_in_batches(&empty(&db, ROOMY).await, &db).await;
}
on_every_database!(database_store);

// The servers break a deadlock by failing one of the statements. A trigger that fails every
// other statement stands for that. SQLite has no such failure.
async fn runs_a_statement_again_after_a_deadlock(url: String) {
    if url.starts_with("sqlite") {
        return;
    }
    // One connection, which is where MySQL counts.
    let mut options = ConnectOptions::new(url.as_str());
    options.max_connections(1);
    let db = database_of(options).await;
    for statement in failing_every_other_statement(&url) {
        db.execute_unprepared(&statement).await.unwrap();
    }
    let store = DatabaseStore::new(db.clone());
    let first = ticket(1, 1, 1);
    let second = Ticket {
        owner: [2; 16],
        ..first
    };
    assert!(matches!(store.claim(first).await.unwrap(), Claim::Started));
    assert!(store.renew(first).await.unwrap());
    assert!(store.finish(first, outcome(1)).await.unwrap());
    store.advance(2 * HOUR).await;
    assert!(matches!(store.claim(second).await.unwrap(), Claim::Started));
    assert!(store.release(second).await.unwrap());
    assert!(matches!(store.claim(second).await.unwrap(), Claim::Started));
    store.advance(2 * HOUR).await;
    store.sweep().await.unwrap();
    assert_eq!(Entity::find().count(&db).await.unwrap(), 0);
}
on_every_database!(runs_a_statement_again_after_a_deadlock);

fn failing_every_other_statement(url: &str) -> Vec<String> {
    let events = ["INSERT", "UPDATE", "DELETE"];
    if url.starts_with("postgres") {
        let count = "CREATE SEQUENCE strikes";
        let strike = "CREATE FUNCTION strike() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                      IF nextval('strikes') % 2 = 1 THEN RAISE SQLSTATE '40P01'; END IF; \
                      IF TG_OP = 'DELETE' THEN RETURN OLD; END IF; RETURN NEW; END $$";
        let trigger = format!(
            "CREATE TRIGGER strike BEFORE {} ON hworks_idempotency FOR EACH ROW \
             EXECUTE FUNCTION strike()",
            events.join(" OR ")
        );
        return vec![count.into(), strike.into(), trigger];
    }
    let triggers = events.map(|event| {
        format!(
            "CREATE TRIGGER strike_{event} BEFORE {event} ON hworks_idempotency FOR EACH ROW \
             BEGIN SET @strikes = @strikes + 1; \
             IF @strikes % 2 = 1 THEN SIGNAL SQLSTATE '40001'; END IF; END"
        )
    });
    std::iter::once("SET @strikes = 0".into())
        .chain(triggers)
        .collect()
}

async fn tells_records_apart_by_every_byte(store: &DatabaseStore) {
    // A text column would take some of these for one another.
    let mut keys = vec![[b'a'; 32], [b'A'; 32], [b' '; 32], [0; 32]];
    for last in [b' ', 0] {
        let mut key = [b'a'; 32];
        key[31] = last;
        keys.push(key);
    }
    for key in &keys {
        let ticket = Ticket {
            id: *key,
            caller: *key,
            request: *key,
            ..ticket(0, 0, 0)
        };
        assert!(matches!(store.claim(ticket).await.unwrap(), Claim::Started));
    }
    for key in &keys {
        assert_eq!(store.find(*key).await.unwrap().unwrap().request, *key);
        assert_eq!(store.held(*key).await.unwrap().0, 1);
    }
}

async fn reads_a_response_back_as_it_was(store: &DatabaseStore) {
    // Far past what a `blob` of MySQL holds, and every byte there is.
    let sealed: Vec<u8> = (0..1_048_000u32).map(|i| (i % 256) as u8).collect();
    let sealed = Bytes::from(sealed);
    let ticket = ticket(1, 1, 1);
    store.claim(ticket).await.unwrap();
    assert!(store.finish(ticket, sealed.clone()).await.unwrap());
    let read = store.find(ticket.id).await.unwrap().unwrap().outcome;
    let read = read.expect("an outcome is stored");
    assert!(read == sealed, "{} bytes", read.len());

    // What did not seal is still an outcome: the request has finished.
    assert!(store.finish(ticket, Bytes::new()).await.unwrap());
    let read = store.find(ticket.id).await.unwrap().unwrap().outcome;
    assert_eq!(read, Some(Bytes::new()));
}

async fn started(store: &DatabaseStore, key: u8) -> usize {
    let claims = (0..16u8).map(|owner| {
        store.claim(Ticket {
            owner: [owner; 16],
            ..ticket(owner, key, owner)
        })
    });
    let claims = join_all(claims).await.into_iter().map(Result::unwrap);
    claims
        .filter(|claim| matches!(claim, Claim::Started))
        .count()
}

async fn gives_a_key_to_one_of_many(store: &DatabaseStore) {
    for key in 0..20 {
        assert_eq!(started(store, key).await, 1, "a free key");
    }
    store.advance(HOUR).await;
    for key in 0..20 {
        assert_eq!(started(store, key).await, 1, "an expired one");
    }
}

// Claims, renewals, outcomes, releases and sweeps of neighbouring keys at once: a database
// that breaks a deadlock among them must not fail a call.
async fn survives_statements_that_cross(store: &DatabaseStore) {
    for _ in 0..5 {
        let requests = (0..60u8).map(|n| async move {
            let ticket = Ticket {
                owner: [n; 16],
                ..ticket(n % 3, n % 20, n)
            };
            if matches!(store.claim(ticket).await.unwrap(), Claim::Started) {
                store.renew(ticket).await.unwrap();
                if n % 2 == 0 {
                    store.finish(ticket, outcome(10)).await.unwrap();
                } else {
                    store.release(ticket).await.unwrap();
                }
            }
        });
        let sweeps = (0..3).map(|_| async { store.sweep().await.unwrap() });
        futures_util::future::join(join_all(requests), join_all(sweeps)).await;
        store.advance(HOUR).await;
    }
}

async fn removes_expired_records_in_batches(store: &DatabaseStore, db: &Db) {
    let row = |number: u32| {
        let mut key = id(7);
        key[..4].copy_from_slice(&number.to_be_bytes());
        ActiveModel {
            key_hash: Set(key.to_vec()),
            caller_hash: Set(id(1).to_vec()),
            request_hash: Set(id(1).to_vec()),
            owner: Set(vec![0; 16]),
            // Long past by any clock.
            expires_at: Set(0),
            size: Set(0),
            ..Default::default()
        }
    };
    let expired: Vec<_> = (0..1203).map(row).collect();
    Entity::insert_many(expired).exec(db).await.unwrap();
    assert!(matches!(claim_of(store, 2, 2, 2).await, Claim::Started));
    store.sweep().await.unwrap();
    assert_eq!(Entity::find().count(db).await.unwrap(), 1);
    assert!(find(store, 2).await.is_some());
    assert!(matches!(claim(store, 3, 3).await, Claim::Started));
}

// The time of the database server, in milliseconds.
async fn now(db: &Db) -> i64 {
    let backend = db.get_database_backend();
    let select = Query::select()
        .expr_as(now_millis(backend), Alias::new("now"))
        .to_owned();
    let row = db.query_one(&select).await.unwrap().unwrap();
    row.try_get("", "now").unwrap()
}

// When the only record's time passes.
async fn expires_at(db: &Db) -> i64 {
    Entity::find().one(db).await.unwrap().unwrap().expires_at
}

// The record ends `length` after a time of the database's clock between `before` and now.
async fn assert_ends(db: &Db, before: i64, length: Duration) -> i64 {
    let ends = expires_at(db).await;
    let length = length.as_millis() as i64;
    let written = before + length..=now(db).await + length;
    assert!(written.contains(&ends), "{ends} is not in {written:?}");
    ends
}

// Every time in a record is the server's at the statement plus the length it was given, and an
// outcome is there until that time and no longer.
async fn keeps_time_by_the_clock_of_the_database(url: String) {
    let db = database(&url).await;
    let store = DatabaseStore::new(db.clone());
    let ticket = Ticket {
        keep: 2 * SECOND,
        ..ticket(1, 1, 1)
    };
    let before = now(&db).await;
    assert!(matches!(store.claim(ticket).await.unwrap(), Claim::Started));
    assert_ends(&db, before, CLAIMED_FOR).await;
    store.advance(HOUR).await;
    let before = now(&db).await;
    assert!(store.renew(ticket).await.unwrap());
    assert_ends(&db, before, CLAIMED_FOR).await;
    let before = now(&db).await;
    assert!(store.finish(ticket, outcome(1)).await.unwrap());
    let ends = assert_ends(&db, before, ticket.keep).await;

    loop {
        let before = now(&db).await;
        store.sweep().await.unwrap();
        let found = store.find(ticket.id).await.unwrap();
        if found.is_none() {
            assert!(now(&db).await >= ends, "forgotten early");
            break;
        }
        assert!(before < ends, "kept too long");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    store.sweep().await.unwrap();
    assert_eq!(Entity::find().count(&db).await.unwrap(), 0);
}
on_every_database!(keeps_time_by_the_clock_of_the_database);

// What is compared with now, or written from it, is worked out by the server: the store sends it
// lengths of time, and no time of this instance's own.
async fn sends_the_database_no_time_of_its_own(url: String) {
    let _tables = database(&url).await;
    let mut options = ConnectOptions::new(url.as_str());
    options.max_connections(1);
    let mut db = Database::connect(options).await.unwrap();
    let statements = Arc::new(Mutex::new(Vec::new()));
    let seen = statements.clone();
    db.set_metric_callback(move |info| seen.lock().unwrap().push(info.statement.clone()));
    let clock = match db.get_database_backend() {
        DbBackend::Postgres => "statement_timestamp()",
        DbBackend::MySql => "UTC_TIMESTAMP(6)",
        _ => "julianday('now')",
    };
    let store = DatabaseStore::new(db);
    let ticket = ticket(1, 1, 1);
    for _ in 0..2 {
        store.claim(ticket).await.unwrap();
    }
    store.advance(HOUR).await;
    store.claim(ticket).await.unwrap();
    store.renew(ticket).await.unwrap();
    store.find(ticket.id).await.unwrap();
    store.finish(ticket, outcome(1)).await.unwrap();
    assert!(store.release(ticket).await.unwrap());
    store.finish(ticket, outcome(1)).await.unwrap();
    store.advance(2 * HOUR).await;
    store.sweep().await.unwrap();

    let statements = statements.lock().unwrap();
    let mut timed = 0;
    for statement in statements.iter() {
        // No time of the years 2001 to 2286, in milliseconds.
        let values = statement.values.iter().flat_map(|values| &values.0);
        for value in values {
            if let sea_orm::Value::BigInt(Some(number)) = value {
                let time = 1_000_000_000_000..10_000_000_000_000;
                assert!(!time.contains(number), "{number}: {}", statement.sql);
            }
        }
        // The moving of the records by this test is not the store's.
        if statement.sql.contains("expires_at")
            && !statement.sql.contains("expires_at` - ")
            && !statement.sql.contains(r#"expires_at" - "#)
        {
            assert!(statement.sql.contains(clock), "{}", statement.sql);
            timed += 1;
        }
    }
    assert!(timed >= 12, "{timed} statements");
}
on_every_database!(sends_the_database_no_time_of_its_own);

// Two instances whose wall clocks are minutes and hours apart. The test binary runs itself
// again, with a library that makes the wall clock of that process read what a file says. It is
// ignored by default, for it builds that library with `cc`.
#[cfg(target_os = "linux")]
mod with_clocks_that_disagree {
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    use futures_util::future::BoxFuture;
    use tokio::sync::Notify;
    use tokio::time::timeout;

    use super::super::super::compare::Digest;
    use super::super::super::store::{Found, IdempotencyStore};
    use super::preload::Preload;
    use super::*;
    use crate::app::Phase;
    use crate::errors::BoxError;
    use crate::testing::TestApp;

    // Set for the second process: the file with the seconds its clock is off by.
    const CLOCK_FILE: &str = "HWORKS_TEST_CLOCK_FILE";
    const CLAIM_MILLIS: i64 = CLAIMED_FOR.as_millis() as i64;
    const PATH: &str = "/receipt?wait=true";

    const CLOCK: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>

int clock_gettime(clockid_t clock, struct timespec *time) {
    static int (*real)(clockid_t, struct timespec *);
    if (!real) real = dlsym(RTLD_NEXT, "clock_gettime");
    int result = real(clock, time);
    const char *path = getenv("HWORKS_TEST_CLOCK_FILE");
    if (result == 0 && path && (clock == CLOCK_REALTIME || clock == CLOCK_REALTIME_COARSE)) {
        int file = open(path, O_RDONLY | O_CLOEXEC);
        if (file >= 0) {
            char seconds[24] = {0};
            if (read(file, seconds, sizeof seconds - 1) > 0) time->tv_sec += atol(seconds);
            close(file);
        }
    }
    return result;
}
"#;

    // From now on the wall clock of this process is `seconds` ahead of the true one.
    fn set_clock(seconds: i64) {
        let file = PathBuf::from(std::env::var_os(CLOCK_FILE).unwrap());
        // Replaced whole, so that no thread reads half of it.
        let new = file.with_extension("new");
        std::fs::write(&new, seconds.to_string()).unwrap();
        std::fs::rename(new, file).unwrap();
    }

    // The wall clock reads `seconds` off, and the database's clock does not.
    async fn assert_off_by(db: &Db, seconds: i64) {
        let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let off = wall.as_millis() as i64 - now(db).await;
        assert!((off - seconds * 1000).abs() < 60_000, "{off} ms off");
    }

    struct Watched {
        store: DatabaseStore,
        renewed: Arc<Notify>,
    }

    impl Store for Watched {
        fn claim(&self, ticket: Ticket) -> BoxFuture<'_, Result<Claim, BoxError>> {
            self.store.claim(ticket)
        }

        fn find(&self, id: Digest) -> BoxFuture<'_, Result<Option<Found>, BoxError>> {
            self.store.find(id)
        }

        fn renew(&self, ticket: Ticket) -> BoxFuture<'_, Result<bool, BoxError>> {
            Box::pin(async move {
                let renewed = self.store.renew(ticket).await;
                if matches!(renewed, Ok(true)) {
                    self.renewed.notify_one();
                }
                renewed
            })
        }

        fn finish(&self, ticket: Ticket, outcome: Bytes) -> BoxFuture<'_, Result<bool, BoxError>> {
            self.store.finish(ticket, outcome)
        }

        fn release(&self, ticket: Ticket) -> BoxFuture<'_, Result<bool, BoxError>> {
            self.store.release(ticket)
        }

        fn sweep(&self) -> BoxFuture<'_, Result<(), BoxError>> {
            self.store.sweep()
        }
    }

    async fn instance(url: &str) -> (TestApp, Runs, Arc<Notify>) {
        let runs = Runs::default();
        let renewed = Arc::new(Notify::new());
        let answered = renewed.clone();
        let app = App::new()
            .without_discovery()
            .database(url)
            .on_start(Phase::BeforeServices, |startup| async move {
                let store = DatabaseStore::new(startup.get()?);
                let renewed = answered;
                startup.insert(IdempotencyStore(Arc::new(Watched { store, renewed })));
                Ok(())
            })
            .endpoint::<Receipt>()
            .service(runs.clone())
            .shutdown_grace(Duration::from_millis(10));
        (TestApp::new(app).await, runs, renewed)
    }

    // As though `duration` passed, by the database's clock and by the monotonic one of the
    // instances.
    async fn pass(store: &DatabaseStore, duration: Duration) {
        store.advance(duration).await;
        tokio::time::pause();
        tokio::time::advance(duration).await;
        tokio::time::resume();
    }

    // Until the running claim ends five minutes from the database's now again.
    async fn renewed(db: &Db, answered: &Notify) {
        let answer = timeout(10 * SECOND, answered.notified()).await;
        assert!(answer.is_ok(), "the claim was not renewed");
        let left = expires_at(db).await - now(db).await;
        assert!(left >= CLAIM_MILLIS - 10_000, "{left} ms left");
    }

    // The status of an answer to the key that another instance holds, which `handle` of the
    // asking one must not make.
    async fn refused(app: &TestApp, runs: &Runs) -> u16 {
        tokio::select! {
            res = send(app, PATH, "k") => res.status().as_u16(),
            () = runs.entered.notified() => panic!("the key was taken over"),
        }
    }

    // One instance holds a key and another asks for it, each while the clock reads its own time.
    async fn hold_and_ask(url: &str, db: &Db, holder: i64, other: i64) {
        let store = DatabaseStore::new(db.clone());
        let rows = async || Entity::find().count(db).await.unwrap();
        let (one, one_runs, answered) = instance(url).await;
        let (two, two_runs, _) = instance(url).await;

        set_clock(holder);
        assert_off_by(db, holder).await;
        let app = one.clone();
        let request = tokio::spawn(async move { send(&app, PATH, "k").await });
        one_runs.entered.notified().await;
        set_clock(other);
        assert_off_by(db, other).await;
        assert_eq!(refused(&two, &two_runs).await, 409);
        // Six minutes, longer than a claim lasts, while the clock steps to and fro.
        let hours = 3 * 60 * 60;
        for step in 0..12 {
            set_clock([holder, other, holder + hours, holder - hours][step % 4]);
            pass(&store, 30 * SECOND).await;
            renewed(db, &answered).await;
            set_clock(other);
            store.sweep().await.unwrap();
            assert_eq!(rows().await, 1, "step {step}");
            assert_eq!(refused(&two, &two_runs).await, 409, "step {step}");
        }

        // The rest of the ten minutes the request takes.
        set_clock(holder);
        let before = now(db).await;
        pass(&store, 240 * SECOND).await;
        assert_eq!(request.await.unwrap().status(), 201);
        let ends = assert_ends(db, before, Duration::from_secs(60)).await;
        set_clock(other);
        let again = send(&two, PATH, "k").await;
        assert_eq!(again.header("idempotent-replayed"), Some("true"));
        assert_eq!((one_runs.count(), two_runs.count()), (1, 0));

        // All but the last two seconds of its minute pass.
        let by = Duration::from_millis((ends - now(db).await - 2_000).try_into().unwrap_or(0));
        store.advance(by).await;
        let ends = ends - by.as_millis() as i64;
        loop {
            store.sweep().await.unwrap();
            let before = now(db).await;
            tokio::select! {
                res = send(&two, PATH, "k") => match res.status().as_u16() {
                    201 => {
                        assert_eq!(res.header("idempotent-replayed"), Some("true"));
                        assert!(before < ends, "replayed past its time");
                    }
                    // Its time passed between the claim and the look at what holds the key.
                    status => {
                        assert_eq!(status, 409);
                        assert!(now(db).await >= ends);
                    }
                },
                () = two_runs.entered.notified() => {
                    assert!(now(db).await >= ends, "forgotten early");
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // The other instance holds the key now. Nothing of it is deleted until the database says
        // that its time has passed.
        set_clock(holder);
        store.sweep().await.unwrap();
        assert_eq!(rows().await, 1);
        store.advance(CLAIMED_FOR).await;
        store.sweep().await.unwrap();
        assert_eq!(rows().await, 0);
        two.running.shutdown().await;
    }

    async fn disagree(url: String) {
        let db = database(&url).await;
        let (minutes, hours) = (10 * 60, 3 * 60 * 60);
        for (holder, other) in [
            (-minutes, minutes),
            (minutes, -minutes),
            (-hours, hours),
            (hours, -hours),
        ] {
            hold_and_ask(&url, &db, holder, other).await;
        }
    }

    async fn run(engine: databases::Engine) {
        if std::env::var_os(CLOCK_FILE).is_some() {
            return databases::run(engine, disagree).await;
        }
        let moved = Preload::build(CLOCK, &[]);
        // The same test, which finds that it is the second process.
        let test = std::thread::current().name().unwrap().to_owned();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &test, "--include-ignored", "--nocapture"])
            .env(CLOCK_FILE, moved.file("seconds"));
        let ended = moved.load(&mut command).output().unwrap();
        let said = String::from_utf8_lossy(&ended.stdout);
        let errors = String::from_utf8_lossy(&ended.stderr);
        let passed = ended.status.success() && said.contains("1 passed");
        assert!(passed, "{said}\n{errors}");
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    #[ignore = "needs `cc` and LD_PRELOAD"]
    async fn sqlite() {
        run(databases::Engine::Sqlite).await;
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    #[ignore = "needs `cc`, LD_PRELOAD and a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
    async fn postgres() {
        run(databases::Engine::Postgres).await;
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    #[ignore = "needs `cc`, LD_PRELOAD and a MySQL server: set HWORKS_TEST_MYSQL_URL"]
    async fn mysql() {
        run(databases::Engine::Mysql).await;
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    #[ignore = "needs `cc`, LD_PRELOAD and a MariaDB server: set HWORKS_TEST_MARIADB_URL"]
    async fn mariadb() {
        run(databases::Engine::MariaDb).await;
    }
}
