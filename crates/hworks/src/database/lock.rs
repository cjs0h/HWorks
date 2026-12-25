//! The session the schema work is done on, holding one lock for each database, so that instances
//! that start together work one at a time. It is one connection from the first statement to the
//! last, on which none of the application's pool hooks run. On PostgreSQL, MySQL and MariaDB the
//! lock is that session's own: losing the session loses both, and work that the server goes on
//! with after a start gave up keeps the lock until it ends. SQLite's lock is on a file beside the
//! database. A PostgreSQL pooler in transaction mode lends a session's backend to others between
//! its transactions, so each transaction of the schema work checks that it has the lock.

use std::fs::File;
use std::future::Future;
use std::time::{Duration, Instant};

#[cfg(any(feature = "postgres", feature = "mysql"))]
use sea_orm::QueryResult;
use sea_orm::{
    ConnectionTrait, DbBackend, DbErr, ExecResult, RuntimeErr, Statement, TransactionTrait, sqlx,
};

use super::Db;

const RETRY: Duration = Duration::from_millis(200);
// How often a start that waits says so.
const SAY_AGAIN: Duration = Duration::from_secs(30);

// No server listens here: a pool pointed at it keeps the session it has and gets no other.
#[cfg(any(feature = "postgres", feature = "mysql"))]
const NOWHERE: &str = "/hworks-opens-no-second-schema-session";

// PostgreSQL's advisory locks have numbers: this one is "hworks".
#[cfg(feature = "postgres")]
const KEY: i64 = 0x6877_6f72_6b73;

// The backends that hold the lock of the number in the parameter, which is not negative. Its
// halves are compared as they are: putting `pg_locks`' together overflows for numbers of other
// programs.
#[cfg(feature = "postgres")]
macro_rules! holders {
    ($parameter:literal) => {
        concat!(
            "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND objsubid = 1 AND \
             classid::bigint = ($",
            $parameter,
            "::bigint >> 32) AND objid::bigint = ($",
            $parameter,
            "::bigint & 4294967295)"
        )
    };
}

// Takes the lock, and one of a number of this start's own beside it. Not on a backend that has
// the lock already, which a pooler may lend: PostgreSQL would give it a second time.
#[cfg(feature = "postgres")]
const TAKE_PG: &str = concat!(
    "SELECT CASE WHEN EXISTS (",
    holders!("1"),
    " AND pid = pg_backend_pid()) THEN NULL WHEN pg_try_advisory_lock($1) THEN \
     CASE WHEN pg_try_advisory_lock($2) THEN pg_backend_pid() END END"
);

#[cfg(feature = "postgres")]
const MINE: &str = concat!(
    "SELECT EXISTS (",
    holders!("1"),
    " AND pid = pg_backend_pid())"
);

// Only on the backend that took them: the lock on another is another start's.
#[cfg(feature = "postgres")]
const UNLOCK: &str = concat!(
    "SELECT CASE WHEN EXISTS (",
    holders!("2"),
    " AND pid = pg_backend_pid()) THEN \
     pg_advisory_unlock($1)::int + pg_advisory_unlock($2)::int = 2 ELSE false END"
);

#[cfg(feature = "postgres")]
const END: &str = concat!(
    "SELECT pg_terminate_backend(pid) FROM (",
    holders!("1"),
    ") holder"
);

#[cfg(feature = "postgres")]
const HOLDER_PG: &str = concat!(
    holders!("1"),
    " AND granted AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
     LIMIT 1"
);

#[cfg(feature = "postgres")]
const POOLED: &str = "this transaction's backend does not hold the schema lock, as behind a \
     pooler in transaction mode, so it does no schema work: run `cargo hworks migrate` against \
     the server itself, or connect through the pooler's session mode";

// PostgreSQL then ends the session of a peer that no longer answers, which frees the lock of a
// machine that vanished, and never that of a session idle between statements.
#[cfg(feature = "postgres")]
const LIMITS: &str = "SELECT set_config(name, CASE name WHEN 'tcp_keepalives_idle' THEN '30' \
     WHEN 'tcp_keepalives_interval' THEN '10' WHEN 'tcp_keepalives_count' THEN '6' ELSE '0' END, \
     false) FROM pg_settings WHERE name IN ('tcp_keepalives_idle', 'tcp_keepalives_interval', \
     'tcp_keepalives_count', 'idle_session_timeout')";

