// How the database is reached, what of its URL anyone gets to see, and what happens when it is
// not there.
#![cfg(feature = "sqlite")]
#![allow(dead_code, unused_imports)] // which are used depends on the features

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hworks::prelude::*;
use hworks::sea_orm::{ConnectOptions, DbBackend, Statement};
use hworks::{BoxError, Running, StartOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;
use tokio_rustls::LazyConfigAcceptor;
use tokio_rustls::rustls::NamedGroup;
use tokio_rustls::rustls::server::Acceptor;

mod databases;
use databases::{Engine, on_every_database};
#[path = "databases/logs.rs"]
mod logs;
use logs::Logs;

#[endpoint]
struct Ping {
    db: Db,
}

impl Endpoint for Ping {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/ping").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        self.db.execute_unprepared("SELECT 1").await?;
        Ok(NoContent)
    }
}

// Reads through `self.db` while a transaction is open.
#[endpoint]
struct Inside {
    db: Db,
}

impl Endpoint for Inside {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/inside").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        let transaction = self.db.begin().await?;
        self.db.execute_unprepared("SELECT 1").await?;
        transaction.commit().await?;
        Ok(NoContent)
    }
}

fn app(url: &str) -> App {
    App::new().without_discovery().database(url)
}

// As `serve` starts an application, unlike a `TestApp`.
async fn serve(app: App) -> std::result::Result<Running, String> {
    let options = StartOptions {
        background: false,
        testing: false,
    };
    app.assemble()
        .start(options)
        .await
        .map_err(|error| error.to_string())
}

fn database_of(running: &Running) -> Db {
    running.services().get().unwrap()
}

// What a fake server was sent after it refused TLS.
type Sent = Arc<Mutex<Vec<u8>>>;

async fn listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

async fn message(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let length = stream.read_u32().await? as usize;
    let mut body = vec![0; length - 4];
    stream.read_exact(&mut body).await?;
    Ok(body)
}

// A PostgreSQL server that refuses TLS and asks for the password in clear text, then refuses
// with `refusal`.
async fn fake_postgres(refusal: &'static str) -> (u16, Sent) {
    let (listener, port) = listener().await;
    let sent = Sent::default();
    let record = sent.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let record = record.clone();
            tokio::spawn(async move {
                // A request for TLS has no other content than its number.
                if message(&mut stream).await? == 80_877_103_u32.to_be_bytes() {
                    stream.write_all(b"N").await?;
                    message(&mut stream).await?;
                }
                stream.write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 3]).await?;
                stream.read_u8().await?;
                let password = message(&mut stream).await?;
                record.lock().unwrap().extend_from_slice(&password);
                let mut fields = Vec::new();
                for (code, value) in [(b'S', "FATAL"), (b'C', "28P01"), (b'M', refusal)] {
                    fields.push(code);
                    fields.extend_from_slice(value.as_bytes());
                    fields.push(0);
                }
                fields.push(0);
                stream.write_u8(b'E').await?;
                stream.write_u32(fields.len() as u32 + 4).await?;
                stream.write_all(&fields).await?;
                std::io::Result::Ok(())
            });
        }
    });
    (port, sent)
}

// Long passwords, protocol 4.1 and secure connections.
const MYSQL_PLAIN: u16 = 0x8201;
const MYSQL_TLS: u16 = 0x0800;

// What a MySQL server that is capable of `capabilities` says first.
fn mysql_greeting(capabilities: u16) -> Vec<u8> {
    let mut greeting = vec![10];
    greeting.extend_from_slice(b"8.4.0\0\x01\0\0\0abcdefgh\0");
    greeting.extend_from_slice(&capabilities.to_le_bytes());
    greeting.extend_from_slice(&[45, 2, 0]);
    // Authentication plugins.
    greeting.extend_from_slice(&0x0008_u16.to_le_bytes());
    greeting.push(21);
    greeting.extend_from_slice(&[0; 10]);
    greeting.extend_from_slice(b"ijklmnopqrst\0mysql_native_password\0");
    let mut packet = (greeting.len() as u32).to_le_bytes()[..3].to_vec();
    packet.push(0);
    packet.extend(greeting);
    packet
}

