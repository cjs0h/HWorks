// The commands that run an application, through the real binary and a real `cargo run` of
// `fixtures/commands-api`.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};
use serde_json::Value;

// The harness of the database tests of hworks.
#[path = "../../hworks/tests/databases/mod.rs"]
#[allow(dead_code, unused_macros, unused_imports)]
mod databases;
use databases::Engine;

const PACKAGE: &str = "fixture-commands-api";
const SECRET: &str = "a-test-secret-that-is-long-enough-for-hs256";

// Every run builds the same binary, some with other features, so they take turns.
static CARGO: Mutex<()> = Mutex::new(());

fn turn() -> MutexGuard<'static, ()> {
    CARGO.lock().unwrap_or_else(PoisonError::into_inner)
}

fn directory(name: &str) -> PathBuf {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    directory
}

// From the workspace, as a developer's shell would be: without what cargo gave this test.
fn shell(program: &str) -> Command {
    let mut command = Command::new(program);
    command.current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        // Settings of the build are kept.
        let kept = ["CARGO_HOME", "CARGO_TARGET_DIR", "CARGO_INCREMENTAL"].contains(&&*text)
            || text.starts_with("CARGO_PROFILE_");
        let of_cargo = text.starts_with("CARGO_") && !kept;
        if of_cargo || text.starts_with("HWORKS_") || text.starts_with("FIXTURE_") {
            command.env_remove(&name);
        }
    }
    for name in ["DATABASE_URL", "JWT_SECRET", "SMTP_URL"] {
        command.env_remove(name);
    }
    command.env("CARGO", env!("CARGO"));
    command
}

fn hworks_with(arguments: &[&str], variables: &[(&str, &str)]) -> Output {
    let _turn = turn();
    // As cargo starts it for `cargo hworks ..`.
    shell(env!("CARGO_BIN_EXE_cargo-hworks"))
        .arg("hworks")
        .args(arguments)
        .envs(variables.iter().copied())
        .output()
        .unwrap()
}

