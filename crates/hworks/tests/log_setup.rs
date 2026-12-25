#![forbid(unsafe_code)]
// What an application prints, seen from outside its process.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use hworks::prelude::*;

const JWT_SECRET: &str = "the-jwt-secret-of-this-test-012345678901234567";
const COOKIE_KEY: &str = "the-cookie-key-of-this-test-0123456789012345678";
const TOKEN: &str = "the-token-in-the-header";
const COOKIE: &str = "the-cookie-in-the-header";
const PASSWORD: &str = "the-password-in-the-body";
const IN_SQL: &str = "written-into-the-statement";

#[request]
pub struct Said {
    pub password: String,
}

#[endpoint]
pub struct Say;

impl Endpoint for Say {
    type Request = Said;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/say").allow_anonymous();
    }

    async fn handle(&self, _: Said) -> Result<NoContent> {
        tracing::debug!("the detail");
        tracing::info!("the handler ran");
        tracing::warn!("the handler warned");
        Ok(NoContent)
    }
}

#[cfg(feature = "sqlite")]
#[endpoint]
pub struct Query {
    db: Db,
}

#[cfg(feature = "sqlite")]
impl Endpoint for Query {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/query").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        let statement = format!("SELECT '{IN_SQL}'");
        self.db.execute_unprepared(&statement).await?;
        tracing::warn!("the handler warned");
        Ok(NoContent)
    }
}

fn app() -> App {
    let app = App::new()
        .jwt(hworks::Jwt::hs256(JWT_SECRET))
        .cookie_auth(hworks::CookieAuth::new(COOKIE_KEY).valid_for(Duration::from_secs(60)));
    #[cfg(feature = "sqlite")]
    let app = app.database("sqlite::memory:");
    app
}

// Lets a Postgres client in, with a warning on the way, which is logged while the connection is
// being opened.
#[cfg(feature = "postgres")]
fn postgres(listener: std::net::TcpListener) {
    thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        let mut length = [0; 4];
        client.read_exact(&mut length).unwrap();
        let mut startup = vec![0; u32::from_be_bytes(length) as usize - 4];
        client.read_exact(&mut startup).unwrap();
        let notice = b"SWARNING\0VWARNING\0C01000\0Ma word from the server\0\0";
        // AuthenticationOk, NoticeResponse and ReadyForQuery.
        let mut answer = b"R\0\0\0\x08\0\0\0\0N".to_vec();
        answer.extend(u32::to_be_bytes(notice.len() as u32 + 4));
        answer.extend(notice);
        answer.extend(b"Z\0\0\0\x05I");
        client.write_all(&answer).unwrap();
        let _ = client.read_to_end(&mut Vec::new());
    });
}

// As an application does that builds its own options and connects with them.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
async fn connect() -> std::result::Result<(), hworks::BoxError> {
    use hworks::sea_orm::{ConnectOptions, Database};

    #[cfg(feature = "postgres")]
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let server = listener.local_addr()?;
        postgres(listener);
        let url = format!("postgres://ann:{PASSWORD}@{server}/db?sslmode=disable");
        Database::connect(ConnectOptions::new(url)).await?;
    }
    #[cfg(feature = "sqlite")]
    {
        let url = format!("sqlite://ann:{PASSWORD}@db?mode=memory");
        Database::connect(ConnectOptions::new(url)).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "the process of the tests in this file"]
async fn process() {
    let Ok(kind) = std::env::var("HWORKS_LOGGING_PROCESS") else {
        return;
    };
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    if kind == "connects" {
        let app = App::new().without_discovery();
        let app = app.on_start(hworks::Phase::AfterServices, |_| connect());
        drop(app.into_router().await.unwrap());
        return;
    }
    if kind.starts_with("test app") {
        let password = PASSWORD.to_owned();
        let app = if kind == "test app with logs" {
            TestApp::with_logs(app()).await
        } else {
            TestApp::new(app()).await
        };
        app.call::<Say>(Said { password }).await;
        return;
    }
    if kind == "own subscriber" {
        tracing_subscriber::fmt()
            .with_writer(std::io::stdout)
            .with_ansi(false)
            .init();
    }
    if kind == "serve" {
        app().serve("127.0.0.1:0").await.unwrap();
        return;
    }
    // Its own line, as the one of HWorks may be filtered out.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    println!("\nlistening on {}", listener.local_addr().unwrap());
    app()
        .serve_listener(listener, std::future::pending())
        .await
        .unwrap();
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct Printed {
    out: String,
    err: String,
}

impl Printed {
    fn all(&self) -> String {
        format!("{}{}", self.out, self.err)
    }
}

fn command(kind: &str, filter: Option<&str>) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "process", "--ignored", "--nocapture"])
        .env("HWORKS_LOGGING_PROCESS", kind)
        .env_remove("RUST_LOG")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(filter) = filter {
        command.env("RUST_LOG", filter);
    }
    command
}

fn post(address: &str, path: &str, body: &str) {
    let mut client = TcpStream::connect(address).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        client,
        "POST {path} HTTP/1.1\r\nhost: test\r\nauthorization: Bearer {TOKEN}\r\n\
         cookie: session={COOKIE}\r\ncontent-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).expect("no answer");
    assert!(answer.starts_with("HTTP/1.1 204"), "{answer}");
}

