#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use hworks::http::Method;
use hworks::prelude::*;
use hworks::{Phase, Setting, StartOptions, StartupError, Versioning};

const SECRET: &str = "a-secret-for-tests-that-is-long-enough";
const SHORT: &str = "App::jwt: the token secret is shorter than 32 bytes, the least HS256 allows: \
                     use a long random one";

macro_rules! endpoint {
    ($name:ident, |$c:ident| $configure:expr) => {
        endpoint!($name, (), |$c| $configure);
    };
    ($name:ident, $request:ty, |$c:ident| $configure:expr) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = NoContent;

            fn configure($c: &mut Config<Self>) {
                $configure;
            }

            async fn handle(&self, _: $request) -> Result<NoContent> {
                Ok(NoContent)
            }
        }
    };
}

fn bare() -> App {
    App::new().without_discovery()
}

fn problems(app: App) -> Vec<String> {
    app.assemble().problems().to_vec()
}

#[track_caller]
fn assert_problem(app: App, expected: &str) {
    let problems = problems(app);
    assert_eq!(problems, [expected]);
}

endpoint!(Routeless, |c| c.allow_anonymous());
endpoint!(TwoRoutes, |c| c.get("/a").post("/b").allow_anonymous());

#[test]
fn check_1_one_route_per_endpoint() {
    assert_problem(
        bare().endpoint::<Routeless>(),
        "`Routeless` has no route: call c.get, c.post, c.put, c.patch or c.delete in configure",
    );
    assert_problem(
        bare().endpoint::<TwoRoutes>(),
        "`TwoRoutes` has more than one route (GET /a, POST /b): keep exactly one and give the \
         others their own endpoint",
    );
}

endpoint!(First, |c| c.get("/same").allow_anonymous());
endpoint!(Second, |c| c.get("/same").allow_anonymous());
endpoint!(SecondPosts, |c| c.post("/same").allow_anonymous());

#[request]
pub struct ById {
    pub id: u32,
}

#[request]
pub struct ByName {
    pub name: String,
}

endpoint!(Numbered, ById, |c| c.get("/users/{id}").allow_anonymous());
endpoint!(Named, ByName, |c| c
    .delete("/users/{name}")
    .allow_anonymous());
endpoint!(VersionTwo, |c| c.get("/same").version(2).allow_anonymous());
endpoint!(AlsoVersionTwo, |c| c
    .get("/same")
    .version(2)
    .allow_anonymous());

#[test]
fn check_2_no_two_endpoints_on_one_route() {
    assert_problem(
        bare().endpoint::<First>().endpoint::<Second>(),
        "`First` and `Second` share the route GET /same: give each its own route or version",
    );
    assert_problem(
        bare().endpoint::<VersionTwo>().endpoint::<AlsoVersionTwo>(),
        "`AlsoVersionTwo` and `VersionTwo` share the route GET /v2/same: give each its own route \
         or version",
    );
    let distinct = bare()
        .endpoint::<First>()
        .endpoint::<SecondPosts>()
        .endpoint::<VersionTwo>();
    assert!(problems(distinct).is_empty());

    let overlapping = problems(bare().endpoint::<Numbered>().endpoint::<Named>());
    assert_eq!(overlapping.len(), 1, "{overlapping:?}");
    for part in [
        "`Numbered`",
        "`Named`",
        "`/users/{id}`",
        "`/users/{name}`",
        "parameter names",
    ] {
        assert!(overlapping[0].contains(part), "{}", overlapping[0]);
    }

    let extra = bare().endpoint::<First>().route(Method::GET, "/same", |_| {
        hworks::axum::routing::get(|| async { "built in" })
    });
    assert_problem(
        extra,
        "`First` and a built-in route share the route GET /same: give each its own route or \
         version",
    );
}

endpoint!(Unmatched, ById, |c| c
    .get("/orgs/{org_id}/users/{id}")
    .allow_anonymous());

#[test]
fn check_3_every_route_parameter_has_a_field() {
    assert_problem(
        bare().endpoint::<Unmatched>(),
        "`Unmatched`: the route has `{org_id}`, but `ById` has no field named `org_id`: add the \
         field or remove it from the route",
    );
}

#[request]
pub struct TwoSources {
    #[header("x-id")]
    pub id: u32,
}

endpoint!(Doubled, TwoSources, |c| c.get("/d/{id}").allow_anonymous());

#[test]
fn check_4_a_field_has_one_source() {
    assert_problem(
        bare().endpoint::<Doubled>(),
        "`Doubled`: the field `id` of `TwoSources` is in the route as `{id}` and also has a \
         source attribute: a field has one source, so rename it or remove the attribute",
    );
}