// A MySQL server that does not offer TLS, and keeps what the client answers its greeting with.
async fn fake_mysql() -> (u16, Sent) {
    let (listener, port) = listener().await;
    let sent = Sent::default();
    let record = sent.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let record = record.clone();
            tokio::spawn(async move {
                stream.write_all(&mysql_greeting(MYSQL_PLAIN)).await?;
                let mut answer = [0; 1024];
                let length = stream.read(&mut answer).await?;
                record.lock().unwrap().extend_from_slice(&answer[..length]);
                std::io::Result::Ok(())
            });
        }
    });
    (port, sent)
}

// 0.0.0.0 reaches the fake server here, and is not an address of this machine to hworks.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_password_goes_to_postgres_in_clear_only_when_the_url_says_disable() {
    let (port, sent) = fake_postgres("refused").await;
    for parameters in [
        "",
        "?sslmode=prefer",
        "?sslmode=allow",
        "?sslmode=require",
        "?sslmode=verify-ca",
        "?sslmode=verify-full",
        "?ssl=true",
        "?sslrootcert=/etc/ssl/certs/ca-certificates.crt",
        "?sslMode=verify-full",
    ] {
        let url = format!("postgres://app:s3cret@0.0.0.0:{port}/app{parameters}");
        assert!(serve(app(&url)).await.is_err(), "{url}");
        assert_eq!(*sent.lock().unwrap(), b"", "{url}");
    }
    let url = format!("postgres://app:s3cret@0.0.0.0:{port}/app?sslmode=disable");
    assert!(serve(app(&url)).await.is_err());
    assert_eq!(*sent.lock().unwrap(), b"s3cret\0");
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn nothing_goes_to_mysql_without_tls_unless_the_url_says_disabled() {
    let (port, sent) = fake_mysql().await;
    for parameters in [
        "",
        "?ssl-mode=PREFERRED",
        "?ssl-mode=REQUIRED",
        "?ssl-mode=VERIFY_CA",
        "?ssl-mode=VERIFY_IDENTITY",
        "?sslMode=VERIFY_IDENTITY",
        "?ssl-ca=/etc/ssl/certs/ca-certificates.crt",
    ] {
        let url = format!("mysql://app:s3cret@0.0.0.0:{port}/app{parameters}");
        assert!(serve(app(&url)).await.is_err(), "{url}");
        assert_eq!(*sent.lock().unwrap(), b"", "{url}");
    }
    let url = format!("mysql://app:s3cret@0.0.0.0:{port}/app?ssl-mode=DISABLED");
    assert!(serve(app(&url)).await.is_err());
    assert!(!sent.lock().unwrap().is_empty());
}

