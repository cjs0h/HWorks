use std::any::TypeId;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, Method, StatusCode};

use crate::discovery::Discovered;
use crate::prelude::*;
use crate::services::inject::{Dependency, Inject, Kind};
use crate::services::walk::Walk;
use crate::{
    Around, BeforeAuth, BeforeRequest, Call, EndpointMeta, Finisher, Next, Phase, Reply,
    RequestHead, Tasks,
};

#[derive(Clone, Default)]
struct Journal(Arc<Mutex<Vec<String>>>);

impl Journal {
    fn write(&self, line: impl Into<String>) {
        self.0.lock().unwrap().push(line.into());
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

struct Mark(&'static str, Journal);

impl BeforeAuth for Mark {
    async fn check(&self, request: BeforeRequest<'_>) -> Result<()> {
        self.1.write(format!("before {}", self.0));
        // The built-in one also plays a rate limit.
        if self.0 == "store" && request.head.headers.contains_key("x-flood") {
            return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "slow down"));
        }
        Ok(())
    }
}

impl Around for Mark {
    async fn around(&self, _: Call, next: Next) -> Reply {
        self.1.write(format!("around {}", self.0));
        next.run().await
    }
}

impl Finisher for Mark {
    fn finish(&self, _: &EndpointMeta, _: &RequestHead, _: &mut HeaderMap) {
        self.1.write(format!("finish {}", self.0));
    }
}

fn hooks(app: App, name: &'static str, journal: &Journal) -> App {
    app.before_auth(Mark(name, journal.clone()))
        .around(Mark(name, journal.clone()))
        .on_finish(Mark(name, journal.clone()))
}

struct StoreSettings(Journal);
struct TokenSettings(Journal);
struct HandlerSettings;

#[derive(Clone)]
struct Store;

#[derive(Clone)]
struct TokenBook;

impl App {
    fn proof_store(mut self, journal: &Journal) -> Self {
        self.extensions_mut().insert(StoreSettings(journal.clone()));
        self
    }

    fn proof_tokens(mut self, journal: &Journal) -> Self {
        self.extensions_mut().insert(TokenSettings(journal.clone()));
        self
    }

    fn proof_handlers(mut self) -> Self {
        self.extensions_mut().insert(HandlerSettings);
        self
    }
}

pub(super) fn install(app: App) -> App {
    let app = store(app);
    let app = tokens(app);
    handlers(app)
}

fn store(app: App) -> App {
    let Some(journal) = app.extensions().get().map(|s: &StoreSettings| s.0.clone()) else {
        return app;
    };
    let closing = journal.clone();
    hooks(app, "store", &journal)
        .provide(Phase::BeforeServices, |_| async move {
            journal.write("open store");
            Ok(Store)
        })
        .on_stop(|_| async move {
            closing.write("close store");
            Ok(())
        })
}

// Needs the store, as refresh tokens need the database.
fn tokens(app: App) -> App {
    let Some(journal) = app.extensions().get().map(|s: &TokenSettings| s.0.clone()) else {
        return app;
    };
    let closing = journal.clone();
    hooks(app, "tokens", &journal)
        .provide(Phase::BeforeServices, |startup| async move {
            startup.get::<Store>()?;
            journal.write("open tokens");
            Ok(TokenBook)
        })
        .on_stop(|_| async move {
            closing.write("close tokens");
            Ok(())
        })
}

struct HandlerEntry {
    module: &'static str,
    name: &'static str,
    dependencies: fn() -> Vec<Dependency>,
}

impl Discovered for HandlerEntry {
    fn module(&self) -> &'static str {
        self.module
    }
}

inventory::collect!(HandlerEntry);

#[derive(Clone)]
struct Clock;

#[derive(Clone)]
struct Mail;

#[service]
#[allow(dead_code)]
struct Charge {
    clock: Clock,
    store: Store,
    tasks: Tasks,
}

#[service]
#[allow(dead_code)]
struct Notify {
    mail: Mail,
}

inventory::submit! {
    HandlerEntry {
        module: "billing::handlers",
        name: "Charge",
        dependencies: <Charge as Inject>::dependencies,
    }
}

inventory::submit! {
    HandlerEntry {
        module: "mail::handlers",
        name: "Notify",
        dependencies: <Notify as Inject>::dependencies,
    }
}

