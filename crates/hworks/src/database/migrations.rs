//! What `App::migrations` keeps of its migrator, and how its migrations are applied: each in a
//! transaction, unless its `use_transaction` says `Some(false)`.

use std::marker::PhantomData;

use futures_util::future::BoxFuture;
use sea_orm::sea_query::{Alias, Order, Query};
use sea_orm::{ConnectionTrait, DbBackend, DbErr, DynIden, Statement, TransactionTrait};
use sea_orm_migration::{
    MigrationName, MigrationTrait, MigratorTrait, SchemaManager, SchemaManagerConnection,
};

use super::{Db, lock};
use crate::log;

type Asked<T> = for<'a> fn(&'a Db) -> BoxFuture<'a, Result<T, DbErr>>;

#[derive(Clone, Copy)]
pub(super) struct Migrations {
    /// Compares the database's record of applied migrations with the migrator's.
    pub(super) status: Asked<Status>,
    /// Makes the table of that record.
    pub(super) install: Asked<()>,
    /// Applies the first pending one, given its name.
    pub(super) next: for<'a> fn(&'a Db, &'a str) -> BoxFuture<'a, Result<(), DbErr>>,
}

pub(super) struct Status {
    /// The migrator's that are not applied, in their order.
    pub(super) pending: Vec<String>,
    /// Applied ones that the migrator does not have, as after a release is rolled back.
    pub(super) unknown: Vec<String>,
}

impl Migrations {
    pub(super) fn of<M: MigratorTrait + 'static>() -> Self {
        Self {
            status: status::<M>,
            install: install::<M>,
            next: next::<M>,
        }
    }
}

// Read here, as SeaORM's own reading refuses a database that has a migration it does not know.
fn status<M: MigratorTrait + 'static>(db: &Db) -> BoxFuture<'_, Result<Status, DbErr>> {
    Box::pin(async move {
        let table = M::migration_table_name();
        let mut applied = Vec::new();
        if SchemaManager::new(db).has_table(table.to_string()).await? {
            let query = Query::select()
                .column(Alias::new("version"))
                .from(table)
                .order_by(Alias::new("version"), Order::Asc)
                .to_owned();
            for row in db.query_all(&query).await? {
                applied.push(row.try_get::<String>("", "version")?);
            }
        }
        let mut pending: Vec<String> = M::migrations()
            .iter()
            .map(|migration| migration.name().to_owned())
            .collect();
        let unknown = applied
            .iter()
            .filter(|name| !pending.contains(name))
            .cloned()
            .collect();
        pending.retain(|name| !applied.contains(name));
        Ok(Status { pending, unknown })
    })
}

// SeaORM would make the table outside a transaction, where the lock cannot be checked.
fn install<M: MigratorTrait + 'static>(db: &Db) -> BoxFuture<'_, Result<(), DbErr>> {
    Box::pin(async move {
        let txn = db.begin().await?;
        lock::check(&txn).await?;
        M::install(&txn).await?;
        txn.commit().await
    })
}

tokio::task_local! {
    // How SQLite's foreign keys stand in a run of a migration; not set where the application
    // has them off.
    static KEYS: Keys;
}

#[derive(Clone, Copy, PartialEq)]
enum Keys {
    // On: a run that drops or replaces a table is rolled back.
    Act,
    // Off, and checked before the commit.
    Checked,
}

// What such a run is rolled back with.
const AGAIN: &str = "hworks: a table was dropped or replaced";

