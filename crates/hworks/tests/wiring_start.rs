#![forbid(unsafe_code)]
// Four instances of an application with every feature switched on, started together on one empty
// database. The application finds its parts itself, so this file declares no others that can be
// found. With the `remote` feature it also calls a second application, which has a database of
// its own, publishes to it and hears its events.
#![cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use futures_util::future::join_all;
use hworks::prelude::*;
use hworks::sea_orm::{ConnectionTrait, Database};
use hworks::{
    CookieAuth, EventStream, RefreshTokens, Running, SignedIn, TokenPair, TokenRequest, Tokens,
};
use serde_json::{Value, json};
use tower::ServiceExt;

// A pair of databases is made for each test, so the macro for one is not used.
#[allow(unused_macros, unused_imports)]
mod databases;

const SECRET: &str = "a-test-secret-that-is-long-enough-for-hs256";
const COOKIE_KEY: &str = "a-test-cookie-key-of-at-least-32-bytes";
const HOUR: Duration = Duration::from_secs(60 * 60);
// The application's own two tables and hworks' own.
const TABLES: &[&str] = &[
    "wiring_audit",
    "wiring_note",
    "hworks_jobs",
    "hworks_job_store",
    "hworks_refresh_tokens",
    "hworks_idempotency",
    #[cfg(feature = "remote")]
    "hworks_remote_events",
    #[cfg(feature = "remote")]
    "hworks_remote_subscribers",
];

mod entities {
    pub mod note {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "wiring_note")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub text: String,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }
}
use entities::note;

mod migrations {
    use sea_orm_migration::prelude::*;

    pub struct Migrator;

    #[async_trait::async_trait]
    impl MigratorTrait for Migrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(CreateAudit)]
        }
    }

    #[derive(DeriveMigrationName)]
    struct CreateAudit;

    #[async_trait::async_trait]
    impl MigrationTrait for CreateAudit {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            manager
                .create_table(
                    Table::create()
                        .table("wiring_audit")
                        .col(ColumnDef::new("id").integer().not_null().primary_key())
                        .to_owned(),
                )
                .await
        }
    }
}

// What the handlers of an application's instances did: a queued job, or an event from another
// application, may be any instance's to run.
#[derive(Clone, Default)]
struct Done(Arc<Mutex<Vec<String>>>);

impl Done {
    fn add(&self, what: String) {
        self.0.lock().unwrap().push(what);
    }

    fn lines(&self) -> Vec<String> {
        let mut lines = self.0.lock().unwrap().clone();
        lines.sort();
        lines
    }
}

#[command(name = "wiring.mail")]
struct Mail {
    text: String,
}

#[command_handler]
struct MailHandler {
    done: Done,
}

impl CommandHandler for MailHandler {
    type Command = Mail;

    async fn handle(&self, mail: Mail) -> Result<()> {
        self.done.add(format!("mailed {}", mail.text));
        Ok(())
    }
}

#[event(name = "wiring.written")]
struct Written {
    text: String,
}

#[event_handler]
struct OnWritten {
    done: Done,
}

impl EventHandler for OnWritten {
    type Event = Written;

    async fn handle(&self, written: &Written) -> Result<()> {
        self.done.add(format!("heard {}", written.text));
        Ok(())
    }
}

#[request]
struct LoginRequest {
    user: String,
}

#[endpoint]
struct Login {
    tokens: Tokens,
}

impl Endpoint for Login {
    type Request = LoginRequest;
    type Response = TokenPair;

    fn configure(c: &mut Config<Self>) {
        c.post("/login").allow_anonymous();
    }

    async fn handle(&self, req: LoginRequest) -> Result<TokenPair> {
        self.tokens.issue(&Principal::new(req.user)).await
    }
}

#[endpoint]
struct Refresh {
    tokens: Tokens,
}

impl Endpoint for Refresh {
    type Request = TokenRequest;
    type Response = TokenPair;

    fn configure(c: &mut Config<Self>) {
        c.post("/refresh").allow_anonymous();
    }

    async fn handle(&self, req: TokenRequest) -> Result<TokenPair> {
        let renewal = self.tokens.redeem(&req).await?;
        let user = Principal::new(renewal.user_id());
        renewal.issue(&user).await
    }
}