fn handlers(app: App) -> App {
    if app.extensions().get::<HandlerSettings>().is_none() {
        return app;
    }
    app.check(|model, problems| {
        let provided = |id| model.provides(id);
        let mut walk = Walk {
            provided: &provided,
            anonymous: None,
            problems,
        };
        for entry in model.linked::<HandlerEntry>() {
            walk.check(entry.name, Kind::Service, (entry.dependencies)());
        }
    })
}

#[endpoint]
struct Probe;

impl Endpoint for Probe {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/probe").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[tokio::test]
async fn built_in_start_steps_run_in_installer_order_whatever_the_calls() {
    for reversed in [false, true] {
        let journal = Journal::default();
        let (step, factory) = (journal.clone(), journal.clone());
        // Registered before the features are turned on, and still run after them.
        let app = App::new()
            .without_discovery()
            .on_start(Phase::BeforeServices, move |startup| async move {
                startup.get::<TokenBook>()?;
                step.write("own step");
                Ok(())
            })
            .service_with(move |startup| async move {
                startup.get::<TokenBook>()?;
                factory.write("own service");
                Ok(Clock)
            });
        let app = if reversed {
            app.proof_tokens(&journal).proof_store(&journal)
        } else {
            app.proof_store(&journal).proof_tokens(&journal)
        };
        app.assemble().start(Default::default()).await.unwrap();
        assert_eq!(
            journal.take(),
            ["open store", "open tokens", "own step", "own service"]
        );
    }
}

#[tokio::test]
async fn built_in_stop_steps_run_after_the_applications_last_installed_first() {
    let journal = Journal::default();
    let step = journal.clone();
    let app = App::new()
        .without_discovery()
        .proof_store(&journal)
        .proof_tokens(&journal)
        .on_stop(move |startup| async move {
            startup.get::<TokenBook>()?;
            step.write("own step");
            Ok(())
        });
    let running = app.assemble().start(Default::default()).await.unwrap();
    journal.take();
    running.shutdown().await;
    assert_eq!(journal.take(), ["own step", "close tokens", "close store"]);
}

#[tokio::test]
async fn built_in_hooks_run_ahead_of_the_applications_own_in_installer_order() {
    let journal = Journal::default();
    let app = hooks(App::new(), "own", &journal)
        .without_discovery()
        .endpoint::<Probe>()
        .proof_tokens(&journal)
        .proof_store(&journal);
    let app = TestApp::new(app).await;
    journal.take();

    let res = app.request(Method::GET, "/probe").send().await;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        journal.take(),
        [
            "before store",
            "before tokens",
            "before own",
            "around store",
            "around tokens",
            "around own",
            "finish store",
            "finish tokens",
            "finish own",
        ]
    );

    let flood = app.request(Method::GET, "/probe").header("x-flood", "yes");
    assert_eq!(flood.send().await.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(journal.take(), ["before store"]);
}

#[test]
fn a_feature_checks_what_is_linked_against_what_is_provided() {
    let app = |one: &str| App::new().proof_handlers().discover_in([one]);

    let billing = app("billing")
        .proof_store(&Journal::default())
        .service_with(|_| async { Ok(Clock) })
        .assemble();
    assert!(billing.problems().is_empty(), "{:?}", billing.problems());
    let model = billing.model();
    assert!(model.provides(TypeId::of::<Clock>()), "a factory");
    assert!(model.provides(TypeId::of::<Store>()), "declared by provide");
    assert!(model.provides(TypeId::of::<Tasks>()), "built in");
    assert!(!model.provides(TypeId::of::<Mail>()));
    let linked: Vec<_> = model.linked::<HandlerEntry>();
    assert_eq!(
        linked.iter().map(|e| e.name).collect::<Vec<_>>(),
        ["Charge"]
    );

    assert!(app("mail").service(Mail).assemble().problems().is_empty());
    assert_eq!(
        app("mail").assemble().problems(),
        [
            "`Notify`: nothing provides `Mail` for the field `mail`: register it with \
             App::service or App::service_with, or mark the type #[service] or #[mapper]"
        ]
    );

    let by_hand = app("mail").without_discovery().assemble();
    assert!(by_hand.problems().is_empty(), "{:?}", by_hand.problems());
    assert!(by_hand.model().linked::<HandlerEntry>().is_empty());
}
