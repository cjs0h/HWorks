//! A fresh database of each kind for one test, dropped when the test ends.
//!
//! ```ignore
//! mod databases;
//! use databases::{Engine, on_every_database};
//!
//! async fn keeps_records(url: String) { .. }
//! on_every_database!(keeps_records);
//! ```
//!
//! The SQLite run uses a temporary file and always runs. The others need the server named by
//! `HWORKS_TEST_POSTGRES_URL`, `HWORKS_TEST_MYSQL_URL` or `HWORKS_TEST_MARIADB_URL`, and run with
//! `cargo test -- --ignored`.

use std::future::Future;
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::FutureExt;
use sea_orm::{ConnectionTrait, Database, DatabaseConnection};

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // which are used depends on the features
pub enum Engine {
    Sqlite,
    Postgres,
    Mysql,
    MariaDb,
}

impl Engine {
    // The variable that names the server, for the engines that have one.
    fn variable(self) -> Option<&'static str> {
        match self {
            Engine::Sqlite => None,
            Engine::Postgres => Some("HWORKS_TEST_POSTGRES_URL"),
            Engine::Mysql => Some("HWORKS_TEST_MYSQL_URL"),
            Engine::MariaDb => Some("HWORKS_TEST_MARIADB_URL"),
        }
    }
}

pub struct FreshDatabase {
    pub url: String,
    server: Option<(DatabaseConnection, String)>,
    file: Option<PathBuf>,
}

impl FreshDatabase {
    pub async fn create(engine: Engine) -> Self {
        let name = unique_name();
        let Some(variable) = engine.variable() else {
            let file = std::env::temp_dir().join(format!("{name}.db"));
            return Self {
                url: format!("sqlite:{}?mode=rwc", file.display()),
                server: None,
                file: Some(file),
            };
        };
        let server = std::env::var(variable)
            .unwrap_or_else(|_| panic!("set {variable} to the URL of the test server"));
        let admin = Database::connect(server.as_str())
            .await
            .unwrap_or_else(|error| panic!("the server in {variable} does not answer: {error}"));
        admin
            .execute_unprepared(&format!("CREATE DATABASE {name}"))
            .await
            .expect("the test server lets databases be created");
        let mut url = url::Url::parse(&server).expect("the server URL parses");
        url.set_path(&name);
        Self {
            url: url.into(),
            server: Some((admin, name)),
            file: None,
        }
    }

    pub async fn remove(self) {
        if let Some((admin, name)) = self.server {
            let force = match admin.get_database_backend() {
                sea_orm::DbBackend::Postgres => " WITH (FORCE)",
                _ => "",
            };
            admin
                .execute_unprepared(&format!("DROP DATABASE {name}{force}"))
                .await
                .expect("the test database can be dropped");
        }
        if let Some(file) = self.file {
            for suffix in ["", "-wal", "-shm", ".hworks-lock"] {
                let mut name = file.clone().into_os_string();
                name.push(suffix);
                let _ = std::fs::remove_file(name);
            }
        }
    }
}

// Unlike other runs on the same server at the same moment.
fn unique_name() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_nanos();
    format!(
        "hworks_test_{}_{now}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

// Runs `test` with the URL of a database of its own, and drops it even when the test fails.
pub async fn run<F, Fut>(engine: Engine, test: F)
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = ()>,
{
    let database = FreshDatabase::create(engine).await;
    let outcome = AssertUnwindSafe(test(database.url.clone()))
        .catch_unwind()
        .await;
    database.remove().await;
    if let Err(panic) = outcome {
        resume_unwind(panic);
    }
}

// One test per engine for `async fn $test(url: String)`, in a module of the same name.
macro_rules! on_every_database {
    ($test:ident) => {
        mod $test {
            #[cfg(feature = "sqlite")]
            #[tokio::test]
            async fn sqlite() {
                super::databases::run(super::databases::Engine::Sqlite, super::$test).await;
            }

            #[cfg(feature = "postgres")]
            #[tokio::test]
            #[ignore = "needs a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
            async fn postgres() {
                super::databases::run(super::databases::Engine::Postgres, super::$test).await;
            }

            #[cfg(feature = "mysql")]
            #[tokio::test]
            #[ignore = "needs a MySQL server: set HWORKS_TEST_MYSQL_URL"]
            async fn mysql() {
                super::databases::run(super::databases::Engine::Mysql, super::$test).await;
            }

            #[cfg(feature = "mysql")]
            #[tokio::test]
            #[ignore = "needs a MariaDB server: set HWORKS_TEST_MARIADB_URL"]
            async fn mariadb() {
                super::databases::run(super::databases::Engine::MariaDb, super::$test).await;
            }
        }
    };
}
pub(crate) use on_every_database;