// MySQL's locks are the server's, not one database's, so the name says which.
#[cfg(feature = "mysql")]
macro_rules! name {
    () => {
        "LEFT(CONCAT('hworks:', COALESCE(DATABASE(), '')), 64)"
    };
}

#[cfg(feature = "mysql")]
const TAKE_MYSQL: &str = concat!("SELECT GET_LOCK(", name!(), ", 0)");

#[cfg(feature = "mysql")]
const HOLDER_MYSQL: &str = concat!("SELECT CAST(IS_USED_LOCK(", name!(), ") AS SIGNED)");

// The longest `wait_timeout` that MySQL takes on every system.
#[cfg(feature = "mysql")]
const LONGEST: u64 = 2_147_483;

// The PostgreSQL backend that took the lock.
#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "postgres"), allow(dead_code))]
struct Owner {
    pid: i32,
    // The number of the second lock it took, which a transaction of the schema work must find.
    token: i64,
}

tokio::task_local! {
    static OWNER: Owner;
}

pub(super) struct Session {
    pub(super) db: Db,
    // Whether `db` is a pool of its own, to be closed.
    own: bool,
    // SQLite's lock. A database in memory needs none.
    file: Option<File>,
    // A database in memory is in the application's own connections: all but the one the work is
    // done on are held.
    #[cfg(feature = "sqlite")]
    #[allow(dead_code)] // never read: they are only kept
    held: Vec<sqlx::pool::PoolConnection<sqlx::Sqlite>>,
    owner: Option<Owner>,
}

impl Session {
    /// Opens the session for the schema work of `pool`'s database and waits for the lock. While
    /// another holds it, `waiting` is told who, at once and then every 30 seconds. MySQL and
    /// MariaDB end the session after `idle` without a statement.
    pub(super) async fn lock(
        pool: &Db,
        idle: Duration,
        mut waiting: impl FnMut(&str),
    ) -> Result<Self, DbErr> {
        let mut session = Self::open(pool, idle).await?;
        let mut said: Option<Instant> = None;
        // Asked again and again: a waiting call would hold a snapshot, which PostgreSQL's
        // CREATE INDEX CONCURRENTLY waits for.
        while !session.take().await? {
            if said.is_none_or(|said| said.elapsed() >= SAY_AGAIN) {
                said = Some(Instant::now());
                waiting(&session.holder().await?);
            }
            tokio::time::sleep(RETRY).await;
        }
        Ok(session)
    }

    // A pool of one connection, or for a database in memory the application's own.
    #[allow(unused_variables)] // without MySQL
    async fn open(pool: &Db, idle: Duration) -> Result<Self, DbErr> {
        #[allow(unreachable_patterns)] // with all three features
        Ok(match pool.get_database_backend() {
            #[cfg(feature = "postgres")]
            DbBackend::Postgres => {
                let one = one_connection(pool.get_postgres_connection_pool()).await?;
                one.set_connect_options((*one.connect_options()).clone().socket(NOWHERE));
                let session =
                    Self::on(sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(one));
                session.db.execute_unprepared(LIMITS).await?;
                session
            }
            #[cfg(feature = "mysql")]
            DbBackend::MySql => {
                let one = one_connection(pool.get_mysql_connection_pool()).await?;
                one.set_connect_options((*one.connect_options()).clone().socket(NOWHERE));
                let session = Self::on(sea_orm::SqlxMySqlConnector::from_sqlx_mysql_pool(one));
                let limit = Statement::from_sql_and_values(
                    DbBackend::MySql,
                    "SET SESSION wait_timeout = ?",
                    [idle.as_secs().min(LONGEST).into()],
                );
                session.db.execute_raw(limit).await?;
                session
            }
            #[cfg(feature = "sqlite")]
            DbBackend::Sqlite => {
                let connections = pool.get_sqlite_connection_pool();
                match lock_file(pool).await? {
                    Some(file) => {
                        let one = one_connection(connections).await?;
                        let db = sea_orm::SqlxSqliteConnector::from_sqlx_sqlite_pool(one);
                        Self {
                            file: Some(file),
                            ..Self::on(db)
                        }
                    }
                    None => {
                        let mut held = Vec::new();
                        for _ in 1..connections.options().get_max_connections() {
                            held.push(connections.acquire().await.map_err(pool_error)?);
                        }
                        Self {
                            own: false,
                            held,
                            ..Self::on(pool.clone())
                        }
                    }
                }
            }
            other => {
                return Err(DbErr::Custom(format!(
                    "no schema lock for {}",
                    other.as_str()
                )));
            }
        })
    }

