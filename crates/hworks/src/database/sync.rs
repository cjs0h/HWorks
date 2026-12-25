//! SeaORM's schema sync, held to adding. What it would drop is left out, and that and whatever
//! it does not change in the tables that exist is logged, a line for each.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use sea_orm::sea_query::extension::postgres::Type;
use sea_orm::sea_query::{
    Alias, ColumnDef, EscapeBuilder, ForeignKeyCreateStatement, MysqlQueryBuilder,
    PostgresQueryBuilder, SelectStatement, SqliteQueryBuilder, TableBuilder, TableCreateStatement,
    TableRef,
};
use sea_orm::{
    ConnectionTrait, DbBackend, DbErr, ExecResult, QueryResult, SchemaBuilder, Statement,
};
use sea_schema::sqlx_types::{SqlxError, SqlxRow};
use tracing::instrument::WithSubscriber;
use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::Interest;
use tracing::{Dispatch, Event, Level, Metadata, Subscriber};

use super::{Db, lock};
use crate::log;

/// Syncs the tables of the entities that `schema` registers; `what` names them in the log.
pub(super) async fn sync(
    db: &Db,
    what: &str,
    schema: impl Fn() -> SchemaBuilder,
) -> Result<(), DbErr> {
    let wanted = wanted(db, schema()).await?;
    let types = add_enum_values(db, what, &wanted).await?;
    let adding = AddOnly { db, what, types };
    schema()
        .sync(&adding)
        .with_subscriber(Unrepeated::new())
        .await?;
    report(db, what, &wanted).await
}

// The statements that would create the tables of `schema`.
async fn wanted(db: &Db, schema: SchemaBuilder) -> Result<Vec<String>, DbErr> {
    let recorder = Recorder {
        db,
        statements: Mutex::default(),
    };
    schema.apply(&recorder).await?;
    let statements = recorder.statements.into_inner();
    Ok(statements.unwrap_or_else(PoisonError::into_inner))
}

/// The patterns in the order to sync them in. SeaORM orders the tables of one pattern only, and
/// all but SQLite refuse a key to a table that is not there.
pub(super) async fn in_order<'a>(db: &Db, patterns: &'a [String]) -> Result<Vec<&'a str>, String> {
    if let [only] = patterns {
        return Ok(vec![only]);
    }
    let mut tables = Vec::new();
    for pattern in patterns {
        let statements = wanted(db, db.get_schema_registry(pattern)).await;
        let statements = statements.map_err(|error| error.to_string())?;
        let declared = statements.iter().filter_map(|sql| declared(&words(sql)));
        tables.push((pattern.as_str(), declared.collect()));
    }
    referred_to_first(tables)
}

fn referred_to_first(mut left: Vec<(&str, Vec<Table>)>) -> Result<Vec<&str>, String> {
    let has = |tables: &[Table], name: &str| tables.iter().any(|table| table.name == name);
    let mut ordered = Vec::new();
    while !left.is_empty() {
        let next = left.iter().position(|(_, own)| {
            let mut keys = own.iter().flat_map(|table| &table.foreign);
            keys.all(|key| {
                has(own, &key.table) || !left.iter().any(|(_, other)| has(other, &key.table))
            })
        });
        let Some(next) = next else {
            let patterns: Vec<&str> = left.iter().map(|(pattern, _)| *pattern).collect();
            return Err(format!(
                "the entities of `{}` refer to each other: give them to one call, by a module \
                 that holds them all",
                patterns.join("`, `")
            ));
        };
        ordered.push(left.remove(next).0);
    }
    Ok(ordered)
}

// SeaORM's sync warns of each column whose type it reads back under another name than the
// entity's, such as `bool` or `datetime(6)` on MySQL. `report` says which columns differ, so
// that warning is left out of the log, whoever set the log up.
struct Unrepeated {
    to: Dispatch,
    // What is listened to without this one, whose being there is to change nothing of it.
    level: LevelFilter,
}

impl Unrepeated {
    fn new() -> Self {
        Self {
            to: tracing::dispatcher::get_default(Dispatch::clone),
            level: LevelFilter::current(),
        }
    }

    fn repeats(about: &Metadata<'_>) -> bool {
        about.target() == "sea_orm::schema::builder" && *about.level() == Level::WARN
    }
}