#[track_caller]
fn succeeds(arguments: &[&str], variables: &[(&str, &str)]) -> String {
    let output = hworks_with(arguments, variables);
    assert!(
        output.status.success(),
        "{arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[track_caller]
fn fails(arguments: &[&str], variables: &[(&str, &str)]) -> String {
    let output = hworks_with(arguments, variables);
    assert!(!output.status.success(), "{arguments:?} succeeded");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn text(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

fn json(path: &Path) -> Value {
    serde_json::from_str(&text(path)).unwrap()
}

// The fixture serving, until dropped.
struct Server {
    process: Child,
    address: String,
    // What it logged while it started.
    started: String,
    // Closing it would break the server's logging.
    _log: BufReader<std::process::ChildStderr>,
}

impl Server {
    fn start(database: &str) -> Self {
        let _turn = turn();
        // On Unix `cargo run` becomes the application, so stopping this process stops it.
        let mut process = shell(env!("CARGO"))
            .args(["run", "--package", PACKAGE])
            .env("DATABASE_URL", database)
            .env("JWT_SECRET", SECRET)
            .env("SMTP_URL", "smtp://mail")
            .env("FIXTURE_LISTEN", "127.0.0.1:0")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(process.stderr.take().unwrap());
        let mut read = String::new();
        let address = loop {
            let mut line = String::new();
            assert_ne!(log.read_line(&mut line).unwrap(), 0, "no server: {read}");
            if let Some((_, address)) = line.split_once("listening on ") {
                break address.trim().to_owned();
            }
            read.push_str(&line);
        };
        Self {
            process,
            address,
            started: read,
            _log: log,
        }
    }

    fn get(&self, path: &str) -> Value {
        let mut stream = TcpStream::connect(&self.address).unwrap();
        let address = &self.address;
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nhost: {address}\r\nconnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        serde_json::from_str(body).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
fn the_document_and_the_client_are_those_of_the_running_application() {
    let directory = directory("commands-document");
    let database = format!("sqlite:{}?mode=rwc", directory.join("served.db").display());
    let server = Server::start(&database);
    let served = server.get("/openapi.json");
    let release = server.get("/openapi/release-1.json");
    drop(server);
    assert_ne!(served, release);

    // Relative to where the command is run from, and in folders that are not there yet.
    let out = directory.join("new/folder/openapi.json");
    let old = directory.join("release-1.json");
    let output = succeeds(
        &["openapi", "--out", out.to_str().unwrap(), "-p", PACKAGE],
        &[],
    );
    succeeds(
        &[
            "openapi",
            "--out",
            old.to_str().unwrap(),
            "--release",
            "release-1",
            "--package",
            PACKAGE,
        ],
        &[],
    );
    // The application prints as it starts, on the way to nowhere near the document.
    assert!(output.contains("starting the commands fixture"), "{output}");
    assert_eq!(json(&out), served);
    assert_eq!(json(&old), release);

    for (name, document, release) in [
        ("main", &out, &[][..]),
        ("release-1", &old, &["--release", "release-1"][..]),
    ] {
        let direct = directory.join(format!("{name}/api.ts"));
        let from = directory.join(format!("{name}-from.ts"));
        let arguments = ["client", "typescript", "-p", PACKAGE, "--out"];
        succeeds(
            &[&arguments[..], &[direct.to_str().unwrap()], release].concat(),
            &[],
        );
        succeeds(
            &[
                "client",
                "typescript",
                "--from",
                document.to_str().unwrap(),
                "--out",
                from.to_str().unwrap(),
            ],
            &[],
        );
        assert_eq!(text(&direct), text(&from), "{name}");
    }
    assert!(text(&directory.join("main/api.ts")).contains("countNotes"));
    assert!(text(&directory.join("release-1/api.ts")).contains("listNotes"));
}

#[test]
fn package_bin_and_features_reach_cargo() {
    let directory = directory("commands-arguments");
    let out = directory.join("openapi.json");
    let out = out.to_str().unwrap();
    let base = ["openapi", "--out", out, "-p", PACKAGE];
    for (features, has_extra) in [
        (&["--bin", "commands-api", "--features", "extra"][..], true),
        (&[][..], false),
    ] {
        succeeds(&[&base[..], features].concat(), &[]);
        let paths = &json(Path::new(out))["paths"];
        assert_eq!(paths.get("/extra").is_some(), has_extra, "{paths}");
    }
    fs::remove_file(out).unwrap();
    let wrong = fails(&[&base[..], &["--bin", "not-a-binary"]].concat(), &[]);
    assert!(wrong.contains("not-a-binary"), "{wrong}");
    let wrong = fails(&["openapi", "--out", out, "-p", "not-a-package"], &[]);
    assert!(wrong.contains("not-a-package"), "{wrong}");
    assert!(!Path::new(out).exists());
}

#[test]
fn a_command_that_fails_writes_nothing() {
    let directory = directory("commands-failures");
    let out = directory.join("out");
    let out = out.to_str().unwrap();
    for command in [&["openapi"][..], &["client", "typescript"][..]] {
        let arguments = [command, &["--out", out, "-p", PACKAGE]].concat();
        let wrong = fails(&[&arguments[..], &["--release", "nope"]].concat(), &[]);
        assert!(wrong.contains("there is no release `nope`"), "{wrong}");
        assert!(
            wrong.contains("`cargo run` for `openapi` failed"),
            "{wrong}"
        );
        let wrong = fails(&arguments, &[("FIXTURE_IDLE", "1")]);
        assert!(wrong.contains("ended without reporting"), "{wrong}");
        assert!(!Path::new(out).exists());
    }
    // A document file and the application are two sources, of which one is used.
    for application in [
        ["--package", PACKAGE],
        ["--bin", "commands-api"],
        ["--features", "extra"],
        ["--release", "release-1"],
    ] {
        let arguments = [
            "client",
            "typescript",
            "--from",
            "openapi.json",
            "--out",
            out,
        ];
        let wrong = fails(&[&arguments[..], &application].concat(), &[]);
        assert!(wrong.contains("cannot be used with"), "{wrong}");
    }
}

#[test]
fn an_application_that_takes_a_router_is_not_left_to_serve() {
    let directory = directory("commands-router");
    let out = directory.join("openapi.json");
    succeeds(
        &["openapi", "--out", out.to_str().unwrap(), "-p", PACKAGE],
        &[("FIXTURE_ROUTER", "1")],
    );
    assert_eq!(json(&out)["info"]["title"], "Commands API");
}

#[test]
fn what_the_shell_holds_from_another_run_is_not_passed_on() {
    let directory = directory("commands-stale");
    let out = directory.join("openapi.json");
    let stale = directory.join("stale.json");
    succeeds(
        &["openapi", "--out", out.to_str().unwrap(), "-p", PACKAGE],
        &[
            ("HWORKS_COMMAND", "migrate"),
            ("HWORKS_OUT", stale.to_str().unwrap()),
            ("HWORKS_RELEASE", "nope"),
        ],
    );
    assert!(out.exists() && !stale.exists());
}

async fn lines(db: &DatabaseConnection, sql: &str) -> Vec<String> {
    let statement = Statement::from_string(db.get_database_backend(), sql);
    db.query_all_raw(statement)
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get("", "line").unwrap())
        .collect()
}

// Every table, column and index, and which migrations ran when.
async fn state(url: &str) -> Vec<String> {
    let db = Database::connect(url).await.unwrap();
    let schema = match db.get_database_backend() {
        DbBackend::Postgres => {
            "SELECT table_name || '.' || column_name || ' ' || data_type AS line \
             FROM information_schema.columns WHERE table_schema = 'public' \
             UNION ALL SELECT tablename || ' ' || indexdef FROM pg_indexes \
             WHERE schemaname = 'public' ORDER BY line"
        }
        DbBackend::MySql => {
            "SELECT CAST(CONCAT(table_name, '.', column_name, ' ', column_type) AS CHAR) AS line \
             FROM information_schema.columns WHERE table_schema = DATABASE() \
             UNION ALL SELECT CAST(CONCAT(table_name, ' ', index_name, ' ', column_name) AS CHAR) \
             FROM information_schema.statistics WHERE table_schema = DATABASE() ORDER BY line"
        }
        _ => "SELECT name || ' ' || coalesce(sql, '') AS line FROM sqlite_master ORDER BY name",
    };
    let mut state = lines(&db, schema).await;
    let statement = Statement::from_string(
        db.get_database_backend(),
        "SELECT version, applied_at FROM seaql_migrations",
    );
    for row in db.query_all_raw(statement).await.unwrap() {
        let version: String = row.try_get("", "version").unwrap();
        let at: i64 = row.try_get("", "applied_at").unwrap();
        state.push(format!("applied {version} {at}"));
    }
    db.close().await.unwrap();
    state
}

// With the database setting alone: no token secret, and nothing the factory asks for.
async fn migrates(url: String, features: &[&str]) {
    let arguments = [&["migrate", "-p", PACKAGE][..], features].concat();
    let variables = [("DATABASE_URL", url.as_str())];
    let mut states = Vec::new();
    for _ in 0..2 {
        let output = succeeds(&arguments, &variables);
        let steps: Vec<_> = output
            .lines()
            .filter_map(|line| line.strip_prefix("HWorks: "))
            .collect();
        assert_eq!(
            steps,
            [
                "App::migrations: every migration is applied",
                "App::sync_schema: the tables of `commands_api::entities::*` are up to date",
                "HWorks' own tables are up to date: `hworks_jobs`, `hworks_job_store`, \
                 `hworks_refresh_tokens`, `hworks_idempotency`",
            ]
        );
        states.push(state(&url).await);
    }
    for table in [
        "audit",
        "note",
        "hworks_jobs",
        "hworks_job_store",
        "hworks_refresh_tokens",
        "hworks_idempotency",
    ] {
        assert!(
            states[0].iter().any(|line| {
                line.strip_prefix(table)
                    .is_some_and(|rest| rest.starts_with([' ', '.']))
            }),
            "no table {table}: {:#?}",
            states[0]
        );
    }
    assert_eq!(states[0], states[1], "the second run changed something");
}

#[tokio::test]
async fn migrate_creates_the_tables_on_sqlite() {
    databases::run(Engine::Sqlite, |url| migrates(url, &[])).await;
}

#[tokio::test]
#[ignore = "needs a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
async fn migrate_creates_the_tables_on_postgres() {
    databases::run(Engine::Postgres, |url| {
        migrates(url, &["--features", "postgres"])
    })
    .await;
}

#[tokio::test]
#[ignore = "needs a MySQL server: set HWORKS_TEST_MYSQL_URL"]
async fn migrate_creates_the_tables_on_mysql() {
    databases::run(Engine::Mysql, |url| migrates(url, &["--features", "mysql"])).await;
}

#[tokio::test]
#[ignore = "needs a MariaDB server: set HWORKS_TEST_MARIADB_URL"]
async fn migrate_creates_the_tables_on_mariadb() {
    databases::run(Engine::MariaDb, |url| {
        migrates(url, &["--features", "mysql"])
    })
    .await;
}

#[test]
fn migrate_names_the_database_setting_that_is_missing() {
    let wrong = fails(&["migrate", "-p", PACKAGE], &[]);
    assert!(wrong.contains("App::database"), "{wrong}");
    assert!(wrong.contains("`DATABASE_URL` is not set"), "{wrong}");
}

// State, attempts and owner of the one job.
async fn job(db: &DatabaseConnection) -> (String, i64, Option<String>) {
    let statement = Statement::from_string(
        DbBackend::Sqlite,
        "SELECT CAST(state AS TEXT) AS state, attempts, CAST(owner AS TEXT) AS owner \
         FROM hworks_jobs",
    );
    let row = db.query_one_raw(statement).await.unwrap().unwrap();
    (
        row.try_get("", "state").unwrap(),
        row.try_get("", "attempts").unwrap(),
        row.try_get("", "owner").unwrap(),
    )
}

// The fixture queues jobs, has handlers on the bus, limits a rate, keeps refresh tokens in its
// database and has an idempotent endpoint.
#[tokio::test]
async fn a_command_starts_no_worker_and_no_background_work() {
    let directory = directory("commands-quiet");
    let url = format!("sqlite:{}?mode=rwc", directory.join("quiet.db").display());
    let out = directory.join("openapi.json");
    let openapi = ["openapi", "--out", out.to_str().unwrap(), "-p", PACKAGE];
    let migrate = ["migrate", "-p", PACKAGE];
    // A start would succeed with these.
    let everything = [
        ("DATABASE_URL", url.as_str()),
        ("JWT_SECRET", SECRET),
        ("SMTP_URL", "smtp://mail"),
    ];
    // What starts logs as it does, and the job's handler prints when it runs. A command logs
    // only the migrations it applies.
    let quiet = |arguments: &[&str], variables: &[(&str, &str)], logged: &[&str]| {
        let output = hworks_with(arguments, variables);
        let printed = String::from_utf8_lossy(&output.stdout);
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{arguments:?}: {log}");
        let lines: Vec<_> = log
            .lines()
            .filter_map(|line| line.strip_prefix("HWorks: "))
            .collect();
        assert_eq!(lines, logged, "{arguments:?}: {log}");
        assert!(!printed.contains("mailing"), "{arguments:?}: {printed}");
    };
    let applied = ["applying migration `main`", "applied migration `main`"];
    quiet(&migrate, &everything, &applied);

    let db = Database::connect(&url).await.unwrap();
    // Due since ever and for ever: the first worker to look takes it. The texts that are
    // compared are kept as bytes.
    let due = r#"INSERT INTO hworks_jobs
        (name, ready_at, id, state, attempts, expires_at, payload) VALUES
        (CAST('note.mail' AS BLOB), 0, CAST('00000000000000000000000000000001' AS BLOB),
         CAST('pending' AS BLOB), 0, 9223372036854775807, '"{\"text\":\"due\"}"')"#;
    db.execute_unprepared(due).await.unwrap();
    let untouched = ("pending".to_owned(), 0, None);

    quiet(&migrate, &everything, &[]);
    quiet(&openapi, &everything, &[]);
    assert_eq!(job(&db).await, untouched);
    // The document needs nothing from the environment.
    quiet(&openapi, &[], &[]);
    assert!(json(&out)["paths"]["/notes"]["post"].is_object());

    // The same application, served: it starts all of this, and takes the job.
    let server = Server::start(&url);
    for line in [
        "command note.mail -> MailHandler",
        "event note.sent -> OnNoteSent",
        "POST /notes -> SendNote",
    ] {
        assert!(server.started.contains(line), "{line}: {}", server.started);
    }
    // Jobs, refresh tokens and idempotency records are all in the database.
    assert!(
        !server.started.contains("kept in memory"),
        "{}",
        server.started
    );
    let taken = async {
        while job(&db).await.0 != "succeeded" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let waited = tokio::time::timeout(Duration::from_secs(60), taken).await;
    assert!(
        waited.is_ok(),
        "no worker took the job: {:?}",
        job(&db).await
    );
    db.close().await.unwrap();
}

// The three commands, as arguments that would succeed, writing to `out`.
fn all_three(out: &str) -> [Vec<&str>; 3] {
    [
        vec!["migrate", "-p", PACKAGE],
        vec!["openapi", "--out", out, "-p", PACKAGE],
        vec!["client", "typescript", "--out", out, "-p", PACKAGE],
    ]
}

#[test]
fn an_application_that_never_starts_fails_every_command() {
    let directory = directory("commands-idle");
    let out = directory.join("out");
    for arguments in all_three(out.to_str().unwrap()) {
        let wrong = fails(&arguments, &[("FIXTURE_IDLE", "1")]);
        assert!(wrong.contains("ended without reporting"), "{wrong}");
        assert!(wrong.contains("serve() or into_router()"), "{wrong}");
    }
    assert!(!out.exists());
}

#[test]
fn a_failure_the_application_ends_well_after_fails_every_command() {
    let directory = directory("commands-swallowed");
    let out = directory.join("out");
    let database = format!("sqlite:{}?mode=rwc", directory.join("m.db").display());
    let swallow = ("FIXTURE_SWALLOW", "1");
    for arguments in all_three(out.to_str().unwrap()) {
        // Nothing to migrate without DATABASE_URL, and no release of this name.
        let arguments = if arguments[0] == "migrate" {
            arguments
        } else {
            [&arguments[..], &["--release", "nope"]].concat()
        };
        let wrong = fails(&arguments, &[swallow]);
        assert!(wrong.contains("reported that"), "{wrong}");
    }
    // A second application that fails is not made up for by the first, which did the job.
    for arguments in all_three(out.to_str().unwrap()) {
        let variables = [
            swallow,
            ("FIXTURE_SECOND", "1"),
            ("DATABASE_URL", &database),
        ];
        let wrong = fails(&arguments, &variables);
        assert!(wrong.contains("reported that"), "{wrong}");
    }
    assert!(!out.exists());
}

#[test]
fn an_application_that_is_killed_fails_every_command() {
    let directory = directory("commands-killed");
    let out = directory.join("out");
    let database = format!("sqlite:{}?mode=rwc", directory.join("m.db").display());
    for arguments in all_three(out.to_str().unwrap()) {
        let variables = [("FIXTURE_ABORT", "1"), ("DATABASE_URL", database.as_str())];
        let wrong = fails(&arguments, &variables);
        assert!(wrong.contains("signal"), "{wrong}");
    }
    assert!(!out.exists());
}

#[test]
#[ignore = "needs npm and fetches TypeScript"]
fn the_client_of_the_application_passes_tsc() {
    let directory = directory("commands-tsc");
    let out = directory.join("api.ts");
    succeeds(
        &[
            "client",
            "typescript",
            "--out",
            out.to_str().unwrap(),
            "-p",
            PACKAGE,
        ],
        &[],
    );
    let output = Command::new("npx")
        .args([
            "--yes",
            "-p",
            "typescript@5",
            "tsc",
            "--strict",
            "--noEmit",
            "--target",
            "es2022",
            "--lib",
            "es2022,dom",
            "api.ts",
        ])
        .current_dir(&directory)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn routes_lists_the_applications_endpoints_and_nothing_else() {
    // With nothing set in the environment, and no database.
    let printed = succeeds(&["routes", "--json", "-p", PACKAGE], &[]);
    // Nothing the application prints on the way is in it.
    let list: Value = serde_json::from_str(&printed).unwrap();
    let paths: Vec<_> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"/notes"), "{paths:?}");
    assert!(!paths.contains(&"/openapi.json"), "{paths:?}");

    let table = succeeds(&["routes", "-p", PACKAGE], &[]);
    let mut lines = table.lines();
    assert!(lines.next().unwrap().starts_with("METHOD  PATH"), "{table}");
    assert_eq!(lines.count(), paths.len(), "{table}");
    assert!(table.contains("SendNote"), "{table}");
}
