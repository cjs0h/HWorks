// Runs what the generators make against SQLite and the three servers: every type of field, the
// orders in which a developer can use the generators, the edges of what a column holds and many
// requests at once. The projects are made in the temporary folder, built one at a time, and share
// the target folder of the other generated projects.

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;

use sea_orm::{ConnectionTrait, Database, DatabaseConnection};
use serde_json::{Value, json};

const SECRET: &str = "a-secret-of-this-test-that-is-long-enough";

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

// The tests run together and build into one folder, where a binary is named after its project:
// each test names its projects its own way.
fn command(program: &str, folder: &Path, url: Option<&str>) -> Command {
    let target = Path::new(env!("CARGO_TARGET_TMPDIR")).join("scaffold");
    let mut command = Command::new(program);
    command
        .current_dir(folder)
        .env_remove("DATABASE_URL")
        .env_remove("COOKIE_KEY")
        .env("JWT_SECRET", SECRET)
        .env("CARGO_BUILD_JOBS", "8")
        .env("RUST_TEST_THREADS", "8")
        .env("CARGO_TARGET_DIR", target);
    if let Some(url) = url {
        command.env("DATABASE_URL", url);
    }
    command
}

fn succeeds(mut command: Command) -> String {
    let output: Output = command.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{command:?}: {text}");
    text
}

fn hworks(folder: &Path, arguments: &str, url: Option<&str>) -> String {
    let mut command = command(env!("CARGO_BIN_EXE_cargo-hworks"), folder, url);
    command.arg("hworks").args(arguments.split_whitespace());
    succeeds(command)
}

fn cargo(project: &Path, arguments: &str) -> String {
    let mut command = command(env!("CARGO"), project, None);
    command.args(arguments.split_whitespace());
    succeeds(command)
}

// The project's tests, with a database in memory, its lints and its format.
fn is_clean(project: &Path) {
    let out = cargo(project, "test");
    assert!(out.contains(" 0 failed; "), "{out}");
    cargo(project, "clippy --all-targets -- -D warnings");
    cargo(project, "fmt --check");
}

// A database of its own on one of the four, gone when it is dropped.
struct Scratch {
    url: String,
    server: Option<(DatabaseConnection, String)>,
}

const DATABASES: [(&str, Option<&str>); 4] = [
    ("sqlite", None),
    ("postgres", Some("HWORKS_TEST_POSTGRES_URL")),
    ("mysql", Some("HWORKS_TEST_MYSQL_URL")),
    ("mysql", Some("HWORKS_TEST_MARIADB_URL")),
];

impl Scratch {
    async fn new((_, variable): (&str, Option<&str>), name: &str) -> Self {
        let Some(variable) = variable else {
            return Self {
                url: format!("sqlite://{name}.db?mode=rwc"),
                server: None,
            };
        };
        let server = std::env::var(variable)
            .unwrap_or_else(|_| panic!("set {variable} to the URL of the test server"));
        let name = format!("generated_{}_{name}", std::process::id());
        let admin = Database::connect(server.as_str()).await.unwrap();
        for statement in [
            format!("DROP DATABASE IF EXISTS {name}"),
            format!("CREATE DATABASE {name}"),
        ] {
            admin.execute_unprepared(&statement).await.unwrap();
        }
        let mut url = url::Url::parse(&server).unwrap();
        url.set_path(&name);
        Self {
            url: url.into(),
            server: Some((admin, name)),
        }
    }

    async fn drop(self) {
        if let Some((admin, name)) = self.server {
            let statement = format!("DROP DATABASE {name}");
            admin.execute_unprepared(&statement).await.unwrap();
        }
    }
}

// The running application of a project, stopped when dropped.
struct Server {
    process: Child,
    address: String,
    // What the start said before that.
    said: Vec<String>,
}

