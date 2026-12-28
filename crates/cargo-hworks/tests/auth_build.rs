// Compiles and tests projects with accounts. They are made in the temporary folder, outside this
// workspace, and share the target folder of the other generated projects.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use sea_orm::{ConnectionTrait, Database, DatabaseConnection};
use serde_json::{Value, json};

const SECRET: (&str, &str) = ("JWT_SECRET", "a-secret-of-this-test-that-is-long-enough");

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

fn target() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("scaffold")
}

// Without the variables a generated application reads, unless the caller sets them.
fn command(program: &str, folder: &Path, variables: &[(&str, &str)]) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(folder)
        .env_remove("DATABASE_URL")
        .env_remove("JWT_SECRET")
        .env("CARGO_TARGET_DIR", target())
        .env("TEST_DATABASE_URL", "sqlite::memory:")
        .envs(variables.iter().copied());
    command
}

fn cargo(project: &Path, variables: &[(&str, &str)]) -> Command {
    command(env!("CARGO"), project, variables)
}

fn tool(folder: &Path, arguments: &[&str], variables: &[(&str, &str)]) -> Output {
    command(env!("CARGO_BIN_EXE_cargo-hworks"), folder, variables)
        .arg("hworks")
        .args(arguments)
        .output()
        .unwrap()
}

