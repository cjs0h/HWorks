#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hworks::http::{Method, StatusCode};
use hworks::prelude::*;
use hworks::serde_json::json;

const SECRET: &str = "a-test-secret-that-is-long-enough-for-hs256";
const MINUTE: Duration = Duration::from_secs(60);

// The role of each user in each organisation.
#[derive(Clone, Default)]
struct Members(Arc<Mutex<HashMap<(String, String), &'static str>>>);

impl Members {
    fn add(&self, user: &str, org: &str, role: &'static str) {
        let key = (user.to_owned(), org.to_owned());
        self.0.lock().unwrap().insert(key, role);
    }

    fn role(&self, user: &str, org: &str) -> Option<&'static str> {
        let key = (user.to_owned(), org.to_owned());
        self.0.lock().unwrap().get(&key).copied()
    }
}

#[processor]
struct ActiveOrg {
    members: Members,
}

impl CallerProcessor for ActiveOrg {
    const HEADER: &'static str = "x-org-id";

    async fn run(&self, who: Principal, ctx: CallerContext<'_>) -> Result<Principal> {
        let Some(org) = ctx.header("x-org-id") else {
            return Ok(who);
        };
        let role = self.members.role(who.id(), org);
        let role = role.ok_or_else(ApiError::forbidden)?;
        Ok(who.claim("org", org).role(role))
    }
}

#[derive(Clone, Default)]
struct Runs(Arc<AtomicUsize>);

#[request]
struct ReportRequest {
    #[claim("org")]
    org: String,
}

#[endpoint]
struct Report {
    runs: Runs,
}

impl Endpoint for Report {
    type Request = ReportRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/report").output_cache(MINUTE).cache(MINUTE);
    }

    async fn handle(&self, req: ReportRequest) -> Result<String> {
        let run = self.runs.0.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(format!("{} run {run}", req.org))
    }
}

#[endpoint]
struct Settle;

impl Endpoint for Settle {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/settle").roles(["owner"]);
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[endpoint]
struct Who {
    caller: Option<Principal>,
}

impl Endpoint for Who {
    type Request = ();
    type Response = hworks::serde_json::Value;

    fn configure(c: &mut Config<Self>) {
        c.get("/who").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<hworks::serde_json::Value> {
        Ok(match &self.caller {
            Some(who) => json!({
                "id": who.id(),
                "roles": who.roles(),
                "org": who.claim_value("org"),
            }),
            None => json!(null),
        })
    }
}

fn app(members: &Members) -> App {
    App::new()
        .jwt(Jwt::hs256(SECRET))
        .service(members.clone())
        .service(Runs::default())
}

struct Client<'a> {
    app: &'a TestApp,
    token: String,
}

impl<'a> Client<'a> {
    fn new(app: &'a TestApp, who: Principal) -> Self {
        let token = app.service::<Jwt>().issue(&who, MINUTE).unwrap();
        Self { app, token }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        org: Option<&str>,
    ) -> hworks::TestResponse<hworks::serde_json::Value> {
        let mut request = self.app.request(method, path);
        request = request.header("authorization", format!("Bearer {}", self.token));
        if let Some(org) = org {
            request = request.header("x-org-id", org);
        }
        request.send().await
    }

