use std::time::{Duration, Instant};

use sea_orm::sqlx;
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DbBackend, DbErr, RuntimeErr, Statement};
use tracing::instrument::WithSubscriber;
use tracing::subscriber::NoSubscriber;

use super::Db;
use super::address::{Address, Driver, problem};
use super::failure::reason;
use super::setup::settings;
use crate::app::Model;
use crate::errors::StartupError;
use crate::log;
use crate::setting::{Env, Setting};

/// What `App::database` takes: a URL as text or from `Env`, or SeaORM's `ConnectOptions`.
pub struct DatabaseSource(pub(super) Source);

pub(super) enum Source {
    Url(Setting),
    Options(Box<ConnectOptions>),
}

macro_rules! from_url {
    ($($url:ty),*) => {$(
        impl From<$url> for DatabaseSource {
            fn from(url: $url) -> Self {
                // It may hold a password.
                let url: Setting = url.into();
                Self(Source::Url(url.secret(0)))
            }
        }
    )*};
}

from_url!(&str, String, &String, Env, Setting);

impl From<ConnectOptions> for DatabaseSource {
    fn from(options: ConnectOptions) -> Self {
        Self(Source::Options(Box::new(options)))
    }
}

// How long a request waits for a connection, unless options given by the application say.
const WAIT: Duration = Duration::from_secs(5);
// At start the database may still be coming up, as one beside the application does.
const WAIT_AT_START: Duration = Duration::from_secs(30);
// SeaORM gives SQLite one connection, which `self.db` inside a transaction would wait for.
const SQLITE_CONNECTIONS: u32 = 10;

// Whether the time to wait for a connection is hworks' to set.
fn hworks_sets_the_wait(source: &Source) -> bool {
    match source {
        Source::Url(_) => true,
        Source::Options(options) => {
            options.get_connect_timeout().is_none() && options.get_acquire_timeout().is_none()
        }
    }
}

fn address(source: &Source) -> Result<Address, StartupError> {
    match source {
        Source::Url(setting) => Address::read(&setting.resolve().map_err(problem)?),
        Source::Options(options) => Address::read(options.get_url()),
    }
}

// `text`, which the database wrote, without what the URL holds.
pub(super) fn scrub(model: &Model, text: &str) -> String {
    let source = settings(model).and_then(|settings| settings.source.as_ref());
    match source.and_then(|source| address(&source.0).ok()) {
        Some(address) => address.scrub(text),
        None => "an error of the database".to_owned(),
    }
}

// The pool settings to open `source` with.
fn pool_options(source: &Source) -> Result<(Address, ConnectOptions), StartupError> {
    let address = address(source)?;
    let mut options = match source {
        Source::Url(_) => driver_options(&address)?,
        Source::Options(options) => (**options).clone(),
    };
    if hworks_sets_the_wait(source) {
        options.acquire_timeout(WAIT);
    }
    if address.in_memory() {
        // It lives only as long as its connection.
        if options.get_idle_timeout().is_none() {
            options.idle_timeout(None::<Duration>);
        }
        if options.get_max_lifetime().is_none() {
            options.max_lifetime(None::<Duration>);
        }
    } else if address.driver == Driver::Sqlite && options.get_max_connections().is_none() {
        options.max_connections(SQLITE_CONNECTIONS);
    }
    Ok((address, options))
}

// SeaORM records the URL it is given, so it gets only the scheme and host, and the driver gets
// the rest as its own settings.
fn driver_options(address: &Address) -> Result<ConnectOptions, StartupError> {
    let stand_in = match address.driver {
        Driver::Sqlite => "sqlite:".to_owned(),
        _ => address.shown(),
    };
    let mut options = ConnectOptions::new(stand_in);
    let level = options.get_sqlx_logging_level();
    match address.driver {
        #[cfg(feature = "postgres")]
        Driver::Postgres => {
            let mut driver: sqlx::postgres::PgConnectOptions = address.options()?;
            if let Some(password) = &address.password {
                driver = driver.password(password);
            }
            let driver = sqlx::ConnectOptions::log_statements(driver, level);
            options.map_sqlx_postgres_opts(move |_| driver.clone());
        }
        #[cfg(feature = "mysql")]
        Driver::Mysql => {
            let mut driver: sqlx::mysql::MySqlConnectOptions = address.options()?;
            if let Some(password) = &address.password {
                driver = driver.password(password);
            }
            let driver = sqlx::ConnectOptions::log_statements(driver, level);
            options.map_sqlx_mysql_opts(move |_| driver.clone());
        }
        #[cfg(feature = "sqlite")]
        Driver::Sqlite => {
            let driver: sqlx::sqlite::SqliteConnectOptions = address.options()?;
            let driver = sqlx::ConnectOptions::log_statements(driver, level);
            options.map_sqlx_sqlite_opts(move |_| driver.clone());
        }
        // `Address::read` refuses a URL whose driver is not built.
        #[allow(unreachable_patterns)]
        _ => {}
    }
    Ok(options)
}

// Opens the pool and checks that the database answers.
pub(crate) async fn open(model: &Model) -> Result<Db, StartupError> {
    let Some(source) = settings(model).and_then(|settings| settings.source.as_ref()) else {
        return Err(problem("no database is set: add App::database(..)"));
    };
    let (address, options) = pool_options(&source.0)?;
    let given_options = matches!(source.0, Source::Options(_));
    let attempt = connect(options, hworks_sets_the_wait(&source.0));
    // Given options keep the password in their URL, which SeaORM's TRACE spans would record.
    let connected = if given_options && tracing::dispatcher::has_been_set() {
        attempt.with_subscriber(NoSubscriber::default()).await
    } else {
        attempt.await
    };
    let db = connected.map_err(|error| refused(&address, &error))?;
    let file = address.driver == Driver::Sqlite && !address.in_memory() && !address.read_only();
    if file && !given_options {
        write_ahead(&db).await;
    }
    Ok(db)
}