// The key exchange that the application at `url` would soonest have, once `until_tls` has led the
// connection to where TLS begins.
async fn first_key_exchange(url: &str, until_tls: impl Future<Output = TcpStream>) -> NamedGroup {
    let hello = async {
        let hello = LazyConfigAcceptor::new(Acceptor::default(), until_tls.await).await;
        hello.unwrap().client_hello().named_groups().unwrap()[0]
    };
    tokio::select! {
        first = hello => first,
        started = serve(app(url)) => panic!("gave up before TLS: {:?}", started.err()),
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn tls_to_postgres_offers_a_post_quantum_key_exchange_first() {
    let (listener, port) = listener().await;
    let until_tls = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        message(&mut stream).await.unwrap();
        stream.write_all(b"S").await.unwrap();
        stream
    };
    let url = format!("postgres://app@127.0.0.1:{port}/app?sslmode=require");
    let first = first_key_exchange(&url, until_tls).await;
    assert_eq!(first, NamedGroup::X25519MLKEM768);
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn tls_to_mysql_offers_a_post_quantum_key_exchange_first() {
    let (listener, port) = listener().await;
    let until_tls = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let greeting = mysql_greeting(MYSQL_PLAIN | MYSQL_TLS);
        stream.write_all(&greeting).await.unwrap();
        // The request for TLS: the four bytes that head a packet, and 32 more.
        stream.read_exact(&mut [0; 36]).await.unwrap();
        stream
    };
    let url = format!("mysql://app@127.0.0.1:{port}/app?ssl-mode=REQUIRED");
    let first = first_key_exchange(&url, until_tls).await;
    assert_eq!(first, NamedGroup::X25519MLKEM768);
}

#[cfg(all(feature = "postgres", feature = "mysql"))]
#[tokio::test]
async fn a_url_of_another_machine_has_to_say_how_the_connection_is_protected() {
    for url in [
        "postgres://app@db.invalid/app",
        "postgres://app@db.invalid/app?sslmode=prefer",
        "postgres://app@db.invalid/app?sslmode=allow",
        "postgres://app@192.0.2.1/app",
        "postgres://app@localhost.invalid/app",
        "postgres://app@localhost/app?host=db.invalid",
        // Any TLS setting without a mode, on this machine too.
        "postgres://app@localhost/app?sslrootcert=ca.pem",
        "postgres://app@127.0.0.1/app?sslcert=me.pem&sslkey=me.key",
    ] {
        let error = serve(app(url)).await.err().unwrap();
        for part in [
            "how the connection is protected",
            "sslmode=verify-full",
            "sslmode=require",
            "sslmode=disable",
        ] {
            assert!(error.contains(part), "{url}: {error}");
        }
    }
    for url in [
        "mysql://app@db.invalid/app",
        "mysql://app@db.invalid/app?ssl-mode=PREFERRED",
        "mysql://app@localhost/app?ssl-ca=ca.pem",
    ] {
        let error = serve(app(url)).await.err().unwrap();
        for part in [
            "how the connection is protected",
            "ssl-mode=VERIFY_IDENTITY",
            "ssl-mode=REQUIRED",
            "ssl-mode=DISABLED",
        ] {
            assert!(error.contains(part), "{url}: {error}");
        }
    }
    // A mode that does not fall back, and the server is looked for.
    for url in [
        "postgres://app@db.invalid/app?sslmode=verify-full",
        "postgres://app@db.invalid/app?sslmode=verify-ca",
        "postgres://app@db.invalid/app?sslmode=require",
        "postgres://app@db.invalid/app?sslmode=disable",
        "mysql://app@db.invalid/app?ssl-mode=VERIFY_IDENTITY",
        "mysql://app@db.invalid/app?ssl-mode=REQUIRED",
    ] {
        let error = serve(app(url)).await.err().unwrap();
        assert!(error.contains("cannot connect to"), "{url}: {error}");
    }
}

// Names, values and everything else in a URL stay in it, but for its scheme and host.
#[cfg(all(feature = "postgres", feature = "mysql"))]
#[tokio::test]
async fn what_hworks_does_not_pass_on_is_refused_without_its_text() {
    let cases = [
        (
            "postgres://userzz@db.invalid/dbzz?sslmode=require&password=ab&s3cret",
            "parameter 3",
        ),
        (
            "postgres://userzz@db.invalid/dbzz?sslpassword=s3cret",
            "parameter 1",
        ),
        (
            "postgres://userzz@db.invalid/dbzz?pwd=s3cret",
            "parameter 1",
        ),
        (
            "postgres://userzz@db.invalid/dbzz?options=-c",
            "parameter 1",
        ),
        ("mysql://userzz@db.invalid/dbzz;password=s3cret", "`;`"),
        ("mysql://userzz@db.invalid;password=s3cret/dbzz", "host"),
        (
            "mysql://userzz@db.invalid/dbzz?sslMode=s3cret",
            "parameter 1",
        ),
        ("postgres://userzz:s3cret@db.invalid/dbzz#s3cret", "`#`"),
        (
            "postgres://userzz@db.invalid/dbzz?sslmode=s3cret",
            "`sslmode`",
        ),
        ("postgres://userzz@db.invalid/dbzz?port=s3cret", "`port`"),
        ("mysql:userzz:s3cret@db.invalid/dbzz", "mysql://"),
        ("sqlite:dbzz.db?s3cret=1", "parameter 1"),
        ("sqlite:dbzz.db?mode=s3cret", "`mode`"),
    ];
    for (url, says) in cases {
        let error = serve(app(url)).await.err().unwrap();
        assert!(error.contains("App::database: "), "{url}: {error}");
        assert!(error.contains(says), "{url}: {error}");
        for text in ["s3cret", "userzz", "dbzz", "sslpassword", "pwd", "sslMode"] {
            assert!(!error.contains(text), "{url}: {error}");
        }
    }
    let error = serve(app(cases[0].0)).await.err().unwrap();
    assert!(error.contains("percent-encode"), "{error}");
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_server_that_quotes_the_password_is_not_quoted() {
    let (port, _) = fake_postgres("no password s3cret for userzz on dbzz").await;
    let url = format!("postgres://userzz:s3cret@127.0.0.1:{port}/dbzz");
    let error = serve(app(&url)).await.err().unwrap();
    assert!(
        error.contains("cannot connect to postgres://127.0.0.1:"),
        "{error}"
    );
    assert!(error.contains("refused the user or password"), "{error}");
    for text in ["s3cret", "userzz", "dbzz"] {
        assert!(!error.contains(text), "{error}");
    }
}

// Passes connections on to a database server until stopped, as a server that goes down.
struct Proxy(Arc<Mutex<Vec<AbortHandle>>>);

impl Proxy {
    // Also gives the URL of the database through it.
    async fn to(url: &str) -> (Self, String) {
        let mut through = url::Url::parse(url).unwrap();
        let target = format!(
            "{}:{}",
            through.host_str().unwrap(),
            through.port().unwrap()
        );
        let (listener, port) = listener().await;
        through.set_port(Some(port)).unwrap();
        let tasks = Arc::new(Mutex::new(Vec::new()));
        let proxy = Self(tasks.clone());
        let connections = tasks.clone();
        let accept = tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let target = target.clone();
                let task = tokio::spawn(async move {
                    let mut server = TcpStream::connect(target).await?;
                    copy_bidirectional(&mut client, &mut server).await
                });
                connections.lock().unwrap().push(task.abort_handle());
            }
        });
        tasks.lock().unwrap().push(accept.abort_handle());
        (proxy, through.into())
    }

    fn stop(&self) {
        for task in self.0.lock().unwrap().iter() {
            task.abort();
        }
    }
}

