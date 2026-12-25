// A PostgreSQL pooler in transaction mode lends a session's backend to other clients between its
// transactions, so hworks' lock does not stay with the start that took it. No schema work may be
// done then, and nothing may stay locked. The pooler here keeps the lock's backend from the
// client that took the lock, as where others use it.
#![cfg(feature = "postgres")]

use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hworks::prelude::*;
use hworks::sea_orm::{Database, DbBackend, Statement, sqlx};
use hworks::{Running, StartOptions};
use sea_orm_migration::prelude::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

#[allow(unused)] // only some of it
mod databases;
use databases::{Engine, run};

mod synced {
    pub mod item {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "item")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub name: String,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }
}

// Adds ten to the account, in a transaction unless it says otherwise.
struct AddTen(Option<bool>);

impl MigrationName for AddTen {
    fn name(&self) -> &str {
        "m_add_ten"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for AddTen {
    fn use_transaction(&self) -> Option<bool> {
        self.0
    }

    async fn up(&self, manager: &SchemaManager) -> std::result::Result<(), DbErr> {
        let add = "UPDATE account SET credit = credit + 10";
        manager
            .get_connection()
            .execute_unprepared(add)
            .await
            .map(drop)
    }
}

struct Plain;
struct Alone;

#[async_trait::async_trait]
impl MigratorTrait for Plain {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(AddTen(None))]
    }
}

#[async_trait::async_trait]
impl MigratorTrait for Alone {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(AddTen(Some(false)))]
    }
}

#[derive(Default)]
struct Pooler {
    // The server connections that no client has, the one given back last at the end.
    idle: Mutex<Vec<(i32, TcpStream)>>,
    given_back: Notify,
    // Those that took a lock, which others have from then on.
    elsewhere: Mutex<Vec<(i32, TcpStream)>>,
    // What a server says about itself when a client connects.
    greeting: Mutex<Vec<u8>>,
    // While set, a client gets a server of its own, which is kept when it leaves.
    seeding: AtomicBool,
}

impl Pooler {
    fn give_back(&self, server: (i32, TcpStream)) {
        self.idle.lock().unwrap().push(server);
        self.given_back.notify_one();
    }

    // The one given back last, as PgBouncer lends them.
    async fn lend(&self) -> (i32, TcpStream) {
        loop {
            {
                let mut idle = self.idle.lock().unwrap();
                // One that was ended has said so, or closed.
                idle.retain(|(_, server)| {
                    let read = server.try_read(&mut [0]);
                    read.is_err_and(|error| error.kind() == ErrorKind::WouldBlock)
                });
                if let Some(server) = idle.pop() {
                    return server;
                }
            }
            self.given_back.notified().await;
        }
    }
}

// A message of the protocol: its type, and the whole of it.
async fn message(from: &mut TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
    let kind = from.read_u8().await?;
    let length = from.read_i32().await?;
    let mut all = vec![kind];
    all.extend(length.to_be_bytes());
    all.resize(1 + length as usize, 0);
    from.read_exact(&mut all[5..]).await?;
    Ok((kind, all))
}

// The first messages of a client have no type.
async fn greeted(from: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let length = from.read_i32().await?;
    let mut all = length.to_be_bytes().to_vec();
    all.resize(length as usize, 0);
    from.read_exact(&mut all[4..]).await?;
    Ok(all)
}

// Passes on what the server says until it is ready, and returns its transaction status.
async fn relay(server: &mut TcpStream, client: &mut TcpStream) -> std::io::Result<u8> {
    loop {
        let (kind, all) = message(server).await?;
        client.write_all(&all).await?;
        if kind == b'Z' {
            return Ok(all[5]);
        }
    }
}

