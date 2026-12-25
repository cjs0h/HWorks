use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::BoxFuture;
use sea_orm::sea_query::{Expr, ExprTrait, Query};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbBackend, DbErr, EntityTrait,
    FromQueryResult, QueryFilter, QueryOrder, QuerySelect, RuntimeErr, Set, UpdateMany, sqlx,
};
use serde_json::Value;
use tokio::sync::OnceCell;
use tokio::time::sleep;

use super::{Job, JobId, JobState, JobStore, NewJob};
use crate::database::Db;
use crate::database::clock::now_millis;
use crate::database::tables::ExactText;
use crate::errors::{ApiError, Result};

mod entity {
    use sea_orm::entity::prelude::*;

    use crate::database::tables::ExactText;

    // The unique key is there for its index, in the order a queue is read.
    #[derive(Clone, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "hworks_jobs")]
    pub struct Model {
        #[sea_orm(unique_key = "queue")]
        pub name: ExactText,
        #[sea_orm(indexed, unique_key = "queue")]
        pub ready_at: i64,
        #[sea_orm(primary_key, auto_increment = false, unique_key = "queue")]
        pub id: ExactText,
        pub state: ExactText,
        pub attempts: i64,
        pub expires_at: i64,
        // `expires_at` while the job is pending, so that the expired ones are looked for among the
        // pending alone, and cost the same to find however many are due.
        #[sea_orm(indexed)]
        pub pending_expiry: Option<i64>,
        pub owner: Option<ExactText>,
        // The JSON as one JSON string: MySQL's TEXT ends at 64 KB, and its JSON type would
        // round large numbers.
        pub payload: Json,
        pub result: Option<Json>,
    }

    impl std::fmt::Debug for Model {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("hworks_jobs row")
        }
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

// One row, with a random text that only this database has: a transaction that finds it is one of
// this database.
mod store_entity {
    use sea_orm::entity::prelude::*;

