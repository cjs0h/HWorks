#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use hworks::http::Method;
use hworks::prelude::*;
use hworks::{BoxError, Phase, StartOptions, Tasks};

#[derive(Clone)]
pub struct Limits {
    pub max_orders: u32,
}

#[derive(Clone)]
pub struct Mailer {
    pub from: String,
}

pub trait Greeter: Send + Sync {
    fn greet(&self) -> String;
}

pub struct English;

impl Greeter for English {
    fn greet(&self) -> String {
        "hello".into()
    }
}

#[service]
#[derive(Clone)]
pub struct Accounts {
    limits: Limits,
    mailer: Mailer,
}

#[service]
pub struct Reports {
    accounts: Accounts,
    greeter: Arc<dyn Greeter>,
}

#[service]
pub struct Clockless;

#[endpoint]
pub struct Show {
    reports: Reports,
    limits: Limits,
    boxed: Box<Accounts>,
    shared: Arc<Reports>,
    unit: Clockless,
}

impl Endpoint for Show {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/show").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        let Clockless = self.unit;
        Ok(format!(
            "{} {} {} {} {} {}",
            self.reports.greeter.greet(),
            self.reports.accounts.limits.max_orders,
            self.reports.accounts.mailer.from,
            self.limits.max_orders,
            self.boxed.mailer.from,
            self.shared.accounts.mailer.from,
        ))
    }
}

fn greeter() -> Arc<dyn Greeter> {
    Arc::new(English)
}

fn shown() -> App {
    App::new()
        .without_discovery()
        .endpoint::<Show>()
        .service(greeter())
        .service(Limits { max_orders: 50 })
}

async fn show(app: App) -> String {
    let app = TestApp::new(app).await;
    app.call::<Show>(()).await.body()
}

#[tokio::test]
async fn values_factories_and_built_types() {
    static BUILT: AtomicUsize = AtomicUsize::new(0);
    let app = shown().service_with(|s| async move {
        BUILT.fetch_add(1, Ordering::SeqCst);
        let limits = s.get::<Limits>()?;
        Ok(Mailer {
            from: format!("m{}", limits.max_orders),
        })
    });
    let app = TestApp::new(app).await;
    for _ in 0..3 {
        assert_eq!(app.call::<Show>(()).await.body(), "hello 50 m50 50 m50 m50");
    }
    assert_eq!(BUILT.load(Ordering::SeqCst), 1);
    assert_eq!(app.services().get::<Mailer>().unwrap().from, "m50");
}

#[tokio::test]
async fn factories_run_in_order_and_may_await_and_use_question_marks() {
    #[derive(Clone)]
    struct Address(String);

    let app = shown()
        .service_with(|s| async move {
            let port: u16 = "25".parse()?;
            tokio::task::yield_now().await;
            let host = s.env("HWORKS_SERVICES_TEST_HOST").unwrap_or("local".into());
            Ok(Address(format!("{host}:{port}")))
        })
        .service_with(|s| async move {
            Ok(Mailer {
                from: s.get::<Address>()?.0,
            })
        });
    assert_eq!(show(app).await, "hello 50 local:25 50 local:25 local:25");
}

#[tokio::test]
async fn registering_a_type_again_replaces_it() {
    let mailer = |from: &str| Mailer { from: from.into() };
    let never = |_| async move { Err::<Mailer, BoxError>("the factory ran".into()) };

    let app = shown().service(mailer("a")).service(mailer("b"));
    assert_eq!(show(app).await, "hello 50 b 50 b b");

    let app = shown().service_with(never).service(mailer("value"));
    assert_eq!(show(app).await, "hello 50 value 50 value value");

    let app = shown().service(mailer("value")).service_with(|_| async {
        Ok(Mailer {
            from: "made".into(),
        })
    });
    assert_eq!(show(app).await, "hello 50 made 50 made made");

    let app = shown()
        .service(mailer("a"))
        .service(Limits { max_orders: 1 })
        .service(Accounts {
            limits: Limits { max_orders: 9 },
            mailer: mailer("fake"),
        });
    assert_eq!(show(app).await, "hello 9 fake 1 fake fake");
}

#[tokio::test]
async fn a_failing_factory_stops_the_start() {
    let app = shown().service_with(|_| async { Err::<Mailer, BoxError>("no route".into()) });
    let error = app.into_router().await.unwrap_err();
    assert_eq!(
        error.problems(),
        ["the factory for `Mailer` failed: no route"]
    );

    let app = shown().service_with(|s| async move {
        Ok(Mailer {
            from: s.env("HWORKS_SERVICES_TEST_UNSET")?,
        })
    });
    let error = app.into_router().await.unwrap_err().to_string();
    assert!(error.contains("`Mailer`"), "{error}");
    assert!(
        error.contains("`HWORKS_SERVICES_TEST_UNSET` is not set"),
        "{error}"
    );
}

