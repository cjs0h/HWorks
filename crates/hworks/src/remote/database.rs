// The queues in the database, in three tables of hworks' own: the payload of each event once,
// and a row for each subscriber that it waits for. What two instances could both want is taken
// by one conditional write; only queueing an event needs a transaction. Every time is the
// database server's: what is compared with now is compared in the statement, and what is written
// it computes from a duration.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use futures_util::future::BoxFuture;
use sea_orm::sea_query::{Expr, ExprTrait, InsertStatement, Query, SelectStatement};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbBackend, DbErr, EntityTrait,
    FromQueryResult, QueryFilter, QueryOrder, QuerySelect, RuntimeErr, Select, SqlErr,
    TransactionTrait, UpdateMany,
};
use serde_json::Value;
use tokio::time::sleep;

use super::Throttles;
use super::store::{Asking, Claimed, NAMES, Noted, Reason, Removals, Store, next_delay, token};
use super::wire::unreadable;
use crate::bus::JsonText;
use crate::database::Db;
use crate::database::clock::now_millis;
use crate::database::tables::ExactText;
use crate::errors::BoxError;
use crate::log;

// How often a statement that deadlocked is run again, and a call that finds what it had just
// read changed by another instance looks again.
const TRIES: u32 = 8;
// How many rows are removed at once.
const SWEPT: u64 = 500;
// The most rows that one statement writes: a server takes a statement of limited size only.
const BATCH_ROWS: usize = 100;
// The longest that a time is moved by: longer than anything lasts, and short enough to add to
// the time in every database.
const CENTURY: i64 = 100 * 365 * 24 * 60 * 60 * 1000;

pub(super) mod payloads {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "hworks_remote_payloads")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        // The payload written out, as one JSON string: each database takes that, however deep
        // the event nests and whatever its texts hold. JSON is the one large text type that
        // all four have.
        pub payload: Json,
        // When its rows expire.
        #[sea_orm(indexed)]
        pub expires_at: i64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

pub(super) mod events {
    use sea_orm::entity::prelude::*;