#[dto]
pub struct Inner {
    pub a: u8,
}

#[request]
pub struct Deep {
    pub filter: Inner,
    pub table: HashMap<String, String>,
    pub grid: Vec<Vec<u8>>,
}

endpoint!(Searching, Deep, |c| c.get("/deep").allow_anonymous());
endpoint!(Posting, Deep, |c| c.post("/deep").allow_anonymous());

#[test]
fn check_5_query_fields_must_be_readable_from_text() {
    let problems_found = problems(bare().endpoint::<Searching>());
    assert_eq!(problems_found.len(), 3, "{problems_found:?}");
    for (problem, field) in problems_found.iter().zip(["filter", "table", "grid"]) {
        assert_eq!(
            problem,
            &format!(
                "`Searching`: the field `{field}` of `Deep` is read from the query string, and \
                 its type cannot come from there: use text, numbers, booleans, enums or a list of \
                 them, or send it in the body of a POST"
            )
        );
    }
    assert!(problems(bare().endpoint::<Posting>()).is_empty());
}

pub struct Database;

#[endpoint]
pub struct NeedsDatabase {
    db: Database,
}

impl Endpoint for NeedsDatabase {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/db").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        let Database = self.db;
        Ok(NoContent)
    }
}

#[endpoint]
pub struct NeedsJwt {
    jwt: Jwt,
}

impl Endpoint for NeedsJwt {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/jwt").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(format!("{:?}", self.jwt))
    }
}

#[test]
fn check_6_every_field_has_a_provider() {
    assert_problem(
        bare().endpoint::<NeedsDatabase>(),
        "`NeedsDatabase`: nothing provides `Database` for the field `db`: register it with \
         App::service or App::service_with, or mark the type #[service] or #[mapper]",
    );
    assert_problem(
        bare().endpoint::<NeedsJwt>(),
        "`NeedsJwt`: nothing provides `Jwt` for the field `jwt`: turn tokens on with App::jwt",
    );
}

endpoint!(Private, |c| c.get("/private"));
endpoint!(AdminOnly, |c| c.get("/admin").roles(["admin"]));

#[test]
fn check_7_sign_in_is_configured_when_needed() {
    assert_problem(
        bare().endpoint::<Private>(),
        "`Private` requires a signed-in user, but no sign-in method is configured: call \
         App::jwt(Jwt::hs256(..)) or App::cookie_auth(..), or add c.allow_anonymous()",
    );
    assert_eq!(problems(bare().endpoint::<AdminOnly>()).len(), 1);
    assert!(problems(bare().endpoint::<Private>().jwt(Jwt::hs256(SECRET))).is_empty());
}

endpoint!(OpenWithRole, |c| c.get("/x").allow_anonymous().roles(["a"]));
endpoint!(OpenWithPermission, |c| c
    .get("/y")
    .permissions(["a"])
    .allow_anonymous());
endpoint!(OpenWithPolicy, |c| c
    .get("/z")
    .allow_anonymous()
    .policy(|_| true));
endpoint!(OpenWithSignIn, |c| c
    .get("/s")
    .allow_anonymous()
    .require_sign_in());

#[test]
fn check_8_anonymous_endpoints_have_no_access_rules() {
    for (app, name) in [
        (bare().endpoint::<OpenWithRole>(), "OpenWithRole"),
        (
            bare().endpoint::<OpenWithPermission>(),
            "OpenWithPermission",
        ),
        (bare().endpoint::<OpenWithPolicy>(), "OpenWithPolicy"),
    ] {
        assert_problem(
            app,
            &format!(
                "`{name}` calls allow_anonymous() together with roles, permissions or a policy: \
                 remove allow_anonymous() or the access rule"
            ),
        );
    }
    assert_problem(
        bare().endpoint::<OpenWithSignIn>(),
        "`OpenWithSignIn` calls allow_anonymous() together with require_sign_in(): remove \
         allow_anonymous() or the access rule",
    );
}

#[request]
pub struct Claimed {
    #[claim("sub")]
    pub caller: String,
}

endpoint!(OpenClaim, Claimed, |c| c.get("/claim").allow_anonymous());

#[endpoint]
pub struct OpenPrincipal {
    user: Principal,
}

impl Endpoint for OpenPrincipal {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/who").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(self.user.id().into())
    }
}