    fn on(db: Db) -> Self {
        Self {
            db,
            own: true,
            file: None,
            #[cfg(feature = "sqlite")]
            held: Vec::new(),
            owner: None,
        }
    }

    async fn take(&mut self) -> Result<bool, DbErr> {
        #[allow(unreachable_patterns)] // with all three features
        match self.db.get_database_backend() {
            #[cfg(feature = "postgres")]
            DbBackend::Postgres => {
                let random = getrandom::u64()
                    .map_err(|error| DbErr::Custom(format!("no random number: {error}")))?;
                let token = (random >> 1) as i64;
                let ask = Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    TAKE_PG,
                    [KEY.into(), token.into()],
                );
                let pid: Option<i32> = self.answer(ask).await?.try_get_by_index(0)?;
                self.owner = pid.map(|pid| Owner { pid, token });
                Ok(pid.is_some())
            }
            #[cfg(feature = "mysql")]
            DbBackend::MySql => {
                let ask = Statement::from_string(DbBackend::MySql, TAKE_MYSQL);
                let taken: Option<i64> = self.answer(ask).await?.try_get_by_index(0)?;
                taken
                    .map(|taken| taken == 1)
                    .ok_or_else(|| DbErr::Custom("GET_LOCK failed".to_owned()))
            }
            _ => match self.file.as_ref().map(File::try_lock) {
                None | Some(Ok(())) => Ok(true),
                Some(Err(std::fs::TryLockError::WouldBlock)) => Ok(false),
                Some(Err(std::fs::TryLockError::Error(error))) => Err(DbErr::Custom(format!(
                    "cannot lock the file beside the database: {error}"
                ))),
            },
        }
    }

    // Who holds the lock and what ends that, for a start that waits to say.
    async fn holder(&self) -> Result<String, DbErr> {
        #[allow(unreachable_patterns)] // with all three features
        match self.db.get_database_backend() {
            #[cfg(feature = "postgres")]
            DbBackend::Postgres => {
                let ask =
                    Statement::from_sql_and_values(DbBackend::Postgres, HOLDER_PG, [KEY.into()]);
                let Some(row) = self.db.query_one_raw(ask).await? else {
                    return Ok(String::new());
                };
                let pid: i32 = row.try_get_by_index(0)?;
                Ok(format!(
                    " (backend pid {pid} holds the lock: if that instance is stuck, end it with \
                     `SELECT pg_terminate_backend({pid})`)"
                ))
            }
            #[cfg(feature = "mysql")]
            DbBackend::MySql => {
                let ask = Statement::from_string(DbBackend::MySql, HOLDER_MYSQL);
                let id: Option<i64> = self.answer(ask).await?.try_get_by_index(0)?;
                Ok(id.map_or_else(String::new, |id| {
                    format!(
                        " (connection id {id} holds the lock: if that instance is stuck, end it \
                         with `KILL {id}`)"
                    )
                }))
            }
            _ => Ok(
                " (another process holds the lock file beside the database: if it is \
                     stuck, stop it)"
                    .to_owned(),
            ),
        }
    }

    #[cfg(any(feature = "postgres", feature = "mysql"))]
    async fn answer(&self, question: Statement) -> Result<QueryResult, DbErr> {
        let row = self.db.query_one_raw(question).await?;
        row.ok_or_else(|| DbErr::Custom("the database gave no answer".to_owned()))
    }

    /// Runs `work`, in which `check` asks about this session's lock.
    pub(super) fn run<F: Future>(&self, work: F) -> impl Future<Output = F::Output> {
        let owner = self.owner;
        async move {
            match owner {
                Some(owner) => OWNER.scope(owner, work).await,
                None => work.await,
            }
        }
    }

    /// Gives the lock back. A PostgreSQL backend that a pooler keeps from this session is ended,
    /// through `app`'s connections. One of a `lost` session is left to end by itself, after any
    /// work it still does.
    #[allow(unused_variables, unused_mut)] // without PostgreSQL
    pub(super) async fn release(self, app: &Db, lost: bool) -> Result<(), DbErr> {
        let mut released = Ok(());
        #[cfg(feature = "postgres")]
        if let Some(owner) = self.owner.filter(|_| !lost) {
            let unlock = Statement::from_sql_and_values(
                DbBackend::Postgres,
                UNLOCK,
                [KEY.into(), owner.token.into()],
            );
            let answer = self.db.query_one_raw(unlock).await.ok().flatten();
            if !answer.is_some_and(|row| row.try_get_by_index(0).unwrap_or(false)) {
                released = end_holder(app, owner).await;
            }
        }
        // MySQL's lock ends with the session, SQLite's with the file.
        if self.own {
            let _ = self.db.close().await;
        }
        released
    }
}