    async fn get(&self, path: &str, org: Option<&str>) -> (StatusCode, String) {
        let answer = self.send(Method::GET, path, org).await;
        (answer.status(), answer.text())
    }
}

fn members() -> Members {
    let members = Members::default();
    members.add("ann", "1", "owner");
    members.add("ann", "2", "viewer");
    members
}

#[tokio::test]
async fn the_role_in_the_active_organisation_counts_for_the_access_rules() {
    let app = TestApp::new(app(&members()).caller_processor::<ActiveOrg>()).await;
    let ann = Client::new(&app, Principal::new("ann"));
    let settle = async |org| ann.send(Method::POST, "/settle", org).await.status();
    assert_eq!(settle(Some("1")).await, 204);
    assert_eq!(settle(Some("2")).await, 403);
    assert_eq!(settle(None).await, 403);
    assert_eq!(settle(Some("3")).await, 403);
}

// Both requests are of one user with one token, so without the claim they would be one to the
// output cache.
#[tokio::test]
async fn a_stored_answer_does_not_follow_a_user_into_another_organisation() {
    let app = TestApp::new(app(&members()).caller_processor::<ActiveOrg>()).await;
    let ann = Client::new(&app, Principal::new("ann"));
    let first = ann.get("/report", Some("1")).await;
    assert_eq!(first, (StatusCode::OK, "\"1 run 1\"".to_owned()));
    assert_eq!(ann.get("/report", Some("1")).await, first);
    let other = ann.get("/report", Some("2")).await;
    assert_eq!(other, (StatusCode::OK, "\"2 run 2\"".to_owned()));
    assert_eq!(ann.get("/report", Some("1")).await, first);
}

#[tokio::test]
async fn it_runs_for_whoever_is_signed_in_and_for_no_one_else() {
    let app = TestApp::new(app(&members()).caller_processor::<ActiveOrg>()).await;
    let nobody = app.request(Method::GET, "/who").header("x-org-id", "9");
    let nobody = nobody.send().await;
    assert_eq!(nobody.status(), 200);
    assert_eq!(nobody.text(), "null");

    let ann = Client::new(&app, Principal::new("ann").role("staff"));
    let known = ann.send(Method::GET, "/who", Some("2")).await;
    assert_eq!(
        known.json(),
        json!({"id": "ann", "roles": ["staff", "viewer"], "org": "2"})
    );
    // An error is not taken for a caller who is not signed in.
    assert_eq!(ann.get("/who", Some("9")).await.0, 403);
}

#[tokio::test]
async fn the_principal_of_as_user_is_taken_as_given() {
    let app = TestApp::new(app(&members()).caller_processor::<ActiveOrg>()).await;
    let given = app.as_user(Principal::new("bob").role("owner").claim("org", "7"));
    let request = given.request(Method::GET, "/report");
    let report = request.header("x-org-id", "1").send().await;
    assert_eq!(report.text(), "\"7 run 1\"");
    assert_eq!(given.call::<Settle>(()).await.status(), 204);
}

#[processor]
struct Trusted;

impl CallerProcessor for Trusted {
    async fn run(&self, who: Principal, ctx: CallerContext<'_>) -> Result<Principal> {
        let by_owner = who.has_role("owner") && ctx.endpoint().path == "/who";
        Ok(if by_owner { who.role("trusted") } else { who })
    }
}

#[processor]
struct Impostor;

impl CallerProcessor for Impostor {
    async fn run(&self, _: Principal, _: CallerContext<'_>) -> Result<Principal> {
        Ok(Principal::new("root"))
    }
}

#[tokio::test]
async fn several_run_in_the_order_added_and_none_may_change_whose_request_it_is() {
    let both = app(&members())
        .caller_processor::<ActiveOrg>()
        .caller_processor::<Trusted>();
    let both = TestApp::new(both).await;
    let ann = Client::new(&both, Principal::new("ann"));
    let who = ann.send(Method::GET, "/who", Some("1")).await;
    assert_eq!(who.json()["roles"], json!(["owner", "trusted"]));

    let app = TestApp::new(app(&members()).caller_processor::<Impostor>()).await;
    let ann = Client::new(&app, Principal::new("ann"));
    assert_eq!(ann.get("/who", None).await.0, 500);
}

#[tokio::test]
async fn caches_and_browsers_are_told_of_the_header() {
    let cors = hworks::Cors::new().allow_origin("https://app.example.com");
    let app = app(&members())
        .cors(cors)
        .openapi("Reports", "1")
        .caller_processor::<ActiveOrg>();
    let app = TestApp::new(app).await;
    let ann = Client::new(&app, Principal::new("ann"));
    let report = ann.send(Method::GET, "/report", Some("1")).await;
    let vary: Vec<&str> = report
        .headers()
        .get_all("vary")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert!(vary.contains(&"x-org-id"), "{vary:?}");

    let preflight = app
        .request(Method::OPTIONS, "/report")
        .header("origin", "https://app.example.com")
        .header("access-control-request-method", "GET")
        .header("access-control-request-headers", "x-org-id")
        .send()
        .await;
    let allowed = &preflight.headers()["access-control-allow-headers"];
    assert!(allowed.to_str().unwrap().contains("x-org-id"));

    let document = app.model().openapi_document(None).unwrap();
    let listed = json!([{
        "name": "x-org-id",
        "in": "header",
        "required": false,
        "schema": { "type": "string" },
        "x-hworks-caller": true,
    }]);
    assert_eq!(document["paths"]["/report"]["get"]["parameters"], listed);
    // No credentials go there, so there is no caller to complete.
    assert!(document["paths"]["/who"]["get"].get("parameters").is_none());
}

// It may read anything, and a cache cannot be told what.
#[tokio::test]
async fn an_answer_is_not_reused_when_the_header_is_not_named() {
    let app = TestApp::new(
        app(&members())
            .caller_processor::<ActiveOrg>()
            .caller_processor::<Trusted>(),
    )
    .await;
    let ann = Client::new(&app, Principal::new("ann"));
    let report = ann.send(Method::GET, "/report", Some("1")).await;
    assert_eq!(report.headers()["vary"], "*");
}

#[service]
struct Missing {
    _runs: Unregistered,
}

#[derive(Clone)]
struct Unregistered;

#[processor]
struct Needy {
    _who: Option<Principal>,
    _notes: RequestState<Vec<u8>>,
    _missing: Missing,
}

impl CallerProcessor for Needy {
    async fn run(&self, who: Principal, _: CallerContext<'_>) -> Result<Principal> {
        Ok(who)
    }
}

#[test]
fn what_it_cannot_have_stops_startup() {
    let problems = |app: App| app.assemble().problems().join("\n");
    let told = problems(app(&members()).caller_processor::<Needy>());
    for part in [
        "`Needy` says who the caller is, so there is nothing yet for its field `_who`, a \
         `Option<Principal>`",
        "nothing yet for its field `_notes`, a `RequestState<Vec<u8>>`",
        "`Missing`: nothing provides `Unregistered` for the field `_runs`",
    ] {
        assert!(told.contains(part), "{told}");
    }

    let nobody = App::new()
        .without_discovery()
        .endpoint::<Who>()
        .caller_processor::<Trusted>();
    let told = problems(nobody);
    assert!(
        told.contains("`Trusted` is a caller processor, but nobody can sign in"),
        "{told}"
    );
}

#[cfg(feature = "sqlite")]
mod with_accounts {
    use super::*;

