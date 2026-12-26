#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hworks::http::Method;
use hworks::prelude::*;
use hworks::{BodyLimit, EndpointMeta, Versioning};

const SECRET: &str = "a-test-secret-that-is-long-enough-for-hs256";
const MINUTE: Duration = Duration::from_secs(60);

#[derive(Clone, Default)]
struct Trail(Arc<Mutex<Vec<String>>>);

impl Trail {
    fn note(&self, line: impl Into<String>) {
        self.0.lock().unwrap().push(line.into());
    }
}

macro_rules! noting {
    ($($name:ident)*) => {
        $(
            #[processor]
            pub struct $name {
                trail: Trail,
            }

            impl<E: Endpoint> PreProcessor<E> for $name {
                async fn run(&self, _: &mut PreContext<'_, E>) -> Result<()> {
                    self.trail.note(concat!(stringify!($name), " before"));
                    Ok(())
                }
            }

            impl<E: Endpoint> PostProcessor<E> for $name {
                async fn run(&self, ctx: &mut PostContext<'_, E>) -> Result<()> {
                    let outcome = if ctx.result.is_ok() { "after" } else { "after a failure" };
                    self.trail.note(format!("{} {outcome}", stringify!($name)));
                    Ok(())
                }
            }
        )*
    };
}

noting!(OfStaff OfReports OfTheEndpoint);

macro_rules! groups {
    ($($name:ident: |$c:ident| $settings:expr;)*) => {
        $(
            pub struct $name;

            impl EndpointGroup for $name {
                fn configure<E: Endpoint>($c: &mut Config<E>) {
                    $settings;
                }
            }
        )*
    };
}

groups!(
    Staff: |c| c
        .prefix("/staff/")
        .roles(["admin", "staff"])
        .tag("Staff")
        .responds(403, "Not one of the staff")
        .version(2)
        .max_body(1000)
        .throttle(2, MINUTE)
        .pre_processor::<OfStaff>()
        .post_processor::<OfStaff>();
    Reports: |c| c
        .group::<Staff>()
        .prefix("/reports")
        .permissions(["reports.read"])
        .tag("Reports")
        .tag("Staff")
        .max_body(500)
        .pre_processor::<OfReports>()
        .post_processor::<OfReports>();
    Shop: |c| c.prefix("/shops/{shop}").allow_anonymous();
    Public: |c| c.allow_anonymous();
    Members: |c| c.require_sign_in();
    // Closed again inside a public group.
    PublicStaff: |c| c.group::<Public>().roles(["staff"]);
    Undecided: |c| c.allow_anonymous().roles(["staff"]);
    Once: |c| c.idempotent();
    Loop: |c| c.group::<Around>();
    Around: |c| c.group::<Loop>();
    Broken: |c| c.prefix("broken").get("/broken").responds(1000, "What?").allow_anonymous();
    Rest: |c| c.prefix("/{*rest}").allow_anonymous();
);

macro_rules! endpoints {
    ($($name:ident: |$c:ident| $settings:expr;)*) => {
        $(
            #[endpoint]
            pub struct $name;

            impl Endpoint for $name {
                type Request = ();
                type Response = NoContent;

                fn configure($c: &mut Config<Self>) {
                    $settings;
                }

                async fn handle(&self, _: ()) -> Result<NoContent> {
                    Ok(NoContent)
                }
            }
        )*
    };
}

endpoints!(
    Home: |c| c.get("/").group::<Staff>();
    Daily: |c| c
        .post_processor::<OfTheEndpoint>()
        .get("/daily")
        .pre_processor::<OfTheEndpoint>()
        .group::<Reports>();
    // What it says itself counts, though the group comes last.
    Import: |c| c
        .post("/import")
        .version(3)
        .max_body(2000)
        .throttle_by_header("x-key", 1, MINUTE)
        .tag("Imports")
        .group::<Reports>();
    Twice: |c| c.get("/twice").group::<Staff>().group::<Reports>();
    Welcome: |c| c.get("/welcome").group::<Public>();
    Pay: |c| c.post("/pay").group::<Once>().idempotent_for(MINUTE).allow_anonymous();
    Stray: |c| c.get("/staff/stray").allow_anonymous();

    OpenedAnyway: |c| c.get("/opened").group::<Reports>().allow_anonymous();
    OpenedMember: |c| c.get("/member").group::<Members>().allow_anonymous();
    OpenedStaff: |c| c.get("/inner").group::<PublicStaff>().allow_anonymous();
    // The public group is the inner one.
    PublicInside: |c| c.get("/inside").group::<Members>().group::<Public>();
    // The group contradicts itself, which a rule of the endpoint does not settle.
    OfUndecided: |c| c.get("/undecided").group::<Undecided>().roles(["admin"]);

    ClosedByRole: |c| c.get("/role").group::<Public>().roles(["admin"]);
    ClosedByPolicy: |c| c.get("/policy").policy(|user| user.id() == "7").group::<Public>();
    ClosedByGroup: |c| c.get("/group").group::<PublicStaff>();
    ClosedByNext: |c| c.get("/next").group::<Public>().group::<Members>();
    InLoop: |c| c.get("/loop").group::<Loop>().allow_anonymous();
    InAround: |c| c.get("/around").group::<Around>().allow_anonymous();
    BrokenOne: |c| c.get("/one").group::<Broken>();
    BrokenTwo: |c| c.get("/two").group::<Broken>();
    AfterRest: |c| c.get("/after").group::<Rest>();
    NoSlash: |c| c.get("daily").group::<Staff>();
    NoShop: |c| c.get("/").group::<Shop>();
    ShopTwice: |c| c.get("/next/{shop}").group::<Shop>();
);

