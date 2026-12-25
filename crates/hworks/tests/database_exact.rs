#![forbid(unsafe_code)]
// What hworks' own tables compare as text is compared exactly on every database: case, accents
// and spaces at the end count.
#![cfg(all(feature = "sqlite", feature = "remote"))]

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use hworks::prelude::*;
use hworks::sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};

#[allow(unused)] // only some of it
mod databases;
use databases::on_every_database;
#[path = "databases/logs.rs"]
mod logs;
use logs::Logs;

// The columns of hworks' tables that are not numbers. What is in the first list the database
// matches, orders or keeps unique; what is in the second it only stores and gives back.
const COMPARED: &[&str] = &[
    "hworks_idempotency.caller_hash",
    "hworks_idempotency.key_hash",
    "hworks_idempotency.owner",
    "hworks_idempotency.request_hash",
    "hworks_job_store.token",
    "hworks_jobs.id",
    "hworks_jobs.name",
    "hworks_jobs.owner",
    "hworks_jobs.state",
    "hworks_refresh_tokens.family",
    "hworks_refresh_tokens.hash",
    "hworks_refresh_tokens.previous",
    "hworks_refresh_tokens.user_id",
    "hworks_remote_events.claim",
    "hworks_remote_events.event",
    "hworks_remote_events.subscriber",
    "hworks_remote_subscribers.name",
];
const STORED: &[&str] = &[
    "hworks_idempotency.outcome",
    "hworks_jobs.payload",
    "hworks_jobs.result",
    "hworks_remote_payloads.payload",
    "hworks_remote_subscribers.events",
];

#[command(result = u32)]
pub struct SyncUrl;

#[command(result = u32, name = "syncurl")]
pub struct LowerCase;

#[command_handler]
pub struct SyncUrlHandler;

impl CommandHandler for SyncUrlHandler {
    type Command = SyncUrl;

    async fn handle(&self, _: SyncUrl) -> Result<u32> {
        Ok(1)
    }
}

#[command_handler]
pub struct LowerCaseHandler;

impl CommandHandler for LowerCaseHandler {
    type Command = LowerCase;

    async fn handle(&self, _: LowerCase) -> Result<u32> {
        Ok(2)
    }
}

#[endpoint]
pub struct Pay;

impl Endpoint for Pay {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/pay").allow_anonymous().idempotent();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[event]
pub struct Paid {
    pub id: u32,
}

fn app(url: &str) -> App {
    App::new()
        .without_discovery()
        .database(url)
        .migrate_on_start()
}

struct Column {
    table: String,
    name: String,
    kind: String,
    exact: bool,
    // A key, a unique index or another index has it.
    indexed: bool,
}

async fn columns(db: &DatabaseConnection) -> Vec<Column> {
    let sql = match db.get_database_backend() {
        DbBackend::Postgres => {
            "SELECT c.relname::text, a.attname::text, t.typname::text, \
             CASE WHEN (t.typname = 'bytea' OR t.typname IN ('text', 'varchar') \
                 AND co.collisdeterministic) AND NOT EXISTS (SELECT 1 FROM pg_index i \
                 CROSS JOIN LATERAL unnest(i.indkey::int2[], i.indcollation::oid[]) \
                 AS k(attnum, coll) JOIN pg_collation ic ON ic.oid = k.coll \
                 WHERE i.indrelid = c.oid AND k.attnum = a.attnum \
                 AND NOT ic.collisdeterministic) THEN 'exact' ELSE '' END, \
             CASE WHEN EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = c.oid \
                 AND a.attnum = ANY (i.indkey::int2[])) THEN 'indexed' ELSE '' END \
             FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
             JOIN pg_type t ON t.oid = a.atttypid \
             LEFT JOIN pg_collation co ON co.oid = a.attcollation \
             WHERE c.relkind = 'r' AND a.attnum > 0 AND NOT a.attisdropped \
             AND c.relnamespace = (SELECT oid FROM pg_namespace WHERE nspname = current_schema()) \
             AND substr(c.relname, 1, 7) = 'hworks_'"
        }
        // Their text ignores case unless its collation is binary, and then a space at the end
        // unless it does not pad.
        DbBackend::MySql => {
            "SELECT CAST(c.TABLE_NAME AS CHAR), CAST(c.COLUMN_NAME AS CHAR), \
             CAST(c.DATA_TYPE AS CHAR), \
             CASE WHEN c.DATA_TYPE IN ('varbinary', 'blob', 'mediumblob', 'longblob') \
                 OR c.COLLATION_NAME IN ('utf8mb4_0900_bin', 'utf8mb4_nopad_bin') \
                 THEN 'exact' ELSE '' END, \
             CASE WHEN EXISTS (SELECT 1 FROM information_schema.STATISTICS s \
                 WHERE s.TABLE_SCHEMA = c.TABLE_SCHEMA AND s.TABLE_NAME = c.TABLE_NAME \
                 AND s.COLUMN_NAME = c.COLUMN_NAME) THEN 'indexed' ELSE '' END \
             FROM information_schema.COLUMNS c \
             WHERE c.TABLE_SCHEMA = DATABASE() AND SUBSTR(c.TABLE_NAME, 1, 7) = 'hworks_'"
        }
        _ => {
            "SELECT m.name, c.name, lower(c.type), \
             CASE WHEN (lower(c.type) LIKE '%blob%' OR lower(c.type) LIKE '%char%' \
                 OR lower(c.type) LIKE '%text%') AND instr(lower(m.sql), 'collate') = 0 \
                 AND NOT EXISTS (SELECT 1 FROM pragma_index_list(m.name) l \
                 JOIN pragma_index_xinfo(l.name) x \
                 WHERE x.key = 1 AND x.name = c.name AND x.coll <> 'BINARY') \
                 THEN 'exact' ELSE '' END, \
             CASE WHEN c.pk > 0 OR EXISTS (SELECT 1 FROM pragma_index_list(m.name) l \
                 JOIN pragma_index_xinfo(l.name) x WHERE x.key = 1 AND x.name = c.name) \
                 THEN 'indexed' ELSE '' END \
             FROM sqlite_master m JOIN pragma_table_info(m.name) c \
             WHERE m.type = 'table' AND substr(m.name, 1, 7) = 'hworks_'"
        }
    };
    let statement = Statement::from_string(db.get_database_backend(), sql);
    let rows = db.query_all_raw(statement).await.unwrap();
    rows.into_iter()
        .map(|row| {
            let text = |at| row.try_get_by_index::<String>(at).unwrap();
            Column {
                table: text(0),
                name: text(1),
                kind: text(2),
                exact: text(3) == "exact",
                indexed: text(4) == "indexed",
            }
        })
        .collect()
}

// The names of hworks' tables in the sources, so that none is left out of the start below.
fn declared(directory: &Path, tables: &mut BTreeSet<String>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            declared(&path, tables);
        } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("tests.rs") {
            let source = std::fs::read_to_string(&path).unwrap();
            for rest in source.split("table_name = \"hworks_").skip(1) {
                tables.insert(format!("hworks_{}", rest.split('"').next().unwrap()));
            }
        }
    }
}