async fn a_server_that_goes_down_is_answered_with_503_in_seconds(url: String) {
    if url.starts_with("sqlite") {
        return;
    }
    let (proxy, url) = Proxy::to(&url).await;
    let test = TestApp::new(app(&url).endpoint::<Ping>()).await;
    assert_eq!(test.call::<Ping>(()).await.status(), 204);
    proxy.stop();
    let (logs, _logging) = Logs::capture();
    let asked = Instant::now();
    let response = test.call::<Ping>(()).await;
    assert_eq!(response.status(), 503);
    assert!(asked.elapsed() < Duration::from_secs(10));
    assert!(!logs.lines_with("503").is_empty());
}
on_every_database!(a_server_that_goes_down_is_answered_with_503_in_seconds);

#[tokio::test]
async fn self_db_inside_a_transaction_in_memory_says_why_it_waited() {
    let test = TestApp::new(app("sqlite::memory:").endpoint::<Inside>()).await;
    let (logs, _logging) = Logs::capture();
    let asked = Instant::now();
    let response = test.call::<Inside>(()).await;
    assert_eq!(response.status(), 503);
    assert!(asked.elapsed() < Duration::from_secs(10));
    let why = logs.lines_with("use the transaction, not `self.db`");
    assert_eq!(why.len(), 1, "{why:?}");
}