impl Server {
    fn start(project: &Path, url: &str) -> Self {
        let mut run = command(env!("CARGO"), project, Some(url));
        // Cargo's own lines are not the application's.
        run.args(["run", "--quiet"])
            .env("LISTEN_ADDR", "127.0.0.1:0")
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut server = Self {
            process: run.spawn().unwrap(),
            address: String::new(),
            said: Vec::new(),
        };
        let mut lines = BufReader::new(server.process.stderr.take().unwrap()).lines();
        for line in lines.by_ref() {
            let line = line.unwrap();
            if let Some((_, address)) = line.split_once("listening on ") {
                server.address = address.to_owned();
                break;
            }
            server.said.push(line);
        }
        assert!(!server.address.is_empty(), "no start: {:#?}", server.said);
        // Read to the end, so that the application never waits for a reader.
        thread::spawn(move || lines.for_each(drop));
        server
    }

    // Fails when the start said anything but its routes.
    fn quiet(self) -> Self {
        let expected = |line: &String| {
            ["GET", "POST", "PUT", "DELETE"]
                .iter()
                .any(|method| line.starts_with(&format!("HWorks: {method} /")))
        };
        assert!(
            self.said.iter().all(expected),
            "the start says: {:#?}",
            self.said
        );
        self
    }

    fn ask(&self, method: &str, path: &str, body: &Value) -> (u16, Value) {
        let mut stream = TcpStream::connect(&self.address).unwrap();
        // Nothing to say is no body: one the application does not read can cost the answer.
        let body = match body {
            Value::Null => String::new(),
            body => body.to_string(),
        };
        let head = format!(
            "{method} {path} HTTP/1.1\r\nhost: {}\r\nconnection: close\r\n\
             content-type: application/json\r\ncontent-length: {}",
            self.address,
            body.len()
        );
        stream
            .write_all(format!("{head}\r\n\r\n{body}").as_bytes())
            .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let status = answer.split(' ').nth(1).unwrap().parse().unwrap();
        let (_, body) = answer.split_once("\r\n\r\n").unwrap();
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }
}