#[test]
fn check_9_anonymous_endpoints_cannot_require_a_user() {
    assert_problem(
        bare().endpoint::<OpenClaim>(),
        "`OpenClaim`: the field `caller` of `Claimed` comes from the `sub` claim, but the \
         endpoint allows anonymous callers: make it an `Option` or remove allow_anonymous()",
    );
    assert_problem(
        bare().endpoint::<OpenPrincipal>(),
        "`OpenPrincipal`: the field `user` is a `Principal`, but the endpoint allows anonymous \
         callers: use `Option<Principal>` or remove allow_anonymous()",
    );
}

#[processor]
pub struct NameIt {
    user: Principal,
}

impl<E: Endpoint> PreProcessor<E> for NameIt {
    async fn run(&self, _: &mut PreContext<'_, E>) -> Result<()> {
        let _ = self.user.id();
        Ok(())
    }
}

impl GlobalPreProcessor for NameIt {
    async fn run(&self, _: &mut GlobalPreContext<'_>) -> Result<()> {
        Ok(())
    }
}

endpoint!(OpenProcessed, |c| c
    .get("/named")
    .allow_anonymous()
    .pre_processor::<NameIt>());

#[test]
fn check_9_covers_the_processors_of_anonymous_endpoints() {
    assert_problem(
        bare().endpoint::<OpenProcessed>(),
        "`NameIt`: the field `user` is a `Principal`, but `OpenProcessed` allows anonymous \
         callers: use `Option<Principal>` or remove allow_anonymous()",
    );
    assert_problem(
        bare()
            .endpoint::<First>()
            .global_pre_processor::<NameIt>(Order::Before),
        "`NameIt`: the field `user` is a `Principal`, but some endpoints allow anonymous \
         callers: use `Option<Principal>` or remove allow_anonymous()",
    );
}

#[tokio::test]
async fn work_spawned_by_a_failed_start_is_stopped() {
    let (running, mut stopped) = tokio::sync::mpsc::channel::<()>(1);
    let app = bare()
        .on_start(hworks::Phase::BeforeServices, move |s| async move {
            s.tasks().spawn(async move {
                let _running = running;
                std::future::pending::<()>().await;
            });
            Ok(())
        })
        .on_start(hworks::Phase::AfterServices, |_| async { Err("no".into()) });
    let error = app.into_router().await.unwrap_err();
    assert!(error.problems()[0].ends_with("` failed: no"), "{error}");
    let closed = tokio::time::timeout(std::time::Duration::from_secs(5), stopped.recv()).await;
    assert_eq!(closed, Ok(None), "the spawned task is still running");
}

#[service]
pub struct WhoAmI {
    user: Option<Principal>,
}

#[derive(Default)]
pub struct Counter;

#[mapper]
pub struct Counting {
    state: RequestState<Counter>,
}

#[endpoint]
pub struct Leaky {
    who: WhoAmI,
    counting: Counting,
}

impl Endpoint for Leaky {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/leaky").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        let _ = (&self.who.user, &self.counting.state);
        Ok(NoContent)
    }
}

#[test]
fn check_10_request_data_stays_on_endpoints_and_processors() {
    assert_eq!(
        problems(bare().endpoint::<Leaky>()),
        [
            "`WhoAmI` is a service: the field `user` holds `Option<Principal>`, which only \
             endpoints and processors can take; pass it in as an argument instead",
            "`Counting` is a mapper: the field `state` holds `RequestState<Counter>`, which only \
             endpoints and processors can take; pass it in as an argument instead",
        ]
    );
}

#[tokio::test]
async fn check_18_environment_settings_must_be_set() {
    let app = || bare().endpoint::<Private>();
    let unset = Env("HWORKS_STARTUP_TEST_UNSET");

    let described = app().jwt(Jwt::hs256(unset));
    assert!(
        described.assemble().problems().is_empty(),
        "assembly reads no environment"
    );

    let error = app()
        .jwt(Jwt::hs256(unset))
        .into_router()
        .await
        .unwrap_err();
    assert_eq!(
        error.problems(),
        [
            "App::jwt: the environment variable `HWORKS_STARTUP_TEST_UNSET` is not set: set it to \
             a value of at least 32 bytes"
        ]
    );

    let with_fallback = app().jwt(Jwt::hs256(unset.or(SECRET)));
    assert!(with_fallback.into_router().await.is_ok());

    let required = app()
        .jwt(Jwt::hs256(SECRET))
        .require_setting("the mail server", unset);
    let error = required.into_router().await.unwrap_err().to_string();
    assert!(
        error.contains("the mail server: the environment variable")
            && error.contains("is not set: set it, or give a fallback with Env("),
        "{error}"
    );

    let empty = app().jwt(Jwt::hs256("")).into_router().await.unwrap_err();
    assert_eq!(empty.problems(), [SHORT]);
}