#[tokio::test]
async fn a_sqlite_file_has_a_write_ahead_log_and_a_pool() {
    databases::run(Engine::Sqlite, |url| async move {
        let db = database_of(&serve(app(&url)).await.unwrap());
        let one = db.begin().await.unwrap();
        let read = "SELECT name FROM sqlite_master";
        one.execute_unprepared(read).await.unwrap();
        for (pragma, value) in [("journal_mode", "wal"), ("busy_timeout", "5000")] {
            let statement = Statement::from_string(DbBackend::Sqlite, format!("PRAGMA {pragma}"));
            let row = one.query_one_raw(statement).await.unwrap().unwrap();
            let found = row
                .try_get_by_index::<String>(0)
                .or_else(|_| row.try_get_by_index::<i64>(0).map(|n| n.to_string()))
                .unwrap();
            assert_eq!(found, value, "{pragma}");
        }
        one.commit().await.unwrap();
        let options = db.get_sqlite_connection_pool().options();
        assert_eq!(options.get_max_connections(), 10);
        assert_eq!(options.get_acquire_timeout(), Duration::from_secs(5));
        // So a read inside a transaction goes through.
        let test = TestApp::new(app(&url).endpoint::<Inside>()).await;
        assert_eq!(test.call::<Inside>(()).await.status(), 204);

        // Options the application gives keep what they say. With no wait of their own, hworks'.
        for (given, expected) in [(None, 10), (Some(2), 2)] {
            let mut options = ConnectOptions::new(url.as_str());
            if let Some(max) = given {
                options.max_connections(max);
            }
            let database = App::new().without_discovery().database(options);
            let db = database_of(&serve(database).await.unwrap());
            let options = db.get_sqlite_connection_pool().options();
            assert_eq!(options.get_max_connections(), expected);
            assert_eq!(options.get_acquire_timeout(), Duration::from_secs(5));
        }
    })
    .await;
    let db = database_of(&serve(app("sqlite::memory:")).await.unwrap());
    assert_eq!(
        db.get_sqlite_connection_pool()
            .options()
            .get_max_connections(),
        1
    );
}

async fn the_pool_is_closed_after_the_applications_stop_steps(url: String) {
    let used = Arc::new(AtomicBool::new(false));
    let note = used.clone();
    let app = app(&url).on_stop(move |startup| async move {
        startup.get::<Db>()?.ping().await?;
        note.store(true, Ordering::SeqCst);
        Ok::<_, BoxError>(())
    });
    let running = serve(app).await.unwrap();
    let db = database_of(&running);
    running.shutdown().await;
    assert!(
        used.load(Ordering::SeqCst),
        "the application's step had no database"
    );
    assert!(db.ping().await.is_err(), "the pool stayed open");
}
on_every_database!(the_pool_is_closed_after_the_applications_stop_steps);

// The driver's own error names the certificate file that the URL gave.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_drivers_error_is_quoted_without_the_urls_files() {
    let file = std::env::temp_dir().join(format!("hworks-s3cret-{}.pem", std::process::id()));
    let broken = "-----BEGIN CERTIFICATE-----\n???\n-----END CERTIFICATE-----\n";
    std::fs::write(&file, broken).unwrap();
    // Offers TLS, so that the driver reads the certificate.
    let (listener, port) = listener().await;
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = message(&mut stream).await;
            let _ = stream.write_all(b"S").await;
        }
    });
    let url = format!(
        "postgres://app@127.0.0.1:{port}/app?sslmode=verify-full&sslrootcert={}",
        file.display()
    );
    let error = serve(App::new().without_discovery().database(url)).await;
    std::fs::remove_file(&file).unwrap();
    let error = error.err().unwrap();
    assert!(error.contains("Invalid certificate file: ***"), "{error}");
    assert!(!error.contains("s3cret"), "{error}");
}