impl Drop for Server {
    // On Unix `cargo run` becomes the application, so stopping this process stops it.
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

// Lets a project of `--db postgres` run on SQLite as well.
fn also_sqlite(project: &Path) {
    let manifest = project.join("Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    let both = text.replacen("\"postgres\"", "\"postgres\", \"sqlite\"", 1);
    assert_ne!(both, text);
    fs::write(manifest, both).unwrap();
}

// Every type, optional, unique and both, where the generators take it.
const AUTHOR: &str = "make resource Author name:string:unique --anonymous";
const THING: &str = "make resource Thing a:string b:string?:unique c:string:unique notes:text \
     more:text? e:int e2:int:unique f:int?:unique g:bigint g2:bigint?:unique h:float? \
     h2:float:unique i:decimal i2:decimal?:unique i3:decimal:unique k:bool k2:bool? l:uuid \
     m:uuid?:unique l2:uuid:unique n:datetime n2:datetime:unique o:datetime?:unique p:date \
     p2:date:unique q:date?:unique r:json s:json? t:email:unique u:email?:unique t2:email? \
     v:url w:url?:unique v2:url:unique owner:ref:author:unique editor:ref:author? --timestamps \
     --anonymous";

// A row of `Thing` that differs from the row of another `number` in every unique column.
fn thing(number: u32, owner: &Value) -> Value {
    let uuid = |last: u32| format!("00000000-0000-4000-8000-{:012}", number * 10 + last);
    let time = |minute: u32| format!("2030-01-01T00:{minute:02}:{:02}Z", number);
    json!({
        "a": "a", "b": format!("b{number}"), "c": format!("c{number}"), "notes": "n",
        "more": null, "e": 1, "e2": number, "f": number, "g": 1, "g2": number, "h": 1.5,
        "h2": f64::from(number) + 0.25, "i": "1.5", "i2": format!("{number}.5"),
        "i3": format!("{number}.25"), "k": true, "k2": null, "l": uuid(1), "m": uuid(2),
        "l2": uuid(3), "n": time(1), "n2": time(2), "o": time(3), "p": "2030-01-01",
        "p2": format!("20{:02}-01-02", number), "q": format!("20{:02}-01-03", number),
        "r": {}, "s": null, "t": format!("t{number}@example.com"),
        "u": format!("u{number}@example.com"), "t2": null, "v": "https://example.com",
        "w": format!("https://example.com/w{number}"),
        "v2": format!("https://example.com/v{number}"), "owner_id": owner, "editor_id": null,
    })
}

fn with(mut row: Value, field: &str, value: Value) -> Value {
    row[field] = value;
    row
}

fn author(server: &Server, name: &str) -> Value {
    let (status, author) = server.ask("POST", "/authors", &json!({ "name": name }));
    assert_eq!(status, 201, "{author}");
    author["id"].clone()
}

// Nested `levels` deep.
fn nested(levels: usize) -> Value {
    (0..levels).fold(json!(1), |inner, _| json!([inner]))
}

// Every value that is accepted comes back as it was sent; what a database could not give back is
// refused on its field.
fn edges(server: &Server) {
    let mut number = 10;
    let mut owner = || {
        number += 1;
        (number, author(server, &format!("author{number}")))
    };
    let accepted = [
        ("n", json!("1970-01-01T00:00:00Z")),
        ("n", json!("2038-01-19T03:14:08Z")),
        ("n", json!("2106-02-07T06:28:15.999999Z")),
        ("p", json!("0001-01-01")),
        ("p", json!("9999-12-31")),
        ("i", json!("99999999999.9999")),
        ("i", json!("-99999999999.9999")),
        ("i", json!("0.0001")),
        ("r", nested(31)),
        // 65,535 bytes written out, and one more below.
        ("r", json!({ "k".repeat(65_510): u64::MAX })),
        ("r", json!(["é 中 🙂", i64::MIN, 1.5, -0.5])),
    ];
    for (field, value) in accepted {
        let (number, owner) = owner();
        let row = with(thing(number, &owner), field, value.clone());
        let (status, made) = server.ask("POST", "/things", &row);
        assert_eq!(status, 201, "{field} {value}: {made}");
        let (status, read) = server.ask("GET", &format!("/things/{}", made["id"]), &Value::Null);
        assert_eq!(status, 200, "{field} {value}: {read}");
        if field == "i" {
            // A column of four digits after the point writes them all.
            let digits = |text: &Value| {
                let text = text.as_str().unwrap();
                text.trim_end_matches('0').trim_end_matches('.').to_owned()
            };
            assert_eq!(digits(&read[field]), digits(&value));
        } else {
            assert_eq!(read[field], value, "{field}");
        }
    }
    let refused = [
        ("n", json!("1969-12-31T23:59:59Z")),
        ("n", json!("2106-02-07T06:28:16Z")),
        ("n", json!("2016-12-31T23:59:60Z")),
        ("n", json!("2030-01-01T00:00:00.0000001Z")),
        ("n", json!("1000-01-01T00:00:00Z")),
        ("n", json!("9999-12-31T00:00:00Z")),
        ("o", json!("1969-12-31T23:59:59Z")),
        ("p", json!("+10000-01-01")),
        ("p", json!("0000-12-31")),
        ("i", json!("100000000000")),
        ("i", json!("0.00001")),
        ("a", json!("a\u{0}b")),
        ("notes", json!("a\u{0}b")),
        ("a", json!("x".repeat(256))),
        ("r", nested(32)),
        ("r", nested(200)),
        ("r", json!(["\u{0}"])),
        ("r", json!({ "\u{0}": 1 })),
        ("r", json!({ "k".repeat(65_511): u64::MAX })),
        // 2 to the 64th, the first integer that comes back rounded.
        ("r", json!([18_446_744_073_709_551_616.0])),
        ("s", json!(-1.797_693_134_862_315_7e308)),
    ];
    let (number, id) = owner();
    for (field, value) in refused {
        let row = with(thing(number, &id), field, value.clone());
        let (status, body) = server.ask("POST", "/things", &row);
        assert_eq!(status, 400, "{field} {value}: {body}");
    }
    let (status, list) = server.ask("GET", "/things?per_page=100", &Value::Null);
    assert_eq!(status, 200, "{list}");
}

// Fifty requests at once on one row: each is answered, and none as an internal error.
fn races(server: &Server) {
    for (round, deletes) in [(0, 0), (1, 10), (2, 25)] {
        let owner = author(server, &format!("racer{round}"));
        let row = thing(50 + round, &owner);
        let (status, made) = server.ask("POST", "/things", &row);
        assert_eq!(status, 201, "{made}");
        let path = format!("/things/{}", made["id"]);
        let answers: Vec<(u16, Value)> = thread::scope(|scope| {
            let requests: Vec<_> = (0..50)
                .map(|request: u32| {
                    let (path, row) = (&path, &row);
                    scope.spawn(move || {
                        if request < deletes {
                            server.ask("DELETE", path, &Value::Null)
                        } else {
                            let row = with(row.clone(), "e", json!(request));
                            server.ask("PUT", path, &row)
                        }
                    })
                })
                .collect();
            requests.into_iter().map(|r| r.join().unwrap()).collect()
        });
        let statuses: BTreeSet<u16> = answers.iter().map(|answer| answer.0).collect();
        let allowed = BTreeSet::from([200, 204, 404, 409]);
        assert!(statuses.is_subset(&allowed), "{answers:?}");
    }

    // And fifty that want the same value.
    let owners: Vec<Value> = (0..50)
        .map(|number| author(server, &format!("claimer{number}")))
        .collect();
    let answers: Vec<u16> = thread::scope(|scope| {
        let requests: Vec<_> = owners
            .iter()
            .map(|owner| scope.spawn(|| server.ask("POST", "/things", &thing(58, owner)).0))
            .collect();
        requests.into_iter().map(|r| r.join().unwrap()).collect()
    });
    let made = answers.iter().filter(|status| **status == 201).count();
    assert_eq!(made, 1, "{answers:?}");
    assert!(
        answers.iter().all(|s| [201, 409].contains(s)),
        "{answers:?}"
    );
}

// Added to a project with migrations: all of them taken back, and made again.
const THERE_AND_BACK: &str = r#"
use hworks::sea_orm::Database;
use hworks::sea_orm_migration::MigratorTrait;

use crate::migrations::Migrator;

#[tokio::test]
#[ignore = "needs a database"]
async fn up_down_up() {
    let url = std::env::var("SCRATCH_URL").unwrap();
    let db = Database::connect(url).await.unwrap();
    Migrator::up(&db, None).await.unwrap();
    Migrator::down(&db, None).await.unwrap();
    Migrator::up(&db, None).await.unwrap();
}
"#;

// An entity as a developer writes one, with names and limits of their own.
fn ledger(kind: &str) -> String {
    let time = if kind == "mysql" {
        "#[sea_orm(column_type = \"custom(\\\"datetime(6)\\\")\")]\n    "
    } else {
        ""
    };
    format!(
        r#"use hworks::sea_orm;
use sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "ledgers", rename_all = "camelCase")]
pub struct Model {{
    #[sea_orm(primary_key, column_name = "Number")]
    pub id: i32,
    #[sea_orm(column_name = "Holder", unique_key = "entry")]
    pub holder_name: String,
    #[sea_orm(unique_key = "entry")]
    pub entry_number: i32,
    #[sea_orm(column_type = "String(StringLen::N(12))", default_value = "open")]
    pub entry_state: String,
    #[sea_orm(column_type = "Decimal(Some((10, 2)))", default_value = 0)]
    pub amount_due: Decimal,
    #[sea_orm(indexed)]
    pub home_url: String,
    {time}pub booked_at: DateTimeUtc,
}}

impl ActiveModelBehavior for ActiveModel {{}}
"#
    )
}

