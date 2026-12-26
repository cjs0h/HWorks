// Compiles and tests the projects the binary generates. They are made in the temporary folder,
// outside this workspace, and share one target folder inside it.

use std::fs;
use std::io::{BufRead, BufReader, Lines, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};
use serde_json::Value;

// The harness of the database tests of hworks.
#[path = "../../hworks/tests/databases/mod.rs"]
#[allow(dead_code, unused_macros, unused_imports)]
mod databases;

use databases::Engine;

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("hworks-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// The one target folder of every generated project.
fn target() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("scaffold")
}

// Without the variables a generated application reads, which `openapi`, `client` and `migrate`
// run.
fn hworks(folder: &Path, arguments: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-hworks"))
        .arg("hworks")
        .args(arguments)
        .current_dir(folder)
        .env_remove("DATABASE_URL")
        .env_remove("JWT_SECRET")
        .env_remove("COOKIE_KEY")
        .env("CARGO_TARGET_DIR", target())
        .output()
        .unwrap();
    assert!(output.status.success(), "{arguments:?}: {}", text(&output));
    text(&output)
}

// Without the variables a generated application reads, unless the caller sets them. The tests of
// a project on a server run without one.
fn cargo(project: &Path, arguments: &[&str], variables: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO"));
    command
        .args(arguments)
        .current_dir(project)
        .env_remove("DATABASE_URL")
        .env_remove("JWT_SECRET")
        .env_remove("COOKIE_KEY")
        .env("CARGO_TARGET_DIR", target())
        .env("TEST_DATABASE_URL", "sqlite::memory:")
        .envs(variables.iter().copied());
    command
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn passes(project: &Path, arguments: &[&str], variables: &[(&str, &str)]) -> String {
    let output = cargo(project, arguments, variables).output().unwrap();
    assert!(output.status.success(), "{arguments:?}: {}", text(&output));
    text(&output)
}

fn tests_pass(project: &Path, count: usize, variables: &[(&str, &str)]) {
    let out = passes(project, &["test"], variables);
    let expected = format!("test result: ok. {count} passed; 0 failed; 0 ignored");
    assert!(out.contains(&expected), "{out}");
}

// Runs the project with LISTEN_ADDR naming a port of the system's choosing, and asks it for
// `path`. It reads no `DATABASE_URL` but the one among `variables`.
fn served(project: &Path, path: &str, variables: &[(&str, &str)]) -> String {
    let mut server = Command::new(env!("CARGO"))
        .arg("run")
        .current_dir(project)
        .env_remove("DATABASE_URL")
        .env("CARGO_TARGET_DIR", target())
        .env("LISTEN_ADDR", "127.0.0.1:0")
        .envs(variables.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut log = BufReader::new(server.stderr.take().unwrap()).lines();
    let address = log.by_ref().map(Result::unwrap).find_map(|line| {
        let (_, address) = line.split_once("listening on ")?;
        Some(address.to_owned())
    });
    let answer = address.as_ref().map(|address| {
        let mut stream = TcpStream::connect(address).unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nhost: {address}\r\nconnection: close");
        write!(stream, "{request}\r\n\r\n").unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    });
    // On Unix `cargo run` becomes the application, so stopping this process stops it.
    server.kill().unwrap();
    server.wait().unwrap();
    // The fallback of the setting.
    assert_ne!(address.as_deref(), Some("127.0.0.1:3000"));
    answer.expect("the project did not listen")
}

fn edit(file: &Path, old: &str, new: &str) {
    let text = fs::read_to_string(file).unwrap();
    assert!(text.contains(old), "{text}");
    fs::write(file, text.replacen(old, new, 1)).unwrap();
}

#[test]
#[ignore = "compiles generated projects"]
fn a_new_project_builds_and_passes_its_tests_on_every_database() {
    for db in ["sqlite", "postgres", "mysql"] {
        let folder = Folder::new(&format!("new-{db}"));
        hworks(&folder.0, &["new", "demo", "--db", db]);
        let project = folder.0.join("demo");

        passes(&project, &["build"], &[]);
        tests_pass(&project, 1, &[]);
        passes(&project, &["fmt", "--check"], &[]);

        hworks(
            &project,
            &[
                "add",
                "notes/create",
                "--method",
                "post",
                "--route",
                "/notes",
                "--anonymous",
            ],
        );

        tests_pass(&project, 2, &[]);
        passes(&project, &["fmt", "--check"], &[]);
        passes(
            &project,
            &["clippy", "--all-targets", "--", "-D", "warnings"],
            &[],
        );
    }
}

// The tests of a project run on the server it is for, on SQLite when told to, and not at all when
// they are switched off.
async fn tests_run_on(engine: Engine, db: &str) {
    let name = format!("tested-{engine:?}").to_lowercase();
    let folder = Folder::new(&name);
    hworks(&folder.0, &["new", &name, "--db", db, "--auth"]);
    let project = folder.0.join(&name);
    let resource = "make resource Post title:string:unique body:text? author:ref:user";
    hworks(&project, &resource.split(' ').collect::<Vec<_>>());
    let ran = |out: &str| {
        let (_, rest) = out.split_once("test result: ").unwrap();
        let number = |what: &str| {
            let (before, _) = rest.split_once(what).unwrap();
            before.rsplit(' ').next().unwrap().parse::<usize>().unwrap()
        };
        (number(" passed"), number(" failed"), number(" ignored"))
    };

    databases::run(engine, |url| async move {
        let server = [("TEST_DATABASE_URL", url.as_str())];
        let (passed, failed, ignored) = ran(&passes(&project, &["test"], &server));
        assert!(passed > 30 && failed == 0 && ignored == 0, "{passed}");
        // The database that the URL names is left alone.
        let db = Database::connect(&url).await.unwrap();
        let tables = "SELECT table_name FROM information_schema.tables \
                      WHERE table_name IN ('user', 'post', 'note') AND table_schema = ";
        let schema = match db.get_database_backend() {
            DbBackend::Postgres => "current_schema()",
            _ => "DATABASE()",
        };
        let tables = Statement::from_string(db.get_database_backend(), format!("{tables}{schema}"));
        assert!(db.query_all_raw(tables).await.unwrap().is_empty());
        db.close().await.unwrap();

        let in_memory = passes(&project, &["test"], &[]);
        assert_eq!(ran(&in_memory), (passed, 0, 0));
        let off = passes(&project, &["test", "--no-default-features"], &server);
        assert_eq!(ran(&off), (0, 0, passed));
        assert!(off.contains("ignored, database-tests is off"), "{off}");
        let lint = [
            "clippy",
            "--all-targets",
            "--no-default-features",
            "--",
            "-D",
            "warnings",
        ];
        passes(&project, &lint, &[]);
        passes(&project, &["fmt", "--check"], &[]);

        let mut unset = cargo(&project, &["test", "lists_the_notes"], &[]);
        let output = unset.env_remove("TEST_DATABASE_URL").output().unwrap();
        assert!(!output.status.success());
        let said = text(&output);
        assert!(said.contains("App::test_database: "), "{said}");
        assert!(said.contains("`TEST_DATABASE_URL`"), "{said}");
    })
    .await;
}

#[tokio::test]
#[ignore = "compiles a generated project and needs a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
async fn the_tests_of_a_project_run_on_postgres() {
    tests_run_on(Engine::Postgres, "postgres").await;
}

#[tokio::test]
#[ignore = "compiles a generated project and needs a MySQL server: set HWORKS_TEST_MYSQL_URL"]
async fn the_tests_of_a_project_run_on_mysql() {
    tests_run_on(Engine::Mysql, "mysql").await;
}

#[tokio::test]
#[ignore = "compiles a generated project and needs a MariaDB server: set HWORKS_TEST_MARIADB_URL"]
async fn the_tests_of_a_project_run_on_mariadb() {
    tests_run_on(Engine::MariaDb, "mysql").await;
}

// A new project's start makes its table on the server, and the endpoint that reads it answers.
// Each project has a name of its own: every one is built into the same target folder.
async fn serves_from(engine: Engine, db: &str) {
    let name = format!("served-{engine:?}").to_lowercase();
    let folder = Folder::new(&name);
    hworks(&folder.0, &["new", &name, "--db", db]);
    let project = folder.0.join(&name);
    databases::run(engine, |url| async move {
        let answer = served(&project, "/notes", &[("DATABASE_URL", &url)]);
        assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
        assert!(answer.ends_with("\r\n\r\n[]"), "{answer}");
    })
    .await;
}

#[tokio::test]
#[ignore = "compiles a generated project and needs a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
async fn a_new_project_serves_from_postgres() {
    serves_from(Engine::Postgres, "postgres").await;
}

#[tokio::test]
#[ignore = "compiles a generated project and needs a MySQL server: set HWORKS_TEST_MYSQL_URL"]
async fn a_new_project_serves_from_mysql() {
    serves_from(Engine::Mysql, "mysql").await;
}

#[tokio::test]
#[ignore = "compiles a generated project and needs a MariaDB server: set HWORKS_TEST_MARIADB_URL"]
async fn a_new_project_serves_from_mariadb() {
    serves_from(Engine::MariaDb, "mysql").await;
}

// A start of a generated project, its lines read as they come. `cargo run --quiet` adds none.
struct Logged {
    process: Child,
    lines: Lines<BufReader<ChildStderr>>,
    said: Vec<String>,
}

impl Logged {
    fn start(project: &Path, variables: &[(&str, &str)]) -> Self {
        let mut process = Command::new(env!("CARGO"))
            .args(["run", "--quiet"])
            .current_dir(project)
            .env_remove("DATABASE_URL")
            .env_remove("RUST_LOG")
            .env("CARGO_TARGET_DIR", target())
            .envs(variables.iter().copied())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(process.stderr.take().unwrap()).lines();
        Self {
            process,
            lines,
            said: Vec::new(),
        }
    }

    // The address it says it listens on, with what it said until then kept.
    fn address(&mut self) -> String {
        for line in self.lines.by_ref().map(Result::unwrap) {
            let address = line.split_once("listening on ").map(|(_, a)| a.to_owned());
            self.said.push(line);
            if let Some(address) = address {
                return address;
            }
        }
        panic!("the project did not listen: {:#?}", self.said)
    }

    // All it said, once stopped.
    fn stop(mut self) -> Vec<String> {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
        self.said.extend(self.lines.map(Result::unwrap));
        self.said
    }
}

fn status(address: &str, path: &str) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nhost: {address}\r\nconnection: close");
    write!(stream, "{request}\r\n\r\n").unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    answer.split(' ').nth(1).unwrap().to_owned()
}

// With no logging set up by the developer: the lines of the start and one for a failed request
// on stderr, as `RUST_LOG` says, and no word about the tables of the second start.
#[tokio::test]
#[ignore = "compiles generated projects and needs servers: set HWORKS_TEST_POSTGRES_URL, \
            HWORKS_TEST_MYSQL_URL and HWORKS_TEST_MARIADB_URL"]
async fn a_new_project_logs_its_start_and_a_failure_and_warns_of_no_schema() {
    let engines = [
        ("sqlite", vec![Engine::Sqlite]),
        ("postgres", vec![Engine::Postgres]),
        ("mysql", vec![Engine::Mysql, Engine::MariaDb]),
    ];
    for (db, engines) in engines {
        let name = format!("logged-{db}");
        let folder = Folder::new(&name);
        hworks(&folder.0, &["new", &name, "--db", db]);
        let project = folder.0.join(&name);
        let every = "make entity Stamp at:datetime seen:datetime?:unique code:string:unique \
                     link:url? amount:decimal flag:bool key:uuid doc:json? note:text? --timestamps";
        hworks(&project, &every.split_whitespace().collect::<Vec<_>>());
        hworks(&project, &["make", "auth"]);
        for engine in engines {
            let project = project.clone();
            databases::run(engine, |url| async move {
                let secret = "a-secret-of-this-test-that-is-long-enough";
                let variables = [
                    ("DATABASE_URL", url.as_str()),
                    ("JWT_SECRET", secret),
                    ("LISTEN_ADDR", "127.0.0.1:0"),
                ];
                // The first start makes the tables, the second compares them.
                let mut first = Logged::start(&project, &variables);
                first.address();
                first.stop();

                let mut second = Logged::start(&project, &variables);
                let address = second.address();
                let start = second.said.clone();
                let expected = |line: &String| {
                    ["GET /", "POST /", "PUT /", "DELETE /", "listening on "]
                        .iter()
                        .any(|part| line.starts_with(&format!("HWorks: {part}")))
                };
                assert!(start.iter().all(expected), "{engine:?}: {start:#?}");
                assert!(start.len() > 5, "{engine:?}: {start:#?}");

                let database = Database::connect(url.as_str()).await.unwrap();
                database
                    .execute_unprepared("DROP TABLE note")
                    .await
                    .unwrap();
                assert_eq!(status(&address, "/notes"), "500");
                let said = second.stop().split_off(start.len());
                assert_eq!(said.len(), 1, "{engine:?}: {said:#?}");
                assert!(said[0].starts_with("HWorks: 500 "), "{engine:?}: {said:#?}");

                // With the level at errors the start says nothing.
                let free = TcpListener::bind("127.0.0.1:0")
                    .unwrap()
                    .local_addr()
                    .unwrap();
                let address = free.to_string();
                let mut variables = variables.to_vec();
                variables.extend([("LISTEN_ADDR", address.as_str()), ("RUST_LOG", "error")]);
                let quiet = Logged::start(&project, &variables);
                let started = Instant::now();
                while TcpStream::connect(&address).is_err() {
                    assert!(started.elapsed() < Duration::from_secs(30), "no start");
                    thread::sleep(Duration::from_millis(50));
                }
                // The start has made the table again.
                database
                    .execute_unprepared("DROP TABLE note")
                    .await
                    .unwrap();
                assert_eq!(status(&address, "/notes"), "500");
                let said = quiet.stop();
                let failed = said.iter().filter(|line| line.starts_with("HWorks: 500 "));
                assert_eq!(failed.count(), 1, "{engine:?}: {said:#?}");
                assert_eq!(said.len(), 1, "{engine:?}: {said:#?}");
            })
            .await;
        }
    }
}

#[test]
#[ignore = "compiles generated projects"]
fn an_endpoint_that_needs_a_user_follows_the_sign_in_of_the_application() {
    let folder = Folder::new("sign-in");
    hworks(&folder.0, &["new", "unsigned"]);
    let project = folder.0.join("unsigned");
    hworks(&project, &["add", "users/get", "--route", "/users/{id}"]);

    // The application had no way to sign anyone in, and was given one. It still does not start
    // until the secret is there.
    let out = passes(&project, &["test"], &[]);
    assert!(out.contains("test result: ok. 2 passed"), "{out}");
    let output = cargo(&project, &["run"], &[]).output().unwrap();
    assert!(!output.status.success(), "{}", text(&output));
    let problem = "the environment variable `JWT_SECRET` is not set";
    assert!(text(&output).contains(problem), "{}", text(&output));

    hworks(&folder.0, &["new", "signed"]);
    let project = folder.0.join("signed");
    let main = project.join("src/main.rs");
    edit(
        &main,
        ".openapi(",
        ".jwt(Jwt::hs256(Env(\"JWT_SECRET\")))\n        .openapi(",
    );
    hworks(&project, &["add", "users/get", "--route", "/users/{id}"]);
    // A route with every kind of character the command takes.
    let awkward = "/café-$&;=:@!%20,+*()~|^[]\u{202e}/{post_id}/{*rest}";
    hworks(
        &project,
        &[
            "add",
            "posts/publish",
            "--method",
            "patch",
            "--route",
            awkward,
        ],
    );

    // The new tests replace the secret, so they need no variable.
    let out = passes(&project, &["test", "answers"], &[]);
    assert!(out.contains("test result: ok. 2 passed"), "{out}");
    let secret = [("JWT_SECRET", "the-secret-of-the-example-test-0123456789")];
    tests_pass(&project, 3, &secret);
    passes(&project, &["fmt", "--check"], &[]);

    edit(
        &main,
        ".openapi(",
        ".cookie_auth(\n            CookieAuth::new(Env(\"COOKIE_KEY\"))\n                \
         .valid_for(std::time::Duration::from_secs(60)),\n        )\n        .openapi(",
    );
    edit(
        &main,
        ".database(\"sqlite::memory:\")",
        ".database(\"sqlite::memory:\")\n            \
         .cookie_auth(\n                \
         CookieAuth::new(\"a-test-key-that-is-long-enough-for-cookies\")\n                    \
         .valid_for(std::time::Duration::from_secs(60)),\n            )",
    );
    hworks(&project, &["add", "users/delete", "--method", "delete"]);

    let out = passes(&project, &["test", "users::delete"], &[]);
    assert!(out.contains("test result: ok. 1 passed"), "{out}");
}

#[test]
#[ignore = "compiles generated projects"]
fn a_project_without_a_test_app_gets_tests_that_run_in_memory() {
    without_a_test_app("sqlite", &[]);
}

#[test]
#[ignore = "compiles a generated project and needs a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
fn a_project_without_a_test_app_gets_tests_that_run_on_its_own_database() {
    let server = std::env::var("HWORKS_TEST_POSTGRES_URL").unwrap();
    without_a_test_app("postgres", &[("TEST_DATABASE_URL", &server)]);
}

fn without_a_test_app(db: &str, variables: &[(&str, &str)]) {
    let hworks_crate = Path::new(env!("CARGO_MANIFEST_DIR")).join("../hworks");
    let hworks_crate = hworks_crate.canonicalize().unwrap();
    let main = "use hworks::prelude::*;\n\npub fn app() -> App {\n    App::new()\n        \
                .cookie_auth(CookieAuth::new(Env(\"COOKIE_KEY\")))\n        \
                .database(Env(\"DATABASE_URL\"))\n}\n\n\
                #[tokio::main]\nasync fn main() -> Result<(), Box<dyn std::error::Error>> {\n    \
                app().serve(\"127.0.0.1:0\").await?;\n    Ok(())\n}\n";
    let folder = Folder::new(&format!("no-test-app-{db}"));
    let project = folder.0.join(format!("no-test-app-{db}"));
    fs::create_dir_all(project.join("src")).unwrap();
    let manifest = format!(
        "[package]\nname = \"no-test-app-{db}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\nhworks = {{ path = {hworks_crate:?}, features = [{db:?}] }}\n\
         tokio = {{ version = \"1\", features = [\"macros\", \"rt-multi-thread\"] }}\n"
    );
    fs::write(project.join("Cargo.toml"), &manifest).unwrap();
    fs::write(project.join("src/main.rs"), main).unwrap();

    hworks(&project, &["add", "users/get", "--anonymous"]);
    hworks(&project, &["add", "users/create", "--method", "post"]);
    hworks(&project, &["make", "command", "Ping"]);
    hworks(&project, &["make", "job", "Sweep"]);
    hworks(&project, &["make", "event", "Pinged"]);
    hworks(
        &project,
        &["make", "handler", "OnPing", "--event", "Pinged"],
    );
    hworks(&project, &["make", "processor", "Stamp", "--global"]);
    hworks(&project, &["make", "middleware", "Log"]);
    hworks(&project, &["make", "group", "Admin", "--roles", "admin"]);
    let now = fs::read_to_string(project.join("Cargo.toml")).unwrap();
    assert_eq!(now, manifest);
    tests_pass(&project, 8, variables);

    hworks(&project, &["make", "service", "Billing"]);
    tests_pass(&project, 9, variables);
    let lint = ["clippy", "--all-targets", "--", "-D", "warnings"];
    passes(&project, &lint, &[]);
    passes(&project, &["fmt", "--check"], &[]);
}

#[test]
#[ignore = "compiles generated projects"]
fn generated_tests_pass_when_the_application_has_an_error_shape_of_its_own() {
    let folder = Folder::new("error-shape");
    hworks(&folder.0, &["new", "error-shape", "--auth"]);
    let project = folder.0.join("error-shape");
    let main = project.join("src/main.rs");
    edit(
        &main,
        "pub fn app() -> App {\n    App::new()\n",
        "#[response]\npub struct ErrorBody {\n    pub error: ErrorInfo,\n}\n\n\
         #[dto]\npub struct ErrorInfo {\n    pub code: String,\n    pub message: String,\n}\n\n\
         pub fn app() -> App {\n    App::new()\n        \
         .error_body(|problem: Problem| ErrorBody {\n            \
         error: ErrorInfo {\n                code: problem.code,\n                \
         message: problem.detail.unwrap_or(problem.title),\n            },\n        })\n",
    );
    hworks(
        &project,
        &["make", "resource", "Post", "title:string:unique"],
    );

    let out = passes(&project, &["test"], &[]);
    assert!(out.contains("0 failed; 0 ignored"), "{out}");
    passes(&project, &["fmt", "--check"], &[]);
    let lint = ["clippy", "--all-targets", "--", "-D", "warnings"];
    passes(&project, &lint, &[]);

    hworks(&project, &["client", "typescript", "--out", "api.ts"]);
    let client = fs::read_to_string(project.join("api.ts")).unwrap();
    assert!(
        client.contains("  body: ErrorBody | undefined;"),
        "{client}"
    );
    let key = [("JWT_SECRET", "the-secret-of-the-example-test-0123456789")];
    let answer = served(&project, "/nowhere", &key);
    assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
    assert!(
        answer.contains("content-type: application/json\r\n"),
        "{answer}"
    );
    let body = r#"{"error":{"code":"not_found","message":"Not Found"}}"#;
    assert!(answer.ends_with(body), "{answer}");
}

// What `add --in-group` reads of a group has to be what the framework makes of it: the tests it
// writes sign in as someone the group lets in, and fill the parameters of its prefix.
#[test]
#[ignore = "compiles generated projects"]
fn endpoints_in_groups_pass_the_tests_they_are_given() {
    let folder = Folder::new("groups");
    hworks(&folder.0, &["new", "grouped"]);
    let project = folder.0.join("grouped");
    let written = "use hworks::prelude::*;\n\npub mod reports;\n\npub struct Lobby;\n\n\
                   impl EndpointGroup for Lobby {\n    \
                   fn configure<E: Endpoint>(c: &mut Config<E>) {\n        \
                   c.prefix(\"/lobby\").allow_anonymous();\n    }\n}\n";
    let reports = "use hworks::prelude::*;\n\npub struct Reports;\n\n\
                   impl EndpointGroup for Reports {\n    \
                   fn configure<E: Endpoint>(c: &mut Config<E>) {\n        \
                   c.prefix(\"/reports/{year}\")\n            \
                   .permissions([\"reports.read\"])\n            \
                   .roles([\"auditor\", \"admin\"])\n            \
                   .group::<super::Lobby>();\n    }\n}\n";
    fs::create_dir(project.join("src/groups")).unwrap();
    fs::write(project.join("src/groups/mod.rs"), written).unwrap();
    fs::write(project.join("src/groups/reports.rs"), reports).unwrap();

    // The first declares the module.
    hworks(&project, &["make", "group", "Admin", "--roles", "admin"]);
    hworks(&project, &["make", "group", "Public", "--anonymous"]);
    let shop = ["make", "group", "Shop", "--prefix", "/shops/{shop}"];
    hworks(&project, &shop);
    for (action, group, more) in [
        ("closed", "Admin", vec!["--method", "delete"]),
        ("open", "Public", vec!["--method", "post"]),
        ("hall", "Lobby", vec!["--route", "/"]),
        ("yearly", "Reports", vec!["--route", "/{month}"]),
        ("signed", "Shop", vec![]),
        ("shown", "Shop", vec!["--route", "/shown", "--anonymous"]),
    ] {
        let path = format!("things/{action}");
        let mut arguments = vec!["add", &path, "--in-group", group];
        arguments.extend(more);
        let out = hworks(&project, &arguments);
        assert!(!out.contains("next: check"), "{out}");
    }

    // The example, one of each generated group and one of each endpoint.
    tests_pass(&project, 1 + 3 + 6, &[]);
    passes(&project, &["fmt", "--check"], &[]);
    let lint = ["clippy", "--all-targets", "--", "-D", "warnings"];
    passes(&project, &lint, &[]);
    let routes = hworks(&project, &["routes"]);
    for listed in [
        ["/admin/things", "roles: admin"],
        ["/lobby", "anonymous"],
        [
            "/lobby/reports/{year}/{month}",
            "roles: auditor, admin; permissions: reports.read",
        ],
        ["/shops/{shop}/shown", "anonymous"],
        ["/shops/{shop}/things", "signed in"],
    ] {
        let found = routes.lines().any(|line| {
            let mut cells = line.split("  ").map(str::trim);
            cells.any(|cell| cell == listed[0]) && line.contains(listed[1])
        });
        assert!(found, "{listed:?}: {routes}");
    }
}

// A library with no `app()`: the test of an added endpoint makes its own application.
#[test]
#[ignore = "compiles generated projects"]
fn an_endpoint_added_to_a_bare_library_passes_its_test() {
    let folder = Folder::new("bare");
    let hworks_crate = Path::new(env!("CARGO_MANIFEST_DIR")).join("../hworks");
    let manifest = format!(
        "[package]\nname = \"bare\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\nhworks = {{ path = {:?} }}\n\
         tokio = {{ version = \"1\", features = [\"macros\", \"rt-multi-thread\"] }}\n",
        hworks_crate.canonicalize().unwrap()
    );
    fs::create_dir(folder.0.join("src")).unwrap();
    fs::write(folder.0.join("Cargo.toml"), manifest).unwrap();
    fs::write(folder.0.join("src/lib.rs"), "#![forbid(unsafe_code)]\n").unwrap();

    hworks(&folder.0, &["add", "users/create", "--method", "post"]);
    hworks(
        &folder.0,
        &["add", "users/get", "--route", "/users/{id}", "--anonymous"],
    );
    hworks(&folder.0, &["make", "command", "Ping"]);

    tests_pass(&folder.0, 3, &[]);
}

#[tokio::test]
#[ignore = "compiles generated projects"]
async fn every_command_works_on_a_new_project() {
    let folder = Folder::new("commands");
    // A name no other test takes: these commands run `debug/<name>` of the shared target folder.
    hworks(&folder.0, &["new", "commands-demo"]);
    let project = folder.0.join("commands-demo");

    tests_pass(&project, 1, &[]);
    hworks(
        &project,
        &[
            "add",
            "notes/create",
            "--method",
            "post",
            "--route",
            "/notes",
            "--anonymous",
        ],
    );
    tests_pass(&project, 2, &[]);

    hworks(&project, &["openapi", "--out", "openapi.json"]);
    let written = fs::read_to_string(project.join("openapi.json")).unwrap();
    let document: Value = serde_json::from_str(&written).unwrap();
    assert_eq!(document["openapi"], "3.1.0");
    assert_eq!(document["info"]["title"], "commands-demo");
    let notes = &document["paths"]["/notes"];
    assert_eq!(notes["get"]["operationId"], "ListNotes");
    assert_eq!(notes["post"]["operationId"], "CreateNote");

    hworks(
        &project,
        &["client", "typescript", "--out", "client/api.ts"],
    );
    let client = fs::read_to_string(project.join("client/api.ts")).unwrap();
    for part in ["export function createClient(", "listNotes(", "createNote("] {
        assert!(client.contains(part), "{part}: {client}");
    }

    // Neither of the two opened the database.
    let database = project.join("app.db");
    assert!(!database.exists());
    let out = hworks(&project, &["migrate"]);
    let step = "the tables of `commands_demo::entities::*` are up to date";
    assert!(out.contains(step), "{out}");
    let db = Database::connect(format!("sqlite:{}", database.display()))
        .await
        .unwrap();
    let statement = Statement::from_string(
        DbBackend::Sqlite,
        "SELECT name FROM pragma_table_info('note')",
    );
    let columns: Vec<String> = db
        .query_all_raw(statement)
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get("", "name").unwrap())
        .collect();
    assert_eq!(columns, ["id", "text"]);
    db.close().await.unwrap();

    let answer = served(&project, "/notes", &[]);
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.ends_with("\r\n\r\n[]"), "{answer}");
}

