// How a migration runs on SQLite: on one connection, in a transaction, so that it is applied
// whole or not at all. Foreign keys are on, and off in a second run of one that drops or rebuilds
// a table or that a key refuses, which checks them before it is committed.
#![cfg(feature = "sqlite")]

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use hworks::prelude::*;
use hworks::sea_orm::{ConnectOptions, Database, DbBackend, Statement};
use hworks::{Running, StartOptions};
use sea_orm_migration::prelude::*;

#[allow(unused)] // only some of it
mod databases;
use databases::{Engine, run};

// A parent with two children that go when it does.
const FAMILY: [&str; 4] = [
    "CREATE TABLE parent (id INTEGER PRIMARY KEY)",
    "CREATE TABLE child (parent INTEGER NOT NULL REFERENCES parent (id) ON DELETE CASCADE)",
    "INSERT INTO parent VALUES (1)",
    "INSERT INTO child VALUES (1), (1)",
];

// The way SQLite asks for a change that its `ALTER TABLE` cannot make.
const REBUILD: [&str; 6] = [
    "PRAGMA foreign_keys = OFF",
    "CREATE TABLE new_parent (id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT '')",
    "INSERT INTO new_parent (id) SELECT id FROM parent",
    "DROP TABLE parent",
    "ALTER TABLE new_parent RENAME TO parent",
    "PRAGMA foreign_keys = ON",
];