impl Subscriber for Unrepeated {
    fn register_callsite(&self, about: &'static Metadata<'static>) -> Interest {
        if Self::repeats(about) {
            Interest::never()
        } else {
            self.to.register_callsite(about)
        }
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(self.level)
    }

    fn enabled(&self, about: &Metadata<'_>) -> bool {
        !Self::repeats(about) && self.to.enabled(about)
    }

    fn new_span(&self, span: &Attributes<'_>) -> Id {
        self.to.new_span(span)
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
        self.to.record(span, values);
    }

    fn record_follows_from(&self, span: &Id, follows: &Id) {
        self.to.record_follows_from(span, follows);
    }

    fn event(&self, event: &Event<'_>) {
        self.to.event(event);
    }

    fn enter(&self, span: &Id) {
        self.to.enter(span);
    }

    fn exit(&self, span: &Id) {
        self.to.exit(span);
    }

    fn clone_span(&self, span: &Id) -> Id {
        self.to.clone_span(span)
    }

    fn try_close(&self, span: Id) -> bool {
        self.to.try_close(span)
    }
}

async fn nothing(db: &Db) -> Result<ExecResult, DbErr> {
    db.execute_unprepared("SELECT 1").await
}

// Keeps the statements that would create the entities' tables, and runs none of them.
struct Recorder<'a> {
    db: &'a Db,
    statements: Mutex<Vec<String>>,
}

impl Recorder<'_> {
    fn keep(&self, sql: String) {
        let mut statements = self
            .statements
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        statements.push(sql);
    }
}

#[async_trait::async_trait]
impl ConnectionTrait for Recorder<'_> {
    fn get_database_backend(&self) -> DbBackend {
        self.db.get_database_backend()
    }

    async fn execute_raw(&self, statement: Statement) -> Result<ExecResult, DbErr> {
        self.keep(statement.sql);
        nothing(self.db).await
    }

    async fn execute_unprepared(&self, sql: &str) -> Result<ExecResult, DbErr> {
        self.keep(sql.to_owned());
        nothing(self.db).await
    }

    async fn query_one_raw(&self, statement: Statement) -> Result<Option<QueryResult>, DbErr> {
        self.db.query_one_raw(statement).await
    }

    async fn query_all_raw(&self, statement: Statement) -> Result<Vec<QueryResult>, DbErr> {
        self.db.query_all_raw(statement).await
    }
}

// The database as SeaORM's sync gets it. That sync also drops unique indexes the entity does
// not declare, such as one a migration added.
struct AddOnly<'a> {
    db: &'a Db,
    what: &'a str,
    // The enum types that exist.
    types: Vec<String>,
}

#[async_trait::async_trait]
impl ConnectionTrait for AddOnly<'_> {
    fn get_database_backend(&self) -> DbBackend {
        self.db.get_database_backend()
    }

    async fn execute_raw(&self, statement: Statement) -> Result<ExecResult, DbErr> {
        let (drops, makes_it_again) = {
            let words = words(&statement.sql);
            let made = type_made(&words);
            (
                drops(&words),
                made.is_some_and(|name| self.types.contains(&name)),
            )
        };
        if drops {
            log::warn(&format!(
                "{} only adds, so it left out: {}",
                self.what, statement.sql
            ));
        } else if !makes_it_again {
            return lock::execute(self.db, statement).await;
        }
        nothing(self.db).await
    }

    async fn execute_unprepared(&self, sql: &str) -> Result<ExecResult, DbErr> {
        let statement = Statement::from_string(self.db.get_database_backend(), sql);
        lock::execute(self.db, statement).await
    }

    async fn query_one_raw(&self, statement: Statement) -> Result<Option<QueryResult>, DbErr> {
        self.db.query_one_raw(statement).await
    }

    async fn query_all_raw(&self, statement: Statement) -> Result<Vec<QueryResult>, DbErr> {
        self.db.query_all_raw(statement).await
    }
}

#[async_trait::async_trait]
impl sea_schema::Connection for AddOnly<'_> {
    async fn query_all(&self, select: SelectStatement) -> Result<Vec<SqlxRow>, SqlxError> {
        sea_schema::Connection::query_all(self.db, select).await
    }

    async fn query_all_raw(&self, sql: String) -> Result<Vec<SqlxRow>, SqlxError> {
        sea_schema::Connection::query_all_raw(self.db, sql).await
    }
}