// Every `make` command of the database, one after another, on one project: resources before the
// project has migrations and after, a reference to a row with a `bigint` id, and a part of the
// endpoints.
#[test]
#[ignore = "compiles generated projects"]
fn what_the_generators_make_builds_and_passes_its_tests_on_every_database() {
    let steps = [
        "make resource Author name:string:unique contact:email:unique",
        "make resource Post title:string:unique body:text? author:ref:author \
         editor:ref:author? views:int rating:float? live:bool link:url?:unique --public-read",
        "make migration add_an_index",
        "make resource Tag label:string post:ref:post:unique --anonymous",
        "make entity Profile nick:string? owner:ref:author:unique --id bigint",
        "make resource Profile",
        "make resource Badge holder:ref:profile meta:json? total:bigint? --only create,delete",
        "make resource OrderLine note:text --only list",
        "make resource Category slug:string:unique parent:int? --only create",
        "make resource Counter count:int --only delete",
        "make resource Setting key_name:string:unique on:bool --only get,update",
        "make endpoint posts/publish --method post --route /posts/{id}/publish",
    ];
    for db in ["sqlite", "postgres", "mysql"] {
        let folder = Folder::new(&format!("make-{db}"));
        hworks(&folder.0, &["new", "shop", "--db", db]);
        let project = folder.0.join("shop");

        for step in steps {
            hworks(&project, &step.split_whitespace().collect::<Vec<_>>());
        }

        let out = passes(&project, &["test"], &[]);
        assert!(out.contains("0 failed; 0 ignored"), "{out}");
        passes(
            &project,
            &["clippy", "--all-targets", "--", "-D", "warnings"],
            &[],
        );
        passes(&project, &["fmt", "--check"], &[]);
    }
}