fn hworks(folder: &Path, arguments: &[&str]) {
    let output = tool(folder, arguments, &[]);
    assert!(output.status.success(), "{arguments:?}: {}", text(&output));
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn passes(project: &Path, arguments: &[&str]) -> String {
    let output = cargo(project, &[]).args(arguments).output().unwrap();
    assert!(output.status.success(), "{arguments:?}: {}", text(&output));
    text(&output)
}

// The project's tests, with no variable set, its lints and its format.
fn is_clean(project: &Path, tests: usize) {
    let out = passes(project, &["test"]);
    let expected = format!("test result: ok. {tests} passed; 0 failed; 0 ignored");
    assert!(out.contains(&expected), "{out}");
    passes(
        project,
        &["clippy", "--all-targets", "--", "-D", "warnings"],
    );
    passes(project, &["fmt", "--check"]);
}

fn does_not_start(project: &Path, variables: &[(&str, &str)], why: &str) {
    let output = cargo(project, variables)
        .arg("run")
        .env("LISTEN_ADDR", "127.0.0.1:0")
        .output()
        .unwrap();
    assert!(!output.status.success(), "{}", text(&output));
    assert!(text(&output).contains(why), "{}", text(&output));
}

// Changes one part of a file of a project, which has to be there.
fn edit(path: &Path, old: &str, new: &str) {
    let text = fs::read_to_string(path).unwrap();
    assert!(text.contains(old), "{old}: {text}");
    fs::write(path, text.replacen(old, new, 1)).unwrap();
}

// The status and the body of an answer.
fn answer(raw: &str) -> (u16, Value) {
    let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
    let (_, body) = raw.split_once("\r\n\r\n").unwrap();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

// What refreshes the refresh token of a pair.
fn renewal(pair: &Value) -> Value {
    json!({ "user_id": pair["user_id"], "refresh_token": pair["refresh_token"] })
}

// Signs out as a caller that sends the access token of `pair` and its refresh token.
fn sign_out(server: &Server, caller: u8, pair: &Value) -> u16 {
    let access = pair["access_token"].as_str().unwrap();
    let headers = format!("x-forwarded-for: 10.0.0.{caller}\r\nauthorization: Bearer {access}\r\n");
    answer(&server.send("POST", "/auth/logout", &headers, &renewal(pair))).0
}

// Signs in, then refreshes the token and signs out with it at the same moment. The statuses of
// the sign-out, of the refresh, and of the new token when it is used afterwards.
fn raced_sign_out(server: &Server, caller: u8, account: &Value) -> (u16, u16, Option<u16>) {
    let (_, pair) = answer(&server.post_from(caller, "/auth/login", account));
    let body = renewal(&pair);
    let (signed_out, refreshed) = thread::scope(|scope| {
        let refresh = scope.spawn(|| answer(&server.post_from(caller, "/auth/refresh", &body)));
        // A little later each time, to fall on every step of the refresh.
        thread::sleep(Duration::from_micros(200 * u64::from(caller)));
        (sign_out(server, caller, &pair), refresh.join().unwrap())
    });
    let after = (refreshed.0 == 200)
        .then(|| answer(&server.post_from(caller, "/auth/refresh", &renewal(&refreshed.1))).0);
    (signed_out, refreshed.0, after)
}

// The running application of a project, stopped when dropped.
struct Server {
    process: Child,
    address: String,
}

impl Server {
    fn start(project: &Path, variables: &[(&str, &str)]) -> Self {
        // Owned by the guard from the start, so that a failure stops it too.
        let mut server = Self {
            process: cargo(project, variables)
                .arg("run")
                .env("LISTEN_ADDR", "127.0.0.1:0")
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
            address: String::new(),
        };
        let mut seen = String::new();
        for line in BufReader::new(server.process.stderr.take().unwrap()).lines() {
            let line = line.unwrap();
            if let Some((_, address)) = line.split_once("listening on ") {
                server.address = address.to_owned();
                return server;
            }
            seen += &line;
            seen.push('\n');
        }
        panic!("the project did not listen: {seen}");
    }

    // Like `start`, with all that it writes kept in `log`.
    fn logged(project: &Path, variables: &[(&str, &str)], log: &Path) -> Self {
        let out = File::create(log).unwrap();
        let mut server = Self {
            process: cargo(project, variables)
                .arg("run")
                .env("LISTEN_ADDR", "127.0.0.1:0")
                .stdout(out.try_clone().unwrap())
                .stderr(out)
                .spawn()
                .unwrap(),
            address: String::new(),
        };
        loop {
            let seen = fs::read_to_string(log).unwrap();
            // A line is whole once its end is there.
            let listening = seen
                .split_inclusive('\n')
                .find_map(|line| line.strip_suffix('\n')?.split_once("listening on "));
            if let Some((_, address)) = listening {
                server.address = address.to_owned();
                return server;
            }
            let ended = server.process.try_wait().unwrap();
            assert!(ended.is_none(), "the project did not listen: {seen}");
            thread::sleep(Duration::from_millis(100));
        }
    }

    // The whole of one answer. `headers` are lines that each end in CRLF.
    fn send(&self, method: &str, path: &str, headers: &str, body: &Value) -> String {
        let mut stream = TcpStream::connect(&self.address).unwrap();
        let body = body.to_string();
        let head = format!(
            "{method} {path} HTTP/1.1\r\nhost: {}\r\nconnection: close\r\n{headers}\
             content-type: application/json\r\ncontent-length: {}",
            self.address,
            body.len()
        );
        write!(stream, "{head}\r\n\r\n{body}").unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    }

    fn ask(&self, method: &str, path: &str, token: &str, body: &Value) -> (u16, Value) {
        let headers = format!("authorization: {token}\r\n");
        answer(&self.send(method, path, &headers, body))
    }

    // As the proxy in front of the application would pass on the request of one caller.
    fn post_from(&self, caller: u8, path: &str, body: &Value) -> String {
        let headers = format!("x-forwarded-for: 10.0.0.{caller}\r\n");
        self.send("POST", path, &headers, body)
    }
}

impl Drop for Server {
    // On Unix `cargo run` becomes the application, so stopping this process stops it.
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
#[ignore = "compiles generated projects"]
fn a_new_project_with_accounts_builds_and_passes_its_tests_on_every_database() {
    for db in ["sqlite", "postgres", "mysql"] {
        let folder = Folder::new(&format!("accounts-{db}"));
        let name = format!("accounts-{db}");
        hworks(&folder.0, &["new", &name, "--db", db, "--auth"]);

        // The example's test and 18 of the accounts.
        is_clean(&folder.0.join(name), 19);
    }
}

#[test]
#[ignore = "compiles generated projects"]
fn accounts_added_to_a_project_leave_its_tests_passing_and_it_needs_a_secret() {
    let folder = Folder::new("accounts-later");
    hworks(&folder.0, &["new", "accounts-later"]);
    let project = folder.0.join("accounts-later");
    let open = [
        "add",
        "notes/create",
        "--method",
        "post",
        "--route",
        "/notes",
        "--anonymous",
    ];
    // Its test was written when the application had no sign-in yet.
    hworks(&project, &open);
    hworks(&project, &["make", "auth"]);
    hworks(&project, &["add", "users/get", "--route", "/users/{id}"]);

    is_clean(&project, 21);
    does_not_start(&project, &[], "`JWT_SECRET` is not set");
    does_not_start(
        &project,
        &[("JWT_SECRET", "short")],
        "shorter than 32 bytes",
    );
    Server::start(&project, &[SECRET]);
}

#[test]
#[ignore = "compiles generated projects"]
fn accounts_fit_between_resources_that_need_a_user() {
    let folder = Folder::new("accounts-resource");
    hworks(&folder.0, &["new", "accounts-resource"]);
    let project = folder.0.join("accounts-resource");
    // This one gives `app()` its `.jwt(..)`.
    hworks(&project, &["make", "resource", "Post", "title:string"]);
    hworks(&project, &["make", "auth"]);
    passes(&project, &["build"]);
    // 19 of the example and the accounts, and 15 of the posts.
    is_clean(&project, 34);
    // And this one's rows point to accounts.
    let comment = "make resource Comment body:text author:ref:user";
    hworks(&project, &comment.split(' ').collect::<Vec<_>>());

    // And 16 of the comments.
    is_clean(&project, 50);
}

// What the generated tests cannot see: what reaches the log, and that the running server, which
// does not wait as long as they do, tells a flood that it is busy.
#[test]
#[ignore = "compiles generated projects"]
fn the_running_accounts_log_no_secret_and_turn_a_flood_away() {
    const PASSWORD: &str = "a-password-no-log-may-hold";
    const WRONG: &str = "a-guess-no-log-may-hold";
    let folder = Folder::new("accounts-watched");
    hworks(&folder.0, &["new", "accounts-watched", "--auth"]);
    let project = folder.0.join("accounts-watched");
    // All that any library logs is written out, and each caller has an address of its own.
    edit(
        &project.join("Cargo.toml"),
        "[dependencies]\n",
        "[dependencies]\ntracing-subscriber = \"0.3\"\n",
    );
    let main = project.join("src/main.rs");
    edit(&main, "App::new()", "App::new().trust_forwarded_for()");
    edit(
        &main,
        "    app().serve(",
        "    tracing_subscriber::fmt()\n        \
         .with_max_level(tracing_subscriber::filter::LevelFilter::TRACE)\n        \
         .with_ansi(false)\n        .init();\n    app().serve(",
    );
    let log = folder.0.join("server.log");
    let server = Server::logged(&project, &[SECRET], &log);
    let account = |email: &str, password: &str| json!({ "email": email, "password": password });
    let post = |path: &str, body: &Value| answer(&server.post_from(1, path, body));
    let token = |pair: &Value, name: &str| pair[name].as_str().unwrap().to_owned();

    let ann = account("ann@example.com", PASSWORD);
    assert_eq!(post("/auth/register", &ann).0, 201);
    let too_long = account("bob@example.com", &PASSWORD.repeat(6));
    assert_eq!(post("/auth/register", &too_long).0, 400);
    let wrong = account("ann@example.com", WRONG);
    assert_eq!(post("/auth/login", &wrong).0, 401);
    let (status, first) = post("/auth/login", &ann);
    assert_eq!(status, 200, "{first}");
    let bearer = format!("Bearer {}", token(&first, "access_token"));
    assert_eq!(server.ask("GET", "/auth/me", &bearer, &Value::Null).0, 200);
    let (status, second) = post("/auth/refresh", &renewal(&first));
    assert_eq!(status, 200, "{second}");
    assert_eq!(post("/auth/logout", &renewal(&second)).0, 204);
    // The access tokens of that sign-in went with it, the one before the refresh too.
    for pair in [&first, &second] {
        let bearer = format!("Bearer {}", token(pair, "access_token"));
        assert_eq!(server.ask("GET", "/auth/me", &bearer, &Value::Null).0, 401);
    }
    assert_eq!(sign_out(&server, 1, &second), 204);
    assert_eq!(post("/auth/refresh", &renewal(&second)).0, 400);

    // Far more at once than are hashed in the time a request waits.
    let flood: Vec<_> = thread::scope(|scope| {
        let callers: Vec<_> = (2..202)
            .map(|caller: u8| {
                let (path, body) = match caller % 2 {
                    0 => ("/auth/login", account("ann@example.com", WRONG)),
                    _ => (
                        "/auth/register",
                        account(&format!("user{caller}@example.com"), PASSWORD),
                    ),
                };
                let server = &server;
                scope.spawn(move || {
                    let asked = Instant::now();
                    let raw = server.post_from(caller, path, &body);
                    (path, body, raw, asked.elapsed())
                })
            })
            .collect();
        callers.into_iter().map(|c| c.join().unwrap()).collect()
    });
    let mut refused = Vec::new();
    for (path, body, raw, waited) in &flood {
        let (status, problem) = answer(raw);
        if status != 503 {
            let admitted = if *path == "/auth/login" { 401 } else { 201 };
            assert_eq!(status, admitted, "{raw}");
            continue;
        }
        let head = raw.split("\r\n\r\n").next().unwrap().to_lowercase();
        assert!(head.contains("\r\nretry-after: 1"), "{raw}");
        assert!(
            problem["detail"].as_str().unwrap().contains("busy"),
            "{raw}"
        );
        assert!((2..15).contains(&waited.as_secs()), "{path}: {waited:?}");
        refused.push((*path, body));
    }
    for path in ["/auth/login", "/auth/register"] {
        assert!(refused.iter().any(|(turned, _)| *turned == path), "{path}");
    }
    // One that was turned away left nothing behind.
    let turned_away = refused.iter().find(|(path, _)| *path == "/auth/register");
    let again = server.post_from(202, "/auth/register", turned_away.unwrap().1);
    assert_eq!(answer(&again).0, 201, "{again}");

    drop(server);
    let written = fs::read_to_string(&log).unwrap();
    assert!(written.contains("/auth/login"), "{written}");
    let mut secrets = vec![PASSWORD, WRONG, SECRET.1, "$argon2"];
    let tokens: Vec<_> = [&first, &second]
        .iter()
        .flat_map(|pair| ["access_token", "refresh_token"].map(|name| token(pair, name)))
        .collect();
    secrets.extend(tokens.iter().map(String::as_str));
    for secret in secrets {
        let line = written.lines().find(|line| line.contains(secret));
        assert_eq!(line, None, "the log holds a secret");
    }
}

const DATABASES: [(&str, Option<&str>); 4] = [
    ("sqlite", None),
    ("postgres", Some("HWORKS_TEST_POSTGRES_URL")),
    ("mysql", Some("HWORKS_TEST_MYSQL_URL")),
    ("mysql", Some("HWORKS_TEST_MARIADB_URL")),
];

// A database of one run's own on a server. SQLite keeps to the project's own file.
struct Scratch {
    admin: DatabaseConnection,
    name: String,
    url: String,
}

impl Scratch {
    async fn database(variable: Option<&str>, number: usize) -> Option<Self> {
        let variable = variable?;
        let server = std::env::var(variable)
            .unwrap_or_else(|_| panic!("set {variable} to the URL of the test server"));
        let name = format!("auth_build_{}_{number}", std::process::id());
        let admin = Database::connect(server.as_str()).await.unwrap();
        admin
            .execute_unprepared(&format!("CREATE DATABASE {name}"))
            .await
            .unwrap();
        let mut url = url::Url::parse(&server).unwrap();
        url.set_path(&name);
        Some(Self {
            admin,
            name,
            url: url.to_string(),
        })
    }

    async fn remove(database: Option<Self>) {
        if let Some(database) = database {
            let drop = format!("DROP DATABASE {}", database.name);
            database.admin.execute_unprepared(&drop).await.unwrap();
        }
    }
}

// What a generated application reads to run on that database.
fn variables(database: &Option<Scratch>) -> Vec<(&str, &str)> {
    let url = database
        .iter()
        .map(|database| ("DATABASE_URL", database.url.as_str()));
    std::iter::once(SECRET).chain(url).collect()
}

// The tables come from the migration: `.sync_schema(..)` is narrowed to the example's entity.
#[tokio::test]
#[ignore = "compiles generated projects and needs servers: set HWORKS_TEST_POSTGRES_URL, \
            HWORKS_TEST_MYSQL_URL and HWORKS_TEST_MARIADB_URL"]
async fn accounts_work_on_a_table_made_by_a_migration() {
    for (number, (db, variable)) in DATABASES.into_iter().enumerate() {
        let folder = Folder::new(&format!("accounts-migrated-{number}"));
        hworks(&folder.0, &["new", "accounts-migrated", "--db", db]);
        let project = folder.0.join("accounts-migrated");
        hworks(&project, &["make", "migration", "begin"]);
        hworks(&project, &["make", "auth"]);
        let main = project.join("src/main.rs");
        let every = "\"accounts_migrated::entities::*\"";
        let written = fs::read_to_string(&main).unwrap();
        assert!(written.contains(every), "{written}");
        let note = "\"accounts_migrated::entities::note\"";
        fs::write(&main, written.replace(every, note)).unwrap();
        is_clean(&project, 19);
        // Each caller has an address of its own from here on, as behind a proxy.
        edit(&main, "App::new()", "App::new().trust_forwarded_for()");

        let server = Scratch::database(variable, number).await;
        let variables = variables(&server);
        let migrated = tool(&project, &["migrate"], &variables);
        let answers = migrated.status.success().then(|| {
            let server = Server::start(&project, &variables);
            let account = json!({ "email": "Ann@example.com", "password": "correct horse" });
            let post = |path, body: &Value| answer(&server.post_from(1, path, body));
            let registered = post("/auth/register", &account);
            let again = post("/auth/register", &account);
            let signed_in = post("/auth/login", &account);
            let token = signed_in.1["access_token"].as_str().unwrap_or_default();
            let token = format!("Bearer {token}");
            let me = server.ask("GET", "/auth/me", &token, &Value::Null);
            // Someone else refreshes first, and then the owner signs out.
            let thiefs = post("/auth/refresh", &renewal(&signed_in.1)).1;
            let signed_out = sign_out(&server, 1, &signed_in.1);
            let thief = (signed_out, post("/auth/refresh", &renewal(&thiefs)).0);
            let raced: Vec<_> = (2..32)
                .map(|caller| raced_sign_out(&server, caller, &account))
                .collect();
            // Addresses a mail library or a browser would read as others.
            let broken = [
                "an\rn@example.com",
                "an\nn@example.com",
                "ann<@example.com",
                "ann>@example.com",
                "\"ann\"@example.com",
                "an\0n@example.com",
            ];
            let broken: Vec<_> = (40..)
                .zip(broken)
                .flat_map(|(caller, email)| {
                    let account = json!({ "email": email, "password": "correct horse" });
                    ["/auth/register", "/auth/login"]
                        .map(|path| (email, answer(&server.post_from(caller, path, &account)).0))
                })
                .collect();
            ([registered, again, signed_in, me], thief, raced, broken)
        });
        Scratch::remove(server).await;

        let out = text(&migrated);
        assert!(migrated.status.success(), "{variable:?}: {out}");
        let ([registered, again, signed_in, me], thief, raced, broken) = answers.unwrap();
        assert_eq!(broken.len(), 12);
        for refused in &broken {
            assert_eq!(refused.1, 400, "{variable:?}: {refused:?}");
        }
        assert_eq!(thief, (204, 400), "{variable:?}");
        for (signed_out, refreshed, after) in &raced {
            let ended = matches!((refreshed, after), (400, None) | (200, Some(400)));
            assert!(*signed_out == 204 && ended, "{variable:?}: {raced:?}");
        }
        assert_eq!(registered.0, 201, "{variable:?}: {registered:?}");
        assert_eq!(again.0, 409, "{variable:?}: {again:?}");
        assert_eq!(signed_in.0, 200, "{variable:?}: {signed_in:?}");
        assert_eq!(me.0, 200, "{variable:?}: {me:?}");
        assert_eq!(me.1["email"], "ann@example.com", "{variable:?}");
    }
}

// A project that starts on `.sync_schema(..)`, gets accounts, and only then migrations.
#[tokio::test]
#[ignore = "compiles generated projects and needs servers: set HWORKS_TEST_POSTGRES_URL, \
            HWORKS_TEST_MYSQL_URL and HWORKS_TEST_MARIADB_URL"]
async fn migrations_added_after_the_accounts_make_every_table() {
    for (number, (db, variable)) in DATABASES.into_iter().enumerate() {
        let folder = Folder::new(&format!("accounts-moved-{number}"));
        hworks(&folder.0, &["new", "accounts-moved", "--db", db]);
        let project = folder.0.join("accounts-moved");
        for arguments in [
            "make auth",
            "make migration begin",
            "make resource Post title:string author:ref:user",
        ] {
            hworks(&project, &arguments.split(' ').collect::<Vec<_>>());
        }
        // Nothing but the migrations makes a table from here on, for the tests too.
        let main = project.join("src/main.rs");
        let synced = fs::read_to_string(&main).unwrap();
        let lines = synced
            .lines()
            .filter(|line| !line.contains(".sync_schema("));
        let migrated_only: String = lines.map(|line| format!("{line}\n")).collect();
        assert_ne!(migrated_only, synced);
        fs::write(&main, migrated_only).unwrap();
        // The example's test, 18 of the accounts and 16 of the posts.
        is_clean(&project, 35);

        let database = Scratch::database(variable, 4 + number).await;
        let variables = variables(&database);
        let migrated = tool(&project, &["migrate"], &variables);
        let answers = migrated.status.success().then(|| {
            let server = Server::start(&project, &variables);
            let account = json!({ "email": "ann@example.com", "password": "correct horse" });
            server.ask("POST", "/auth/register", "", &account);
            let signed_in = server.ask("POST", "/auth/login", "", &account);
            let token = signed_in.1["access_token"].as_str().unwrap_or_default();
            let token = format!("Bearer {token}");
            let me = server.ask("GET", "/auth/me", &token, &Value::Null);
            let post = json!({ "title": "First", "author_id": me.1["id"] });
            let posted = server.ask("POST", "/posts", &token, &post);
            let notes = server.ask("GET", "/notes", "", &Value::Null);
            drop(server);
            // With `.sync_schema(..)` kept, as the generators leave it, it starts all the same.
            fs::write(&main, &synced).unwrap();
            let server = Server::start(&project, &variables);
            let posts = server.ask("GET", "/posts", &token, &Value::Null);
            [signed_in, me, posted, notes, posts]
        });
        Scratch::remove(database).await;

        let out = text(&migrated);
        assert!(migrated.status.success(), "{variable:?}: {out}");
        let [signed_in, me, posted, notes, posts] = answers.unwrap();
        assert_eq!(signed_in.0, 200, "{variable:?}: {signed_in:?}");
        assert_eq!(me.0, 200, "{variable:?}: {me:?}");
        assert_eq!(posted.0, 201, "{variable:?}: {posted:?}");
        assert_eq!(notes.0, 200, "{variable:?}: {notes:?}");
        assert_eq!(posts.0, 200, "{variable:?}: {posts:?}");
    }
}