#[response]
struct Session {
    user: String,
}

#[endpoint]
struct SignIn {
    cookies: CookieAuth,
}

impl Endpoint for SignIn {
    type Request = LoginRequest;
    type Response = SignedIn<Session>;

    fn configure(c: &mut Config<Self>) {
        c.post("/sign-in").allow_anonymous();
    }

    async fn handle(&self, req: LoginRequest) -> Result<SignedIn<Session>> {
        let who = Principal::new(req.user.clone());
        Ok(self.cookies.sign_in(&who, Session { user: req.user }))
    }
}

#[request]
struct WriteRequest {
    #[validate(length(min = 1, max = 100))]
    text: String,
}

#[response]
struct Note {
    text: String,
}

#[endpoint]
struct Write {
    db: Db,
    jobs: Jobs,
    bus: Bus,
    done: Done,
}

impl Endpoint for Write {
    type Request = WriteRequest;
    type Response = Created<Note>;

    fn configure(c: &mut Config<Self>) {
        c.post("/notes").idempotent();
    }

    async fn handle(&self, req: WriteRequest) -> Result<Created<Note>> {
        let transaction = self.db.begin().await?;
        let note = note::ActiveModel {
            text: Set(req.text),
            ..Default::default()
        }
        .insert(&transaction)
        .await?;
        // The jobs are queued exactly when the note is written.
        let text = note.text.clone();
        self.jobs.enqueue_in(&transaction, Mail { text }).await?;
        #[cfg(feature = "remote")]
        across::queue_stamp(&self.jobs, &transaction, &note.text).await?;
        transaction.commit().await?;
        #[cfg(feature = "remote")]
        across::send_stamp(&self.bus, &self.done, &note.text).await?;
        #[cfg(not(feature = "remote"))]
        let _ = &self.done;
        let text = note.text.clone();
        self.bus.publish(Written { text }).await?;
        Ok(Created(Note { text: note.text }))
    }
}

#[endpoint]
struct ListNotes {
    db: Db,
}

impl Endpoint for ListNotes {
    type Request = ();
    type Response = Vec<Note>;

    fn configure(c: &mut Config<Self>) {
        c.get("/notes")
            .allow_anonymous()
            .cache(Duration::from_secs(60))
            .throttle(100, Duration::from_secs(60));
    }

    async fn handle(&self, _: ()) -> Result<Vec<Note>> {
        let notes = note::Entity::find()
            .order_by_asc(note::Column::Id)
            .all(&self.db)
            .await?;
        Ok(notes.into_iter().map(|n| Note { text: n.text }).collect())
    }
}

#[endpoint]
struct Watch;

impl Endpoint for Watch {
    type Request = ();
    type Response = EventStream<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/watch");
    }

    async fn handle(&self, _: ()) -> Result<EventStream<u32>> {
        Ok(EventStream::new(
            "tick",
            |out| async move { out.send(1).await },
        ))
    }
}

fn app(url: &str, done: &Done) -> App {
    App::new()
        .database(url)
        .migrations::<migrations::Migrator>()
        .sync_schema("wiring_start::entities::*")
        .migrate_on_start()
        .jwt(Jwt::hs256(SECRET))
        .cookie_auth(CookieAuth::new(COOKIE_KEY).valid_for(HOUR))
        .refresh_tokens(
            RefreshTokens::new()
                .access_valid_for(HOUR)
                .refresh_valid_for(HOUR),
        )
        .openapi("Wiring", "1.0.0")
        .service(done.clone())
}

// The second application and what passes between the two: the first one sends it a command,
// directly and queued, publishes to it and hears its events.
#[cfg(feature = "remote")]
mod across {
    use axum::Router;
    use hworks::sea_orm::{DatabaseConnection, DatabaseTransaction, Statement};
    use hworks::{Remote, RemoteServer};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    use super::*;

    const KEY: &str = "a-test-remote-key-of-at-least-32-bytes";

    // Handled by the second application.
    #[command(name = "wiring.stamp", result = String)]
    struct Stamp {
        how: String,
        text: String,
    }