#[endpoint]
pub struct Account {
    caller: Principal,
}

impl Endpoint for Account {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/account").group::<Public>().require_sign_in();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(self.caller.id().to_owned())
    }
}

#[endpoint]
pub struct Failing;

impl Endpoint for Failing {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/failing").group::<Reports>();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Err(ApiError::conflict("no"))
    }
}

#[request]
pub struct ShelfRequest {
    pub shop: String,
    pub shelf: i32,
}

#[endpoint]
pub struct Shelf;

impl Endpoint for Shelf {
    type Request = ShelfRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/shelves/{shelf}").group::<Shop>();
    }

    async fn handle(&self, req: ShelfRequest) -> Result<String> {
        Ok(format!("{} {}", req.shop, req.shelf))
    }
}

fn bare() -> App {
    App::new()
        .without_discovery()
        .jwt(Jwt::hs256(SECRET))
        .service(Trail::default())
}

fn app() -> App {
    bare()
        .endpoint::<Home>()
        .endpoint::<Daily>()
        .endpoint::<Import>()
        .endpoint::<Twice>()
        .endpoint::<Welcome>()
        .endpoint::<Pay>()
        .endpoint::<Failing>()
        .endpoint::<Shelf>()
}

fn reader() -> Principal {
    Principal::new("7").role("staff").permission("reports.read")
}

fn meta<'a>(app: &'a TestApp, name: &str) -> &'a EndpointMeta {
    let mut all = app.model().endpoints().iter();
    all.find(|e| e.name == name).unwrap()
}

fn problems(app: App) -> Vec<String> {
    app.assemble().problems().to_vec()
}

#[tokio::test]
async fn prefixes_go_between_the_version_and_the_route() {
    let app = TestApp::new(app().route_prefix("/api")).await;
    for (name, route, path) in [
        ("Home", "/staff", "/api/v2/staff"),
        (
            "Daily",
            "/staff/reports/daily",
            "/api/v2/staff/reports/daily",
        ),
        (
            "Import",
            "/staff/reports/import",
            "/api/v3/staff/reports/import",
        ),
        ("Welcome", "/welcome", "/api/welcome"),
    ] {
        let meta = meta(&app, name);
        assert_eq!((&*meta.route, &*meta.path), (route, path), "{name}");
    }
    let res = app.as_user(reader()).call::<Home>(()).await;
    assert_eq!(res.status(), 204, "{}", res.text());
}

#[tokio::test]
async fn a_version_at_the_end_follows_the_prefix_too() {
    let app = TestApp::new(app().versioning(Versioning::new().at_end())).await;
    assert_eq!(meta(&app, "Daily").path, "/staff/reports/daily/v2");
}

#[tokio::test]
async fn a_parameter_of_the_prefix_is_a_field_of_the_request() {
    let app = TestApp::new(app()).await;
    let request = ShelfRequest {
        shop: "north".into(),
        shelf: 4,
    };
    assert_eq!(app.call::<Shelf>(request).await.body(), "north 4");
}

#[tokio::test]
async fn every_access_rule_has_to_be_passed() {
    let stranger = TestApp::new(app()).await;
    assert_eq!(stranger.call::<Daily>(()).await.status(), 401);
    assert_eq!(stranger.call::<Welcome>(()).await.status(), 204);
    for (caller, status) in [
        (Principal::new("1").role("staff"), 403),
        (Principal::new("2").permission("reports.read"), 403),
        (reader(), 204),
    ] {
        let id = caller.id().to_owned();
        // The rate limit of `Staff` counts refused calls too.
        let app = TestApp::new(app()).await;
        let res = app.as_user(caller).call::<Daily>(()).await;
        assert_eq!(res.status(), status, "{id}");
    }
}