fn next<'a, M: MigratorTrait + 'static>(
    db: &'a Db,
    name: &'a str,
) -> BoxFuture<'a, Result<(), DbErr>> {
    Box::pin(async move {
        // One that opts out runs as SeaORM runs it, on the one session and in no transaction.
        let opted_out = M::migrations()
            .iter()
            .any(|m| m.name() == name && m.use_transaction() == Some(false));
        if opted_out {
            lock::check_apart(db).await?;
            return M::up(db, Some(1)).await;
        }
        if db.get_database_backend() != DbBackend::Sqlite {
            return InTransactions::<M>::up(db, Some(1)).await;
        }
        let ask = Statement::from_string(DbBackend::Sqlite, "PRAGMA foreign_keys");
        let row = db.query_one_raw(ask).await?;
        if row.map(|row| row.try_get_by_index(0)).transpose()? != Some(1_i64) {
            return InTransactions::<M>::up(db, Some(1))
                .await
                .map_err(needs_none);
        }
        // With foreign keys on first, as on the other databases: rows that refer to a row
        // follow it, and none may be left referring to one that is not there.
        let done = KEYS
            .scope(Keys::Act, InTransactions::<M>::up(db, Some(1)))
            .await;
        let again = match &done {
            Err(DbErr::Custom(said)) if said == AGAIN => true,
            Err(error) => error.to_string().contains("FOREIGN KEY constraint failed"),
            Ok(()) => false,
        };
        if !again {
            return done.map_err(needs_none);
        }
        // Then as SQLite asks for a table to be rebuilt. The change of foreign keys does
        // nothing in a transaction, so it is made around it.
        log::info(&format!(
            "the migration `{name}` drops or replaces a table, or a foreign key refused it: it \
             was rolled back, and runs again with foreign keys off"
        ));
        db.execute_unprepared("PRAGMA foreign_keys = OFF").await?;
        let done = KEYS
            .scope(Keys::Checked, InTransactions::<M>::up(db, Some(1)))
            .await;
        db.execute_unprepared("PRAGMA foreign_keys = ON").await?;
        done.map_err(needs_none)
    })
}

// The migrator with each migration in a transaction.
struct InTransactions<M>(PhantomData<M>);

impl<M: MigratorTrait> MigratorTrait for InTransactions<M> {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        M::migrations()
            .into_iter()
            .map(|migration| {
                let record = M::migration_table_name().to_string();
                Box::new(InTransaction { migration, record }) as Box<dyn MigrationTrait>
            })
            .collect()
    }

    fn migration_table_name() -> DynIden {
        M::migration_table_name()
    }
}

struct InTransaction {
    migration: Box<dyn MigrationTrait>,
    // The table of applied migrations.
    record: String,
}

impl MigrationName for InTransaction {
    fn name(&self) -> &str {
        self.migration.name()
    }
}

#[async_trait::async_trait]
impl MigrationTrait for InTransaction {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        match db.get_database_backend() {
            DbBackend::Sqlite => self.on_sqlite(manager).await,
            DbBackend::MySql => self.on_mysql(manager).await,
            _ => {
                lock::check(db).await?;
                self.migration.up(manager).await
            }
        }
    }

    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }
}

impl InTransaction {
    async fn on_sqlite(&self, manager: &SchemaManager<'_>) -> Result<(), DbErr> {
        let db = manager.get_connection();
        // The write lock first: a transaction that has read cannot take it once another wrote.
        let write = format!("DELETE FROM \"{}\" WHERE 0", self.record);
        db.execute_unprepared(&write).await?;
        // A migration that rolls back with a statement of its own takes this table with it, and
        // the drop then fails before anything records the migration.
        db.execute_unprepared("CREATE TEMP TABLE hworks_migration (n)")
            .await?;
        let keys = KEYS.try_with(|keys| *keys).ok();
        let marked = match keys {
            Some(Keys::Act) => mark(db).await?,
            _ => Vec::new(),
        };
        let done = self.migration.up(manager).await;
        // Gone when the migration ended the transaction, and nothing is left to look at.
        let ended = db
            .execute_unprepared("DROP TABLE temp.hworks_migration")
            .await;
        if let Err(ended) = ended {
            return done.and(Err(ended));
        }
        if !unmark(db, &marked).await? {
            return Err(DbErr::Custom(AGAIN.to_owned()));
        }
        done?;
        if keys == Some(Keys::Checked) {
            references_hold(db, self.name()).await?;
        }
        Ok(())
    }