    use crate::database::tables::ExactText;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "hworks_job_store")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i32,
        pub token: ExactText,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

// A row of the front of a queue, and the server's time when it was read.
#[derive(FromQueryResult)]
struct Front {
    #[sea_orm(nested)]
    job: entity::Model,
    looked_at: i64,
}

use entity::Column;
pub(super) use entity::Entity;
pub(super) use store_entity::Entity as StoreEntity;

const PENDING: &str = "pending";
const SUCCEEDED: &str = "succeeded";
const FAILED: &str = "failed";
const CANCELLED: &str = "cancelled";

// `ready_at` of a job that is no longer pending is this plus its `expires_at`: later than any
// time, so that looking for due jobs never walks over the finished ones, and in the order in
// which they expire, so that the clean-up finds them by the same index.
const FINISHED: i64 = 1 << 62;

// The most finished jobs one statement deletes.
const REMOVED: u64 = 500;

const CENTURY: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

// A length of time in milliseconds; no longer than a century, so that no sum runs over.
fn span(duration: Duration) -> i64 {
    i64::try_from(duration.min(CENTURY).as_millis()).unwrap_or_default()
}

fn time(millis: i64) -> SystemTime {
    let since = Duration::from_millis(u64::try_from(millis).unwrap_or_default());
    UNIX_EPOCH.checked_add(since).unwrap_or(UNIX_EPOCH)
}

fn text(json: Value) -> String {
    match json {
        Value::String(text) => text,
        other => other.to_string(),
    }
}

// `None` for a row that another program wrote and that is not a job.
fn job(row: entity::Model) -> Option<Job> {
    Some(Job {
        id: row.id.into_string()?.parse().ok()?,
        name: row.name.into_string()?,
        payload: text(row.payload),
        state: match row.state.into_string()?.as_str() {
            PENDING => JobState::Pending,
            SUCCEEDED => JobState::Succeeded,
            CANCELLED => JobState::Cancelled,
            _ => JobState::Failed,
        },
        attempts: u32::try_from(row.attempts).unwrap_or(u32::MAX),
        ready_at: time(row.ready_at),
        expires_at: time(row.expires_at),
        owner: row.owner.and_then(ExactText::into_string),
        result: row.result.map(text),
    })
}

fn key(id: JobId) -> ExactText {
    ExactText::from(id.to_string())
}

// The one job, while it is pending.
fn pending(id: JobId) -> UpdateMany<Entity> {
    Entity::update_many()
        .filter(Column::Id.eq(key(id)))
        .filter(Column::State.eq(ExactText::from(PENDING)))
}

fn claimed(id: JobId, owner: &str) -> UpdateMany<Entity> {
    pending(id).filter(Column::Owner.eq(ExactText::from(owner)))
}

fn close(update: UpdateMany<Entity>, state: &str) -> UpdateMany<Entity> {
    update
        .col_expr(Column::State, Expr::value(ExactText::from(state)))
        .col_expr(Column::Owner, Expr::value(None::<ExactText>))
        .col_expr(Column::PendingExpiry, Expr::value(None::<i64>))
        .col_expr(Column::ReadyAt, Expr::col(Column::ExpiresAt).add(FINISHED))
}

// A job that has just been queued, as columns and their values. It is pending and nobody's, so it
// has no owner and no result.
fn row(backend: DbBackend, job: NewJob) -> ([Column; 8], [Expr; 8]) {
    let from_now = |delay| now_millis(backend).add(span(delay));
    let columns = [
        Column::Id,
        Column::Name,
        Column::Payload,
        Column::State,
        Column::Attempts,
        Column::ReadyAt,
        Column::ExpiresAt,
        Column::PendingExpiry,
    ];
    let values = [
        Expr::value(key(job.id)),
        Expr::value(ExactText::from(job.name)),
        Expr::value(Value::String(job.payload)),
        Expr::value(ExactText::from(PENDING)),
        Expr::value(0i64),
        from_now(job.run_after),
        from_now(job.expire_after),
        from_now(job.expire_after),
    ];
    (columns, values)
}

// A statement that a server picks to end a deadlock is rolled back whole, and one that finds a
// SQLite file locked does nothing: both can be run again.
fn gave_way(error: &DbErr) -> bool {
    if let DbErr::Exec(RuntimeErr::SqlxError(error)) | DbErr::Query(RuntimeErr::SqlxError(error)) =
        error
        && let sqlx::Error::Database(error) = &**error
    {
        // The first is MySQL's, MariaDB's and PostgreSQL's, the others SQLite's.
        matches!(
            error.code().as_deref(),
            Some("40001" | "40P01" | "5" | "517")
        )
    } else {
        false
    }
}

// Whether a write failed for a reason that passes: there was no connection, or a lock it had to
// give way to.
pub(super) fn transient(error: &ApiError) -> bool {
    match error
        .cause()
        .and_then(|cause| cause.downcast_ref::<DbErr>())
    {
        Some(DbErr::ConnectionAcquire(_) | DbErr::Conn(_)) => true,
        Some(error) => gave_way(error),
        None => false,
    }
}

async fn retried<T, F>(statement: impl Fn() -> F) -> Result<T, DbErr>
where
    F: Future<Output = Result<T, DbErr>>,
{
    let mut pause = Duration::from_millis(10);
    loop {
        match statement().await {
            Err(error) if gave_way(&error) && pause < Duration::from_millis(500) => {
                sleep(pause).await;
                pause *= 2;
            }
            outcome => return outcome,
        }
    }
}

// The database has none of hworks' tables: PostgreSQL's and MySQL's codes, and SQLite's words.
fn no_table(error: &DbErr) -> bool {
    if let DbErr::Exec(RuntimeErr::SqlxError(error)) | DbErr::Query(RuntimeErr::SqlxError(error)) =
        error
        && let sqlx::Error::Database(error) = &**error
    {
        matches!(error.code().as_deref(), Some("42P01" | "42S02"))
            || error.message().starts_with("no such table")
    } else {
        false
    }
}

// The row of `hworks_job_store`, which the schema work makes with its table.
pub(super) fn first_row(db: &Db) -> BoxFuture<'_, Result<()>> {
    Box::pin(async move { DatabaseStore::new(db.clone()).token().await.map(drop) })
}

pub(super) struct DatabaseStore {
    db: Db,
    token: OnceCell<ExactText>,
}

impl DatabaseStore {
    pub(super) fn new(db: Db) -> Self {
        Self {
            db,
            token: OnceCell::new(),
        }
    }

    async fn one(&self, update: UpdateMany<Entity>) -> Result<bool> {
        let done = retried(|| update.clone().exec(&self.db)).await?;
        Ok(done.rows_affected == 1)
    }

    fn now(&self) -> Expr {
        now_millis(self.db.get_database_backend())
    }

    // The server's time `delay` from now.
    fn later(&self, delay: Duration) -> Expr {
        self.now().add(span(delay))
    }