// Fields a developer adds once the table has its migration: each way a column can be added.
fn gain(project: &Path, kind: &str) {
    let time = if kind == "mysql" {
        "#[sea_orm(column_type = \"custom(\\\"datetime(6)\\\")\")]\n    "
    } else {
        ""
    };
    let fields = format!(
        r#"    pub note: Option<String>,
    #[sea_orm(column_type = "String(StringLen::N(40))", unique)]
    pub iban: Option<String>,
    #[sea_orm(default_value = 7)]
    pub weight: i32,
    #[sea_orm(indexed)]
    pub rank: Option<i64>,
    #[sea_orm(default_value = true)]
    pub open: bool,
    {time}pub paid_at: Option<DateTimeUtc>,
    #[sea_orm(column_type = "Text")]
    pub remark: Option<String>,
    pub extra: Option<Json>,
    #[sea_orm(unique_key = "pair")]
    pub side: Option<i32>,
    #[sea_orm(unique_key = "pair")]
    pub slot: Option<i32>,
    pub keeper_id: Option<i32>,
    #[sea_orm(belongs_to, from = "keeper_id", to = "id", on_delete = "Cascade")]
    pub keeper: BelongsTo<Option<super::author::Entity>>,
"#
    );
    let entity = project.join("src/entities/ledger.rs");
    let text = fs::read_to_string(&entity).unwrap();
    let end = text.find("}\n\nimpl ActiveModelBehavior").unwrap();
    let (head, tail) = text.split_at(end);
    fs::write(&entity, format!("{head}{fields}{tail}")).unwrap();

    let out = hworks(project, "make migration gain", None);
    assert!(
        out.contains("added to the table `ledgers`: note, iban"),
        "{out}"
    );
    let out = hworks(project, "make migration again", None);
    assert!(out.contains("nothing was written"), "{out}");
}