async fn serve_client(
    pooler: Arc<Pooler>,
    mut client: TcpStream,
    server: String,
) -> std::io::Result<()> {
    let mut first = greeted(&mut client).await?;
    // A request for TLS, which is declined.
    if first[4..8] == 80_877_103_i32.to_be_bytes() {
        client.write_all(b"N").await?;
        first = greeted(&mut client).await?;
    }
    if pooler.seeding.load(Ordering::SeqCst) {
        return seed(&pooler, client, &first, &server).await;
    }
    client.write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 0]).await?;
    let greeting = pooler.greeting.lock().unwrap().clone();
    client.write_all(&greeting).await?;
    client.write_all(&[b'Z', 0, 0, 0, 5, b'I']).await?;

    let mut lent: Option<(i32, TcpStream)> = None;
    let (mut parsed, mut executed, mut locks) = (false, false, false);
    loop {
        let (kind, all) = message(&mut client).await?;
        if kind == b'X' {
            // A server left in a transaction is closed with its client.
            return Ok(());
        }
        let (pid, mut server) = match lent.take() {
            Some(lent) => lent,
            None => pooler.lend().await,
        };
        server.write_all(&all).await?;
        parsed |= kind == b'P';
        executed |= kind == b'E';
        locks |= kind == b'P' && String::from_utf8_lossy(&all).contains("pg_try_advisory_lock");
        if kind == b'Q' || kind == b'S' {
            let status = relay(&mut server, &mut client).await?;
            // A statement that is only prepared is run by what the client sends next.
            if status != b'I' || (parsed && !executed) {
                lent = Some((pid, server));
            } else if locks {
                pooler.elsewhere.lock().unwrap().push((pid, server));
                locks = false;
            } else {
                pooler.give_back((pid, server));
            }
            (parsed, executed) = (false, false);
        } else {
            lent = Some((pid, server));
        }
    }
}

// Passes the client through to a server of its own, which stays when the client leaves.
async fn seed(
    pooler: &Pooler,
    mut client: TcpStream,
    first: &[u8],
    address: &str,
) -> std::io::Result<()> {
    let mut server = TcpStream::connect(address).await?;
    server.write_all(first).await?;
    let mut pid = 0;
    let mut greeting = Vec::new();
    loop {
        let (kind, all) = message(&mut server).await?;
        client.write_all(&all).await?;
        match kind {
            b'S' => greeting.extend_from_slice(&all),
            b'K' => pid = i32::from_be_bytes(all[5..9].try_into().unwrap()),
            // The kinds of authentication that the client answers.
            b'R' if matches!(all[8], 3 | 5 | 10 | 11) => {
                let (_, answer) = message(&mut client).await?;
                server.write_all(&answer).await?;
            }
            b'Z' => break,
            _ => {}
        }
    }
    *pooler.greeting.lock().unwrap() = greeting;
    loop {
        let (kind, all) = message(&mut client).await?;
        if kind == b'X' {
            break;
        }
        server.write_all(&all).await?;
        if kind == b'Q' || kind == b'S' {
            relay(&mut server, &mut client).await?;
        }
    }
    pooler.give_back((pid, server));
    Ok(())
}

