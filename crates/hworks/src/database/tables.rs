use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use futures_util::future::BoxFuture;
use sea_orm::sea_query::{Expr, StringLen};
use sea_orm::{
    ColumnTrait, DbBackend, DbErr, DeriveValueType, EntityTrait, QuerySelect, SchemaBuilder,
    TryFromU64,
};

use super::Db;
use super::connect;
use super::lock::Session;
use super::migrations::{Migrations, Status};
use super::setup::{Settings, settings};
use super::sync;
use crate::app::{App, Model};
use crate::errors::{ApiError, StartupError};
use crate::log;

// One of hworks' own tables, declared by the feature that keeps its records there.
pub(super) struct OwnTable {
    name: &'static str,
    needed: fn(&Model) -> bool,
    register: fn(SchemaBuilder, DbBackend) -> SchemaBuilder,
    probe: for<'a> fn(&'a Db) -> BoxFuture<'a, Result<(), DbErr>>,
    fill: Option<Fill>,
}

// Makes what a table holds from the start, where that is missing.
pub(crate) type Fill = for<'a> fn(&'a Db) -> BoxFuture<'a, Result<(), ApiError>>;

// Text that is compared for identity (a name, a key, an owner) in one of hworks' own tables. It
// is kept as bytes, so that every server compares it byte for byte: MySQL and MariaDB compare
// their text without regard to case. A column takes 255 bytes, unless the entity's field gives
// another `column_type`.
// Filter such a column with `ExactText::is`, `is_not` and `is_in`, and nothing else.
#[allow(dead_code)] // for the stores
#[derive(Clone, Debug, PartialEq, Eq, DeriveValueType)]
#[sea_orm(column_type = "VarBinary(StringLen::N(255))")]
pub struct ExactText(Vec<u8>);

impl From<&str> for ExactText {
    fn from(text: &str) -> Self {
        Self(text.into())
    }
}

impl From<String> for ExactText {
    fn from(text: String) -> Self {
        Self(text.into_bytes())
    }
}

#[allow(dead_code)] // for the stores
impl ExactText {
    // A plain `String` compared with a byte column finds nothing on SQLite, so that `!=` keeps
    // every row, and can fail on PostgreSQL.
    pub(crate) fn is(column: impl ColumnTrait, text: &str) -> Expr {
        column.eq(Self::from(text))
    }

    pub(crate) fn is_not(column: impl ColumnTrait, text: &str) -> Expr {
        column.ne(Self::from(text))
    }

    pub(crate) fn is_in<'a>(
        column: impl ColumnTrait,
        texts: impl IntoIterator<Item = &'a str>,
    ) -> Expr {
        column.is_in(texts.into_iter().map(Self::from))
    }

    // `None` for bytes that another program wrote and that are no text.
    pub(crate) fn into_string(self) -> Option<String> {
        String::from_utf8(self.0).ok()
    }
}

// So that it can be a key. No number is one.
impl TryFromU64 for ExactText {
    fn try_from_u64(_: u64) -> Result<Self, DbErr> {
        Err(DbErr::ConvertFromU64("ExactText"))
    }
}

impl App {
    // The table is made or looked for at start when `needed` says the application uses it.
    #[allow(dead_code)] // for the stores
    pub(crate) fn own_table<E: EntityTrait>(self, needed: fn(&Model) -> bool) -> Self {
        self.own_table_with_mysql::<E, E>(needed)
    }

    // As `own_table`, where MySQL and MariaDB need `M`: the same columns with types of their own.
    pub(crate) fn own_table_with_mysql<E: EntityTrait, M: EntityTrait>(
        mut self,
        needed: fn(&Model) -> bool,
    ) -> Self {
        let name = E::default().table_name();
        assert!(
            name.starts_with("hworks_"),
            "HWorks' own table `{name}` must start with `hworks_`"
        );
        let settings: &mut Settings = self.extensions_mut().get_or_default();
        settings.tables.push(OwnTable {
            name,
            needed,
            register: register::<E, M>,
            probe: probe::<E>,
            fill: None,
        });
        self
    }

    // As `own_table`, for a table that holds a row from the start: the schema work runs `fill`,
    // so that a start after it has only to read the row.
    #[allow(dead_code)] // for the stores
    pub(crate) fn own_table_filled<E: EntityTrait>(
        self,
        needed: fn(&Model) -> bool,
        fill: Fill,
    ) -> Self {
        let mut app = self.own_table::<E>(needed);
        let settings: &mut Settings = app.extensions_mut().get_or_default();
        if let Some(table) = settings.tables.last_mut() {
            table.fill = Some(fill);
        }
        app
    }
}

fn register<E: EntityTrait, M: EntityTrait>(
    builder: SchemaBuilder,
    backend: DbBackend,
) -> SchemaBuilder {
    match backend {
        DbBackend::MySql => builder.register(M::default()),
        _ => builder.register(E::default()),
    }
}

// Reading no rows still names every column, so an outdated table fails too.
fn probe<E: EntityTrait>(db: &Db) -> BoxFuture<'_, Result<(), DbErr>> {
    Box::pin(async move { E::find().limit(0).all(db).await.map(drop) })
}