fn ledger_takes_what_its_entity_says(server: &Server) {
    let entry = |holder: &str, number: i32| {
        json!({
            "holder_name": holder, "entry_number": number, "entry_state": "open",
            "amount_due": "12345678.25", "home_url": "https://example.com",
            "booked_at": "2030-01-01T00:00:00.000001Z",
        })
    };
    for (row, expected) in [
        (entry("ann", 1), 201),
        (entry("ann", 2), 201),
        (entry("bob", 1), 201),
        // The two together are taken.
        (entry("ann", 1), 409),
        (
            with(entry("cy", 1), "entry_state", json!("x".repeat(13))),
            400,
        ),
        (with(entry("cy", 1), "amount_due", json!("123456789")), 400),
        (with(entry("cy", 1), "amount_due", json!("0.001")), 400),
        (
            with(entry("cy", 1), "home_url", json!("x".repeat(256))),
            400,
        ),
    ] {
        let (status, body) = server.ask("POST", "/ledgers", &row);
        assert_eq!(status, expected, "{row}: {body}");
    }
}

// What `--anonymous` lets one address write in a minute is less than these tests do.
fn many_calls(project: &Path) {
    for group in ["authors", "ledgers", "things"] {
        for file in ["create", "update", "delete"] {
            let path = project.join(format!("src/features/{group}/{file}.rs"));
            let source = fs::read_to_string(&path).unwrap();
            assert_eq!(source.matches(".throttle(30, ").count(), 1, "{path:?}");
            fs::write(&path, source.replace(".throttle(30, ", ".throttle(9_000, ")).unwrap();
        }
    }
}

// Two projects, as MySQL has columns of its own: one for SQLite and PostgreSQL, one for MySQL
// and MariaDB.
#[tokio::test]
#[ignore = "needs servers: set HWORKS_TEST_POSTGRES_URL, HWORKS_TEST_MYSQL_URL and \
            HWORKS_TEST_MARIADB_URL"]
async fn every_type_of_field_migrates_up_down_up_and_keeps_what_it_is_given_on_every_database() {
    for (number, engines) in DATABASES.chunks(2).enumerate() {
        let kind = engines[1].0;
        let folder = Folder::new(&format!("types-{kind}"));
        hworks(&folder.0, &format!("new typed-shop --db {kind}"), None);
        let project = folder.0.join("typed-shop");
        if kind == "postgres" {
            also_sqlite(&project);
        }
        hworks(&project, "make migration begin", None);
        fs::write(project.join("src/entities/ledger.rs"), ledger(kind)).unwrap();
        let entities = project.join("src/entities/mod.rs");
        let listed = fs::read_to_string(&entities).unwrap();
        fs::write(&entities, format!("pub mod ledger;\n{listed}")).unwrap();
        for step in ["make resource Ledger --anonymous", AUTHOR, THING] {
            hworks(&project, step, None);
        }
        many_calls(&project);
        gain(&project, kind);
        fs::write(
            project.join("src/there_and_back.rs"),
            THERE_AND_BACK.trim_start(),
        )
        .unwrap();
        let main = project.join("src/main.rs");
        let text = fs::read_to_string(&main).unwrap();
        fs::write(&main, text + "\n#[cfg(test)]\nmod there_and_back;\n").unwrap();
        // The generated tests are the same for both, so run once.
        if number == 0 {
            is_clean(&project);
        }

        for (engine, &database) in engines.iter().enumerate() {
            println!("{database:?}");
            let database = Scratch::new(database, &format!("types_{number}_{engine}")).await;
            let url = database.url.as_str();
            let mut migrations = command(env!("CARGO"), &project, None);
            migrations
                .args(["test", "there_and_back::", "--", "--ignored"])
                .env("SCRATCH_URL", url);
            let out = succeeds(migrations);
            assert!(out.contains("1 passed"), "{out}");
            hworks(&project, "migrate", Some(url));

            let server = Server::start(&project, url).quiet();
            ledger_takes_what_its_entity_says(&server);
            edges(&server);
            races(&server);
            drop(server);
            database.drop().await;
        }
    }
}