    use crate::database::tables::ExactText;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "hworks_remote_events")]
    pub struct Model {
        // The first four columns and the number are one index, along which a claim reads.
        #[sea_orm(unique_key = "queue")]
        pub subscriber: ExactText,
        #[sea_orm(unique_key = "queue")]
        pub event: ExactText,
        // 0 until it is claimed for the first time, then 1.
        #[sea_orm(unique_key = "queue")]
        pub tried: i16,
        // Never claimed: when it expires, so that a claim's search passes over those that
        // have. Claimed before: when it may be claimed again.
        #[sea_orm(unique_key = "queue")]
        pub due: i64,
        #[sea_orm(primary_key, unique_key = "queue")]
        pub id: i64,
        #[sea_orm(indexed)]
        pub payload_id: i64,
        // How deep the call that published it was nested.
        pub depth: i32,
        #[sea_orm(indexed)]
        pub expires_at: i64,
        // Zero while nobody has claimed it.
        pub held_until: i64,
        // How long after that it waits before it may be claimed again.
        pub retry_delay: i64,
        pub claim: ExactText,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

pub(super) mod subscribers {
    use sea_orm::entity::prelude::*;

    use crate::database::tables::ExactText;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "hworks_remote_subscribers")]
    pub struct Model {
        // A number below the cap, so that the cap holds for every instance at once, or one
        // below zero for a known subscriber, which needs no place under it.
        #[sea_orm(primary_key, auto_increment = false)]
        pub slot: i32,
        #[sea_orm(unique)]
        pub name: ExactText,
        // Every event it has ever asked for, separated by commas, which no event name holds.
        #[sea_orm(column_type = "Text")]
        pub events: String,
        // Counts the changes to the events and the slot, so that no instance overwrites
        // another's.
        pub revision: i32,
        // When it last connected.
        pub seen_at: i64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

// A deadlock or a serialization failure, or SQLite saying that it is busy or locked: nothing
// of the statement was applied.
pub(super) fn deadlocked(error: &DbErr) -> bool {
    let (DbErr::Exec(RuntimeErr::SqlxError(error)) | DbErr::Query(RuntimeErr::SqlxError(error))) =
        error
    else {
        return false;
    };
    let code = error.as_database_error().and_then(|error| error.code());
    matches!(
        code.as_deref(),
        Some("40001" | "40P01" | "5" | "6" | "261" | "262" | "517")
    )
}

// Single statements still deadlock against each other on MySQL and MariaDB.
pub(super) async fn retried<T, F>(statement: impl Fn() -> F) -> Result<T, DbErr>
where
    F: Future<Output = Result<T, DbErr>>,
{
    let mut pause = Duration::from_millis(5);
    for _ in 1..TRIES {
        match statement().await {
            Err(error) if deadlocked(&error) => sleep(pause).await,
            result => return result,
        }
        pause *= 2;
    }
    statement().await
}

// `duration` in milliseconds, as the database counts it.
fn span(duration: Duration) -> i64 {
    let millis = i64::try_from(duration.as_millis()).unwrap_or(i64::MAX);
    Ord::min(millis, CENTURY)
}

// The database server's time, `after` the statement runs.
fn later(backend: DbBackend, after: i64) -> Expr {
    now_millis(backend).add(after)
}

// What `subscriber` may claim of `event` now, those ready longest first: of the events never
// claimed, or of those claimed before. The index on these columns gives either in this order.
// One never claimed is due when it expires, so the search passes over every expired one, and a
// claim costs the same however much waits or lies expired.
pub(super) fn free(
    backend: DbBackend,
    subscriber: &str,
    event: &str,
    tried: bool,
    max: u64,
) -> Select<events::Entity> {
    use events::Column;

    let (due, now) = (Expr::col(Column::Due), now_millis(backend));
    let remaining = Expr::col(Column::ExpiresAt).sub(now_millis(backend));
    events::Entity::find()
        .select_only()
        .column(Column::Id)
        .column(Column::Due)
        .column(Column::RetryDelay)
        .column(Column::Depth)
        .column(Column::PayloadId)
        .column_as(remaining, "remaining")
        .filter(Column::Subscriber.eq(ExactText::from(subscriber)))
        .filter(Column::Event.eq(ExactText::from(event)))
        .filter(Column::Tried.eq(i16::from(tried)))
        .filter(if tried { due.lte(now) } else { due.gt(now) })
        .order_by_asc(Column::Due)
        .order_by_asc(Column::Id)
        .limit(max)
}

// What `free` reads.
#[derive(FromQueryResult)]
struct Free {
    id: i64,
    due: i64,
    retry_delay: i64,
    depth: i32,
    payload_id: i64,
    // Until it expires.
    remaining: i64,
}

// Holds an event under a new claim, only if nobody else has taken it, and it has not expired,
// in the meantime.
fn take(
    backend: DbBackend,
    id: i64,
    tried: bool,
    claim: &str,
    delay: i64,
    lease: i64,
) -> UpdateMany<events::Entity> {
    use events::Column;

    let update = events::Entity::update_many()
        .col_expr(Column::HeldUntil, later(backend, lease))
        .col_expr(Column::RetryDelay, Expr::value(delay))
        .col_expr(Column::Due, later(backend, lease.saturating_add(delay)))
        .col_expr(Column::Claim, Expr::value(ExactText::from(claim)))
        .col_expr(Column::Tried, Expr::value(1i16))
        .filter(Column::Id.eq(id))
        .filter(Column::Tried.eq(i16::from(tried)))
        .filter(Expr::col(Column::ExpiresAt).gt(now_millis(backend)));
    match tried {
        true => update.filter(Expr::col(Column::Due).lte(now_millis(backend))),
        false => update,
    }
}

// A row for each subscriber that the payload `number` waits for.
fn queued_rows(
    backend: DbBackend,
    subscribers: &[String],
    event: &str,
    number: i64,
    depth: i32,
    life: i64,
) -> InsertStatement {
    use events::Column;

    let mut insert = Query::insert();
    insert.into_table(events::Entity).columns([
        Column::Subscriber,
        Column::Event,
        Column::Tried,
        Column::Due,
        Column::PayloadId,
        Column::Depth,
        Column::ExpiresAt,
        Column::HeldUntil,
        Column::RetryDelay,
        Column::Claim,
    ]);
    for subscriber in subscribers {
        insert.values_panic([
            Expr::value(ExactText::from(&**subscriber)),
            Expr::value(ExactText::from(event)),
            Expr::value(0i16),
            later(backend, life),
            Expr::value(number),
            Expr::value(depth),
            later(backend, life),
            Expr::value(0i64),
            Expr::value(0i64),
            Expr::value(ExactText::from("")),
        ]);
    }
    insert
}

// Writes the payload of an event once, and says under which number.
async fn write_payload(
    transaction: &DatabaseTransaction,
    payload: &str,
    life: i64,
) -> Result<i64, DbErr> {
    use payloads::Column;

    let backend = transaction.get_database_backend();
    let mut insert = Query::insert();
    insert
        .into_table(payloads::Entity)
        .columns([Column::Payload, Column::ExpiresAt])
        .values_panic([
            Expr::value(Value::String(payload.to_owned())),
            later(backend, life),
        ]);
    if backend == DbBackend::Postgres {
        insert.returning_col(Column::Id);
        let row = transaction.query_one(&insert).await?;
        let row = row.ok_or_else(|| DbErr::Custom("no payload was written".to_owned()))?;
        return row.try_get_by_index(0);
    }
    let done = transaction.execute(&insert).await?;
    i64::try_from(done.last_insert_id()).map_err(|error| DbErr::Custom(error.to_string()))
}

// Whether a subscriber still waits for the payload of the row that is being looked at.
fn waited_for() -> SelectStatement {
    let payload = Expr::col((events::Entity, events::Column::PayloadId));
    Query::select()
        .expr(Expr::val(1))
        .from(events::Entity)
        .and_where(payload.equals((payloads::Entity, payloads::Column::Id)))
        .to_owned()
}

// Every name here was written from a `String`.
fn text(name: ExactText) -> String {
    name.into_string().unwrap_or_default()
}

// What `push` wrote.
fn written(stored: Value, event: &str) -> Result<JsonText, String> {
    let what = || format!("a queued event `{event}`");
    match stored {
        Value::String(text) => {
            serde_json::from_str(&text).map_err(|error| unreadable(&what(), &error))
        }
        _ => Err(format!(
            "{} cannot be read: it is not as it was written",
            what()
        )),
    }
}

fn names(listed: &str) -> BTreeSet<String> {
    let names = listed.split(',').filter(|name| !name.is_empty());
    names.map(str::to_owned).collect()
}

fn joined(names: &BTreeSet<String>) -> String {
    names
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(",")
}

// A subscriber's row, as noting that it connects reads it.
#[derive(FromQueryResult)]
struct Noting {
    slot: i32,
    name: ExactText,
    events: String,
    revision: i32,
    // Since it last connected.
    since_seen: i64,
}

// A free number below zero.
fn below_zero(rows: &[Noting]) -> i32 {
    let mut slots = (1..i32::MAX).map(|number| -number);
    let free = slots.find(|slot| rows.iter().all(|row| row.slot != *slot));
    free.unwrap_or(i32::MIN)
}

pub(super) struct Database {
    db: Db,
    // How long an event is kept, which puts those never claimed in their place in time.
    life: Duration,
    removals: Removals,
    said: Throttles,
}

impl Database {
    pub(super) fn new(db: Db, life: Duration) -> Self {
        Self {
            db,
            life,
            removals: Removals::default(),
            said: Throttles::default(),
        }
    }

    async fn claim_free(
        &self,
        subscriber: &str,
        wanted: &[String],
        lease: Duration,
        max: usize,
    ) -> Result<Vec<Claimed>, BoxError> {
        let backend = self.db.get_database_backend();
        let lease = span(lease);
        for _ in 0..TRIES {
            let mut found = Vec::new();
            for event in wanted {
                for tried in [false, true] {
                    let query = || {
                        let query = free(backend, subscriber, event, tried, max as u64);
                        query.into_model::<Free>().all(&self.db)
                    };
                    for one in retried(query).await? {
                        // Since when it has been ready: since it was published, or since its
                        // wait ended.
                        let since = match tried {
                            true => one.due,
                            false => one.due.saturating_sub(span(self.life)),
                        };
                        found.push((since, tried, event, one));
                    }
                }
            }
            if found.is_empty() {
                break;
            }
            // Claimed once, and expired since: out of the way of the next ones.
            let expired = found.iter().filter(|(.., one)| one.remaining <= 0);
            let expired: Vec<i64> = expired.map(|(.., one)| one.id).collect();
            if !expired.is_empty() {
                let removed = self.delete(&expired).await?;
                if removed > 0 {
                    self.removals.add(Reason::Expired, subscriber, removed);
                }
            }
            found.retain(|(.., one)| one.remaining > 0);
            found.sort_unstable_by_key(|(since, .., one)| (*since, one.id));
            let mut taken = Vec::new();
            for (_, tried, event, one) in found {
                if taken.len() == max {
                    break;
                }
                let claim = token()?;
                let delay = next_delay(one.retry_delay);
                let taking = || take(backend, one.id, tried, &claim, delay, lease).exec(&self.db);
                if retried(taking).await?.rows_affected == 1 {
                    taken.push((claim, event, one));
                }
            }
            if !taken.is_empty() {
                let claimed = self.load(taken).await?;
                if !claimed.is_empty() {
                    return Ok(claimed);
                }
            }
        }
        Ok(Vec::new())
    }

    // The claimed events with their payloads. One that cannot be read stays where it is, and
    // holds back no other.
    async fn load(&self, taken: Vec<(String, &String, Free)>) -> Result<Vec<Claimed>, BoxError> {
        use payloads::{Column, Entity};

        let numbers: Vec<i64> = taken.iter().map(|(.., one)| one.payload_id).collect();
        let rows = retried(|| {
            Entity::find()
                .filter(Column::Id.is_in(numbers.iter().copied()))
                .all(&self.db)
        })
        .await?;
        let stored: HashMap<i64, Value> =
            rows.into_iter().map(|row| (row.id, row.payload)).collect();
        let mut claimed = Vec::with_capacity(taken.len());
        for (claim, event, one) in taken {
            // None when another instance removed the event in the meantime.
            let Some(payload) = stored.get(&one.payload_id).cloned() else {
                continue;
            };
            match written(payload, event) {
                Ok(payload) => claimed.push(Claimed {
                    id: one.id,
                    claim,
                    event: event.clone(),
                    payload,
                    depth: u32::try_from(one.depth).unwrap_or(u32::MAX),
                }),
                Err(why) => {
                    if let Some(count) = self.said.due("unreadable") {
                        log::error(&format!("{why} ({count} since the last such line)"));
                    }
                }
            }
        }
        Ok(claimed)
    }

    // Removes these rows, and says how many there were.
    async fn delete(&self, ids: &[i64]) -> Result<u64, DbErr> {
        use events::{Column, Entity};

        let removed = retried(|| {
            Entity::delete_many()
                .filter(Column::Id.is_in(ids.iter().copied()))
                .exec(&self.db)
        })
        .await?;
        Ok(removed.rows_affected)
    }

    // Removes those of these payloads that no subscriber waits for any more.
    async fn drop_payloads(&self, numbers: &[i64]) -> Result<(), DbErr> {
        use payloads::{Column, Entity};

        if numbers.is_empty() {
            return Ok(());
        }
        retried(|| {
            Entity::delete_many()
                .filter(Column::Id.is_in(numbers.iter().copied()))
                .filter(Expr::not_exists(waited_for()))
                .exec(&self.db)
        })
        .await?;
        Ok(())
    }

    async fn connect(
        &self,
        name: &str,
        wanted: &[String],
        refresh: Duration,
        known: &BTreeSet<String>,
        cap: usize,
    ) -> Result<Noted, DbErr> {
        use subscribers::{Column, Entity};

        let backend = self.db.get_database_backend();
        let refresh = span(refresh);
        let is_taken =
            |error: &DbErr| matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_)));
        // Each failed try means that another instance took a slot or changed the row, which can
        // only happen so often.
        for _ in 0..cap.saturating_add(TRIES as usize) {
            let rows = retried(|| {
                let since_seen = now_millis(backend).sub(Expr::col(Column::SeenAt));
                let query = Entity::find().column_as(since_seen, "since_seen");
                query.into_model::<Noting>().all(&self.db)
            })
            .await?;
            let wanted_name = ExactText::from(name);
            if let Some(row) = rows.iter().find(|row| row.name == wanted_name) {
                let mut names = names(&row.events);
                let had = names.len();
                names.extend(wanted.iter().cloned());
                if names.len() > NAMES {
                    return Ok(Noted::TooMany);
                }
                // One that is known by now gives its place to the unknown ones.
                let slot = match known.contains(name) && row.slot >= 0 {
                    true => below_zero(&rows),
                    false => row.slot,
                };
                if names.len() == had && slot == row.slot && row.since_seen < refresh {
                    return Ok(Noted::Yes);
                }
                let events = joined(&names);
                let changed = retried(|| {
                    Entity::update_many()
                        .col_expr(Column::Slot, Expr::value(slot))
                        .col_expr(Column::Events, Expr::value(events.as_str()))
                        .col_expr(Column::SeenAt, now_millis(backend))
                        .col_expr(Column::Revision, Expr::value(row.revision.wrapping_add(1)))
                        .filter(Column::Slot.eq(row.slot))
                        .filter(Column::Revision.eq(row.revision))
                        .exec(&self.db)
                })
                .await;
                match changed {
                    Ok(changed) if changed.rows_affected == 1 => return Ok(Noted::Yes),
                    Ok(_) => {}
                    Err(error) if is_taken(&error) => {}
                    Err(error) => return Err(error),
                }
                continue;
            }
            if wanted.len() > NAMES {
                return Ok(Noted::TooMany);
            }
            let slot = if known.contains(name) {
                below_zero(&rows)
            } else {
                let others = rows.iter();
                let others = others.filter(|row| !known.contains(&text(row.name.clone())));
                let mut slots = 0..i32::try_from(cap).unwrap_or(i32::MAX);
                let free = slots.find(|slot| rows.iter().all(|row| row.slot != *slot));
                match free {
                    Some(slot) if others.count() < cap => slot,
                    _ => return Ok(Noted::NoPlace),
                }
            };
            let mut insert = Query::insert();
            insert
                .into_table(Entity)
                .columns([
                    Column::Slot,
                    Column::Name,
                    Column::Events,
                    Column::Revision,
                    Column::SeenAt,
                ])
                .values_panic([
                    Expr::value(slot),
                    Expr::value(ExactText::from(name)),
                    Expr::value(joined(&wanted.iter().cloned().collect())),
                    Expr::value(0),
                    now_millis(backend),
                ]);
            match retried(|| self.db.execute(&insert)).await {
                Ok(_) => return Ok(Noted::Yes),
                // The slot or the name was taken in the meantime.
                Err(error) if is_taken(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Err(DbErr::Custom(format!(
            "the subscriber `{name}` kept changing while it was being noted"
        )))
    }

    // The number of the last row that was queued.
    pub(super) async fn newest(&self) -> Result<i64, DbErr> {
        use events::{Column, Entity};

        let newest = || {
            Entity::find()
                .select_only()
                .column(Column::Id)
                .order_by_desc(Column::Id)
                .limit(1)
                .into_tuple::<i64>()
                .one(&self.db)
        };
        Ok(retried(newest).await?.unwrap_or(0))
    }

    // As `forget`, taking what was queued up to `newest`: what comes later is for a subscriber
    // that is back, and stays.
    pub(super) async fn forget_up_to(
        &self,
        newest: i64,
        quiet: Duration,
        known: &BTreeSet<String>,
    ) -> Result<(), DbErr> {
        use subscribers::{Column, Entity};

        let backend = self.db.get_database_backend();
        let quiet = span(quiet);
        let gone = || Expr::col(Column::SeenAt).lt(now_millis(backend).sub(quiet));
        for row in retried(|| Entity::find().filter(gone()).all(&self.db)).await? {
            let name = text(row.name.clone());
            if known.contains(&name) {
                continue;
            }
            // Only if it has not connected in the meantime.
            let removed = retried(|| {
                Entity::delete_many()
                    .filter(Column::Slot.eq(row.slot))
                    .filter(Column::Name.eq(row.name.clone()))
                    .filter(gone())
                    .exec(&self.db)
            })
            .await?;
            if removed.rows_affected == 1 {
                self.removals.add(Reason::Forgotten, &name, 0);
                self.drop_queue(&name, newest).await?;
            }
        }
        Ok(())
    }

    async fn drop_queue(&self, subscriber: &str, newest: i64) -> Result<(), DbErr> {
        use events::{Column, Entity};

        loop {
            let rows: Vec<(i64, i64)> = retried(|| {
                Entity::find()
                    .select_only()
                    .column(Column::Id)
                    .column(Column::PayloadId)
                    .filter(Column::Subscriber.eq(ExactText::from(subscriber)))
                    .filter(Column::Id.lte(newest))
                    .limit(SWEPT)
                    .into_tuple()
                    .all(&self.db)
            })
            .await?;
            if rows.is_empty() {
                return Ok(());
            }
            let (ids, numbers): (Vec<i64>, Vec<i64>) = rows.into_iter().unzip();
            let removed = self.delete(&ids).await?;
            self.removals.add(Reason::Forgotten, subscriber, removed);
            self.drop_payloads(&numbers).await?;
        }
    }

    async fn drop_expired(&self) -> Result<(), DbErr> {
        use events::{Column, Entity};

        let backend = self.db.get_database_backend();
        loop {
            let expired: Vec<(i64, ExactText, i64)> = retried(|| {
                Entity::find()
                    .select_only()
                    .column(Column::Id)
                    .column(Column::Subscriber)
                    .column(Column::PayloadId)
                    .filter(Expr::col(Column::ExpiresAt).lte(now_millis(backend)))
                    .limit(SWEPT)
                    .into_tuple()
                    .all(&self.db)
            })
            .await?;
            let found = expired.len() as u64;
            let mut of: BTreeMap<String, Vec<i64>> = BTreeMap::new();
            let mut numbers = Vec::with_capacity(expired.len());
            for (id, subscriber, number) in expired {
                of.entry(text(subscriber)).or_default().push(id);
                numbers.push(number);
            }
            // By subscriber, so that each event is counted by the instance that removed it.
            for (subscriber, ids) in of {
                let removed = self.delete(&ids).await?;
                if removed > 0 {
                    self.removals.add(Reason::Expired, &subscriber, removed);
                }
            }
            numbers.sort_unstable();
            numbers.dedup();
            self.drop_payloads(&numbers).await?;
            if found < SWEPT {
                break;
            }
        }
        // What a failure left behind.
        retried(|| {
            payloads::Entity::delete_many()
                .filter(Expr::col(payloads::Column::ExpiresAt).lte(now_millis(backend)))
                .filter(Expr::not_exists(waited_for()))
                .exec(&self.db)
        })
        .await?;
        Ok(())
    }
}

impl Store for Database {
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
            let backend = self.db.get_database_backend();
            let depth = i32::try_from(depth).unwrap_or(i32::MAX);
            let (db, life) = (&self.db, span(life));
            // Every subscriber gets the event, or none does, and no statement grows with how
            // many there are.
            retried(|| async move {
                let transaction = db.begin().await?;
                let number = write_payload(&transaction, payload, life).await?;
                for batch in subscribers.chunks(BATCH_ROWS) {
                    let insert = queued_rows(backend, batch, event, number, depth, life);
                    transaction.execute(&insert).await?;
                }
                transaction.commit().await
            })
            .await?;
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
        Box::pin(self.claim_free(subscriber, events, lease, max))
    }

    fn renew<'a>(
        &'a self,
        subscriber: &'a str,
        id: i64,
        claim: &'a str,
        lease: Duration,
    ) -> BoxFuture<'a, Result<bool, BoxError>> {
        use events::{Column, Entity};

        Box::pin(async move {
            let backend = self.db.get_database_backend();
            let lease = span(lease);
            let changed = retried(|| {
                let due = Expr::col(Column::RetryDelay).add(later(backend, lease));
                Entity::update_many()
                    .col_expr(Column::HeldUntil, later(backend, lease))
                    .col_expr(Column::Due, due)
                    .filter(Column::Id.eq(id))
                    .filter(Column::Subscriber.eq(ExactText::from(subscriber)))
                    .filter(Column::Claim.eq(ExactText::from(claim)))
                    .filter(Expr::col(Column::HeldUntil).gt(now_millis(backend)))
                    .exec(&self.db)
            })
            .await?;
            Ok(changed.rows_affected == 1)
        })
    }

    fn confirm<'a>(
        &'a self,
        subscriber: &'a str,
        id: i64,
        claim: &'a str,
    ) -> BoxFuture<'a, Result<bool, BoxError>> {
        use events::{Column, Entity};

        Box::pin(async move {
            let backend = self.db.get_database_backend();
            let while_held = || {
                Entity::delete_many()
                    .filter(Column::Id.eq(id))
                    .filter(Column::Subscriber.eq(ExactText::from(subscriber)))
                    .filter(Column::Claim.eq(ExactText::from(claim)))
                    .filter(Expr::col(Column::HeldUntil).gt(now_millis(backend)))
            };
            let number = retried(|| {
                Entity::find_by_id(id)
                    .select_only()
                    .column(Column::PayloadId)
                    .into_tuple::<i64>()
                    .one(&self.db)
            })
            .await?;
            let Some(number) = number else {
                return Ok(false);
            };
            if retried(|| while_held().exec(&self.db)).await?.rows_affected != 1 {
                return Ok(false);
            }
            // The sweep removes what a failure here leaves behind.
            let _ = self.drop_payloads(&[number]).await;
            Ok(true)
        })
    }

    fn subscribers(&self) -> BoxFuture<'_, Result<Vec<Asking>, BoxError>> {
        Box::pin(async move {
            let rows = retried(|| subscribers::Entity::find().all(&self.db)).await?;
            Ok(rows
                .into_iter()
                .map(|row| {
                    let events = names(&row.events);
                    (text(row.name), events)
                })
                .collect())
        })
    }

    fn remember<'a>(
        &'a self,
        name: &'a str,
        events: &'a [String],
        refresh: Duration,
        known: &'a BTreeSet<String>,
        cap: usize,
    ) -> BoxFuture<'a, Result<Noted, BoxError>> {
        Box::pin(async move { Ok(self.connect(name, events, refresh, known, cap).await?) })
    }

    fn forget<'a>(
        &'a self,
        quiet: Duration,
        known: &'a BTreeSet<String>,
    ) -> BoxFuture<'a, Result<(), BoxError>> {
        Box::pin(async move {
            let newest = self.newest().await?;
            Ok(self.forget_up_to(newest, quiet, known).await?)
        })
    }

    fn sweep(&self) -> BoxFuture<'_, Result<(), BoxError>> {
        Box::pin(async move { Ok(self.drop_expired().await?) })
    }

    fn removals(&self) -> &Removals {
        &self.removals
    }
}