    // Published by the second application.
    #[event(name = "wiring.stamped")]
    struct Stamped {
        text: String,
    }

    #[event_handler]
    struct OnStamped {
        done: Done,
    }

    impl EventHandler for OnStamped {
        type Event = Stamped;

        async fn handle(&self, stamped: &Stamped) -> Result<()> {
            self.done.add(format!("stamp heard {}", stamped.text));
            Ok(())
        }
    }

    // The second application's handlers are not marked to be found, so that the first one, which
    // finds its parts itself, does not take them for its own.
    #[derive(hworks::__private::Built)]
    #[hworks(kind = "CommandHandler")]
    struct StampHandler {
        done: Done,
        bus: Bus,
    }

    impl hworks::__private::DeclaredCommandHandler for StampHandler {
        fn define() -> hworks::__private::CommandDef {
            hworks::__private::command_def::<Self, _>()
        }
    }

    impl CommandHandler for StampHandler {
        type Command = Stamp;

        async fn handle(&self, stamp: Stamp) -> Result<String> {
            let stamped = format!("{} {}", stamp.how, stamp.text);
            self.done.add(format!("stamped {stamped}"));
            let text = stamped.clone();
            self.bus.publish(Stamped { text }).await?;
            Ok(stamped)
        }
    }

    #[derive(hworks::__private::Built)]
    #[hworks(kind = "EventHandler")]
    struct OnWrittenThere {
        done: Done,
    }

    impl EventHandler for OnWrittenThere {
        type Event = Written;

        async fn handle(&self, written: &Written) -> Result<()> {
            self.done.add(format!("written {}", written.text));
            Ok(())
        }
    }

    // In the transaction that writes the note, so that it is sent exactly when the note is there.
    pub async fn queue_stamp(
        jobs: &Jobs,
        transaction: &DatabaseTransaction,
        text: &str,
    ) -> Result<()> {
        let (how, text) = ("queued".to_owned(), text.to_owned());
        jobs.enqueue_in(transaction, Stamp { how, text }).await?;
        Ok(())
    }

    pub async fn send_stamp(bus: &Bus, done: &Done, text: &str) -> Result<()> {
        let (how, text) = ("direct".to_owned(), text.to_owned());
        let stamped = bus.send(Stamp { how, text }).await?;
        done.add(format!("answered {stamped}"));
        Ok(())
    }

    pub struct Across {
        second: Running,
        database: DatabaseConnection,
        // Where the first application is to be served.
        listener: Option<TcpListener>,
        // Of the second one.
        url: String,
        serving: Vec<JoinHandle<()>>,
    }

    impl Across {
        // Starts the second application on its database and serves it.
        pub async fn start(database: &str, done: &Done) -> Self {
            // Each application needs the other's address before it starts.
            let (listener, first) = listen().await;
            let (second_listener, url) = listen().await;
            let server = RemoteServer::new(KEY).command::<Stamp>().event::<Stamped>();
            let app = App::new()
                .without_discovery()
                .database(database)
                .migrate_on_start()
                .remote_server(server)
                .remote(Remote::new(first, KEY).subscribe::<Written>("second"))
                .command_handler::<StampHandler>()
                .event_handler::<OnWrittenThere>()
                .service(done.clone());
            let second = app.assemble().start(Default::default()).await;
            let second = second.unwrap_or_else(|error| panic!("{error}"));
            let serving = vec![serve(second_listener, second.router())];
            Self {
                second,
                database: Database::connect(database).await.unwrap(),
                listener: Some(listener),
                url,
                serving,
            }
        }

        // The first application's side.
        pub fn wire(&self, app: App) -> App {
            let remote = Remote::new(self.url.as_str(), KEY)
                .command::<Stamp>()
                .subscribe::<Stamped>("wiring");
            app.remote_server(RemoteServer::new(KEY).event::<Written>())
                .remote(remote)
        }

        // Serves the first application, and waits until each has asked the other for its events:
        // from then on they are queued for it.
        pub async fn serve_first(&mut self, router: Router, first: &DatabaseConnection) {
            let listener = self.listener.take().unwrap();
            self.serving.push(serve(listener, router));
            subscribed(first).await;
            subscribed(&self.database).await;
        }