// A developer adds fields, starts the application, which syncs them in, and only then makes the
// migration: it adds what is not there, on that database and on a fresh one.
#[tokio::test]
#[ignore = "needs a server: set HWORKS_TEST_POSTGRES_URL"]
async fn a_migration_made_after_the_start_has_synced_its_columns_still_applies() {
    let folder = Folder::new("synced-first");
    hworks(&folder.0, "new synced-first", None);
    let project = folder.0.join("synced-first");
    // The default project, able to run on a server too.
    let manifest = project.join("Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    let both = text.replacen("\"sqlite\"", "\"sqlite\", \"postgres\"", 1);
    assert_ne!(both, text);
    fs::write(manifest, both).unwrap();
    for step in [
        "make migration begin",
        "make entity Author name:string",
        "make entity Post title:string",
    ] {
        hworks(&project, step, None);
    }
    fs::write(
        project.join("src/there_and_back.rs"),
        THERE_AND_BACK.trim_start(),
    )
    .unwrap();
    let main = project.join("src/main.rs");
    let text = fs::read_to_string(&main).unwrap();
    fs::write(&main, text + "\n#[cfg(test)]\nmod there_and_back;\n").unwrap();
    let add = |fields: &str| {
        let entity = project.join("src/entities/post.rs");
        let text = fs::read_to_string(&entity).unwrap();
        let end = text.find("}\n\nimpl ActiveModelBehavior").unwrap();
        let (head, tail) = text.split_at(end);
        fs::write(&entity, format!("{head}{fields}{tail}")).unwrap();
    };
    // SQLite's file is named whole, as the test reads it too.
    let databases = async |name: &str| {
        let file = folder.0.join(format!("{name}.db"));
        let sqlite = Scratch {
            url: format!("sqlite://{}?mode=rwc", file.display()),
            server: None,
        };
        [sqlite, Scratch::new(DATABASES[1], name).await]
    };
    let has = async |url: &str, columns: &str| {
        let database = Database::connect(url).await.unwrap();
        let found = database
            .execute_unprepared(&format!("SELECT {columns} FROM post"))
            .await;
        database.close().await.unwrap();
        found.is_ok()
    };

    let synced = databases("synced").await;
    for database in &synced {
        hworks(&project, "migrate", Some(&database.url));
    }
    add(
        "    pub summary: Option<String>,\n    #[sea_orm(indexed)]\n    \
         pub code: Option<String>,\n    pub author_id: Option<i32>,\n    \
         #[sea_orm(belongs_to, from = \"author_id\", to = \"id\")]\n    \
         pub author: BelongsTo<Option<super::author::Entity>>,\n",
    );
    for database in &synced {
        drop(Server::start(&project, &database.url));
        assert!(has(&database.url, "summary, code, author_id").await);
    }
    // One column the start has not seen, beside those it has added.
    add("    pub views: Option<i32>,\n");
    hworks(&project, "make migration add_summary", None);

    let fresh = databases("fresh").await;
    for database in synced.into_iter().chain(fresh) {
        let url = database.url.as_str();
        hworks(&project, "migrate", Some(url));
        assert!(has(url, "summary, code, author_id, views").await, "{url}");
        // A start with a migration pending would say so.
        drop(Server::start(&project, url).quiet());
        let mut migrations = command(env!("CARGO"), &project, None);
        migrations
            .args(["test", "there_and_back::", "--", "--ignored"])
            .env("SCRATCH_URL", url);
        let out = succeeds(migrations);
        assert!(out.contains("1 passed"), "{out}");
        assert!(has(url, "summary, code, author_id, views").await, "{url}");
        drop(Server::start(&project, url).quiet());
        database.drop().await;
    }
}