// Added to a generated project: its endpoints against a server, where each engine reports a
// refused write in its own way.
const AGAINST_A_SERVER: &str = include_str!("server.rs.txt");

#[tokio::test]
#[ignore = "needs servers: set HWORKS_TEST_POSTGRES_URL, HWORKS_TEST_MYSQL_URL and \
            HWORKS_TEST_MARIADB_URL"]
async fn generated_resources_name_the_broken_rule_on_the_three_servers() {
    let servers = [
        ("postgres", "HWORKS_TEST_POSTGRES_URL"),
        ("mysql", "HWORKS_TEST_MYSQL_URL"),
        ("mysql", "HWORKS_TEST_MARIADB_URL"),
    ];
    let resources = [
        "make resource Author name:string:unique contact:email:unique",
        "make resource Post title:string:unique body:text? author:ref:author \
         editor:ref:author? link:url?:unique views:int total:bigint? rating:float? live:bool \
         meta:json?",
    ];
    let mut number = 0;
    // Tables made by migrations, and tables made by `sync_schema`.
    for migrations in [true, false] {
        for (db, variable) in servers {
            number += 1;
            let server = std::env::var(variable)
                .unwrap_or_else(|_| panic!("set {variable} to the URL of the test server"));
            let folder = Folder::new(&format!("server-{number}"));
            hworks(&folder.0, &["new", "served", "--db", db]);
            let project = folder.0.join("served");
            if migrations {
                hworks(&project, &["make", "migration", "begin"]);
            }
            for resource in resources {
                hworks(&project, &resource.split_whitespace().collect::<Vec<_>>());
            }
            fs::write(project.join("src/server.rs"), AGAINST_A_SERVER).unwrap();
            edit(
                &project.join("src/main.rs"),
                "mod entities;",
                "mod entities;\n#[cfg(test)]\nmod server;",
            );

            let name = format!("scaffold_make_{}_{number}", std::process::id());
            let admin = Database::connect(server.as_str()).await.unwrap();
            admin
                .execute_unprepared(&format!("CREATE DATABASE {name}"))
                .await
                .unwrap();
            let mut url = url::Url::parse(&server).unwrap();
            url.set_path(&name);
            let output = cargo(
                &project,
                &["test", "server::", "--", "--ignored"],
                &[("SERVER_URL", url.as_str())],
            )
            .output()
            .unwrap();
            admin
                .execute_unprepared(&format!("DROP DATABASE {name}"))
                .await
                .unwrap();

            let out = text(&output);
            assert!(
                output.status.success() && out.contains("test result: ok. 1 passed"),
                "{variable}, migrations: {migrations}: {out}"
            );
        }
    }
}