#[test]
fn a_missing_service_names_the_type_and_the_field() {
    let assembled = App::new()
        .without_discovery()
        .endpoint::<Show>()
        .service(greeter())
        .assemble();
    assert_eq!(
        assembled.problems(),
        [
            "`Accounts`: nothing provides `Limits` for the field `limits`: register it with \
             App::service or App::service_with, or mark the type #[service] or #[mapper]",
            "`Accounts`: nothing provides `Mailer` for the field `mailer`: register it with \
             App::service or App::service_with, or mark the type #[service] or #[mapper]",
            "`Show`: nothing provides `Limits` for the field `limits`: register it with \
             App::service or App::service_with, or mark the type #[service] or #[mapper]",
        ]
    );

    let assembled = App::new()
        .without_discovery()
        .endpoint::<Show>()
        .service(Limits { max_orders: 1 })
        .service(Mailer { from: "x".into() })
        .assemble();
    let problems = assembled.problems().join("\n");
    assert!(
        problems.contains("`Reports`: nothing provides `Arc<dyn Greeter>` for the field `greeter`"),
        "{problems}"
    );
}

#[service]
pub struct Chicken {
    egg: Box<Egg>,
}

#[service]
pub struct Egg {
    chicken: Box<Chicken>,
}

#[service]
pub struct Snake {
    tail: Arc<Snake>,
}

#[endpoint]
pub struct Farm {
    chicken: Chicken,
    again: Egg,
    snake: Snake,
}

impl Endpoint for Farm {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/farm").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        let _ = (&self.chicken.egg, &self.again.chicken, &self.snake.tail);
        Ok(NoContent)
    }
}

#[test]
fn a_type_that_needs_itself_is_reported() {
    let assembled = App::new().without_discovery().endpoint::<Farm>().assemble();
    let problems = assembled.problems();
    assert!(
        problems.contains(
            &"`Chicken` needs itself (Chicken -> Egg -> Chicken): break the cycle, or register \
              one of these types with App::service"
                .to_owned()
        ),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|p| p.starts_with("`Snake` needs itself (Snake -> Snake)")),
        "{problems:?}"
    );
}

#[tokio::test]
async fn start_steps_run_around_the_factories() {
    #[derive(Clone)]
    struct Opened(&'static str);

    let order = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = |name: &'static str| {
        let order = order.clone();
        move || order.lock().unwrap().push(name)
    };
    let (before, factory, after, default) =
        (log("before"), log("factory"), log("after"), log("built-in"));
    let app = shown()
        .on_start(Phase::AfterServices, move |s| async move {
            s.get::<Mailer>()?;
            after();
            Ok(())
        })
        .service_with(move |s| async move {
            factory();
            Ok(Mailer {
                from: s.get::<Opened>()?.0.into(),
            })
        })
        .provide(Phase::BeforeServices, move |_| async move {
            default();
            Ok(Opened("built-in"))
        })
        .on_start(Phase::BeforeServices, move |s| async move {
            assert!(s.is_testing());
            assert!(s.get::<Mailer>().is_err());
            before();
            Ok(())
        });
    assert_eq!(show(app).await, "hello 50 built-in 50 built-in built-in");
    assert_eq!(
        *order.lock().unwrap(),
        ["built-in", "before", "factory", "after"]
    );
}

#[tokio::test]
async fn an_application_service_takes_the_place_of_a_built_in_one() {
    let app = shown()
        .provide(Phase::BeforeServices, |_| async {
            Err::<Mailer, BoxError>("the built-in one was built".into())
        })
        .service(Mailer {
            from: "mine".into(),
        });
    assert_eq!(show(app).await, "hello 50 mine 50 mine mine");
}

#[tokio::test]
async fn a_started_application_exposes_its_services() {
    let app = shown().service(Mailer { from: "x".into() });
    let running = app.assemble().start(StartOptions::default()).await.unwrap();
    assert_eq!(running.services().get::<Limits>().unwrap().max_orders, 50);
    assert!(running.services().get::<Tasks>().is_some());
    let request = hworks::http::Request::builder()
        .method(Method::GET)
        .uri("/show")
        .body(hworks::axum::body::Body::empty())
        .unwrap();
    let response = tower::ServiceExt::oneshot(running.router(), request)
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    running.shutdown().await;
}