#[tokio::test]
async fn an_endpoint_can_close_itself_in_a_public_group() {
    async fn status<E: Endpoint<Request = ()>>(app: &TestApp, caller: Option<Principal>) -> u16 {
        let res = match caller {
            Some(caller) => app.as_user(caller).call::<E>(()).await,
            None => app.call::<E>(()).await,
        };
        res.status().as_u16()
    }
    let app = TestApp::new(
        app()
            .endpoint::<ClosedByRole>()
            .endpoint::<ClosedByPolicy>()
            .endpoint::<ClosedByGroup>()
            .endpoint::<ClosedByNext>()
            .endpoint::<Account>(),
    )
    .await;
    let admin = || Some(Principal::new("1").role("admin"));
    let seven = || Some(Principal::new("7").role("staff"));

    assert_eq!(status::<ClosedByRole>(&app, None).await, 401);
    assert_eq!(status::<ClosedByRole>(&app, seven()).await, 403);
    assert_eq!(status::<ClosedByRole>(&app, admin()).await, 204);
    assert_eq!(status::<ClosedByPolicy>(&app, None).await, 401);
    assert_eq!(status::<ClosedByPolicy>(&app, admin()).await, 403);
    assert_eq!(status::<ClosedByPolicy>(&app, seven()).await, 204);
    assert_eq!(status::<ClosedByGroup>(&app, None).await, 401);
    assert_eq!(status::<ClosedByGroup>(&app, admin()).await, 403);
    assert_eq!(status::<ClosedByGroup>(&app, seven()).await, 204);
    assert_eq!(status::<ClosedByNext>(&app, None).await, 401);
    assert_eq!(status::<ClosedByNext>(&app, admin()).await, 204);
    // It takes a `Principal`, which an endpoint that is open cannot.
    assert_eq!(status::<Account>(&app, None).await, 401);
    assert_eq!(status::<Account>(&app, admin()).await, 200);
    // The rest of the group stays open.
    assert_eq!(status::<Welcome>(&app, None).await, 204);
}

#[tokio::test]
async fn processors_of_an_outer_group_run_around_those_inside() {
    let app = TestApp::new(app()).await;
    let trail: Trail = app.services().get().unwrap();
    let reader = app.as_user(reader());

    assert_eq!(reader.call::<Daily>(()).await.status(), 204);
    let expected = [
        "OfStaff before",
        "OfReports before",
        "OfTheEndpoint before",
        "OfTheEndpoint after",
        "OfReports after",
        "OfStaff after",
    ];
    assert_eq!(*trail.0.lock().unwrap(), expected);

    trail.0.lock().unwrap().clear();
    assert_eq!(reader.call::<Failing>(()).await.status(), 409);
    let lines = trail.0.lock().unwrap().clone();
    assert_eq!(
        lines[2..],
        ["OfReports after a failure", "OfStaff after a failure"]
    );
}

#[tokio::test]
async fn the_innermost_value_of_a_setting_counts() {
    let app = TestApp::new(app()).await;
    let limit = |name| meta(&app, name).extensions.get::<BodyLimit>().unwrap().0;
    assert_eq!(limit("Home"), 1000);
    assert_eq!(limit("Daily"), 500);
    assert_eq!(limit("Import"), 2000);
    assert_eq!(meta(&app, "Daily").version, Some(2));
    assert_eq!(meta(&app, "Import").version, Some(3));
}

#[tokio::test]
async fn a_rate_limit_counts_for_each_member_and_can_be_replaced() {
    let app = TestApp::new(app()).await;
    let reader = app.as_user(reader());
    for status in [204, 204, 429] {
        assert_eq!(reader.call::<Daily>(()).await.status(), status);
    }
    assert_eq!(reader.call::<Home>(()).await.status(), 204);

    let import = |key: &'static str| {
        let path = meta(&app, "Import").path.clone();
        reader.request(Method::POST, path).header("x-key", key)
    };
    assert_eq!(import("a").send().await.status(), 204);
    assert_eq!(import("a").send().await.status(), 429);
    assert_eq!(import("b").send().await.status(), 204);
}

#[tokio::test]
async fn a_group_that_is_reached_twice_counts_once() {
    let app = TestApp::new(app()).await;
    let twice = meta(&app, "Twice");
    assert_eq!(twice.route, "/staff/reports/twice");
    assert_eq!(twice.access.role_rules().len(), 1);
    let names: Vec<String> = twice.groups.iter().map(|g| g.name()).collect();
    assert_eq!(names, ["Staff", "Reports"]);
}