#[cfg(feature = "remote")]
#[tokio::test]
async fn an_unset_remote_key_is_asked_for_without_a_fallback() {
    let unset = Env("HWORKS_STARTUP_TEST_UNSET");
    let app = bare()
        .remote_server(hworks::RemoteServer::new(unset))
        .remote(hworks::Remote::new("http://elsewhere.test", unset));
    let error = app.into_router().await.unwrap_err();
    let why = "the environment variable `HWORKS_STARTUP_TEST_UNSET` is not set: set it to a value \
               of at least 32 bytes";
    assert_eq!(
        error.problems(),
        [
            format!("RemoteServer::new (the key): {why}"),
            format!("Remote::new (the key of remote 1): {why}"),
        ]
    );
}

endpoint!(ColonRoute, |c| c.get("/a/:id").allow_anonymous());
endpoint!(RelativeRoute, |c| c.get("a").allow_anonymous());

#[test]
fn routes_and_prefixes_axum_would_reject_are_reported() {
    assert_problem(
        bare().endpoint::<ColonRoute>(),
        "`ColonRoute`: the route `/a/:id` is not valid: write a parameter as {name} and the rest \
         of a path as {*name}",
    );
    assert_problem(
        bare().endpoint::<RelativeRoute>(),
        "`RelativeRoute`: the route `a` must start with `/`",
    );
    assert_problem(
        bare().endpoint::<First>().route_prefix("api"),
        "App::route_prefix(\"api\"): use a plain path that starts with `/`, such as \"/api\"",
    );
    assert_eq!(problems(bare().route_prefix("/{v}")).len(), 1);
}

#[tokio::test]
async fn every_problem_is_listed_at_once() {
    let app = || {
        bare()
            .endpoint::<Routeless>()
            .endpoint::<Private>()
            .endpoint::<NeedsDatabase>()
            .check(|model, problems| {
                problems.push(format!("a feature check saw {}", model.endpoints().len()));
            })
            .jwt(Jwt::hs256(Env("HWORKS_STARTUP_TEST_MISSING")))
    };
    let error: StartupError = app().into_router().await.unwrap_err();
    let text = error.to_string();
    for part in [
        "HWorks cannot start",
        "`Routeless`",
        "`NeedsDatabase`",
        "a feature check saw 2",
        "HWORKS_STARTUP_TEST_MISSING",
    ] {
        assert!(text.contains(part), "{text}");
    }
    assert_eq!(error.problems().len(), 4, "{text}");
    assert_eq!(format!("{error:?}"), text);

    let running = app().assemble().start(StartOptions::default()).await;
    assert_eq!(running.err().unwrap().problems().len(), 4);
}

#[tokio::test]
#[should_panic(expected = "`Private` requires a signed-in user")]
async fn the_test_helper_panics_with_the_problems() {
    TestApp::new(bare().endpoint::<Private>()).await;
}

endpoint!(Parameterless, |c| c.get("/things/{id}").allow_anonymous());

#[test]
fn check_3_says_what_an_endpoint_without_input_needs() {
    assert_problem(
        bare().endpoint::<Parameterless>(),
        "`Parameterless`: the route has the parameter `{id}`: give the endpoint a request type \
         with a field named `id` instead of `()`, or remove it from the route",
    );
}

#[processor]
pub struct Stamping {
    db: Database,
}

impl<E: Endpoint> PreProcessor<E> for Stamping {
    async fn run(&self, _: &mut PreContext<'_, E>) -> Result<()> {
        let Database = self.db;
        Ok(())
    }
}

impl<E: Endpoint> PostProcessor<E> for Stamping {
    async fn run(&self, _: &mut PostContext<'_, E>) -> Result<()> {
        Ok(())
    }
}

impl GlobalPreProcessor for Stamping {
    async fn run(&self, _: &mut GlobalPreContext<'_>) -> Result<()> {
        Ok(())
    }
}

impl GlobalPostProcessor for Stamping {
    async fn run(&self, _: &mut GlobalPostContext<'_>) -> Result<()> {
        Ok(())
    }
}

endpoint!(PreStamped, |c| c
    .get("/pre")
    .allow_anonymous()
    .pre_processor::<Stamping>());
endpoint!(PostStamped, |c| c
    .get("/post")
    .allow_anonymous()
    .post_processor::<Stamping>());

#[test]
fn check_6_covers_every_kind_of_processor() {
    let missing = "`Stamping`: nothing provides `Database` for the field `db`: register it with \
                   App::service or App::service_with, or mark the type #[service] or #[mapper]";
    assert_problem(bare().endpoint::<PreStamped>(), missing);
    assert_problem(bare().endpoint::<PostStamped>(), missing);
    assert_problem(
        bare().global_pre_processor::<Stamping>(Order::Before),
        missing,
    );
    assert_problem(
        bare().global_post_processor::<Stamping>(Order::After),
        missing,
    );
}

