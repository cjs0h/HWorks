//! A database for each `TestApp`: made when it starts, and dropped with it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sea_orm::{ConnectionTrait, DbErr, Statement};
use url::Url;

use super::Db;
use super::address::{Address, Driver, problem};
use super::connect::{DatabaseSource, open_to_administer};
use crate::app::App;
use crate::errors::StartupError;
use crate::setting::Setting;

const PREFIX: &str = "hworks_testapp_";
// Left by a test that was killed. No test runs this long.
const LEFT_BEHIND: Duration = Duration::from_secs(24 * 60 * 60);

impl App {
    /// The database a `TestApp` uses, whatever `App::database` says before or after this. Only
    /// a `TestApp` looks at it.
    ///
    /// The URL is that of a PostgreSQL, MySQL or MariaDB server on which its user may create
    /// databases, or `sqlite::memory:`. On a server each `TestApp` makes a new, empty database
    /// and drops it when it goes, also when the test fails; the database that the URL names is
    /// only connected to. A database that a killed test left is dropped by a later one, after a
    /// day.
    pub fn test_database(mut self, server: impl Into<Setting>) -> Self {
        self.database_settings().test = Some(server.into().secret(0));
        self
    }

    // For `TestApp`, before it starts the application.
    pub(crate) async fn on_test_database(mut self) -> Result<Self, StartupError> {
        let Some(server) = self.database_settings().test.take() else {
            return Ok(self);
        };
        let source = on(&server).await.map_err(named)?;
        self.database_settings().source = Some(source.0);
        Ok(match source.1 {
            // A service of the application, so it goes when the last of that does.
            Some(made) => self.service(Arc::new(made)),
            None => self,
        })
    }
}

// A problem of the URL is one of this setting here.
fn named(error: StartupError) -> StartupError {
    let of_the_setting = |problem: &String| {
        let why = problem.strip_prefix("App::database: ").unwrap_or(problem);
        format!("App::test_database: {why}")
    };
    StartupError::all(error.problems().iter().map(of_the_setting).collect())
}

async fn on(server: &Setting) -> Result<(DatabaseSource, Option<TestDatabase>), StartupError> {
    let url = server.resolve().map_err(|why| problem(say_what(why)))?;
    let address = Address::read(&url)?;
    if address.driver == Driver::Sqlite {
        if !address.in_memory() {
            return Err(problem(
                "a file would be shared by all tests: use sqlite::memory:, which each has to \
                 itself",
            ));
        }
        return Ok((url.into(), None));
    }
    let admin = open_to_administer(&url).await?;
    static SWEPT: AtomicBool = AtomicBool::new(false);
    if !SWEPT.swap(true, Ordering::Relaxed) {
        sweep(&admin, address.driver).await;
    }
    let made = async {
        let name = new_name()?;
        let create = format!("CREATE DATABASE {name}");
        admin.execute_unprepared(&create).await.map_err(|error| {
            let why = address.scrub(&error.to_string());
            problem(format!(
                "no database can be created on {}: {why}; its user needs the right to create \
                 databases",
                address.shown()
            ))
        })?;
        Ok(name)
    };
    let made = made.await;
    let _ = admin.close().await;
    let name = made?;
    // From here on it is dropped, whatever becomes of the start.
    let database = TestDatabase {
        server: url,
        driver: address.driver,
        name,
    };
    Ok((database.url()?.into(), Some(database)))
}

// `why` ends in "set it" for a variable that is not set.
fn say_what(why: String) -> String {
    if !why.ends_with(": set it") {
        return why;
    }
    let server = if cfg!(feature = "postgres") {
        "postgres://postgres:password@127.0.0.1/postgres"
    } else if cfg!(feature = "mysql") {
        "mysql://root:password@127.0.0.1/mysql"
    } else {
        return format!("{why} to sqlite::memory:");
    };
    let memory = if cfg!(feature = "sqlite") {
        ", or to sqlite::memory: to test without a server"
    } else {
        ""
    };
    format!(
        "{why} to the URL of a server on which tests may create databases, such as \
         {server}{memory}"
    )
}

// When it was made is in the name, for `sweep`.
fn new_name() -> Result<String, StartupError> {
    let random = getrandom::u64().map_err(|error| problem(error.to_string()))?;
    Ok(format!("{PREFIX}{}_{random:016x}", now().as_secs()))
}

fn now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

// When the database of this name was made, if `new_name` gave it that name.
fn made_at(name: &str) -> Option<Duration> {
    let (seconds, random) = name.strip_prefix(PREFIX)?.split_once('_')?;
    let digits = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    if !digits(seconds) || random.len() != 16 || !random.bytes().all(hex) {
        return None;
    }
    seconds.parse().ok().map(Duration::from_secs)
}