    // A change to the schema commits MySQL's transaction, and what the migration does with one
    // of its own after that fails.
    async fn on_mysql(&self, manager: &SchemaManager<'_>) -> Result<(), DbErr> {
        let done = self.migration.up(manager).await;
        // The rollback of a transaction that the migration dropped goes with the next statement,
        // which reports it.
        let after = manager.get_connection().execute_unprepared("DO 0").await;
        let after = after.map(drop);
        let said: String = [&done, &after]
            .into_iter()
            .filter_map(|result| result.as_ref().err())
            .map(DbErr::to_string)
            .collect();
        let ended = said.contains("_sqlx_savepoint_")
            || said.contains("after attempting to begin transaction");
        done.and(after).map_err(|error| {
            // A deadlock ends the transaction too.
            if !ended || said.contains("(40001)") {
                return error;
            }
            DbErr::Custom(format!(
                "on MySQL and MariaDB a change to the schema ends the transaction, so a \
                 migration that makes one and uses a transaction of its own needs \
                 `use_transaction` to return `Some(false)`. What this one changed in the schema \
                 stays: remove it before the next start ({error})"
            ))
        })
    }
}

// A trigger on each table, which goes with the table. SQLite can give a table that is made
// again the `rootpage` of the one dropped, so what `sqlite_master` says does not tell them
// apart.
async fn mark(db: &SchemaManagerConnection<'_>) -> Result<Vec<String>, DbErr> {
    let ask = Statement::from_string(
        DbBackend::Sqlite,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' \
         ESCAPE '\\' AND sql NOT LIKE 'CREATE VIRTUAL%'",
    );
    let mut tables = Vec::new();
    for row in db.query_all_raw(ask).await? {
        let table: String = row.try_get_by_index(0)?;
        let quoted = table.replace('"', "\"\"");
        db.execute_unprepared(&format!(
            "CREATE TEMP TRIGGER \"hworks_on_{quoted}\" BEFORE DELETE ON main.\"{quoted}\" \
             WHEN 0 BEGIN SELECT 1; END"
        ))
        .await?;
        tables.push(table);
    }
    Ok(tables)
}

// Takes the triggers off, and says whether each was still on the table it was made on.
async fn unmark(db: &SchemaManagerConnection<'_>, tables: &[String]) -> Result<bool, DbErr> {
    if tables.is_empty() {
        return Ok(true);
    }
    let ask = Statement::from_string(
        DbBackend::Sqlite,
        "SELECT COUNT(*) FROM sqlite_temp_master WHERE type = 'trigger' \
         AND name = 'hworks_on_' || tbl_name",
    );
    let left = db.query_one_raw(ask).await?;
    let left: Option<i64> = left.map(|row| row.try_get_by_index(0)).transpose()?;
    for table in tables {
        let quoted = table.replace('"', "\"\"");
        db.execute_unprepared(&format!(
            "DROP TRIGGER IF EXISTS temp.\"hworks_on_{quoted}\""
        ))
        .await?;
    }
    Ok(left == i64::try_from(tables.len()).ok())
}

// What SQLite says to a statement that cannot run in a transaction, or that ended this one.
fn needs_none(error: DbErr) -> DbErr {
    let said = error.to_string();
    let signs = [
        "within a transaction",
        "no transaction is active",
        "temp.hworks_migration",
    ];
    if !signs.iter().any(|sign| said.contains(sign)) {
        return error;
    }
    DbErr::Custom(format!(
        "on SQLite a migration runs in a transaction: one that runs VACUUM, or begins or ends a \
         transaction with a statement of its own, needs `use_transaction` to return \
         `Some(false)` ({said})"
    ))
}

// Foreign keys were off, so it is seen here that every row still refers to one that is there.
async fn references_hold(db: &SchemaManagerConnection<'_>, name: &str) -> Result<(), DbErr> {
    let ask = Statement::from_string(
        DbBackend::Sqlite,
        "SELECT DISTINCT \"table\", \"parent\" FROM pragma_foreign_key_check LIMIT 10",
    );
    let mut broken = Vec::new();
    for row in db.query_all_raw(ask).await? {
        let child: String = row.try_get_by_index(0)?;
        let parent: String = row.try_get_by_index(1)?;
        broken.push(format!("from `{child}` to `{parent}`"));
    }
    if broken.is_empty() {
        return Ok(());
    }
    Err(DbErr::Custom(format!(
        "the migration `{name}` was rolled back, as it would leave rows that refer to rows that \
         are not there ({}). Foreign keys are off in this run, as it drops or replaces a table \
         or a key refused it, so it deletes or updates dependent rows itself",
        broken.join(", ")
    )))
}