// PostgreSQL refuses to make a type that exists, so the values that are new are added to it
// first. Returns the names of the types that exist.
async fn add_enum_values(db: &Db, what: &str, wanted: &[String]) -> Result<Vec<String>, DbErr> {
    let mut existing = Vec::new();
    if db.get_database_backend() != DbBackend::Postgres {
        return Ok(existing);
    }
    for statement in wanted {
        let words = words(statement);
        let (Some(name), Some(values)) = (type_made(&words), words.last().and_then(|w| inside(w)))
        else {
            continue;
        };
        let values: Vec<String> = list(values).iter().flatten().map(|v| label(v)).collect();
        let mut found = labels(db, &name).await?;
        if found.is_empty() {
            continue;
        }
        for (at, value) in values.iter().enumerate() {
            if found.contains(value) {
                continue;
            }
            // Where the entity has it: after the value before it, or before those that exist.
            let alter = Type::alter()
                .name(Alias::new(&name))
                .add_value(Alias::new(value));
            let place = |label: &String| found.iter().position(|found| found == label);
            let (alter, at) = if let Some(before) = at.checked_sub(1) {
                let before = &values[before];
                let at = place(before).map_or(found.len(), |at| at + 1);
                (alter.after(Alias::new(before)), at)
            } else if let Some(next) = values.iter().find(|value| found.contains(value)) {
                (alter.before(Alias::new(next)), place(next).unwrap_or(0))
            } else {
                (alter, found.len())
            };
            lock::execute(db, db.get_database_backend().build(&alter)).await?;
            found.insert(at, value.clone());
        }
        if found != values {
            let listed = |values: &[String]| format!("`{}`", values.join("`, `"));
            log::warn(&format!(
                "{what}: the type `{name}` has the values {} in the database but {} in the \
                 entity; it was not changed",
                listed(&found),
                listed(&values)
            ));
        }
        existing.push(name);
    }
    Ok(existing)
}

// The values of an enum type, in their order; none when there is no such type.
async fn labels(db: &Db, name: &str) -> Result<Vec<String>, DbErr> {
    let query = Statement::from_sql_and_values(
        DbBackend::Postgres,
        "SELECT e.enumlabel FROM pg_enum e JOIN pg_type t ON t.oid = e.enumtypid \
         JOIN pg_namespace n ON n.oid = t.typnamespace \
         WHERE t.typname = $1 AND n.nspname = current_schema() ORDER BY e.enumsortorder",
        [name.into()],
    );
    let rows = db.query_all_raw(query).await?;
    rows.iter().map(|row| row.try_get_by_index(0)).collect()
}