        pub async fn stop(self) {
            self.second.shutdown().await;
            for serving in self.serving {
                serving.abort();
            }
            self.database.close().await.unwrap();
        }
    }

    // A port of the system's choosing, and the address of what will be served on it.
    async fn listen() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        (listener, url)
    }

    fn serve(listener: TcpListener, router: Router) -> JoinHandle<()> {
        let service = router.into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, service).await.unwrap() })
    }

    async fn subscribed(db: &DatabaseConnection) {
        let count = "SELECT COUNT(*) AS n FROM hworks_remote_subscribers";
        let asked = async {
            loop {
                let statement = Statement::from_string(db.get_database_backend(), count);
                let row = db.query_one_raw(statement).await.unwrap().unwrap();
                if row.try_get::<i64>("", "n").unwrap() > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let waited = tokio::time::timeout(Duration::from_secs(60), asked).await;
        assert!(waited.is_ok(), "nobody subscribed");
    }
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

async fn send(
    app: &Running,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> Answer {
    let mut request = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = match body {
        Some(body) => {
            request = request.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let mut request = request.body(body).unwrap();
    // As a server would: the rate limit refuses a client it cannot tell apart.
    let client = ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000)));
    request.extensions_mut().insert(client);
    let response = app.router().oneshot(request).await.unwrap();
    let (head, body) = response.into_parts();
    let body = to_bytes(body, usize::MAX).await.unwrap();
    Answer {
        status: head.status,
        headers: head.headers,
        body: String::from_utf8(body.to_vec()).unwrap(),
    }
}

// A line for each of `starts` and each of `texts`, in the order `Done::lines` gives them.
fn expected(starts: &[&str], texts: &[String]) -> Vec<String> {
    let lines = starts
        .iter()
        .flat_map(|start| texts.iter().map(move |text| format!("{start} {text}")));
    let mut lines: Vec<_> = lines.collect();
    lines.sort();
    lines
}

async fn four_instances_with_every_feature_start_on_an_empty_database(
    url: String,
    second_url: String,
) {
    let (done, there) = (Done::default(), Done::default());
    #[cfg(feature = "remote")]
    let mut across = across::Across::start(&second_url, &there).await;
    #[cfg(not(feature = "remote"))]
    drop(second_url);
    let starts = (0..4).map(|_| {
        let app = app(&url, &done);
        #[cfg(feature = "remote")]
        let app = across.wire(app);
        tokio::spawn(async move { app.assemble().start(Default::default()).await })
    });
    let mut instances = Vec::new();
    for started in join_all(starts.collect::<Vec<_>>()).await {
        let started = started.unwrap().map_err(|error| error.to_string());
        instances.push(started.unwrap_or_else(|why| panic!("{why}")));
    }

    let db = Database::connect(url.as_str()).await.unwrap();
    #[cfg(feature = "remote")]
    across.serve_first(instances[0].router(), &db).await;
    for table in TABLES {
        let count = format!("SELECT COUNT(*) FROM {table}");
        db.execute_unprepared(&count).await.unwrap();
    }

    // Signed in on one, the token is good on the others, and renewed on yet another.
    let user = Some(json!({ "user": "ann" }));
    let pair = send(&instances[0], Method::POST, "/login", &[], user.clone()).await;
    assert_eq!(pair.status, StatusCode::OK, "{}", pair.body);
    let pair = pair.json();
    let bearer = format!("Bearer {}", pair["access_token"].as_str().unwrap());
    let renew = json!({ "user_id": "ann", "refresh_token": pair["refresh_token"] });
    let renewing = Some(renew.clone());
    let renewed = send(&instances[1], Method::POST, "/refresh", &[], renewing).await;
    assert_eq!(renewed.status, StatusCode::OK, "{}", renewed.body);
    let spent = send(&instances[2], Method::POST, "/refresh", &[], Some(renew)).await;
    assert_eq!(spent.status, StatusCode::BAD_REQUEST, "{}", spent.body);

    let signed_in = send(&instances[3], Method::POST, "/sign-in", &[], user).await;
    assert_eq!(signed_in.status, StatusCode::OK, "{}", signed_in.body);
    let cookie = signed_in.headers["set-cookie"].to_str().unwrap();
    let cookie = [("cookie", cookie.split(';').next().unwrap())];
    let watched = send(&instances[0], Method::GET, "/watch", &cookie, None).await;
    assert_eq!(watched.status, StatusCode::OK, "{}", watched.body);
    assert!(watched.body.contains("event: tick"), "{}", watched.body);

    // One note written through each instance, and the first one sent again to the last, which
    // replays it: `handle` runs once for each key.
    let mut texts = Vec::new();
    for (n, instance) in instances.iter().enumerate() {
        let key = format!("note-{n}");
        let headers = [
            ("authorization", bearer.as_str()),
            ("idempotency-key", &key),
        ];
        let text = format!("hello {n}");
        let note = Some(json!({ "text": text }));
        let written = send(instance, Method::POST, "/notes", &headers, note).await;
        assert_eq!(written.status, StatusCode::CREATED, "{}", written.body);
        texts.push(text);
    }
    let headers = [
        ("authorization", bearer.as_str()),
        ("idempotency-key", "note-0"),
    ];
    let note = Some(json!({ "text": "hello 0" }));
    let again = send(&instances[3], Method::POST, "/notes", &headers, note).await;
    assert_eq!(again.status, StatusCode::CREATED, "{}", again.body);
    assert_eq!(again.headers["idempotent-replayed"], "true");

    let listed: Vec<_> = texts.iter().map(|text| json!({ "text": text })).collect();
    for instance in &instances {
        let notes = send(instance, Method::GET, "/notes", &[], None).await;
        assert_eq!(notes.json(), json!(listed));
        assert_eq!(notes.headers["cache-control"], "public, max-age=60");
        let document = send(instance, Method::GET, "/openapi.json", &[], None).await;
        assert!(document.json()["paths"]["/notes"]["post"].is_object());
    }

    // Each job is run by whichever worker takes it, each event where it was published, and what
    // the other application sends by whichever instance asks first. Every one once.
    let mut here = vec!["heard", "mailed"];
    let mut across_there = Vec::new();
    if cfg!(feature = "remote") {
        here.extend([
            "answered direct",
            "stamp heard direct",
            "stamp heard queued",
        ]);
        across_there.extend(["stamped direct", "stamped queued", "written"]);
    }
    let worked = async {
        while done.lines().len() < here.len() * texts.len()
            || there.lines().len() < across_there.len() * texts.len()
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let waited = tokio::time::timeout(Duration::from_secs(60), worked).await;
    assert!(waited.is_ok(), "{:?} {:?}", done.lines(), there.lines());
    assert_eq!(done.lines(), expected(&here, &texts));
    assert_eq!(there.lines(), expected(&across_there, &texts));

    for instance in instances {
        instance.shutdown().await;
    }
    #[cfg(feature = "remote")]
    across.stop().await;
    db.close().await.unwrap();
}

// As `on_every_database!`, with a second database on the same server for the other application.
macro_rules! on_every_pair_of_databases {
    ($test:ident) => {
        mod $test {
            use super::databases::{Engine, run};

            async fn pair(engine: Engine) {
                run(engine, move |first| {
                    run(engine, move |second| super::$test(first, second))
                })
                .await;
            }

            #[cfg(feature = "sqlite")]
            #[tokio::test]
            async fn sqlite() {
                pair(Engine::Sqlite).await;
            }

            #[cfg(feature = "postgres")]
            #[tokio::test]
            #[ignore = "needs a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
            async fn postgres() {
                pair(Engine::Postgres).await;
            }

            #[cfg(feature = "mysql")]
            #[tokio::test]
            #[ignore = "needs a MySQL server: set HWORKS_TEST_MYSQL_URL"]
            async fn mysql() {
                pair(Engine::Mysql).await;
            }

            #[cfg(feature = "mysql")]
            #[tokio::test]
            #[ignore = "needs a MariaDB server: set HWORKS_TEST_MARIADB_URL"]
            async fn mariadb() {
                pair(Engine::MariaDb).await;
            }
        }
    };
}
on_every_pair_of_databases!(four_instances_with_every_feature_start_on_an_empty_database);