// A job to queue, an endpoint that keeps what it answered and an event for another application.
const WORK: &str = r#"
#[event(name = "tables.worked")]
struct Worked {}

#[command(name = "tables.work")]
struct Work {}

#[command_handler]
struct WorkHandler;

impl CommandHandler for WorkHandler {
    type Command = Work;

    async fn handle(&self, _: Work) -> Result<()> {
        Ok(())
    }
}

#[endpoint]
struct StartWork {
    jobs: Jobs,
}

impl Endpoint for StartWork {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/work").allow_anonymous().idempotent();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        self.jobs.enqueue(Work {}).await?;
        Ok(NoContent)
    }
}
"#;

// Jobs, idempotency, refresh tokens and remote events keep tables of hworks' own.
#[tokio::test]
#[ignore = "compiles generated projects"]
async fn migrate_creates_every_framework_table_on_a_new_project_under_the_schema_lock() {
    let folder = Folder::new("tables");
    hworks(&folder.0, &["new", "tables-demo"]);
    let project = folder.0.join("tables-demo");
    let main = project.join("src/main.rs");
    edit(
        &main,
        ".openapi(",
        ".jwt(Jwt::hs256(Env(\"JWT_SECRET\")))\n        \
         .refresh_tokens(\n            hworks::RefreshTokens::new()\n                \
         .access_valid_for(std::time::Duration::from_secs(600))\n                \
         .refresh_valid_for(std::time::Duration::from_secs(3600)),\n        )\n        \
         .remote_server(hworks::RemoteServer::new(Env(\"REMOTE_KEY\")).event::<Worked>())\n        \
         .openapi(",
    );
    let written = fs::read_to_string(&main).unwrap();
    fs::write(&main, written + WORK).unwrap();
    edit(
        &project.join("Cargo.toml"),
        r#"features = ["sqlite"]"#,
        r#"features = ["sqlite", "remote"]"#,
    );

    // As another instance at its schema work.
    let held = fs::File::create(project.join("app.db.hworks-lock")).unwrap();
    held.lock().unwrap();
    let mut migrate = Command::new(env!("CARGO_BIN_EXE_cargo-hworks"))
        .args(["hworks", "migrate"])
        .current_dir(&project)
        .env_remove("DATABASE_URL")
        .env_remove("JWT_SECRET")
        .env_remove("REMOTE_KEY")
        .env("CARGO_TARGET_DIR", target())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut log = BufReader::new(migrate.stderr.take().unwrap());
    let mut read = String::new();
    while !read.contains("waiting for another instance") {
        let more = log.read_line(&mut read).unwrap();
        assert_ne!(more, 0, "it did not wait: {read}");
    }
    let database = project.join("app.db");
    let db = Database::connect(format!("sqlite:{}", database.display()))
        .await
        .unwrap();
    assert_eq!(tables(&db).await, Vec::<String>::new());

    drop(held);
    log.read_to_string(&mut read).unwrap();
    assert!(
        migrate.wait_with_output().unwrap().status.success(),
        "{read}"
    );
    let made = tables(&db).await;
    for table in [
        "note",
        "hworks_jobs",
        "hworks_job_store",
        "hworks_refresh_tokens",
        "hworks_idempotency",
        "hworks_remote_events",
        "hworks_remote_subscribers",
    ] {
        assert!(
            made.iter().any(|name| name == table),
            "no table {table}: {made:?}"
        );
    }
    db.close().await.unwrap();
}

async fn tables(db: &DatabaseConnection) -> Vec<String> {
    let statement = Statement::from_string(
        DbBackend::Sqlite,
        "SELECT name FROM sqlite_master WHERE type = 'table'",
    );
    db.query_all_raw(statement)
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get("", "name").unwrap())
        .collect()
}