// Says what in the tables that exist is not as their entities have it, which the sync leaves so.
async fn report(db: &Db, what: &str, wanted: &[String]) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    let indexes: Vec<(String, Vec<String>)> = wanted
        .iter()
        .filter_map(|sql| unique_index(&words(sql)))
        .collect();
    let mut schemas: HashMap<Option<String>, Vec<TableCreateStatement>> = HashMap::new();
    for table in wanted.iter().filter_map(|sql| declared(&words(sql))) {
        if !schemas.contains_key(&table.schema) {
            let found = discover(db, table.schema.as_deref()).await?;
            schemas.insert(table.schema.clone(), found);
        }
        let found = schemas[&table.schema].iter();
        let Some(found) = found.into_iter().find(|found| is_named(found, &table.name)) else {
            continue;
        };
        for column in &table.columns {
            let at = format!("{what}: column `{}`.`{}`", table.name, column.name);
            let mut have = found.get_columns().iter();
            let Some(have) = have.find(|have| have.get_column_name() == column.name) else {
                continue;
            };
            let kind = type_of(backend, have);
            // What MySQL and MariaDB keep of what an entity asks under a name of their own:
            // `datetime(6)` has all that either time has, and `tinyint(1)` is their `bool`.
            let holds = backend == DbBackend::MySql
                && matches!(
                    (kind.as_str(), column.kind.as_str()),
                    ("datetime(6)", "timestamp" | "datetime") | ("tinyint(1)", "bool" | "tinyint")
                );
            if !holds && alike(backend, &kind) != alike(backend, &column.kind) {
                log::warn(&format!(
                    "{at} is `{kind}` in the database but `{}` in the entity; it was not changed",
                    column.kind
                ));
            }
            let not_null = have.get_column_spec().nullable == Some(false);
            if !column.key && column.nullable == not_null {
                let (here, there) = if not_null {
                    ("is NOT NULL", "may be NULL")
                } else {
                    ("may be NULL", "is NOT NULL")
                };
                log::warn(&format!(
                    "{at} {here} in the database but {there} in the entity; it was not changed"
                ));
            }
        }
        // SeaORM tries to drop a unique index that the entity does not have, which is left out
        // and logged. One that SQLite named itself it passes over in silence.
        for index in found.get_indexes() {
            let spec = index.get_index_spec();
            let columns = spec.get_column_names();
            let elsewhere = |(of, of_columns): &(String, Vec<String>)| {
                *of == table.name && *of_columns == columns
            };
            if index.is_unique_key()
                && spec.get_name().is_none()
                && !table.unique.contains(&columns)
                && !indexes.iter().any(elsewhere)
            {
                log::warn(&format!(
                    "{what}: `{}` of `{}` is unique in the database but not in the entity; that \
                     was not changed",
                    columns.join("`, `"),
                    table.name
                ));
            }
        }
        // SeaORM has added the keys a table lacked, which it does not do on SQLite.
        for key in &table.foreign {
            let mut have = found.get_foreign_key_create_stmts().iter();
            if !have.any(|have| key.is(have)) {
                let why = if backend == DbBackend::Sqlite {
                    "which SQLite cannot add to a table that exists: a migration that rebuilds \
                     the table is needed"
                } else {
                    "and it was not added"
                };
                log::warn(&format!(
                    "{what}: `{}` has no foreign key (`{}`) to `{}` (`{}`), {why}",
                    table.name,
                    key.columns.join("`, `"),
                    key.table,
                    key.referenced.join("`, `"),
                ));
            }
        }
        for have in found.get_columns() {
            let name = have.get_column_name();
            if !table.columns.iter().any(|column| column.name == name) {
                log::warn(&format!(
                    "{what}: column `{}`.`{name}` is in the database but not in the entity; it \
                     was not dropped",
                    table.name
                ));
            }
        }
    }
    Ok(())
}

// The tables there are, in `schema` or else the current one.
async fn discover(db: &Db, schema: Option<&str>) -> Result<Vec<TableCreateStatement>, DbErr> {
    #[allow(unreachable_patterns)] // with all three features
    match db.get_database_backend() {
        #[cfg(feature = "sqlite")]
        DbBackend::Sqlite => {
            let _ = schema;
            let found = sea_schema::sqlite::discovery::SchemaDiscovery::discover_with(db).await;
            let found = found.map_err(|error| DbErr::Custom(format!("{error:?}")))?;
            let found = found.merge_indexes_into_table();
            Ok(found.tables.iter().map(|table| table.write()).collect())
        }
        #[cfg(feature = "postgres")]
        DbBackend::Postgres => {
            let schema = current(db, schema, "SELECT current_schema()").await?;
            let found = sea_schema::postgres::discovery::SchemaDiscovery::new_no_exec(&schema)
                .discover_with(db)
                .await
                .map_err(unread)?;
            Ok(found.tables.iter().map(|table| table.write()).collect())
        }
        #[cfg(feature = "mysql")]
        DbBackend::MySql => {
            let schema = current(db, schema, "SELECT DATABASE()").await?;
            let mut found = sea_schema::mysql::discovery::SchemaDiscovery::new_no_exec(&schema)
                .discover_with(db)
                .await
                .map_err(unread)?;
            // Writing a type out leaves out what `report` asks about.
            let json = checked_json(db, &schema).await?;
            for table in &mut found.tables {
                for column in &mut table.columns {
                    use sea_schema::mysql::def::Type as Kind;
                    let check = format!("json_valid(`{}`)", column.name);
                    column.col_type = match &column.col_type {
                        Kind::DateTime(time) if time.fractional == Some(6) => {
                            Kind::Unknown("datetime(6)".to_owned())
                        }
                        Kind::TinyInt(number)
                            if number.maximum == Some(1) && number.unsigned.is_none() =>
                        {
                            Kind::Unknown("tinyint(1)".to_owned())
                        }
                        Kind::LongText(_)
                            if json.iter().any(|(of, checked)| {
                                *of == table.info.name && *checked == check
                            }) =>
                        {
                            Kind::Json
                        }
                        _ => continue,
                    };
                }
            }
            Ok(found.tables.iter().map(|table| table.write()).collect())
        }
        other => Err(DbErr::Custom(format!(
            "cannot read the schema of {}",
            other.as_str()
        ))),
    }
}

