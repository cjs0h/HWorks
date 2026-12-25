#![forbid(unsafe_code)]

use hworks::Versioning;
use hworks::http::Method;
use hworks::prelude::*;

macro_rules! endpoint {
    ($name:ident, $answer:literal, |$c:ident| $configure:expr) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = ();
            type Response = String;

            fn configure($c: &mut Config<Self>) {
                $configure;
                $c.allow_anonymous();
            }

            async fn handle(&self, _: ()) -> Result<String> {
                Ok($answer.into())
            }
        }
    };
}

endpoint!(Plain, "plain", |c| c.get("/orders"));
endpoint!(Second, "second", |c| c
    .get("/orders")
    .version(2)
    .deprecate_at(4));
endpoint!(Third, "third", |c| c.get("/orders").version(3));
endpoint!(Health, "health", |c| c.get("/health").unversioned());
endpoint!(Root, "root", |c| c.get("/").version(2));
// Deprecated at the highest version of the application they are in.
endpoint!(Retired, "retired", |c| c
    .get("/reports")
    .version(1)
    .deprecate_at(3));
endpoint!(Totals, "totals", |c| c.get("/totals").version(3));

fn app() -> App {
    App::new()
        .without_discovery()
        .endpoint::<Plain>()
        .endpoint::<Second>()
        .endpoint::<Third>()
        .endpoint::<Health>()
        .endpoint::<Root>()
}

async fn answers(app: &TestApp, path: &str) -> Option<String> {
    let res = app.request(Method::GET, path).send().await;
    res.status()
        .is_success()
        .then(|| res.json().as_str().unwrap().to_owned())
}

#[tokio::test]
async fn a_version_goes_in_front_of_the_route() {
    let app = TestApp::new(app()).await;
    for (path, expected) in [
        ("/orders", Some("plain")),
        ("/v2/orders", Some("second")),
        ("/v3/orders", Some("third")),
        ("/v1/orders", None),
        ("/health", Some("health")),
        ("/v2", Some("root")),
    ] {
        assert_eq!(answers(&app, path).await.as_deref(), expected, "{path}");
    }
    let meta = app
        .model()
        .endpoints()
        .iter()
        .find(|e| e.name == "Second")
        .unwrap();
    assert_eq!(
        (meta.route.as_str(), meta.path.as_str()),
        ("/orders", "/v2/orders")
    );
    assert_eq!((meta.version, meta.deprecate_at), (Some(2), Some(4)));
}

#[tokio::test]
async fn versioning_can_change_its_text_place_and_default() {
    let versioning = Versioning::new()
        .prefix("release-")
        .at_end()
        .default_version(1);
    let app = TestApp::new(app().versioning(versioning).route_prefix("/api/")).await;
    for (path, expected) in [
        ("/api/orders/release-1", Some("plain")),
        ("/api/orders/release-2", Some("second")),
        ("/api/health", Some("health")),
        ("/api/release-2", Some("root")),
        ("/api/orders", None),
        ("/orders/release-1", None),
    ] {
        assert_eq!(answers(&app, path).await.as_deref(), expected, "{path}");
    }
    let plain = app
        .model()
        .endpoints()
        .iter()
        .find(|e| e.name == "Plain")
        .unwrap();
    assert_eq!(plain.version, Some(1));
    assert_eq!(app.model().route_prefix(), "/api");
}

#[test]
fn a_prefix_that_would_change_the_route_is_refused() {
    let problems = app()
        .versioning(Versioning::new().prefix("a/b"))
        .assemble()
        .problems()
        .to_vec();
    assert_eq!(
        problems,
        ["Versioning::prefix(\"a/b\"): use plain text such as \"v\""]
    );
}

#[tokio::test]
async fn the_version_follows_the_route_prefix() {
    let app = TestApp::new(app().route_prefix("/api")).await;
    let second = answers(&app, "/api/v2/orders").await;
    assert_eq!(second.as_deref(), Some("second"));
    assert_eq!(answers(&app, "/v2/api/orders").await, None);
}

#[tokio::test]
async fn a_deprecated_endpoint_is_still_served_once_its_deprecation_has_taken_effect() {
    let app = App::new()
        .without_discovery()
        .endpoint::<Retired>()
        .endpoint::<Totals>()
        .openapi("Shop", "1");
    let app = TestApp::new(app).await;
    let document = app.request(Method::GET, "/openapi.json").send().await;
    let paths = &document.json()["paths"];
    assert!(paths.get("/v3/totals").is_some(), "{paths}");
    assert!(paths.get("/v1/reports").is_none(), "{paths}");
    assert_eq!(
        answers(&app, "/v1/reports").await.as_deref(),
        Some("retired")
    );
}