// A pooler with three server connections in front of the database of `url`, and its own URL.
async fn pooled(url: &str, prepared: bool) -> String {
    let mut own = url::Url::parse(url).unwrap();
    let server = format!("{}:{}", own.host_str().unwrap(), own.port().unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    own.set_port(Some(listener.local_addr().unwrap().port()))
        .unwrap();
    own.set_query(Some(if prepared {
        "sslmode=disable"
    } else {
        "sslmode=disable&statement-cache-capacity=0"
    }));
    let pooler = Arc::new(Pooler {
        seeding: AtomicBool::new(true),
        ..Pooler::default()
    });
    let accepted = pooler.clone();
    tokio::spawn(async move {
        loop {
            let (client, _) = listener.accept().await.unwrap();
            tokio::spawn(serve_client(accepted.clone(), client, server.clone()));
        }
    });
    let mut seeds = Vec::new();
    for _ in 0..3 {
        use sqlx::Connection;
        let mut seed = sqlx::PgConnection::connect(own.as_str()).await.unwrap();
        sqlx::query("SELECT 1").execute(&mut seed).await.unwrap();
        seeds.push(seed);
    }
    for seed in seeds {
        sqlx::Connection::close(seed).await.unwrap();
    }
    while pooler.idle.lock().unwrap().len() < 3 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    pooler.seeding.store(false, Ordering::SeqCst);
    own.into()
}

async fn serve(app: App) -> std::result::Result<Running, String> {
    let options = StartOptions {
        background: false,
        testing: false,
    };
    let start = app.assemble().start(options);
    let started = tokio::time::timeout(Duration::from_secs(20), start).await;
    started
        .expect("the start hung")
        .map_err(|error| error.to_string())
}

async fn number(db: &Db, sql: &str) -> i64 {
    let statement = Statement::from_string(DbBackend::Postgres, sql);
    let row = db.query_one_raw(statement).await.unwrap().unwrap();
    row.try_get_by_index(0).unwrap()
}

async fn locks_held(db: &Db) -> i64 {
    let held = "SELECT COUNT(*) FROM pg_locks WHERE locktype = 'advisory' AND database = \
                (SELECT oid FROM pg_database WHERE datname = current_database())";
    number(db, held).await
}

fn app<M: MigratorTrait + 'static>(url: &str) -> App {
    App::new()
        .without_discovery()
        .database(url)
        .migrations::<M>()
        .migrate_on_start()
}

fn synced_app(url: &str) -> App {
    App::new()
        .without_discovery()
        .database(url)
        .sync_schema("database_pooler::synced::*")
        .migrate_on_start()
}

// How one of the applications above is built for a database.
type Built = fn(&str) -> App;

#[tokio::test]
#[ignore = "needs a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
async fn behind_a_pooler_in_transaction_mode_no_schema_work_is_done() {
    // With and without statements prepared once, which such a pooler may lose.
    let cases: [(Built, bool); 4] = [
        (app::<Plain>, false),
        (app::<Plain>, true),
        (app::<Alone>, false),
        (synced_app, false),
    ];
    for (case, (app_of, prepared)) in cases.into_iter().enumerate() {
        run(Engine::Postgres, |url| async move {
            let db = Database::connect(url.as_str()).await.unwrap();
            for sql in [
                "CREATE TABLE account (credit BIGINT)",
                "INSERT INTO account VALUES (100)",
            ] {
                db.execute_unprepared(sql).await.unwrap();
            }
            let pooler = pooled(&url, prepared).await;
            let error = serve(app_of(&pooler)).await.err().unwrap_or_default();
            for part in [
                "a pooler in transaction mode",
                "migrate` against the server itself",
                "session mode",
            ] {
                assert!(error.contains(part), "{case}: {error}");
            }
            let made = "SELECT COUNT(*) FROM pg_tables WHERE schemaname = 'public'";
            assert_eq!(number(&db, made).await, 1, "{case}");
            assert_eq!(
                number(&db, "SELECT credit FROM account").await,
                100,
                "{case}"
            );
            assert_eq!(locks_held(&db).await, 0, "{case}");
            // Nothing is in the way of the start that goes to the server itself.
            let since = Instant::now();
            serve(app_of(&url)).await.unwrap();
            assert!(since.elapsed() < Duration::from_secs(5), "{case}");
        })
        .await;
    }
}

// With nothing to do, a start behind such a pooler goes on, and ends the backend that the
// lock stayed on.
#[tokio::test]
#[ignore = "needs a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
async fn behind_a_pooler_a_start_with_nothing_to_do_leaves_nothing_locked() {
    run(Engine::Postgres, |url| async move {
        let db = Database::connect(url.as_str()).await.unwrap();
        for sql in [
            "CREATE TABLE account (credit BIGINT)",
            "INSERT INTO account VALUES (100)",
        ] {
            db.execute_unprepared(sql).await.unwrap();
        }
        serve(app::<Plain>(&url)).await.unwrap();
        let pooler = pooled(&url, false).await;
        serve(app::<Plain>(&pooler)).await.unwrap();
        assert_eq!(number(&db, "SELECT credit FROM account").await, 110);
        assert_eq!(locks_held(&db).await, 0);
    })
    .await;
}