fn needed<'a>(settings: &'a Settings, model: &'a Model) -> impl Iterator<Item = &'a OwnTable> {
    settings
        .tables
        .iter()
        .filter(move |table| (table.needed)(model))
}

// What the schema work is doing, to say when it runs out of time, and what it found.
#[derive(Default)]
pub(super) struct Progress {
    doing: Mutex<String>,
    // The database has migrations that the application does not, and its entities are left be.
    ahead: AtomicBool,
}

impl Progress {
    fn set(&self, doing: impl Into<String>) {
        *self.doing.lock().unwrap_or_else(PoisonError::into_inner) = doing.into();
    }

    pub(super) fn now(&self) -> String {
        self.doing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn failed(model: &Model, what: &str, error: &dyn std::fmt::Display) -> StartupError {
    let mut why = connect::scrub(model, &error.to_string());
    // What a pooler in transaction mode does to statements that are prepared once, which can
    // end a start before the lock is asked about.
    if why.contains("prepared statement") {
        why.push_str(
            " (a pooler in transaction mode can cause this: run `cargo hworks migrate` against \
             the server itself, or connect through the pooler's session mode)",
        );
    }
    StartupError::new(format!("{what}: {why}"))
}

// What the schema work runs on, once it holds the lock.
async fn locked(db: &Db, model: &Model, settings: &Settings) -> Result<Session, StartupError> {
    let progress = &settings.progress;
    progress.set("taking the schema lock");
    let mut waited = false;
    let waiting = |holder: &str| {
        let waiting = format!("waiting for another instance's schema work{holder}");
        if waited {
            log::warn(&waiting);
        } else {
            log::info(&waiting);
        }
        waited = true;
        progress.set(waiting);
    };
    let taken = Session::lock(db, settings.idle_limit(), waiting).await;
    taken.map_err(|error| failed(model, "the schema lock", &error))
}

// Gives the lock back, after a failure too: behind a pooler it would stay held. A lost session
// is not replaced, so what failed then may say no more than that another could not be opened.
async fn end(
    session: Session,
    app: &Db,
    model: &Model,
    done: Result<(), StartupError>,
) -> Result<(), StartupError> {
    let lost = done.is_err() && session.db.ping().await.is_err();
    let done = match done {
        Err(error) if lost => Err(StartupError::new(format!(
            "the database session of the schema work was lost, and no other is opened, as it \
             would not hold the lock: {}",
            error.problems().join("; ")
        ))),
        done => done,
    };
    let Err(held) = session.release(app, lost).await else {
        return done;
    };
    let held = failed(model, "the schema lock", &held);
    let mut problems = done.err().map_or_else(Vec::new, |e| e.problems().to_vec());
    problems.extend_from_slice(held.problems());
    Err(StartupError::all(problems))
}

/// Applies the pending migrations, syncs the entities when `sync_schema` is set and makes
/// hworks' own tables, while no other instance does any of it. For `TestApp`,
/// `migrate_on_start` and `cargo hworks migrate`. The time limit is the caller's.
pub(crate) async fn bring_up_to_date(db: &Db, model: &Model) -> Result<(), StartupError> {
    let Some(settings) = settings(model) else {
        return Ok(());
    };
    let session = locked(db, model, settings).await?;
    let done = session.run(migrate(&session.db, model, settings)).await;
    end(session, db, model, done).await
}

async fn migrate(db: &Db, model: &Model, settings: &Settings) -> Result<(), StartupError> {
    let mut ahead = false;
    if let Some(migrations) = settings.migrations {
        let status = compare(db, model, settings, migrations).await?;
        ahead = !status.unknown.is_empty();
        apply(db, migrations, status.pending, &settings.progress)
            .await
            .map_err(|error| failed(model, "App::migrations", &error))?;
    }
    update(db, model, settings, !ahead).await
}

// Which migrations are pending, and which the database has that the application does not, as
// after a release is rolled back. Those stop a start only if there are pending ones too.
async fn compare(
    db: &Db,
    model: &Model,
    settings: &Settings,
    migrations: Migrations,
) -> Result<Status, StartupError> {
    settings
        .progress
        .set("reading which migrations are applied");
    let status = (migrations.status)(db)
        .await
        .map_err(|error| failed(model, "App::migrations", &error))?;
    let ahead = !status.unknown.is_empty();
    settings.progress.ahead.store(ahead, Ordering::Relaxed);
    if !ahead {
        return Ok(status);
    }
    let unknown = format!(
        "the database has migrations that this application does not: `{}`",
        status.unknown.join("`, `")
    );
    if !status.pending.is_empty() {
        return Err(StartupError::new(format!(
            "App::migrations: {unknown}, and lacks some that it has: `{}`: start a release that \
             has them all, or revert the former with the release that applied them",
            status.pending.join("`, `")
        )));
    }
    let sync = if settings.sync.is_empty() {
        ""
    } else {
        ", so App::sync_schema does not run"
    };
    log::warn(&format!("{unknown}{sync}"));
    Ok(status)
}

// One at a time, so that each is logged as it starts and ends.
async fn apply(
    db: &Db,
    migrations: Migrations,
    pending: Vec<String>,
    progress: &Progress,
) -> Result<(), DbErr> {
    if !pending.is_empty() {
        (migrations.install)(db).await?;
    }
    for name in pending {
        progress.set(format!("applying migration `{name}`"));
        log::info(&format!("applying migration `{name}`"));
        (migrations.next)(db, &name).await?;
        log::info(&format!("applied migration `{name}`"));
    }
    Ok(())
}

// For a start with `sync_schema` that migrates nothing. The entities are not synced while
// migrations are pending, which would then find their tables made.
pub(super) async fn sync_unless_pending(db: &Db, model: &Model) -> Result<(), StartupError> {
    let Some(settings) = settings(model) else {
        return Ok(());
    };
    let session = locked(db, model, settings).await?;
    let done = session
        .run(sync_current(&session.db, model, settings))
        .await;
    end(session, db, model, done).await
}

async fn sync_current(db: &Db, model: &Model, settings: &Settings) -> Result<(), StartupError> {
    // Whether the database is as the application's migrations leave it.
    let mut current = true;
    if let Some(migrations) = settings.migrations {
        let status = compare(db, model, settings, migrations).await?;
        let pending = status.pending.len();
        if pending > 0 {
            let are = if pending == 1 {
                "migration is"
            } else {
                "migrations are"
            };
            log::warn(&format!(
                "{pending} {are} pending, so App::sync_schema did not run: run \
                 `cargo hworks migrate`"
            ));
        }
        current = pending == 0 && status.unknown.is_empty();
    }
    update(db, model, settings, current).await
}

// Syncs the application's entities, if `entities` and `sync_schema` is set, and then hworks'
// own tables.
async fn update(
    db: &Db,
    model: &Model,
    settings: &Settings,
    entities: bool,
) -> Result<(), StartupError> {
    let progress = &settings.progress;
    if entities && !settings.sync.is_empty() {
        let what = "App::sync_schema";
        progress.set("running App::sync_schema");
        let patterns = sync::in_order(db, &settings.sync)
            .await
            .map_err(|error| failed(model, what, &error))?;
        for pattern in patterns {
            sync::sync(db, what, || db.get_schema_registry(pattern))
                .await
                .map_err(|error| failed(model, what, &error))?;
        }
    }
    if needed(settings, model).next().is_some() {
        let what = "HWorks' own tables";
        progress.set("making HWorks' own tables");
        let own = || {
            needed(settings, model).fold(db.get_schema_builder(), |builder, table| {
                (table.register)(builder, db.get_database_backend())
            })
        };
        sync::sync(db, what, own)
            .await
            .map_err(|error| failed(model, what, &error))?;
        for fill in needed(settings, model).filter_map(|table| table.fill) {
            fill(db).await.map_err(|error| match error.cause() {
                Some(cause) => failed(model, what, &cause),
                None => failed(model, what, &error),
            })?;
        }
    }
    Ok(())
}

// For a start that changes no tables: stops unless hworks' own tables are there.
pub(super) async fn require(db: &Db, model: &Model) -> Result<(), StartupError> {
    let Some(settings) = settings(model) else {
        return Ok(());
    };
    settings.progress.set("looking for HWorks' own tables");
    let mut missing = Vec::new();
    let mut first = None;
    for table in needed(settings, model) {
        if let Err(error) = (table.probe)(db).await {
            missing.push(format!("`{}`", table.name));
            first.get_or_insert(error);
        }
    }
    match first {
        None => Ok(()),
        Some(error) => Err(StartupError::new(format!(
            "HWorks' own tables {} are missing or out of date: run `cargo hworks migrate`, or \
             turn on App::sync_schema or App::migrate_on_start ({})",
            missing.join(", "),
            connect::scrub(model, &error.to_string())
        ))),
    }
}

// What `bring_up_to_date` has done for this application, a line for each step, for the
// `migrate` command to print.
pub(crate) fn steps(model: &Model) -> Vec<String> {
    let Some(settings) = settings(model) else {
        return Vec::new();
    };
    let mut steps = Vec::new();
    if settings.migrations.is_some() {
        steps.push("App::migrations: every migration is applied".to_owned());
    }
    if !settings.sync.is_empty() {
        steps.push(if settings.progress.ahead.load(Ordering::Relaxed) {
            "App::sync_schema did not run: the database has migrations that this application \
             does not"
                .to_owned()
        } else {
            format!(
                "App::sync_schema: the tables of `{}` are up to date",
                settings.sync.join("`, `")
            )
        });
    }
    let own: Vec<_> = needed(settings, model)
        .map(|table| format!("`{}`", table.name))
        .collect();
    if !own.is_empty() {
        steps.push(format!(
            "HWorks' own tables are up to date: {}",
            own.join(", ")
        ));
    }
    if steps.is_empty() {
        steps.push(
            "nothing to do: no App::migrations, no App::sync_schema and no table of HWorks' own"
                .to_owned(),
        );
    }
    steps
}
