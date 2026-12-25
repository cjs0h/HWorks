// A feature written the way the next modules will be: its own file, inherent methods on
// `App`, `Config` and `TestApp`, and no change to a core struct.

use std::sync::{Arc, Mutex};

use axum::http::Method;
use axum::routing::get;

use crate::discovery::{Discovered, EndpointEntry, linked};
use crate::prelude::*;
use crate::{Around, Call, EndpointMeta, Next, Phase, Reply, Setting};

struct LedgerUrl(Setting);

#[derive(Default)]
struct Audited;

#[derive(Clone)]
struct Ledger {
    url: String,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Ledger {
    fn write(&self, line: impl Into<String>) {
        self.lines.lock().unwrap().push(line.into());
    }

    fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
}

struct Audit;

impl Around for Audit {
    fn applies(&self, endpoint: &EndpointMeta) -> bool {
        endpoint.extensions.get::<Audited>().is_some()
    }

    async fn around(&self, call: Call, next: Next) -> Reply {
        let ledger = call.services.get::<Ledger>().expect("the ledger is open");
        let reply = next.run().await;
        ledger.write(format!(
            "{} {}",
            call.endpoint.name,
            reply.status().as_u16()
        ));
        reply
    }
}

impl App {
    fn ledger(mut self, url: impl Into<Setting>) -> Self {
        let url = url.into();
        self = self.require_setting("App::ledger", url.clone());
        // Called again, only the setting changes.
        if self.extensions_mut().insert(LedgerUrl(url)).is_some() {
            return self;
        }
        self.provide(Phase::BeforeServices, |startup| async move {
            let LedgerUrl(url) = startup
                .model()
                .extensions()
                .get()
                .ok_or("the ledger has no address")?;
            let ledger = Ledger {
                url: startup.resolve(url)?,
                lines: Arc::default(),
            };
            ledger.write("opened");
            Ok(ledger)
        })
        .check(|model, problems| {
            for endpoint in model.endpoints() {
                if endpoint.extensions.get::<Audited>().is_some() && endpoint.access.is_anonymous()
                {
                    problems.push(format!(
                        "`{}` is audited and anonymous: remove allow_anonymous()",
                        endpoint.name
                    ));
                }
            }
        })
        .around(Audit)
        .route(Method::GET, "/ledger", |startup| {
            let ledger = startup.get::<Ledger>().expect("opened before the routes");
            get(move || async move { ledger.lines().join("\n") })
        })
        .background(|startup| async move {
            if let Ok(ledger) = startup.get::<Ledger>() {
                ledger.write("flushing");
                startup.tasks().stopping().await;
                ledger.write("closed");
            }
        })
    }
}

impl<E: Endpoint> Config<E> {
    fn audited(&mut self) -> &mut Self {
        self.extensions_mut().insert(Audited);
        self
    }
}

impl TestApp {
    fn ledger_lines(&self) -> Vec<String> {
        self.running
            .runtime
            .services
            .get::<Ledger>()
            .map(|ledger| ledger.lines())
            .unwrap_or_default()
    }
}

#[endpoint]
struct Record {
    ledger: Ledger,
}

impl Endpoint for Record {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/record").audited();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(self.ledger.url.clone())
    }
}

#[endpoint]
struct OpenRecord;

impl Endpoint for OpenRecord {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/open-record").allow_anonymous().audited();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

fn app() -> App {
    App::new()
        .without_discovery()
        .endpoint::<Record>()
        .jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"))
}

#[tokio::test]
async fn a_feature_adds_settings_services_hooks_routes_and_work() {
    let replaced = Env("HWORKS_EXTENSION_TEST_REPLACED");
    let app = TestApp::new(app().ledger(replaced).ledger("second")).await;
    let res = app.as_user(Principal::new("u")).call::<Record>(()).await;
    assert_eq!(res.body(), "second", "the later setting wins");
    let res = app.request(Method::GET, "/ledger").send().await;
    assert_eq!(res.text(), "opened\nRecord 200");
    assert_eq!(app.ledger_lines(), ["opened", "Record 200"]);
    assert_eq!(app.model().routes().len(), 1);
}

#[tokio::test]
async fn background_work_shares_the_shutdown_signal() {
    let running = app()
        .ledger("x")
        .assemble()
        .start(Default::default())
        .await
        .unwrap();
    let ledger = running.services().get::<Ledger>().unwrap();
    tokio::task::yield_now().await;
    running.shutdown().await;
    assert!(
        ledger
            .lines()
            .starts_with(&["opened".into(), "flushing".into()])
    );
    assert!(ledger.lines().contains(&"closed".into()));
}

#[tokio::test]
async fn a_feature_reports_its_own_problems() {
    let problems = app()
        .endpoint::<OpenRecord>()
        .ledger("x")
        .assemble()
        .problems()
        .to_vec();
    assert_eq!(
        problems,
        ["`OpenRecord` is audited and anonymous: remove allow_anonymous()"]
    );
    let error = app()
        .ledger(Env("HWORKS_EXTENSION_TEST_UNSET"))
        .into_router()
        .await
        .unwrap_err();
    assert!(error.problems()[0].starts_with("App::ledger: "), "{error}");
}

struct CommandEntry {
    module: &'static str,
    command: &'static str,
}

impl Discovered for CommandEntry {
    fn module(&self) -> &'static str {
        self.module
    }
}

inventory::collect!(CommandEntry);

inventory::submit! {
    CommandEntry { module: "billing::commands", command: "Charge" }
}

inventory::submit! {
    CommandEntry { module: "mail::commands", command: "Send" }
}

#[test]
fn another_kind_of_registration_is_discovered_without_touching_endpoints() {
    let mut all: Vec<&str> = linked::<CommandEntry>(None)
        .iter()
        .map(|entry| entry.command)
        .collect();
    all.sort_unstable();
    assert_eq!(all, ["Charge", "Send"]);

    let mail = linked::<CommandEntry>(Some(&["mail".to_owned()]));
    assert_eq!(mail.len(), 1);
    assert_eq!(mail[0].command, "Send");

    let endpoints = linked::<EndpointEntry>(Some(&["hworks".to_owned()]));
    assert!(!endpoints.is_empty());
}