/// Stops unless `conn`, a transaction of the schema work, is on the backend that took the
/// PostgreSQL lock.
pub(super) async fn check<C: ConnectionTrait>(conn: &C) -> Result<(), DbErr> {
    let Ok(owner) = OWNER.try_with(|owner| *owner) else {
        return Ok(());
    };
    #[cfg(feature = "postgres")]
    {
        let mine = Statement::from_sql_and_values(DbBackend::Postgres, MINE, [owner.token.into()]);
        if let Some(row) = conn.query_one_raw(mine).await?
            && row.try_get_by_index::<bool>(0)?
        {
            return Ok(());
        }
        Err(DbErr::Custom(POOLED.to_owned()))
    }
    #[cfg(not(feature = "postgres"))]
    {
        let _ = (conn, owner);
        Ok(())
    }
}

/// As `check`, in a transaction of its own, for work that runs in none.
pub(super) async fn check_apart(db: &Db) -> Result<(), DbErr> {
    let txn = db.begin().await?;
    check(&txn).await?;
    txn.commit().await
}

/// Runs a statement of the schema work, on PostgreSQL in a transaction that first checks the
/// lock.
pub(super) async fn execute(db: &Db, statement: Statement) -> Result<ExecResult, DbErr> {
    if OWNER.try_with(|_| ()).is_err() {
        return db.execute_raw(statement).await;
    }
    let txn = db.begin().await?;
    check(&txn).await?;
    let done = txn.execute_raw(statement).await?;
    txn.commit().await?;
    Ok(done)
}

// A pool of one connection, set up as `pool` is whatever its size, and never replaced. None of
// the application's hooks runs on it once it is open: one that resets a session would drop the
// lock.
async fn one_connection<D: sqlx::Database>(pool: &sqlx::Pool<D>) -> Result<sqlx::Pool<D>, DbErr> {
    let options = pool.options().clone().max_connections(1).min_connections(0);
    options
        .idle_timeout(None)
        .max_lifetime(None)
        .before_acquire(|_, _| Box::pin(std::future::ready(Ok(true))))
        .after_release(|_, _| Box::pin(std::future::ready(Ok(true))))
        .connect_with((*pool.connect_options()).clone())
        .await
        .map_err(pool_error)
}

fn pool_error(error: sqlx::Error) -> DbErr {
    DbErr::Conn(RuntimeErr::SqlxError(error.into()))
}