    // The size of the pool, if a write failed for want of a connection from it; `None` is for one
    // that got no answer in time, which is that where the pool had nothing to give.
    pub(super) fn starved(&self, error: Option<&ApiError>) -> Option<u32> {
        #[allow(unreachable_patterns)] // with all three features
        let (size, idle, most) = match self.db.get_database_backend() {
            #[cfg(feature = "postgres")]
            DbBackend::Postgres => {
                let pool = self.db.get_postgres_connection_pool();
                let most = pool.options().get_max_connections();
                (pool.size(), pool.num_idle(), most)
            }
            #[cfg(feature = "mysql")]
            DbBackend::MySql => {
                let pool = self.db.get_mysql_connection_pool();
                let most = pool.options().get_max_connections();
                (pool.size(), pool.num_idle(), most)
            }
            #[cfg(feature = "sqlite")]
            DbBackend::Sqlite => {
                let pool = self.db.get_sqlite_connection_pool();
                let most = pool.options().get_max_connections();
                (pool.size(), pool.num_idle(), most)
            }
            _ => return None,
        };
        let starved = match error {
            Some(error) => matches!(
                error
                    .cause()
                    .and_then(|cause| cause.downcast_ref::<DbErr>()),
                Some(DbErr::ConnectionAcquire(_))
            ),
            None => size >= most && idle == 0,
        };
        starved.then_some(most)
    }

    // What only this database has, made by the instance that is first, and read once.
    pub(super) async fn token(&self) -> Result<ExactText> {
        let token = self.token.get_or_try_init(|| async {
            let read = || async {
                let row = StoreEntity::find().one(&self.db).await?;
                Ok::<_, DbErr>(row.map(|row| row.token))
            };
            if let Some(token) = read().await? {
                return Ok(token);
            }
            let row = store_entity::ActiveModel {
                id: Set(1),
                token: Set(JobId::random()?.to_string().into()),
            };
            let insert = || StoreEntity::insert(row.clone()).exec_without_returning(&self.db);
            // Another instance may have been first, and then this one fails.
            let inserted = retried(insert).await;
            match read().await? {
                Some(token) => Ok(token),
                None => {
                    inserted?;
                    Err(ApiError::internal("the job store has lost its token"))
                }
            }
        });
        token.await.cloned()
    }