async fn every_text_that_hworks_compares_is_exact(url: String) {
    // Everything that keeps a table of hworks' own.
    let everything = || {
        app(&url)
            .command_handler::<SyncUrlHandler>()
            .endpoint::<Pay>()
            .jwt(Jwt::hs256("a-test-secret-that-is-long-enough-for-hs256"))
            .refresh_tokens(
                RefreshTokens::new()
                    .access_valid_for(Duration::from_secs(60))
                    .refresh_valid_for(Duration::from_secs(600)),
            )
            .remote_server(RemoteServer::new("0123456789abcdef-0123456789abcdef").event::<Paid>())
    };
    let _app = TestApp::new(everything()).await;
    // A start on the tables as hworks has them says nothing about them.
    let (logs, _logging) = Logs::capture();
    let _again = TestApp::new(everything()).await;
    for said in ["HWorks' own tables", "schema sync"] {
        assert_eq!(logs.lines_with(said), [""; 0]);
    }
    let db = Database::connect(url.as_str()).await.unwrap();
    let columns = columns(&db).await;

    let tables: BTreeSet<String> = columns.iter().map(|column| column.table.clone()).collect();
    let mut in_the_sources = BTreeSet::new();
    declared(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src").as_path(),
        &mut in_the_sources,
    );
    assert_eq!(
        tables, in_the_sources,
        "the start makes every table of hworks'"
    );

    // The numbers are of integer types alone.
    let others = columns.iter().filter(|column| !column.kind.contains("int"));
    let mut found = BTreeSet::new();
    let mut inexact = Vec::new();
    for column in others {
        let name = format!("{}.{}", column.table, column.name);
        if !column.exact && (column.indexed || !STORED.contains(&name.as_str())) {
            inexact.push(format!("{name} ({})", column.kind));
        }
        found.insert(name);
    }
    let listed: BTreeSet<String> = COMPARED.iter().chain(STORED).map(|&c| c.into()).collect();
    assert_eq!(
        found, listed,
        "a column that is no number goes on one of the lists"
    );
    assert_eq!(inexact, [""; 0], "compared, and not exact");
}
on_every_database!(every_text_that_hworks_compares_is_exact);

// The job's name is all that tells a worker whose it is.
async fn a_sync_url_worker_leaves_a_syncurl_job(url: String) {
    let sender = TestApp::new(app(&url).command_handler::<LowerCaseHandler>()).await;
    let id = sender.jobs().enqueue(LowerCase).await.unwrap();
    let worker = TestApp::new(app(&url).command_handler::<SyncUrlHandler>()).await;
    worker.run_jobs().await;
    let db = Database::connect(url.as_str()).await.unwrap();
    let unclaimed = "SELECT COUNT(*) FROM hworks_jobs WHERE attempts = 0";
    let statement = Statement::from_string(db.get_database_backend(), unclaimed);
    let row = db.query_one_raw(statement).await.unwrap().unwrap();
    assert_eq!(row.try_get_by_index::<i64>(0).unwrap(), 1);
    sender.run_jobs().await;
    assert_eq!(
        sender.jobs().result::<LowerCase>(id).await.unwrap(),
        Some(2)
    );
}
on_every_database!(a_sync_url_worker_leaves_a_syncurl_job);