// The checks of each table of `schema` on MariaDB, whose `json` is a `longtext` with a check
// that its text is JSON. MySQL has a type of its own for it.
#[cfg(feature = "mysql")]
async fn checked_json(db: &Db, schema: &str) -> Result<Vec<(String, String)>, DbErr> {
    let version = current(db, None, "SELECT VERSION()").await?;
    if !version.contains("MariaDB") {
        return Ok(Vec::new());
    }
    let query = Statement::from_sql_and_values(
        DbBackend::MySql,
        "SELECT TABLE_NAME, CHECK_CLAUSE FROM information_schema.CHECK_CONSTRAINTS \
         WHERE CONSTRAINT_SCHEMA = ?",
        [schema.into()],
    );
    let rows = db.query_all_raw(query).await?;
    rows.iter()
        .map(|row| Ok((row.try_get_by_index(0)?, row.try_get_by_index(1)?)))
        .collect()
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn current(db: &Db, schema: Option<&str>, query: &str) -> Result<String, DbErr> {
    if let Some(schema) = schema {
        return Ok(schema.to_owned());
    }
    let query = Statement::from_string(db.get_database_backend(), query);
    let row = db.query_one_raw(query).await?;
    row.ok_or_else(|| DbErr::Custom("no current schema".to_owned()))?
        .try_get_by_index(0)
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
fn unread(error: SqlxError) -> DbErr {
    DbErr::Query(sea_orm::RuntimeErr::SqlxError(error.into()))
}

fn is_named(table: &TableCreateStatement, name: &str) -> bool {
    refers_to(table.get_table_name(), name)
}

fn refers_to(table: Option<&TableRef>, name: &str) -> bool {
    matches!(table, Some(TableRef::Table(found, _)) if found.1.to_string() == name)
}

fn type_of(backend: DbBackend, column: &ColumnDef) -> String {
    let mut sql = String::new();
    if let Some(kind) = column.get_column_type() {
        match backend {
            DbBackend::MySql => MysqlQueryBuilder.prepare_column_type(kind, &mut sql),
            DbBackend::Postgres => PostgresQueryBuilder.prepare_column_type(kind, &mut sql),
            _ => SqliteQueryBuilder.prepare_column_type(kind, &mut sql),
        }
    }
    sql
}

// One name for a type that the database and SeaORM name differently.
fn alike(backend: DbBackend, kind: &str) -> String {
    if kind.starts_with("ENUM(") {
        return kind.to_owned();
    }
    let kind = kind.replace('"', "").to_lowercase();
    let same = match (backend, kind.as_str()) {
        (DbBackend::Postgres, "timestamp without time zone") => "timestamp",
        (DbBackend::Sqlite, "enum_text") => "text",
        _ => return kind,
    };
    same.to_owned()
}

struct Table {
    schema: Option<String>,
    name: String,
    columns: Vec<Column>,
    // The columns of each unique constraint.
    unique: Vec<Vec<String>>,
    foreign: Vec<ForeignKey>,
}

// The columns of a foreign key, and the table and columns they point to.
struct ForeignKey {
    columns: Vec<String>,
    table: String,
    referenced: Vec<String>,
}

impl ForeignKey {
    fn is(&self, have: &ForeignKeyCreateStatement) -> bool {
        let have = have.get_foreign_key();
        let referenced = have.get_ref_columns();
        refers_to(have.get_ref_table(), &self.table)
            && have.get_columns() == self.columns
            // SQLite keeps no columns for a key that names none: it points to the primary key.
            && (referenced == self.referenced || referenced.iter().all(String::is_empty))
    }
}

struct Column {
    name: String,
    kind: String,
    nullable: bool,
    key: bool,
}

// Where the type of a column ends.
const AFTER_TYPE: &[&str] = &[
    "NOT",
    "NULL",
    "PRIMARY",
    "UNIQUE",
    "DEFAULT",
    "GENERATED",
    "AUTO_INCREMENT",
    "AUTOINCREMENT",
    "CHECK",
    "COMMENT",
    "REFERENCES",
    "COLLATE",
    "CONSTRAINT",
    "ON",
];

// What a `CREATE TABLE` asks for.
fn declared(words: &[&str]) -> Option<Table> {
    let [create, table, rest @ ..] = words else {
        return None;
    };
    if !is(create, "CREATE") || !is(table, "TABLE") {
        return None;
    }
    let rest = match rest {
        [first, _, _, rest @ ..] if is(first, "IF") => rest,
        _ => rest,
    };
    let [table, body, ..] = rest else {
        return None;
    };
    let mut columns = Vec::new();
    let mut keys = Vec::new();
    let mut unique = Vec::new();
    let mut foreign = Vec::new();
    for item in list(inside(body)?) {
        let Some((first, after)) = item.split_first() else {
            continue;
        };
        let says = |one: &str, two: &str| item.windows(2).any(|w| is(w[0], one) && is(w[1], two));
        let constraint = [
            "CONSTRAINT",
            "PRIMARY",
            "UNIQUE",
            "FOREIGN",
            "KEY",
            "INDEX",
            "CHECK",
        ];
        if constraint.iter().any(|keyword| is(first, keyword)) {
            let names = item.iter().rev().find_map(|word| inside(word));
            let names = names.map(column_names).unwrap_or_default();
            if says("PRIMARY", "KEY") {
                keys.extend(names);
            } else if item.iter().any(|word| is(word, "UNIQUE")) {
                unique.push(names);
            }
            // `FOREIGN KEY (columns) REFERENCES table (columns)`
            if let Some(at) = item.iter().position(|word| is(word, "REFERENCES"))
                && let ([.., from], [table, to, ..]) = (&item[..at], &item[at + 1..])
            {
                foreign.push(ForeignKey {
                    columns: column_names(inside(from)?),
                    table: qualified(table).1,
                    referenced: column_names(inside(to)?),
                });
            }
            continue;
        }
        if after.iter().any(|word| is(word, "UNIQUE")) {
            unique.push(vec![unquoted(first)]);
        }
        let kind: Vec<&str> = after
            .iter()
            .take_while(|word| !AFTER_TYPE.iter().any(|end| is(word, end)))
            .copied()
            .collect();
        columns.push(Column {
            name: unquoted(first),
            kind: kind.join(" "),
            nullable: !says("NOT", "NULL"),
            key: says("PRIMARY", "KEY"),
        });
    }
    for column in &mut columns {
        column.key |= keys.contains(&column.name);
    }
    let (schema, name) = qualified(table);
    Some(Table {
        schema,
        name,
        columns,
        unique,
        foreign,
    })
}

// The schema, if the name of a table has one, and the table.
fn qualified(table: &str) -> (Option<String>, String) {
    let parts = table
        .split_once("\".\"")
        .or_else(|| table.split_once("`.`"));
    match parts {
        Some((schema, name)) => (Some(unquoted(schema)), unquoted(name)),
        None => (None, unquoted(table)),
    }
}

// The table and columns of a `CREATE UNIQUE INDEX`.
fn unique_index(words: &[&str]) -> Option<(String, Vec<String>)> {
    let [create, unique, rest @ ..] = words else {
        return None;
    };
    if !is(create, "CREATE") || !is(unique, "UNIQUE") {
        return None;
    }
    let on = rest.iter().position(|word| is(word, "ON"))?;
    let [table, columns, ..] = &rest[on + 1..] else {
        return None;
    };
    Some((unquoted(table), column_names(inside(columns)?)))
}

fn column_names(list_of_them: &str) -> Vec<String> {
    let items = list(list_of_them);
    items
        .iter()
        .filter_map(|item| item.first())
        .map(|name| unquoted(name))
        .collect()
}

fn is(word: &str, keyword: &str) -> bool {
    word.eq_ignore_ascii_case(keyword)
}

// By the kind of statement: what a default or a name says does not count.
fn drops(words: &[&str]) -> bool {
    match words {
        [first, ..] if is(first, "DROP") => true,
        [alter, table, _, drop, ..] => is(alter, "ALTER") && is(table, "TABLE") && is(drop, "DROP"),
        _ => false,
    }
}

fn type_made(words: &[&str]) -> Option<String> {
    match words {
        [create, kind, name, ..] if is(create, "CREATE") && is(kind, "TYPE") => {
            Some(unquoted(name))
        }
        _ => None,
    }
}

// A name without its quotes.
fn unquoted(word: &str) -> String {
    let quote = |c| matches!(c, '"' | '`' | '\'');
    let name = word.strip_prefix(quote).unwrap_or(word);
    name.strip_suffix(quote).unwrap_or(name).to_owned()
}

// The text of a quoted value.
fn label(word: &str) -> String {
    let quoted = word.strip_prefix('E').unwrap_or(word);
    let text = quoted.strip_prefix('\'').unwrap_or(quoted);
    let text = text.strip_suffix('\'').unwrap_or(text);
    PostgresQueryBuilder.unescape_string(text)
}

// What is between the parentheses of a word.
fn inside(word: &str) -> Option<&str> {
    word.get(word.find('(')? + 1..)?.strip_suffix(')')
}

// The items of a comma-separated list, each as its words.
fn list(text: &str) -> Vec<Vec<&str>> {
    let words = words(text);
    words
        .split(|word| *word == ",")
        .map(<[_]>::to_vec)
        .collect()
}

// The words of a statement. Quoted names and values, and parentheses with all that is in them,
// stay within their word; a comma outside them is a word of its own.
fn words(sql: &str) -> Vec<&str> {
    let mut words = Vec::new();
    let (mut start, mut depth, mut quote) = (None, 0_usize, None);
    let mut characters = sql.char_indices();
    while let Some((at, c)) = characters.next() {
        if quote.is_none() && depth == 0 && (c.is_whitespace() || c == ',') {
            words.extend(start.take().map(|start| &sql[start..at]));
            if c == ',' {
                words.push(",");
            }
            continue;
        }
        start.get_or_insert(at);
        match (quote, c) {
            (Some('\''), '\\') => {
                characters.next();
            }
            (Some(open), c) if c == open => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, _) => {}
        }
    }
    words.extend(start.map(|start| &sql[start..]));
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    // A table with a key to each of `others`.
    fn table(name: &str, others: &[&str]) -> Table {
        let keys: String = others
            .iter()
            .map(|other| format!(r#", FOREIGN KEY ("of") REFERENCES "{other}" ("id")"#))
            .collect();
        let sql = format!(r#"CREATE TABLE "{name}" ( "id" integer PRIMARY KEY{keys} )"#);
        declared(&words(&sql)).unwrap()
    }

    #[test]
    fn a_pattern_comes_after_those_its_tables_refer_to() {
        let ordered = referred_to_first(vec![
            (
                "shop::*",
                vec![table("order", &["user", "order", "elsewhere"])],
            ),
            ("users::*", vec![table("user", &["tenant"])]),
            ("tenants::*", vec![table("tenant", &[])]),
        ]);
        assert_eq!(ordered.unwrap(), ["tenants::*", "users::*", "shop::*"]);

        // One within another does not wait for the tables they share.
        let ordered = referred_to_first(vec![
            ("app::users", vec![table("user", &["order"])]),
            (
                "app::*",
                vec![table("user", &["order"]), table("order", &["user"])],
            ),
        ]);
        assert_eq!(ordered.unwrap(), ["app::*", "app::users"]);

        let crossed = referred_to_first(vec![
            ("tenants::*", vec![table("tenant", &[])]),
            (
                "a::*",
                vec![table("egg", &["hen"]), table("nest", &["tenant"])],
            ),
            ("b::*", vec![table("hen", &[]), table("perch", &["nest"])]),
        ]);
        assert_eq!(
            crossed.unwrap_err(),
            "the entities of `a::*`, `b::*` refer to each other: give them to one call, by a \
             module that holds them all"
        );
    }
}