    // Adds a new job through the caller's transaction; `false` if that is a transaction of another
    // database, into which nothing is written. Where that one has no table, the statement fails,
    // and PostgreSQL gives up the transaction with it.
    pub(super) async fn add_in(
        &self,
        transaction: &DatabaseTransaction,
        job: NewJob,
    ) -> Result<bool> {
        let token = self.token().await?;
        // Selected from the token's table, so that there is a row only where the token is.
        let (columns, values) = row(transaction.get_database_backend(), job);
        let row = Query::select()
            .exprs(values)
            .from(StoreEntity)
            .and_where(store_entity::Column::Token.eq(token))
            .to_owned();
        let mut insert = Query::insert();
        insert.into_table(Entity).columns(columns);
        let insert = insert
            .select_from(row)
            .map_err(|error| ApiError::internal(error.to_string()))?
            .to_owned();
        // The one thing done with the caller's transaction, so that it may be abandoned at any
        // `await`. No savepoint: SeaORM rolls back the whole transaction if the start of one is
        // dropped.
        match transaction.execute(&insert).await {
            Ok(done) => Ok(done.rows_affected() == 1),
            Err(error) if no_table(&error) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

// Every time that is compared with now, and every one written from it, is the database server's.
impl JobStore for DatabaseStore {
    async fn add(&self, job: NewJob) -> Result<()> {
        let (columns, values) = row(self.db.get_database_backend(), job);
        let mut insert = Query::insert();
        insert.into_table(Entity).columns(columns);
        let insert = insert
            .values(values)
            .map_err(|error| ApiError::internal(error.to_string()))?
            .to_owned();
        retried(|| self.db.execute(&insert)).await?;
        Ok(())
    }

    async fn get(&self, id: JobId) -> Result<Option<Job>> {
        let found = Entity::find().filter(Column::Id.eq(key(id)));
        Ok(found.one(&self.db).await?.and_then(job))
    }

    // Only the front of the queue is read, expired or not: a statement that left the expired ones
    // out would walk over every one of them. Those in the way of others are marked here.
    async fn due(&self, name: &str, limit: usize) -> Result<Vec<Job>> {
        let rows = Entity::find()
            .filter(Column::Name.eq(ExactText::from(name)))
            .filter(Expr::col(Column::ReadyAt).lte(self.now()))
            .filter(Column::State.eq(ExactText::from(PENDING)))
            .order_by_asc(Column::ReadyAt)
            .limit(limit as u64)
            .expr_as(self.now(), "looked_at")
            .into_model::<Front>()
            .all(&self.db)
            .await?;
        let full = rows.len() >= limit;
        let (expired, live): (Vec<_>, Vec<_>) = rows
            .into_iter()
            .partition(|front| front.job.expires_at <= front.looked_at);
        let mut jobs: Vec<Job> = Vec::new();
        // Where the front is all there is, nothing is behind them.
        if full && !expired.is_empty() {
            let ids = expired.iter().map(|front| front.job.id.clone());
            let update = Entity::update_many()
                .filter(Column::Id.is_in(ids))
                .filter(Column::State.eq(ExactText::from(PENDING)))
                .filter(Expr::col(Column::ReadyAt).lte(self.now()))
                .filter(Expr::col(Column::ExpiresAt).lte(self.now()));
            let update = close(update, FAILED);
            let done = retried(|| update.clone().exec(&self.db)).await?;
            // None where another was faster.
            if done.rows_affected > 0 {
                jobs.extend(expired.into_iter().filter_map(|front| {
                    let state = JobState::Failed;
                    job(front.job).map(|job| Job { state, ..job })
                }));
            }
        }
        jobs.extend(live.into_iter().filter_map(|front| job(front.job)));
        Ok(jobs)
    }

    async fn claim(&self, id: JobId, owner: &str, lease: Duration) -> Result<bool> {
        let update = pending(id)
            .filter(Column::Owner.is_null())
            .filter(Expr::col(Column::ReadyAt).lte(self.now()))
            .filter(Expr::col(Column::ExpiresAt).gt(self.now()))
            .col_expr(Column::Owner, Expr::value(ExactText::from(owner)))
            .col_expr(Column::ReadyAt, self.later(lease))
            .col_expr(Column::Attempts, Expr::col(Column::Attempts).add(1));
        self.one(update).await
    }

    async fn renew(&self, id: JobId, owner: &str, lease: Duration) -> Result<bool> {
        let update = claimed(id, owner).col_expr(Column::ReadyAt, self.later(lease));
        self.one(update).await
    }

    async fn take_over(&self, id: JobId, from: &str, to: &str, lease: Duration) -> Result<bool> {
        let update = claimed(id, from)
            .filter(Expr::col(Column::ReadyAt).lte(self.now()))
            .col_expr(Column::Owner, Expr::value(ExactText::from(to)))
            .col_expr(Column::ReadyAt, self.later(lease));
        self.one(update).await
    }

    async fn finish(&self, id: JobId, owner: &str, result: String) -> Result<bool> {
        let result = Expr::value(Value::String(result));
        let update = close(claimed(id, owner), SUCCEEDED).col_expr(Column::Result, result);
        self.one(update).await
    }

    async fn release(&self, id: JobId, owner: &str, delay: Duration) -> Result<bool> {
        let update = claimed(id, owner)
            .col_expr(Column::Owner, Expr::value(None::<ExactText>))
            .col_expr(Column::ReadyAt, self.later(delay));
        self.one(update).await
    }

    async fn fail(&self, id: JobId, owner: &str, why: Option<String>) -> Result<bool> {
        let why = Expr::value(why.map(Value::String));
        let update = close(claimed(id, owner), FAILED).col_expr(Column::Result, why);
        self.one(update).await
    }

    async fn fail_expiring(&self, id: JobId, owner: &str, within: Duration) -> Result<bool> {
        let expiring = Expr::col(Column::ExpiresAt).lte(self.later(within));
        self.one(close(claimed(id, owner).filter(expiring), FAILED))
            .await
    }

    async fn cancel(&self, id: JobId) -> Result<bool> {
        self.one(close(pending(id), CANCELLED)).await
    }

    async fn overdue(&self, limit: usize) -> Result<Vec<Job>> {
        let rows = Entity::find()
            .filter(Expr::col(Column::PendingExpiry).lte(self.now()))
            .filter(Expr::col(Column::ReadyAt).lte(self.now()))
            .filter(Column::State.eq(ExactText::from(PENDING)))
            .order_by_asc(Column::PendingExpiry)
            .limit(limit as u64)
            .all(&self.db)
            .await?;
        Ok(rows.into_iter().filter_map(job).collect())
    }

    async fn expire(&self, id: JobId) -> Result<bool> {
        let update = pending(id)
            .filter(Expr::col(Column::ReadyAt).lte(self.now()))
            .filter(Expr::col(Column::ExpiresAt).lte(self.now()));
        self.one(close(update, FAILED)).await
    }

    // A small part at a time, so that no claim and no new job waits long for it.
    async fn remove(&self) -> Result<u64> {
        loop {
            let found: Vec<ExactText> = Entity::find()
                .select_only()
                .column(Column::Id)
                .filter(Column::ReadyAt.gte(FINISHED))
                .filter(Expr::col(Column::ReadyAt).lte(self.now().add(FINISHED)))
                .order_by_asc(Column::ReadyAt)
                .limit(REMOVED)
                .into_tuple()
                .all(&self.db)
                .await?;
            if found.is_empty() {
                return Ok(0);
            }
            let delete = Entity::delete_many().filter(Column::Id.is_in(found));
            let done = retried(|| delete.clone().exec(&self.db)).await?;
            // None where another instance was faster: there may be more behind those.
            if done.rows_affected > 0 {
                return Ok(done.rows_affected);
            }
        }
    }
}