// Ends the backend that took the lock, which this session cannot reach to give it back.
#[cfg(feature = "postgres")]
async fn end_holder(app: &Db, owner: Owner) -> Result<(), DbErr> {
    let ask = |sql| Statement::from_sql_and_values(DbBackend::Postgres, sql, [owner.token.into()]);
    let ended = app.query_all_raw(ask(END)).await;
    // A backend goes once it has read the signal.
    for _ in 0..20 {
        if let Ok(None) = app.query_one_raw(ask(holders!("1"))).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let pid = owner.pid;
    let why = ended
        .err()
        .map_or_else(String::new, |error| format!(" ({error})"));
    Err(DbErr::Custom(format!(
        "backend {pid} still holds the schema lock and could not be ended: end it with `SELECT \
         pg_terminate_backend({pid})`{why}"
    )))
}

#[cfg(feature = "sqlite")]
async fn lock_file(db: &Db) -> Result<Option<File>, DbErr> {
    let list = Statement::from_string(DbBackend::Sqlite, "PRAGMA database_list");
    let mut path = String::new();
    for row in db.query_all_raw(list).await? {
        if row.try_get_by_index::<String>(1)? == "main" {
            path = row.try_get_by_index(2)?;
        }
    }
    // In memory, or a temporary file: only the application's connections have such a database.
    if path.is_empty() {
        return Ok(None);
    }
    path.push_str(".hworks-lock");
    // The messages leave out the path, which is the URL's.
    let cannot = |why: &dyn std::fmt::Display| {
        DbErr::Custom(format!(
            "cannot open the lock file beside the database: {why}"
        ))
    };
    // A link is not followed: it could make or hold a file anywhere.
    let link = || std::path::Path::new(&path).is_symlink();
    let linked = "it is a link: remove it";
    if cfg!(not(unix)) && link() {
        return Err(cannot(&linked));
    }
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
    options.open(&path).map(Some).map_err(|error| {
        if link() {
            cannot(&linked)
        } else {
            cannot(&error)
        }
    })
}

#[cfg(all(test, feature = "postgres"))]
mod tests {
    use std::time::Duration;

    use sea_orm::{ConnectOptions, ConnectionTrait, Database, DbBackend, Statement};

    use super::{Db, Owner, Session, check_apart, end_holder};

    // One connection, so that what is set on it stays.
    async fn one(url: &str) -> Db {
        let mut options = ConnectOptions::new(url);
        options.max_connections(1);
        Database::connect(options).await.unwrap()
    }

    // `pg_locks` shows the locks of the whole server, and some programs number theirs below zero.
    #[tokio::test]
    #[ignore = "needs a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
    async fn another_programs_lock_numbers_are_not_in_the_way() {
        let url = std::env::var("HWORKS_TEST_POSTGRES_URL").unwrap();
        let (other, pool) = (one(&url).await, one(&url).await);
        other
            .execute_unprepared("SELECT pg_advisory_lock(-1)")
            .await
            .unwrap();
        // With the schema lock free, the question about its holder looks at every lock there is.
        let idle = Duration::from_secs(60);
        let session = Session::open(&pool, idle).await.unwrap();
        session.holder().await.unwrap();
        session.release(&pool, false).await.unwrap();
        let session = Session::lock(&pool, idle, |_| {}).await.unwrap();
        session.run(check_apart(&session.db)).await.unwrap();
        session.release(&pool, false).await.unwrap();
    }

    // As where the pooler's connections belong to another user than the application's.
    #[tokio::test]
    #[ignore = "needs a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
    async fn a_holder_that_cannot_be_ended_is_named() {
        let url = std::env::var("HWORKS_TEST_POSTGRES_URL").unwrap();
        let (holder, other) = (one(&url).await, one(&url).await);
        let token = (getrandom::u64().unwrap() >> 1) as i64;
        let take = Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT pg_backend_pid() FROM (SELECT pg_advisory_lock($1)) taken",
            [token.into()],
        );
        let row = holder.query_one_raw(take).await.unwrap().unwrap();
        let pid: i32 = row.try_get_by_index(0).unwrap();
        let owner = Owner { pid, token };
        // A role that may not end the backend of the test server's user.
        other
            .execute_unprepared("SET ROLE pg_monitor")
            .await
            .unwrap();
        let refused = end_holder(&other, owner).await.unwrap_err().to_string();
        for part in [
            format!("backend {pid} still holds the schema lock"),
            format!("end it with `SELECT pg_terminate_backend({pid})`"),
        ] {
            assert!(refused.contains(&part), "{refused}");
        }
        other.execute_unprepared("RESET ROLE").await.unwrap();
        end_holder(&other, owner).await.unwrap();
        let free = Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT pg_try_advisory_lock($1)",
            [token.into()],
        );
        let row = other.query_one_raw(free).await.unwrap().unwrap();
        assert!(row.try_get_by_index::<bool>(0).unwrap());
    }
}