// What the generators are asked, `run` a start of the application and `migrate` its migrations,
// both on every database of the test.
const ORDERS: &[&str] = &[
    // Tables made by `sync_schema`, then given migrations.
    AUTHOR,
    "run",
    "make migration begin",
    "migrate",
    "run",
    // Migrations, then a resource, then a start before its migration is applied by hand.
    "make resource Post title:string:unique author:ref:author at:datetime? --anonymous",
    "run",
    "migrate",
    // Accounts, rows that belong to them, and a migration asked for once more.
    "make auth",
    "make resource Memo body:text writer:ref:user",
    "make migration later",
    "migrate",
    "make migration later",
];

#[tokio::test]
#[ignore = "needs a server: set HWORKS_TEST_POSTGRES_URL"]
async fn every_order_of_the_generators_ends_in_a_migration_the_tests_and_a_start() {
    let databases = [
        Scratch::new(DATABASES[0], "orders").await,
        Scratch::new(DATABASES[1], "orders").await,
    ];
    let folder = Folder::new("orders");
    hworks(&folder.0, "new ordered-shop --db postgres", None);
    let project = folder.0.join("ordered-shop");
    also_sqlite(&project);

    for &step in ORDERS.iter().chain(&["migrate"]) {
        println!("{step}");
        match step {
            "run" => {
                for database in &databases {
                    drop(Server::start(&project, &database.url));
                }
            }
            "migrate" => {
                for database in &databases {
                    hworks(&project, step, Some(&database.url));
                }
            }
            _ => drop(hworks(&project, step, None)),
        }
    }

    is_clean(&project);
    for database in databases {
        let server = Server::start(&project, &database.url).quiet();
        let (status, body) = server.ask("GET", "/authors", &Value::Null);
        assert_eq!(status, 200, "{body}");
        drop(server);
        database.drop().await;
    }
}

// Names a generator takes that the generated code also has a use for, or nearly.
#[test]
#[ignore = "compiles generated projects"]
fn every_name_the_generators_take_compiles() {
    let folder = Folder::new("names");
    hworks(&folder.0, "new named-shop", None);
    let project = folder.0.join("named-shop");
    for name in [
        "Error",
        "Entity",
        "Model",
        "Column",
        "Value",
        "Page",
        "Json",
        "Duration",
        "StatusCode",
        "DbErr",
        "Request",
        "Created",
        "Migrations",
        "User",
    ] {
        let resource = format!("make resource {name} label:string:unique day:date?");
        hworks(&project, &resource, None);
    }
    let fields = [
        "db",
        "req",
        "validate",
        "page",
        "per_page",
        "model",
        "row",
        "errors",
        "value",
        "app",
        "table",
        "column",
        "entity",
        "relation",
        "count",
        "delete",
        "insert",
        "update",
        "find",
        "set",
        "data",
        "body",
        "status",
        "message",
        "code",
        "kind",
        "name",
        "result",
        "option",
        "string",
        "vec",
        "uuid",
        "date",
        "decimal",
        "json",
        "error",
        "tries",
        "others",
        "on_field",
        "lost",
        "refused",
        "said",
        "again",
        "gave_way",
        "no_nul",
        "handle",
        "configure",
        "endpoint",
        "res",
        "list",
        "get",
        "create",
        "key",
        "query",
        "filter",
    ];
    let plain: Vec<String> = fields
        .iter()
        .map(|f| format!("{f}:string?:unique"))
        .collect();
    let references: Vec<String> = fields.iter().map(|f| format!("{f}:ref:user?")).collect();
    for (name, fields) in [("Plain", plain), ("Refs", references)] {
        hworks(
            &project,
            &format!("make resource {name} {}", fields.join(" ")),
            None,
        );
    }

    is_clean(&project);
}