#[derive(Clone)]
pub struct Store(pub &'static str);

#[derive(Clone)]
pub struct Prefix(pub &'static str);

#[tokio::test]
async fn a_default_gives_way_to_the_applications_factory() {
    let built = Arc::new(AtomicUsize::new(0));
    let default = built.clone();
    let seen = Arc::new(std::sync::Mutex::new(""));
    let step = seen.clone();
    let running = App::new()
        .without_discovery()
        .provide(Phase::BeforeServices, move |_| async move {
            default.fetch_add(1, Ordering::SeqCst);
            Ok(Store("default"))
        })
        // A step that works with the store, as preparing a database does.
        .on_start(Phase::BeforeServices, move |startup| async move {
            *step.lock().unwrap() = startup.get::<Store>()?.0;
            Ok(())
        })
        .service_with(|_| async { Ok(Prefix("own")) })
        .service_with(|startup| async move { Ok(Store(startup.get::<Prefix>()?.0)) })
        .assemble()
        .start(StartOptions::default())
        .await
        .unwrap();
    assert_eq!(built.load(Ordering::SeqCst), 0);
    assert_eq!(running.services().get::<Store>().unwrap().0, "own");
    assert_eq!(*seen.lock().unwrap(), "own");
}

// From here on: built types asked for by type, outside any request.

#[mapper]
pub struct Labels {
    accounts: Accounts,
}

#[derive(Clone)]
struct Summary(String);

#[tokio::test]
async fn a_factory_and_a_start_step_get_built_types() {
    let app = shown()
        .service(Mailer { from: "m".into() })
        .service_with(|s| async move {
            // Not `Clone`, and made of another built type and a trait object.
            let reports = s.get::<Reports>()?;
            let orders = reports.accounts.limits.max_orders;
            Ok(Summary(format!("{} {orders}", reports.greeter.greet())))
        })
        .on_start(Phase::AfterServices, |s| async move {
            let from = s.get::<Labels>()?.accounts.mailer.from;
            s.insert(Summary(format!("{} {from}", s.get::<Summary>()?.0)));
            Ok(())
        });
    let app = TestApp::new(app).await;
    assert_eq!(app.services().get::<Summary>().unwrap().0, "hello 50 m");
}

#[tokio::test]
async fn a_built_type_that_cannot_be_filled_says_why() {
    let app = App::new()
        .without_discovery()
        .service(Mailer { from: "m".into() })
        .service_with(|s| async move {
            s.get::<Accounts>()?;
            Ok(Summary(String::new()))
        });
    let error = app.into_router().await.unwrap_err();
    assert_eq!(
        error.problems(),
        [
            "the factory for `Summary` failed: `Accounts`: nothing provides `Limits` for the \
             field `limits`: register it with App::service or App::service_with, or mark the \
             type #[service] or #[mapper]"
        ]
    );

    // Building a type that needs itself would never end.
    let app = App::new()
        .without_discovery()
        .on_start(Phase::AfterServices, |s| async move {
            s.get::<Egg>()?;
            Ok(())
        });
    let error = app.into_router().await.unwrap_err().to_string();
    assert!(error.contains("`Chicken` needs itself"), "{error}");
}

#[tokio::test]
async fn a_test_gets_any_service_the_application_can_build() {
    let app = TestApp::new(shown().service(Mailer { from: "m".into() })).await;
    assert_eq!(app.service::<Reports>().accounts.mailer.from, "m");
    assert_eq!(app.service::<Labels>().accounts.limits.max_orders, 50);
    assert_eq!(app.service::<Limits>().max_orders, 50);
    assert!(!app.service::<Tasks>().is_stopping());
    assert!(app.services().get::<Reports>().is_some());
    assert!(app.services().get::<Snake>().is_none());
    assert!(app.services().get::<String>().is_none());

    // A registered value takes the place of a built one.
    let fake = Accounts {
        limits: Limits { max_orders: 1 },
        mailer: Mailer {
            from: "fake".into(),
        },
    };
    let app = TestApp::new(App::new().without_discovery().service(fake)).await;
    assert_eq!(app.service::<Labels>().accounts.mailer.from, "fake");
}

#[tokio::test]
#[should_panic(expected = "`Accounts`: nothing provides `Limits` for the field `limits`")]
async fn a_test_is_told_what_a_service_is_missing() {
    let app = TestApp::new(App::new().without_discovery()).await;
    app.service::<Accounts>();
}