struct Named(&'static str, &'static [&'static str], Option<bool>);

impl MigrationName for Named {
    fn name(&self) -> &str {
        self.0
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Named {
    fn use_transaction(&self) -> Option<bool> {
        self.2
    }

    async fn up(&self, manager: &SchemaManager) -> std::result::Result<(), DbErr> {
        for sql in self.1 {
            manager.get_connection().execute_unprepared(sql).await?;
        }
        Ok(())
    }
}

macro_rules! migrator {
    ($name:ident, $($migration:expr),+) => {
        struct $name;

        #[async_trait::async_trait]
        impl MigratorTrait for $name {
            fn migrations() -> Vec<Box<dyn MigrationTrait>> {
                vec![$(Box::new($migration)),+]
            }
        }
    };
}

migrator!(Rebuild, Named("m_rebuild", &REBUILD, None));
migrator!(
    FamilyThenRebuild,
    Named("m_family", &FAMILY, None),
    Named("m_rebuild", &REBUILD, None)
);
// A rebuild that leaves the parent's row behind.
migrator!(
    Orphan,
    Named(
        "m_orphan",
        &[
            "CREATE TABLE extra (n INTEGER)",
            "CREATE TABLE new_parent (id INTEGER PRIMARY KEY)",
            "DROP TABLE parent",
            "ALTER TABLE new_parent RENAME TO parent",
        ],
        None
    )
);

// Two tenants, and an invoice of the first one.
const TENANTS: [&str; 4] = [
    "CREATE TABLE tenant (slug TEXT PRIMARY KEY, name TEXT NOT NULL)",
    "CREATE TABLE invoice (tenant TEXT NOT NULL REFERENCES tenant (slug) ON UPDATE CASCADE)",
    "INSERT INTO tenant VALUES ('acme', 'Alice'), ('acme-new', 'Bob')",
    "INSERT INTO invoice VALUES ('acme')",
];

// The second tenant takes the name of the first, who gets another.
struct Swap;

impl MigrationName for Swap {
    fn name(&self) -> &str {
        "m_swap"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Swap {
    async fn up(&self, manager: &SchemaManager) -> std::result::Result<(), DbErr> {
        for (from, to) in [("acme", "acme-old"), ("acme-new", "acme")] {
            rename(manager, from, to).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> std::result::Result<(), DbErr> {
        for (from, to) in [("acme", "acme-new"), ("acme-old", "acme")] {
            rename(manager, from, to).await?;
        }
        Ok(())
    }
}

async fn rename(
    manager: &SchemaManager<'_>,
    from: &str,
    to: &str,
) -> std::result::Result<(), DbErr> {
    let sql = format!("UPDATE tenant SET slug = '{to}' WHERE slug = '{from}'");
    manager.get_connection().execute_unprepared(&sql).await?;
    Ok(())
}

migrator!(Swapping, Swap);

// A rebuild by way of a copy, after which the table has the `rootpage` it had.
migrator!(
    Remade,
    Named(
        "m_remade",
        &[
            "CREATE TEMP TABLE kept AS SELECT id FROM parent",
            "DROP TABLE parent",
            "CREATE TABLE parent (id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT '')",
            "INSERT INTO parent (id) SELECT id FROM kept",
            "DROP TABLE temp.kept",
        ],
        None
    )
);
migrator!(Leaf, Named("m_leaf", &["DROP TABLE child"], None));
migrator!(Removing, Named("m_remove", &["DELETE FROM parent"], None));
// Only with the keys off does a child come before its parent.
const CHILD_FIRST: [&str; 2] = [
    "INSERT INTO child VALUES (2)",
    "INSERT INTO parent VALUES (2)",
];
migrator!(ChildFirst, Named("m_child_first", &CHILD_FIRST, None));
// A key that is looked at when the transaction commits.
migrator!(
    OrphanAtTheCommit,
    Named("m_child_first", &CHILD_FIRST, None),
    Named(
        "m_late",
        &[
            "CREATE TABLE late (p INTEGER REFERENCES parent (id) DEFERRABLE INITIALLY DEFERRED)",
            "INSERT INTO late VALUES (7)",
        ],
        None
    )
);
migrator!(
    Alone,
    Named("m_vacuum", &["VACUUM"], Some(false)),
    Named("m_rebuild", &REBUILD, Some(false))
);
migrator!(
    ThenCascade,
    Named("m_vacuum", &["VACUUM"], Some(false)),
    Named("m_rebuild", &REBUILD, Some(false)),
    Named("m_cascade", &["DELETE FROM parent"], Some(false))
);
migrator!(Vacuum, Named("m_own", &["VACUUM"], None));
migrator!(
    Begin,
    Named("m_own", &["BEGIN", "DELETE FROM child", "COMMIT"], None)
);
migrator!(
    Commit,
    Named("m_own", &["DELETE FROM child", "COMMIT"], None)
);
migrator!(
    RollBack,
    Named("m_own", &["DELETE FROM child", "ROLLBACK"], None)
);

async fn start(app: App) -> std::result::Result<Running, String> {
    let options = StartOptions {
        background: false,
        testing: false,
    };
    app.assemble()
        .start(options)
        .await
        .map_err(|error| error.to_string())
}

fn app<M: MigratorTrait + 'static>(url: &str) -> App {
    App::new()
        .without_discovery()
        .database(url)
        .migrations::<M>()
        .migrate_on_start()
}

async fn number(db: &Db, sql: &str) -> i64 {
    let statement = Statement::from_string(DbBackend::Sqlite, sql);
    let row = db.query_one_raw(statement).await.unwrap().unwrap();
    row.try_get_by_index(0).unwrap()
}

async fn has_table(db: &Db, table: &str) -> bool {
    let sql = format!("SELECT COUNT(*) FROM sqlite_master WHERE name = '{table}'");
    number(db, &sql).await == 1
}

async fn recorded(db: &Db, name: &str) -> bool {
    let sql = format!("SELECT COUNT(*) FROM seaql_migrations WHERE version = '{name}'");
    has_table(db, "seaql_migrations").await && number(db, &sql).await == 1
}

// A database with the family.
async fn family(url: &str) -> Db {
    let db = Database::connect(url).await.unwrap();
    for sql in FAMILY {
        db.execute_unprepared(sql).await.unwrap();
    }
    db
}

#[tokio::test]
async fn a_table_is_rebuilt_without_losing_the_rows_that_refer_to_it() {
    let mut wrong = Vec::new();
    for round in 0..30 {
        run(Engine::Sqlite, |url| {
            let wrong = &mut wrong;
            async move {
                let db = family(&url).await;
                let started = start(app::<Rebuild>(&url)).await.map(drop);
                let children = number(&db, "SELECT COUNT(*) FROM child").await;
                if started.is_err() || children != 2 {
                    wrong.push(format!("{round}: {children} children, {started:?}"));
                }
            }
        })
        .await;
    }
    assert!(wrong.is_empty(), "{} of 30: {wrong:#?}", wrong.len());
}

#[tokio::test]
async fn a_database_in_memory_is_rebuilt_whatever_the_size_of_its_pool() {
    for connections in [1, 4] {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options
            .max_connections(connections)
            .min_connections(connections);
        let app = App::new()
            .without_discovery()
            .database(options)
            .migrations::<FamilyThenRebuild>()
            .migrate_on_start();
        let running = start(app).await.unwrap();
        let db: Db = running.services().get().unwrap();
        assert_eq!(number(&db, "SELECT COUNT(*) FROM child").await, 2);
        assert_eq!(number(&db, "PRAGMA foreign_keys").await, 1);
    }
}

#[tokio::test]
async fn a_migration_that_leaves_rows_referring_to_none_is_rolled_back() {
    run(Engine::Sqlite, |url| async move {
        let db = family(&url).await;
        let error = start(app::<Orphan>(&url)).await.err().unwrap();
        for part in [
            "`m_orphan` was rolled back",
            "from `child` to `parent`",
            "Foreign keys are off in this run",
        ] {
            assert!(error.contains(part), "{error}");
        }
        assert_eq!(number(&db, "SELECT COUNT(*) FROM parent").await, 1);
        assert_eq!(number(&db, "SELECT COUNT(*) FROM child").await, 2);
        assert!(!has_table(&db, "extra").await && !has_table(&db, "new_parent").await);
        assert!(!recorded(&db, "m_orphan").await);

        // An application that turned foreign keys off has nothing checked.
        let mut options = ConnectOptions::new(url);
        options.map_sqlx_sqlite_opts(|options| options.foreign_keys(false));
        let off = App::new()
            .without_discovery()
            .database(options)
            .migrations::<Orphan>()
            .migrate_on_start();
        start(off).await.unwrap();
        assert!(recorded(&db, "m_orphan").await);
    })
    .await;
}

// Whose invoice it is.
async fn invoices_of(db: &Db, tenant: &str) -> i64 {
    let sql = format!(
        "SELECT COUNT(*) FROM invoice JOIN tenant ON tenant.slug = invoice.tenant \
         WHERE tenant.name = '{tenant}'"
    );
    number(db, &sql).await
}

async fn tenants(url: &str) -> Db {
    let db = Database::connect(url).await.unwrap();
    for sql in TENANTS {
        db.execute_unprepared(sql).await.unwrap();
    }
    db
}

#[tokio::test]
async fn a_swap_of_keys_leaves_each_invoice_with_its_tenant() {
    run(Engine::Sqlite, |url| async move {
        let db = tenants(&url).await;
        start(app::<Swapping>(&url)).await.unwrap();
        assert_eq!(invoices_of(&db, "Alice").await, 1);
        assert!(recorded(&db, "m_swap").await);
    })
    .await;
}

// As the application's own code takes it back: hworks only applies.
#[tokio::test]
async fn the_down_of_a_swap_leaves_each_invoice_with_its_tenant() {
    run(Engine::Sqlite, |url| async move {
        let db = tenants(&url).await;
        start(app::<Swapping>(&url)).await.unwrap();
        Swapping::down(&db, None).await.unwrap();
        assert_eq!(invoices_of(&db, "Alice").await, 1);
        assert!(!recorded(&db, "m_swap").await);
    })
    .await;
}

#[tokio::test]
async fn a_table_dropped_and_made_again_keeps_the_rows_that_refer_to_it() {
    run(Engine::Sqlite, |url| async move {
        let db = family(&url).await;
        start(app::<Remade>(&url)).await.unwrap();
        assert_eq!(number(&db, "SELECT COUNT(*) FROM child").await, 2);
        assert!(recorded(&db, "m_remade").await);
    })
    .await;
}

#[tokio::test]
async fn a_migration_drops_a_leaf_table() {
    run(Engine::Sqlite, |url| async move {
        let db = family(&url).await;
        start(app::<Leaf>(&url)).await.unwrap();
        assert!(!has_table(&db, "child").await && recorded(&db, "m_leaf").await);
        assert_eq!(number(&db, "SELECT COUNT(*) FROM parent").await, 1);
    })
    .await;
}

#[tokio::test]
async fn a_migration_that_deletes_parents_takes_their_children_with_them() {
    run(Engine::Sqlite, |url| async move {
        let db = family(&url).await;
        start(app::<Removing>(&url)).await.unwrap();
        assert_eq!(number(&db, "SELECT COUNT(*) FROM child").await, 0);
        assert!(recorded(&db, "m_remove").await);
    })
    .await;
}

#[tokio::test]
async fn a_migration_that_a_key_refuses_runs_again_with_the_keys_off() {
    run(Engine::Sqlite, |url| async move {
        let db = family(&url).await;
        start(app::<ChildFirst>(&url)).await.unwrap();
        assert_eq!(number(&db, "SELECT COUNT(*) FROM child").await, 3);
        assert!(recorded(&db, "m_child_first").await);

        // Refused at the commit, and by the check of the second run.
        let error = start(app::<OrphanAtTheCommit>(&url)).await.err().unwrap();
        assert!(error.contains("`m_late` was rolled back"), "{error}");
        assert!(!has_table(&db, "late").await && !recorded(&db, "m_late").await);
    })
    .await;
}

#[tokio::test]
async fn one_that_opts_out_runs_on_one_connection_and_in_no_transaction() {
    run(Engine::Sqlite, |url| async move {
        let db = family(&url).await;
        start(app::<Alone>(&url)).await.unwrap();
        assert_eq!(number(&db, "SELECT COUNT(*) FROM child").await, 2);
        // Foreign keys are on, as the connection has them: the children go with their parent.
        start(app::<ThenCascade>(&url)).await.unwrap();
        assert_eq!(number(&db, "SELECT COUNT(*) FROM child").await, 0);
    })
    .await;
}

// How one of the applications above is built for a database.
type Built = fn(&str) -> App;

#[tokio::test]
async fn a_statement_that_needs_no_transaction_is_explained() {
    // A migration that committed is recorded, so that it is not made again.
    let cases: [(Built, bool); 4] = [
        (app::<Vacuum>, false),
        (app::<Begin>, false),
        (app::<Commit>, true),
        (app::<RollBack>, false),
    ];
    for (app, committed) in cases {
        run(Engine::Sqlite, |url| async move {
            let db = family(&url).await;
            let error = start(app(&url)).await.err().unwrap_or_default();
            let advice = "`use_transaction` to return `Some(false)`";
            assert!(error.contains(advice), "{error}");
            assert_eq!(recorded(&db, "m_own").await, committed, "{error}");
        })
        .await;
    }
}

static READ: AtomicBool = AtomicBool::new(false);

struct ReadsThenWrites;

impl MigrationName for ReadsThenWrites {
    fn name(&self) -> &str {
        "m_reads_then_writes"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for ReadsThenWrites {
    async fn up(&self, manager: &SchemaManager) -> std::result::Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("SELECT * FROM child").await?;
        READ.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(500)).await;
        db.execute_unprepared("UPDATE parent SET id = id")
            .await
            .map(drop)
    }
}

migrator!(Reading, ReadsThenWrites);

// Another process of the application may write at any time.
#[tokio::test]
async fn a_migration_holds_the_write_lock_before_it_reads() {
    run(Engine::Sqlite, |url| async move {
        let db = family(&url).await;
        let started = tokio::spawn(start(app::<Reading>(&url)));
        while !READ.load(Ordering::SeqCst) {
            assert!(!started.is_finished());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        db.execute_unprepared("INSERT INTO child VALUES (1)")
            .await
            .unwrap();
        started.await.unwrap().unwrap();
    })
    .await;
}

// The rebuild and ten more on the account, a statement at a time.
const STEPS: [&str; 7] = [
    REBUILD[0],
    REBUILD[1],
    REBUILD[2],
    REBUILD[3],
    REBUILD[4],
    REBUILD[5],
    "UPDATE account SET credit = credit + 10",
];

struct Stepwise;

impl MigrationName for Stepwise {
    fn name(&self) -> &str {
        "m_stepwise"
    }
}

// The places a start passes: before each statement and after the last one, in the run with
// foreign keys on and in the one with them off.
const PLACES: usize = 2 * (STEPS.len() + 1);

static PASSED: AtomicUsize = AtomicUsize::new(0);

// At the place that the environment names, it says so and waits to be killed.
async fn pause() {
    let place = PASSED.fetch_add(1, Ordering::SeqCst);
    if std::env::var("HWORKS_KILL_AT").is_ok_and(|at| at == place.to_string()) {
        std::fs::write(std::env::var("HWORKS_MARKER").unwrap(), "").unwrap();
        std::future::pending::<()>().await;
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Stepwise {
    async fn up(&self, manager: &SchemaManager) -> std::result::Result<(), DbErr> {
        for sql in STEPS {
            pause().await;
            manager.get_connection().execute_unprepared(sql).await?;
            // So that a kill at any moment is likely to land between two.
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        pause().await;
        Ok(())
    }
}

migrator!(Killed, Stepwise);

// Whether the migration is there: all of it and its record, or none of them.
async fn applied(db: &Db) -> bool {
    let recorded = recorded(db, "m_stepwise").await;
    let credit = number(db, "SELECT credit FROM account").await;
    let column = "SELECT COUNT(*) FROM pragma_table_info('parent') WHERE name = 'name'";
    let rebuilt = number(db, column).await == 1;
    assert_eq!((credit == 110, rebuilt), (recorded, recorded), "{credit}");
    assert_eq!(number(db, "SELECT COUNT(*) FROM child").await, 2);
    recorded
}

#[tokio::test]
async fn a_start_killed_at_any_moment_leaves_the_migration_whole_or_not_begun() {
    const NAME: &str = "a_start_killed_at_any_moment_leaves_the_migration_whole_or_not_begun";
    if let Ok(url) = std::env::var("HWORKS_KILLED") {
        let _ = start(app::<Killed>(&url)).await;
        return;
    }
    for round in 0..30 {
        run(Engine::Sqlite, |url| async move {
            let db = family(&url).await;
            for sql in [
                "CREATE TABLE account (credit INTEGER)",
                "INSERT INTO account VALUES (100)",
            ] {
                db.execute_unprepared(sql).await.unwrap();
            }
            let marker = url.strip_prefix("sqlite:").unwrap().split('?').next();
            let marker = format!("{}.marker", marker.unwrap());
            let at = (round < PLACES).then_some(round);
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", NAME])
                .env("HWORKS_KILLED", &url)
                .env("HWORKS_MARKER", &marker)
                .envs(at.map(|at| ("HWORKS_KILL_AT", at.to_string())))
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut child = command.spawn().unwrap();
            let since = Instant::now();
            if at.is_some() {
                while !std::path::Path::new(&marker).exists() {
                    assert!(since.elapsed() < Duration::from_secs(10), "{round}");
                    std::thread::sleep(Duration::from_millis(2));
                }
            } else {
                // Spread over the whole of a start.
                let after = (round - PLACES) as u64 * 4;
                std::thread::sleep(Duration::from_millis(after));
            }
            child.kill().unwrap();
            child.wait().unwrap();
            let _ = std::fs::remove_file(&marker);
            let there = applied(&db).await;
            assert!(at.is_none() || !there, "{round}: there before the commit");
            start(app::<Killed>(&url)).await.unwrap();
            assert!(applied(&db).await);
        })
        .await;
    }
}