#[derive(Debug)]
pub struct Unreachable(std::io::Error);

impl fmt::Display for Unreachable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("cannot reach the mail server")
    }
}

impl std::error::Error for Unreachable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

#[derive(Clone)]
pub struct Mailbox;

#[tokio::test]
async fn a_failed_start_step_says_which_and_why() {
    let app = bare().on_start(Phase::BeforeServices, |_| async {
        Err(Unreachable(std::io::Error::other("connection refused")).into())
    });
    assert_eq!(
        app.into_router().await.unwrap_err().problems(),
        [
            "the start step from `startup::a_failed_start_step_says_which_and_why` failed: \
             cannot reach the mail server: connection refused"
        ]
    );

    let app = bare().provide(Phase::AfterServices, |_| async {
        Err::<Mailbox, _>("no mailbox".into())
    });
    assert_eq!(
        app.into_router().await.unwrap_err().problems(),
        ["the start step that provides `Mailbox` failed: no mailbox"]
    );
}

#[tokio::test]
async fn a_test_app_starts_no_background_work() {
    let started = Arc::new(AtomicUsize::new(0));
    let app = || {
        let started = started.clone();
        bare().background(move |_| {
            started.fetch_add(1, Ordering::SeqCst);
            async {}
        })
    };
    TestApp::new(app()).await;
    assert_eq!(started.load(Ordering::SeqCst), 0);
    let _router = app().into_router().await.unwrap();
    assert_eq!(
        started.load(Ordering::SeqCst),
        1,
        "the application itself does"
    );
}

#[tokio::test]
async fn a_token_secret_needs_32_bytes() {
    let app = |secret: Setting| bare().endpoint::<Private>().jwt(Jwt::hs256(secret));
    let thirty_one = "0123456789012345678901234567890";
    for secret in [
        Setting::from("x"),
        Setting::from(thirty_one),
        Env("HWORKS_STARTUP_TEST_UNSET").or(thirty_one),
        // Cargo sets this one for the test process, to a few bytes.
        Env("CARGO_PKG_VERSION").into(),
    ] {
        let error = app(secret).into_router().await.unwrap_err();
        assert_eq!(error.problems(), [SHORT]);
    }
    let thirty_two = "01234567890123456789012345678901";
    assert!(app(thirty_two.into()).into_router().await.is_ok());

    let unstarted = Jwt::hs256(thirty_one);
    let lifetime = std::time::Duration::from_secs(60);
    assert!(unstarted.issue(&Principal::new("u1"), lifetime).is_err());
}

#[tokio::test]
async fn a_prefix_the_router_cannot_take_is_a_startup_problem() {
    for prefix in ["*", ":", "*v", "v*"] {
        let app = bare()
            .endpoint::<VersionTwo>()
            .versioning(Versioning::new().prefix(prefix));
        let problem = format!("Versioning::prefix(\"{prefix}\"): use plain text such as \"v\"");
        let error = app.into_router().await.unwrap_err();
        assert_eq!(error.problems(), [problem]);
    }
    for prefix in ["/*", "/:id", "/a/*rest", "api"] {
        let app = bare().endpoint::<First>().route_prefix(prefix);
        let error = app.into_router().await.unwrap_err();
        let problem = format!("App::route_prefix(\"{prefix}\"): use a plain path");
        assert!(error.problems()[0].starts_with(&problem), "{error}");
    }
}

#[tokio::test]
async fn a_start_step_passes_an_api_error_on() {
    fn seed() -> Result<()> {
        Err(ApiError::conflict("already seeded"))
    }
    let app = bare().on_start(Phase::AfterServices, |_| async {
        seed()?;
        Ok(())
    });
    let error = app.into_router().await.unwrap_err();
    let why = "failed: 409 Conflict: already seeded";
    assert!(error.problems()[0].ends_with(why), "{error}");
}

#[test]
fn a_boxed_api_error_says_what_it_is() {
    let invalid: Box<dyn std::error::Error> = ApiError::invalid("name", "is taken").into();
    assert_eq!(invalid.to_string(), "400 Bad Request; name: is taken");
    assert!(invalid.source().is_none());

    let cause = std::io::Error::other("the disk is full");
    let internal: hworks::BoxError = ApiError::internal(cause).into();
    assert_eq!(internal.to_string(), "500 Internal Server Error");
    assert_eq!(internal.source().unwrap().to_string(), "the disk is full");
}