// Drops what killed tests left. That it cannot is no reason for a test to fail.
async fn sweep(admin: &Db, driver: Driver) {
    let names = match driver {
        Driver::Postgres => "SELECT datname FROM pg_database",
        _ => "SELECT CAST(schema_name AS CHAR) FROM information_schema.schemata",
    };
    let names = Statement::from_string(admin.get_database_backend(), names);
    for row in admin.query_all_raw(names).await.unwrap_or_default() {
        let Ok(name) = row.try_get_by_index::<String>(0) else {
            continue;
        };
        let old = |made| now().saturating_sub(made) > LEFT_BEHIND;
        if made_at(&name).is_some_and(old) {
            let drop = format!("DROP DATABASE IF EXISTS {name}");
            let _ = admin.execute_unprepared(&drop).await;
        }
    }
}

struct TestDatabase {
    server: String,
    driver: Driver,
    name: String,
}

impl TestDatabase {
    // The server's URL, with this database in it.
    fn url(&self) -> Result<String, StartupError> {
        let mut url = Url::parse(&self.server).map_err(|error| problem(error.to_string()))?;
        // The parameter would win over the path.
        let kept: Vec<_> = url
            .query_pairs()
            .into_owned()
            .filter(|(name, _)| name != "dbname")
            .collect();
        url.set_path(&self.name);
        url.set_query(None);
        if !kept.is_empty() {
            url.query_pairs_mut().extend_pairs(kept);
        }
        Ok(url.into())
    }

    async fn remove(&self) -> Result<(), String> {
        let admin = open_to_administer(&self.server)
            .await
            .map_err(|error| error.problems().join("; "))?;
        let removed = self.remove_through(&admin).await;
        let _ = admin.close().await;
        removed.map_err(|error| match Address::read(&self.server) {
            Ok(address) => address.scrub(&error.to_string()),
            Err(_) => "an error of the database".to_owned(),
        })
    }

    // The pool of the application may still hold connections, and nothing runs that would
    // close them.
    async fn remove_through(&self, admin: &Db) -> Result<(), DbErr> {
        let name = &self.name;
        if self.driver == Driver::Postgres {
            let drop = format!("DROP DATABASE {name} WITH (FORCE)");
            admin.execute_unprepared(&drop).await?;
            return Ok(());
        }
        let open = format!("SELECT id FROM information_schema.processlist WHERE db = '{name}'");
        let open = Statement::from_string(admin.get_database_backend(), open);
        for row in admin.query_all_raw(open).await? {
            // Unsigned on MySQL and signed on MariaDB.
            let id = row.try_get_by_index::<u64>(0).ok();
            let id = id.or_else(|| u64::try_from(row.try_get_by_index::<i64>(0).ok()?).ok());
            if let Some(id) = id {
                // It may have ended by itself.
                let _ = admin.execute_unprepared(&format!("KILL {id}")).await;
            }
        }
        // Without it a lock that is left would be waited for almost without end.
        admin
            .execute_unprepared("SET SESSION lock_wait_timeout = 10")
            .await?;
        let drop = format!("DROP DATABASE {name}");
        admin.execute_unprepared(&drop).await?;
        Ok(())
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        // On a thread of its own, because a test is inside a runtime, which cannot start
        // another. Waited for: the process may end right after the test.
        let removed = thread::scope(|scope| {
            let remove = scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| error.to_string())?;
                runtime.block_on(self.remove())
            });
            remove
                .join()
                .unwrap_or_else(|_| Err("it panicked".to_owned()))
        });
        if let Err(why) = removed {
            eprintln!("the test database {} was not dropped: {why}", self.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_name_that_a_test_gave_says_when_it_was_made() {
        let name = new_name().unwrap();

        let age = now().saturating_sub(made_at(&name).unwrap());
        assert!(age < Duration::from_secs(60), "{name}");
        // Within the 63 characters of PostgreSQL and the 64 of MySQL.
        assert!(name.len() < 63, "{name}");
        for other in [
            "hworks_testapp_",
            "hworks_testapp_1",
            "hworks_testapp_1_shop",
            "hworks_testapp_1_00000000000000000",
            "hworks_testapp_1_0000000000000000; DROP DATABASE shop",
            "hworks_testapp_-1_0000000000000000",
            "hworks_testapp_x_0000000000000000",
            "shop_hworks_testapp_1_0000000000000000",
            "shop",
        ] {
            assert_eq!(made_at(other), None, "{other}");
        }
    }

    #[test]
    fn the_url_keeps_all_but_the_database() {
        for (server, wanted) in [
            (
                "postgres://ann:s3c%40ret@127.0.0.1:55432/shop?sslmode=disable&dbname=shop",
                "postgres://ann:s3c%40ret@127.0.0.1:55432/new?sslmode=disable",
            ),
            ("mysql://root@127.0.0.1", "mysql://root@127.0.0.1/new"),
            (
                "postgres://%2Ftmp/shop?user=ann",
                "postgres://%2Ftmp/new?user=ann",
            ),
        ] {
            let database = TestDatabase {
                server: server.to_owned(),
                driver: Driver::Postgres,
                name: "new".to_owned(),
            };
            let url = database.url();
            // It was never made.
            std::mem::forget(database);
            assert_eq!(url.unwrap(), wanted);
        }
    }
}