// One connection to a server, to create and drop databases with.
pub(super) async fn open_to_administer(url: &str) -> Result<Db, StartupError> {
    let (address, mut options) = pool_options(&DatabaseSource::from(url).0)?;
    options.max_connections(1);
    let connected = connect(options, true).await;
    connected.map_err(|error| refused(&address, &error))
}

async fn connect(options: ConnectOptions, patient: bool) -> Result<Db, DbErr> {
    let since = Instant::now();
    loop {
        let attempt = async {
            let db = Box::pin(Database::connect(options.clone())).await?;
            Box::pin(db.ping()).await?;
            Ok::<_, DbErr>(db)
        };
        match attempt.await {
            // An application that set a wait of its own gets just that.
            Err(error) if timed_out(&error) && patient && since.elapsed() < WAIT_AT_START => {}
            done => return done,
        }
    }
}

fn timed_out(error: &DbErr) -> bool {
    match error {
        DbErr::ConnectionAcquire(_) => true,
        DbErr::Conn(RuntimeErr::SqlxError(error)) => {
            matches!(**error, sqlx::Error::PoolTimedOut)
        }
        _ => false,
    }
}

// Why it failed, in hworks' words where the server's or SeaORM's could quote the URL.
fn refused(address: &Address, error: &DbErr) -> StartupError {
    let why = match error {
        _ if timed_out(error) => "no connection in time".to_owned(),
        DbErr::Conn(RuntimeErr::SqlxError(error)) => {
            reason(error).unwrap_or_else(|| address.scrub(&error.to_string()))
        }
        _ => "the database layer could not open it".to_owned(),
    };
    let fix = if address.driver == Driver::Sqlite {
        "check that the file's folder exists, and end the URL with ?mode=rwc to create the file"
    } else {
        "check that the server is running and reachable, and that the address, database name, \
         user and password are right"
    };
    problem(format!(
        "cannot connect to {}: {why}; {fix}",
        address.shown()
    ))
}

// Readers then do not wait for a writer, and the file keeps the mode. Another instance that
// switches at the same moment makes it fail at once, so it is tried again.
async fn write_ahead(db: &Db) {
    let switch = Statement::from_string(DbBackend::Sqlite, "PRAGMA journal_mode = WAL");
    let mut why = String::new();
    for _ in 0..50 {
        match db.query_one_raw(switch.clone()).await {
            Ok(row) => {
                let mode = row.and_then(|row| row.try_get_by_index::<String>(0).ok());
                if mode.as_deref() != Some("wal") {
                    log::warn("the SQLite database cannot use write-ahead logging");
                }
                return;
            }
            Err(error) => why = error.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    log::warn(&format!(
        "the SQLite database is not in write-ahead mode: {why}"
    ));
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)] // which tests run depends on the features
    use super::{ConnectOptions, DatabaseSource, Duration, pool_options};

    // Its one connection is never closed for age or idleness, which would empty it.
    #[cfg(feature = "sqlite")]
    #[test]
    fn an_in_memory_database_is_not_dropped_by_the_pool() {
        for (url, stays) in [("sqlite::memory:", true), ("sqlite:app.db?mode=rwc", false)] {
            let (_, options) = pool_options(&DatabaseSource::from(url).0).unwrap();
            assert_eq!(options.get_idle_timeout(), stays.then_some(None), "{url}");
            assert_eq!(options.get_max_lifetime(), stays.then_some(None), "{url}");
        }
        let minute = Duration::from_secs(60);
        let mut given = ConnectOptions::new("sqlite::memory:");
        given.idle_timeout(minute);
        let (_, options) = pool_options(&DatabaseSource::from(given).0).unwrap();
        assert_eq!(options.get_idle_timeout(), Some(Some(minute)));
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn options_without_a_wait_of_their_own_get_hworks() {
        let wait = |options: &ConnectOptions| {
            let (_, options) = pool_options(&DatabaseSource::from(options.clone()).0).unwrap();
            options.get_acquire_timeout()
        };
        let mut given = ConnectOptions::new("sqlite::memory:");
        assert_eq!(wait(&given), Some(Duration::from_secs(5)));
        given.connect_timeout(Duration::from_secs(60));
        assert_eq!(wait(&given), None);
        given.acquire_timeout(Duration::from_secs(40));
        assert_eq!(wait(&given), Some(Duration::from_secs(40)));
    }

    #[cfg(all(feature = "postgres", feature = "mysql"))]
    #[test]
    fn seaorm_is_given_only_the_scheme_and_host_of_a_url() {
        for url in [
            "postgres://app:s3c%40ret@db.internal:5432/app?sslmode=require",
            "postgres://app@db.internal/app?password=s3c%40ret&sslmode=require",
            "mysql://app:s3c%40ret@db.internal/app?ssl-mode=REQUIRED",
        ] {
            let (address, options) = pool_options(&DatabaseSource::from(url).0).unwrap();
            assert_eq!(options.get_url(), address.shown(), "{url}");
            assert!(options.get_url().ends_with("://db.internal"), "{url}");
            assert!(!format!("{options:?}").contains("s3c"), "{options:?}");
            assert_eq!(options.get_acquire_timeout(), Some(Duration::from_secs(5)));
        }
    }
}
