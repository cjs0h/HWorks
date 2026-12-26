use std::time::Duration;

use sea_orm::EntityRegistry;
use sea_orm_migration::MigratorTrait;

use super::Db;
use super::connect::{self, DatabaseSource, Source};
use super::migrations::Migrations;
use super::tables::{self, OwnTable, Progress};
use crate::app::{App, Model, Phase};
use crate::errors::{ApiError, BoxError, StartupError};
use crate::services::Startup;
use crate::services::inject::{Dependency, Provide, Scope};
use crate::setting::Setting;

// How long the schema work at start may take unless `schema_timeout` says.
const SCHEMA_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Default)]
pub(super) struct Settings {
    pub(super) source: Option<DatabaseSource>,
    // The server of `App::test_database`.
    pub(super) test: Option<Setting>,
    // The patterns of every `sync_schema`.
    pub(super) sync: Vec<String>,
    pub(super) migrations: Option<Migrations>,
    migrate_on_start: bool,
    pub(super) tables: Vec<OwnTable>,
    schema_timeout: Option<Duration>,
    // What the schema work of the start is doing.
    pub(super) progress: Progress,
}

impl Settings {
    pub(super) fn schema_timeout(&self) -> Duration {
        self.schema_timeout.unwrap_or(SCHEMA_TIMEOUT)
    }

    // How long the database lets the session of the schema work stay without a statement, so
    // that a machine that vanished does not hold the lock for ever. Not under five minutes, for
    // `cargo hworks migrate`, which has no time limit.
    pub(super) fn idle_limit(&self) -> Duration {
        self.schema_timeout().max(SCHEMA_TIMEOUT)
    }
}

pub(super) fn settings(model: &Model) -> Option<&Settings> {
    model.extensions().get()
}

pub(super) fn has_database(model: &Model) -> bool {
    settings(model).is_some_and(|settings| settings.source.is_some())
}

impl App {
    // These only store what is set; `install` below acts on it.
    pub(super) fn database_settings(&mut self) -> &mut Settings {
        self.extensions_mut().get_or_default()
    }

    /// Turns the database on: a URL as text, an `Env`, or SeaORM's `ConnectOptions`. Behind a
    /// PostgreSQL pooler in transaction mode, a start with schema work to do is refused.
    pub fn database(mut self, url: impl Into<DatabaseSource>) -> Self {
        self.database_settings().source = Some(url.into());
        self
    }

    /// Creates the missing tables, columns and keys of the entities in these modules at start,
    /// for example `"users_api::entities::*"`. Nothing is dropped. Call it again for entities
    /// elsewhere, such as in another crate; the order does not matter.
    pub fn sync_schema(mut self, entities: impl Into<String>) -> Self {
        self.database_settings().sync.push(entities.into());
        self
    }

    /// The migrations to apply. Each runs in a transaction unless its `use_transaction` says
    /// otherwise, so one that only changes data is applied once. On SQLite one that drops or
    /// rebuilds a table, or that a foreign key refuses, runs twice: the first run is rolled
    /// back, and in the second foreign keys are off and checked before the commit, so it moves
    /// dependent rows itself. One that runs `VACUUM`, or a `BEGIN` or `COMMIT` of its own,
    /// needs `use_transaction` to return `Some(false)`. MySQL and MariaDB cannot roll back a
    /// change to the schema: a migration cut off after one stays half applied, and one that
    /// makes one and uses a transaction of its own needs `Some(false)` too. Read all the rows
    /// before writing any.
    pub fn migrations<M: MigratorTrait + 'static>(mut self) -> Self {
        self.database_settings().migrations = Some(Migrations::of::<M>());
        self
    }

    pub fn migrate_on_start(mut self) -> Self {
        self.database_settings().migrate_on_start = true;
        self
    }

    /// How long the schema work at start may take: waiting for another instance's, the
    /// migrations, `sync_schema` and hworks' own tables. Five minutes unless set.
    pub fn schema_timeout(mut self, limit: Duration) -> Self {
        self.database_settings().schema_timeout = Some(limit);
        self
    }
}

pub(crate) fn install(app: App) -> App {
    let Some(settings) = app.extensions().get::<Settings>() else {
        return app;
    };
    let setting = settings.source.as_ref().map(|source| match &source.0 {
        Source::Url(setting) => Some(setting.clone()),
        Source::Options(_) => None,
    });
    let app = app.check(check);
    let Some(setting) = setting else {
        return app;
    };
    let app = match setting {
        Some(setting) => app.require_setting("App::database", setting),
        None => app,
    };
    app.provide(Phase::BeforeServices, |startup| async move {
        Ok(connect::open(startup.model()).await?)
    })
    .on_start(Phase::BeforeServices, prepare)
    // After the application's own stop steps, which may still use the database.
    .on_stop(|startup| async move { Ok(startup.get::<Db>()?.close_by_ref().await?) })
}

async fn prepare(startup: Startup) -> Result<(), BoxError> {
    let db = startup.get::<Db>()?;
    let model = startup.model();
    let Some(settings) = settings(model) else {
        return Ok(());
    };
    let limit = settings.schema_timeout();
    let work = async {
        // Migrations run at start only when asked for, and always in a `TestApp`.
        if startup.is_testing() || settings.migrate_on_start {
            tables::bring_up_to_date(&db, model).await
        } else if !settings.sync.is_empty() {
            tables::sync_unless_pending(&db, model).await
        } else {
            tables::require(&db, model).await
        }
    };
    match tokio::time::timeout(limit, work).await {
        Ok(done) => Ok(done?),
        Err(_) => Err(StartupError::new(format!(
            "the database's schema work did not finish within {limit:?}, while {}: give it \
             longer with App::schema_timeout, and run long migrations with \
             `cargo hworks migrate`",
            settings.progress.now()
        ))
        .into()),
    }
}

fn check(model: &Model, problems: &mut Vec<String>) {
    let Some(settings) = settings(model) else {
        return;
    };
    if settings.source.is_none() {
        for (set, name) in [
            (!settings.sync.is_empty(), "App::sync_schema"),
            (settings.migrations.is_some(), "App::migrations"),
            (settings.migrate_on_start, "App::migrate_on_start"),
        ] {
            if set {
                problems.push(format!(
                    "{name} needs a database: add App::database(..) with its URL"
                ));
            }
        }
    }
    for entities in settings.sync.iter().filter(|of| !names_an_entity(of)) {
        problems.push(format!(
            "App::sync_schema: no entity is in `{entities}`: give the entities' module from the \
             crate's name, such as \"my_app::entities::*\""
        ));
    }
}

// Reads the text the way SeaORM's `get_schema_registry` does.
fn names_an_entity(entities: &str) -> bool {
    let mut prefix = entities.trim_end_matches('*').to_owned();
    if !prefix.contains("::") {
        prefix.push_str("::");
    }
    if let Some((crate_name, rest)) = prefix.split_once("::") {
        prefix = format!("{}::{rest}", crate_name.replace('-', "_"));
    }
    inventory::iter::<EntityRegistry>().any(|entity| entity.module_path.starts_with(&prefix))
}

impl Provide for Db {
    fn dependency(field: &'static str) -> Dependency {
        Dependency {
            type_name: "Db",
            ..Dependency::hinted::<Self>(field, "add App::database(..) with the database's URL")
        }
    }

    fn provide(scope: &Scope) -> Result<Self, ApiError> {
        scope.required()
    }
}