// Everything a served application prints, from its start until it has answered.
fn served(kind: &str, filter: Option<&str>) -> Printed {
    let mut process = Process(command(kind, filter).spawn().unwrap());
    let (send, receive) = mpsc::channel();
    let out: Box<dyn Read + Send> = Box::new(process.0.stdout.take().unwrap());
    let err: Box<dyn Read + Send> = Box::new(process.0.stderr.take().unwrap());
    for (is_error, stream) in [(false, out), (true, err)] {
        let send = send.clone();
        thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let _ = send.send((is_error, line));
            }
        });
    }
    drop(send);

    let mut printed = Printed::default();
    let keep = |printed: &mut Printed, (is_error, line): (bool, String)| {
        let to = if is_error {
            &mut printed.err
        } else {
            &mut printed.out
        };
        to.push_str(&line);
        to.push('\n');
        line
    };
    let until = |printed: &mut Printed, part: &str| loop {
        let next = receive.recv_timeout(Duration::from_secs(20));
        let line = keep(printed, next.unwrap_or_else(|_| panic!("no {part:?}")));
        if let Some((_, rest)) = line.split_once(part) {
            break rest.to_owned();
        }
    };

    let address = until(&mut printed, "listening on ");
    post(&address, "/say", &format!(r#"{{"password":"{PASSWORD}"}}"#));
    until(&mut printed, "the handler warned");
    if cfg!(feature = "sqlite") {
        post(&address, "/query", "");
        until(&mut printed, "the handler warned");
    }
    drop(process);
    for line in receive {
        keep(&mut printed, line);
    }
    printed
}

fn assert_no_secret(printed: &Printed) {
    let all = printed.all();
    for secret in [JWT_SECRET, COOKIE_KEY, TOKEN, COOKIE, PASSWORD, IN_SQL] {
        assert!(!all.contains(secret), "{secret} in {all}");
    }
}

#[test]
fn the_lines_of_a_served_application_show_with_no_setup() {
    let printed = served("serve", None);
    let err = &printed.err;
    assert!(err.contains(" INFO log_setup: the handler ran"), "{err}");
    assert!(err.contains(" WARN log_setup: the handler warned"), "{err}");
    assert!(!err.contains("the detail"), "{err}");
    // Those of HWorks read as before.
    assert!(err.contains("HWorks: listening on 127.0.0.1:"), "{err}");
    let listed = |line| line == "HWorks: POST /say -> Say (anonymous)";
    assert!(err.lines().any(listed), "{err}");
    assert_no_secret(&printed);
}

#[test]
fn a_subscriber_of_the_application_is_the_only_one() {
    let printed = served("own subscriber", None);
    let (out, err) = (&printed.out, &printed.err);
    assert_eq!(out.matches("the handler ran").count(), 1, "{out}");
    assert!(out.contains("hworks: POST /say -> Say"), "{out}");
    assert!(!err.contains("the handler"), "{err}");
    assert!(!err.contains("HWorks"), "{err}");
}

#[test]
fn rust_log_says_what_is_shown() {
    let quiet = served("listener", Some("warn")).err;
    assert!(quiet.contains("the handler warned"), "{quiet}");
    assert!(!quiet.contains("the handler ran"), "{quiet}");
    assert!(!quiet.contains("HWorks: POST /say"), "{quiet}");

    let detailed = served("listener", Some("info, log_setup=debug")).err;
    assert!(
        detailed.contains("DEBUG log_setup: the detail"),
        "{detailed}"
    );
    assert!(detailed.contains("HWorks: POST /say"), "{detailed}");

    let unread = served("listener", Some("a=b=c"));
    let err = &unread.err;
    assert!(
        err.contains("RUST_LOG is not a filter HWorks can read"),
        "{err}"
    );
    assert!(err.contains("the handler ran"), "{err}");
    assert!(!err.contains("the detail"), "{err}");
    assert_no_secret(&unread);
}

#[test]
fn a_test_app_says_nothing_of_the_handler_unless_asked() {
    let run = |kind, filter| {
        let output = command(kind, filter).output().unwrap();
        let printed = Printed {
            out: String::from_utf8(output.stdout).unwrap(),
            err: String::from_utf8(output.stderr).unwrap(),
        };
        assert!(output.status.success(), "{}", printed.all());
        printed
    };
    // `RUST_LOG` alone, as a shell may have it set, is not asking.
    for filter in [None, Some("info")] {
        let quiet = run("test app", filter).all();
        assert!(!quiet.contains("the handler"), "{quiet}");
    }

    let asked = run("test app with logs", None);
    let out = &asked.out;
    assert!(out.contains(" INFO log_setup: the handler ran"), "{out}");
    assert!(!out.contains("the detail"), "{out}");
    assert_no_secret(&asked);

    let detailed = run("test app with logs", Some("debug")).out;
    assert!(detailed.contains("the detail"), "{detailed}");
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
#[test]
fn the_options_a_connection_is_opened_with_are_never_logged() {
    let filter = "trace,sea_orm::driver::sqlx_postgres=trace,sea_orm::driver::sqlx_sqlite=trace";
    let output = command("connects", Some(filter)).output().unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{err}");
    // What is logged while the connections are opened shows.
    #[cfg(feature = "postgres")]
    assert!(err.contains("a word from the server"), "{err}");
    #[cfg(feature = "sqlite")]
    assert!(err.contains("PRAGMA foreign_keys"), "{err}");
    assert!(!err.contains(PASSWORD), "{err}");
}