#[tokio::test]
async fn the_document_shows_what_the_groups_add() {
    let app = TestApp::new(app().openapi("Groups", "1")).await;
    let res = app.request(Method::GET, "/openapi.json").send().await;
    let document = res.json();

    let import = &document["paths"]["/v3/staff/reports/import"]["post"];
    assert_eq!(
        import["tags"],
        hworks::serde_json::json!(["Staff", "Reports", "Imports"])
    );
    assert_eq!(
        import["responses"]["403"]["description"],
        "Not one of the staff"
    );
    // Asked for by the group and by the endpoint, and listed once.
    let keys = document["paths"]["/pay"]["post"]["parameters"].as_array();
    let keys = keys.unwrap().iter();
    assert_eq!(keys.filter(|p| p["name"] == "Idempotency-Key").count(), 1);
}

#[test]
fn nothing_inside_a_group_can_lift_its_rule() {
    let app = bare()
        .endpoint::<OpenedAnyway>()
        .endpoint::<OpenedMember>()
        .endpoint::<OpenedStaff>()
        .endpoint::<PublicInside>()
        .endpoint::<OfUndecided>();
    assert_eq!(
        problems(app),
        [
            "`OfUndecided` has allow_anonymous() together with roles, permissions or a policy, \
             counting what it takes from `Undecided`: remove allow_anonymous() or the access \
             rule, or leave the group",
            "`OpenedAnyway` has allow_anonymous() together with roles, permissions or a policy, \
             counting what it takes from `Staff` and `Reports`: remove allow_anonymous() or the \
             access rule, or leave the group",
            "`OpenedMember` has allow_anonymous() together with require_sign_in(), counting what \
             it takes from `Members`: remove allow_anonymous() or the access rule, or leave the \
             group",
            "`OpenedStaff` has allow_anonymous() together with roles, permissions or a policy, \
             counting what it takes from `Public` and `PublicStaff`: remove allow_anonymous() or \
             the access rule, or leave the group",
            "`PublicInside` has allow_anonymous() together with require_sign_in(), counting what \
             it takes from `Members` and `Public`: remove allow_anonymous() or the access rule, \
             or leave the group",
        ]
    );
}

#[test]
fn a_faulty_group_is_reported_once() {
    let app = bare().endpoint::<BrokenOne>().endpoint::<BrokenTwo>();
    assert_eq!(
        problems(app),
        [
            "group `Broken`: responds(1000, ..): not a status code",
            "group `Broken`: prefix(\"broken\"): use a path that starts with `/`, such as \
             \"/admin\" or \"/shops/{shop}\"",
            "group `Broken`: a group has no route of its own (GET /broken): call c.prefix for \
             what its endpoints have in common",
        ]
    );
}

#[test]
fn groups_inside_each_other_are_refused() {
    let app = bare().endpoint::<InLoop>().endpoint::<InAround>();
    assert_eq!(
        problems(app),
        [
            "group `Around` is inside itself (Around -> Loop -> Around): remove one of the calls \
             of c.group"
        ]
    );
}

#[test]
fn paths_that_cannot_be_put_together_are_refused() {
    let found = problems(bare().endpoint::<AfterRest>());
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with("group `Rest`: prefix(\"/{*rest}\"): use a path"),
        "{found:?}"
    );
    assert_eq!(
        problems(bare().endpoint::<NoSlash>()),
        ["`NoSlash`: the route `daily` must start with `/`"]
    );
    let found = problems(bare().endpoint::<NoShop>());
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("the route has the parameter `{shop}`"),
        "{found:?}"
    );
}

#[test]
fn a_parameter_is_named_once_in_a_path() {
    let found = problems(bare().endpoint::<ShopTwice>());
    assert_eq!(
        found[0],
        "`ShopTwice`: the route `/shops/{shop}/next/{shop}`, with its prefix, has the parameter \
         `{shop}` twice: rename one"
    );
}

// The way for an application to insist that nothing is left out of a group.
#[test]
fn a_check_can_ask_for_a_group() {
    let app = app().endpoint::<Stray>().check(|model, problems| {
        for endpoint in model.endpoints() {
            if endpoint.route.starts_with("/staff") && !endpoint.in_group::<Staff>() {
                problems.push(format!("`{}` is not in `Staff`", endpoint.name));
            }
        }
    });
    assert_eq!(problems(app), ["`Stray` is not in `Staff`"]);
}