    mod account {
        use hworks::sea_orm;
        use hworks::sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "account")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            #[sea_orm(unique)]
            pub email: String,
            pub password_hash: Option<hworks::PasswordHash>,
            pub role: String,
            pub disabled: bool,
        }

        impl ActiveModelBehavior for ActiveModel {}

        impl hworks::UserEntity for Entity {
            const EMAIL: Column = Column::Email;
            const PASSWORD_HASH: Column = Column::PasswordHash;
            const ROLE: Column = Column::Role;
            const DISABLED: Column = Column::Disabled;
        }
    }

    // The organisation a token was made for, looked up anew: the user may have left it since.
    #[processor]
    struct OrgOfToken {
        members: Members,
    }

    impl CallerProcessor for OrgOfToken {
        const HEADER: &'static str = "authorization";

        async fn run(&self, who: Principal, ctx: CallerContext<'_>) -> Result<Principal> {
            assert_eq!(who.claim_value("org"), None, "not from the account");
            let org = ctx.credential().claim_value("org");
            let Some(org) = org.as_ref().and_then(|org| org.as_str()) else {
                return Ok(who);
            };
            Ok(match self.members.role(who.id(), org) {
                Some(role) => who.claim("org", org).role(role),
                None => who,
            })
        }
    }

    #[tokio::test]
    async fn the_claims_that_an_account_leaves_out_are_still_there_to_read() {
        let members = Members::default();
        let app = app(&members)
            .database("sqlite::memory:")
            .sync_schema("caller_processor::with_accounts::account")
            .users::<account::Entity>()
            .caller_processor::<OrgOfToken>();
        let app = TestApp::new(app).await;
        let db = app.service::<Db>();
        let row = account::ActiveModel {
            email: Set("ann@example.com".into()),
            password_hash: Set(None),
            role: Set("member".into()),
            disabled: Set(false),
            ..Default::default()
        };
        let ann = row.insert(&db).await.unwrap();
        members.add(&ann.id.to_string(), "1", "owner");

        let token = Principal::new(ann.id).role("admin").claim("org", "1");
        let client = Client::new(&app, token);
        let who = client.send(Method::GET, "/who", None).await.json();
        assert_eq!(who["roles"], json!(["member", "owner"]));
        assert_eq!(who["org"], "1");

        members.0.lock().unwrap().clear();
        let who = client.send(Method::GET, "/who", None).await.json();
        assert_eq!(who["roles"], json!(["member"]));

        let mut gone = ann.into_active_model();
        gone.disabled = Set(true);
        gone.update(&db).await.unwrap();
        assert_eq!(client.get("/report", None).await.0, 401);
    }
}
