#![forbid(unsafe_code)]

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::stream;
use hworks::axum::body::Body;
use hworks::http::{Method, Request};
use hworks::prelude::*;
use hworks::serde_json::{Value, json};
use hworks::{Authenticator, Env, RequestHead, SignInScheme, TestResponse};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use tower::ServiceExt;

const SECRET: &str = "a-test-secret-that-is-long-enough-for-hs256";

#[response]
pub struct Who {
    pub id: Option<String>,
    pub roles: Vec<String>,
    pub team: Option<Value>,
}

fn who(principal: Option<&Principal>) -> Who {
    Who {
        id: principal.map(|p| p.id().to_owned()),
        roles: principal.map(|p| p.roles().to_vec()).unwrap_or_default(),
        team: principal.and_then(|p| p.claim_value("team")),
    }
}

#[endpoint]
pub struct Me {
    user: Principal,
}

impl Endpoint for Me {
    type Request = ();
    type Response = Who;

    fn configure(c: &mut Config<Self>) {
        c.get("/me");
    }

    async fn handle(&self, _: ()) -> Result<Who> {
        Ok(who(Some(&self.user)))
    }
}

#[endpoint]
pub struct Open {
    user: Option<Principal>,
}

impl Endpoint for Open {
    type Request = ();
    type Response = Who;

    fn configure(c: &mut Config<Self>) {
        c.get("/open").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<Who> {
        Ok(who(self.user.as_ref()))
    }
}

macro_rules! guarded {
    ($($name:ident at $path:literal: |$c:ident| $rules:expr;)*) => {
        $(
            #[endpoint]
            pub struct $name;

            impl Endpoint for $name {
                type Request = ();
                type Response = NoContent;

                fn configure($c: &mut Config<Self>) {
                    $c.get($path);
                    $rules;
                }

                async fn handle(&self, _: ()) -> Result<NoContent> {
                    Ok(NoContent)
                }
            }
        )*
    };
}

guarded!(
    Staff at "/staff": |c| c.roles(["admin", "staff"]);
    Writers at "/writers": |c| c.permissions(["write", "publish"]);
    Adults at "/adults": |c| c.policy(|user| {
        user.claim_value("age").and_then(|age| age.as_u64()).is_some_and(|age| age >= 18)
    });
    Everything at "/everything": |c| c
        .roles(["admin"])
        .permissions(["write"])
        .policy(|user| user.id().starts_with('a'))
        .policy(|user| user.id().ends_with('z'));
);

#[request]
pub struct LoginRequest {
    pub user: String,
}

#[response]
pub struct Token {
    pub token: String,
}

#[endpoint]
pub struct Login {
    jwt: Jwt,
}

impl Endpoint for Login {
    type Request = LoginRequest;
    type Response = Token;

    fn configure(c: &mut Config<Self>) {
        c.post("/login").allow_anonymous();
    }

    async fn handle(&self, req: LoginRequest) -> Result<Token> {
        if req.user == "nobody" {
            return Err(ApiError::unauthorized());
        }
        let principal = Principal::new(req.user).role("admin").claim("team", "core");
        Ok(Token {
            token: self.jwt.issue(&principal, Duration::from_secs(60))?,
        })
    }
}

async fn app() -> TestApp {
    TestApp::new(App::new().jwt(Jwt::hs256(SECRET))).await
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn sign(algorithm: Algorithm, secret: &str, claims: &Value) -> String {
    let key = EncodingKey::from_secret(secret.as_bytes()).unwrap();
    jsonwebtoken::encode(&Header::new(algorithm), claims, &key).unwrap()
}

async fn get(app: &TestApp, path: &str, authorization: &str) -> TestResponse<Value> {
    app.request(Method::GET, path)
        .header("authorization", authorization)
        .send()
        .await
}

#[tokio::test]
async fn an_endpoint_without_access_settings_requires_sign_in() {
    let app = app().await;
    let res = app.request(Method::GET, "/me").send().await;
    assert_eq!(res.status(), 401);
    assert_eq!(res.header("www-authenticate"), Some("Bearer"));
    assert_eq!(res.header("content-type"), Some("application/problem+json"));
    assert_eq!(res.json()["title"], "Unauthorized");

    let res = app
        .as_user(
            Principal::new("u1")
                .role("admin")
                .claim("team", json!({"name": "core"})),
        )
        .call::<Me>(())
        .await;
    assert_eq!(res.status(), 200);
    let body = res.body();
    assert_eq!(body.id.as_deref(), Some("u1"));
    assert_eq!(body.roles, ["admin"]);
    assert_eq!(body.team, Some(json!({"name": "core"})));
}

#[tokio::test]
async fn bad_tokens_are_refused_and_ignored_on_anonymous_endpoints() {
    let app = app().await;
    let good = json!({"sub": "u1", "exp": now() + 600});
    let good_token = sign(Algorithm::HS256, SECRET, &good);
    assert_eq!(
        get(&app, "/me", &format!("Bearer {good_token}"))
            .await
            .status(),
        200
    );
    assert_eq!(
        get(&app, "/me", &format!("bearer {good_token}"))
            .await
            .status(),
        200
    );

    let unsigned = "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.\
                    eyJzdWIiOiJ1MSIsImV4cCI6OTk5OTk5OTk5OX0.";
    let tampered = {
        let mut parts: Vec<&str> = good_token.split('.').collect();
        parts[1] = "eyJzdWIiOiJ1MSIsImV4cCI6OTk5OTk5OTk5OX0";
        parts.join(".")
    };
    let bad = [
        (
            "another secret",
            sign(
                Algorithm::HS256,
                "another-secret-of-the-same-length-000",
                &good,
            ),
        ),
        ("HS512", sign(Algorithm::HS512, SECRET, &good)),
        (
            "expired",
            sign(
                Algorithm::HS256,
                SECRET,
                &json!({"sub": "u1", "exp": now() - 600}),
            ),
        ),
        (
            "no expiry",
            sign(Algorithm::HS256, SECRET, &json!({"sub": "u1"})),
        ),
        (
            "not yet valid",
            sign(
                Algorithm::HS256,
                SECRET,
                &json!({"sub": "u1", "exp": now() + 600, "nbf": now() + 500}),
            ),
        ),
        (
            "no subject",
            sign(Algorithm::HS256, SECRET, &json!({"exp": now() + 600})),
        ),
        (
            "a subject that is not text",
            sign(
                Algorithm::HS256,
                SECRET,
                &json!({"sub": 1, "exp": now() + 600}),
            ),
        ),
        (
            "roles that are not text",
            sign(
                Algorithm::HS256,
                SECRET,
                &json!({"sub": "u1", "exp": now() + 600, "roles": [1]}),
            ),
        ),
        ("unsigned", unsigned.to_owned()),
        ("a changed payload", tampered),
        ("nonsense", "a.b.c".to_owned()),
    ];
    for (what, token) in &bad {
        let res = get(&app, "/me", &format!("Bearer {token}")).await;
        assert_eq!(res.status(), 401, "{what}");
        assert_eq!(res.header("www-authenticate"), Some("Bearer"), "{what}");
        let res = get(&app, "/open", &format!("Bearer {token}")).await;
        assert_eq!(res.status(), 200, "{what}");
        assert_eq!(res.json()["id"], Value::Null, "{what}");
    }

    for authorization in ["Basic dTpw", "Bearer", good_token.as_str()] {
        assert_eq!(
            get(&app, "/me", authorization).await.status(),
            401,
            "{authorization}"
        );
    }
    let twice = app
        .request(Method::GET, "/me")
        .header("authorization", format!("Bearer {good_token}"))
        .header("authorization", format!("Bearer {good_token}"))
        .send()
        .await;
    assert_eq!(twice.status(), 401);
}

#[tokio::test]
async fn roles_may_be_one_string() {
    let app = app().await;
    let claims = json!({"sub": "u1", "exp": now() + 600, "roles": "staff"});
    let token = sign(Algorithm::HS256, SECRET, &claims);
    let res = get(&app, "/staff", &format!("Bearer {token}")).await;
    assert_eq!(res.status(), 204);
}

#[tokio::test]
async fn any_listed_role_or_permission_is_enough() {
    let app = app().await;
    let status = async |path: &str, user: Principal| {
        app.as_user(user)
            .request(Method::GET, path)
            .send()
            .await
            .status()
            .as_u16()
    };
    assert_eq!(
        status("/staff", Principal::new("u").role("admin")).await,
        204
    );
    assert_eq!(
        status("/staff", Principal::new("u").role("staff")).await,
        204
    );
    assert_eq!(
        status("/staff", Principal::new("u").role("guest")).await,
        403
    );
    assert_eq!(
        status("/staff", Principal::new("u").permission("admin")).await,
        403
    );
    assert_eq!(
        status("/writers", Principal::new("u").permission("write")).await,
        204
    );
    assert_eq!(
        status("/writers", Principal::new("u").permission("publish")).await,
        204
    );
    assert_eq!(
        status("/writers", Principal::new("u").permission("read")).await,
        403
    );
    assert_eq!(
        status("/adults", Principal::new("u").claim("age", 18)).await,
        204
    );
    assert_eq!(
        status("/adults", Principal::new("u").claim("age", 17)).await,
        403
    );
    assert_eq!(status("/adults", Principal::new("u")).await, 403);
}

#[tokio::test]
async fn every_access_setting_must_pass() {
    let app = app().await;
    let full = |id: &str| Principal::new(id).role("admin").permission("write");
    let cases = [
        (full("a-z"), 204),
        (full("a-b"), 403),
        (full("b-z"), 403),
        (Principal::new("a-z").role("admin"), 403),
        (Principal::new("a-z").permission("write"), 403),
    ];
    for (user, expected) in cases {
        let res = app.as_user(user.clone()).call::<Everything>(()).await;
        assert_eq!(res.status(), expected, "{user:?}");
    }
    let res = app.as_user(Principal::new("u")).call::<Staff>(()).await;
    assert_eq!(res.problem().title, "Forbidden");
    assert_eq!(res.header("www-authenticate"), None);
}

#[tokio::test]
async fn a_claim_cannot_grant_a_role() {
    let app = app().await;
    let user = Principal::new("u")
        .claim("roles", ["admin"])
        .claim("permissions", ["write"])
        .claim("sub", "root");
    assert_eq!(
        app.as_user(user.clone()).call::<Staff>(()).await.status(),
        403
    );
    let res = app.as_user(user).call::<Me>(()).await;
    assert_eq!(res.body().id.as_deref(), Some("u"));
}

#[tokio::test]
async fn an_endpoint_issues_tokens_that_the_application_accepts() {
    let app = app().await;
    let res = app.call::<Login>(LoginRequest { user: "ann".into() }).await;
    let token = res.body().token;
    let res = get(&app, "/me", &format!("Bearer {token}")).await;
    assert_eq!(res.status(), 200);
    assert_eq!(
        res.json(),
        json!({"id": "ann", "roles": ["admin"], "team": "core"})
    );

    let jwt = app.services().get::<Jwt>().unwrap();
    assert_eq!(jwt.verify(&token).unwrap().id(), "ann");
    let res = app
        .call::<Login>(LoginRequest {
            user: "nobody".into(),
        })
        .await;
    assert_eq!(res.status(), 401);
}

struct ApiKeys;

impl Authenticator for ApiKeys {
    fn scheme(&self) -> SignInScheme {
        SignInScheme::Custom("api-key".into())
    }

    fn applies(&self, head: &RequestHead) -> bool {
        head.headers.contains_key("x-api-key")
    }

    async fn authenticate(&self, head: &RequestHead) -> Result<Option<Principal>> {
        match head.headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
            Some("good") => Ok(Some(Principal::new("machine").role("admin"))),
            Some("down") => Err(ApiError::internal(
                "the key store at 10.0.0.1 is unreachable",
            )),
            _ => Ok(None),
        }
    }
}

#[tokio::test]
async fn the_first_authenticator_that_applies_decides() {
    let app = TestApp::new(App::new().jwt(Jwt::hs256(SECRET)).authenticator(ApiKeys)).await;
    let key = async |key: &str, path: &str| {
        app.request(Method::GET, path)
            .header("x-api-key", key)
            .send()
            .await
    };
    assert_eq!(key("good", "/me").await.json()["id"], "machine");
    assert_eq!(key("bad", "/me").await.status(), 401);
    assert_eq!(key("bad", "/open").await.status(), 200);

    let token = sign(
        Algorithm::HS256,
        SECRET,
        &json!({"sub": "u1", "exp": now() + 600}),
    );
    let res = app
        .request(Method::GET, "/me")
        .header("authorization", "Bearer broken")
        .header("x-api-key", "good")
        .send()
        .await;
    assert_eq!(
        res.status(),
        401,
        "a bad token is not rescued by the next authenticator"
    );
    let res = app
        .request(Method::GET, "/me")
        .header("authorization", format!("Bearer {token}"))
        .header("x-api-key", "good")
        .send()
        .await;
    assert_eq!(res.json()["id"], "u1");

    for path in ["/me", "/open"] {
        let res = key("down", path).await;
        assert_eq!(res.status(), 500, "a failed check fails closed on {path}");
        assert!(!res.text().contains("10.0.0.1"));
    }
}

#[tokio::test]
async fn sign_in_can_work_without_tokens() {
    let app = App::new()
        .without_discovery()
        .endpoint::<Me>()
        .authenticator(ApiKeys);
    let app = TestApp::new(app).await;
    let res = app.request(Method::GET, "/me").send().await;
    assert_eq!(res.status(), 401);
    assert_eq!(res.header("www-authenticate"), None);
    let res = app
        .request(Method::GET, "/me")
        .header("x-api-key", "good")
        .send()
        .await;
    assert_eq!(res.status(), 200);
}

struct Challenging(&'static str);

impl Authenticator for Challenging {
    fn scheme(&self) -> SignInScheme {
        SignInScheme::Custom("shop-key".into())
    }

    fn applies(&self, _: &RequestHead) -> bool {
        false
    }

    async fn authenticate(&self, _: &RequestHead) -> Result<Option<Principal>> {
        Ok(None)
    }

    fn challenge(&self) -> Option<&'static str> {
        Some(self.0)
    }
}

#[tokio::test]
async fn a_challenge_is_sent_with_a_401_and_checked_at_start() {
    let app = |challenge| {
        App::new()
            .without_discovery()
            .endpoint::<Me>()
            .jwt(Jwt::hs256(SECRET))
            .authenticator(Challenging(challenge))
    };
    let test = TestApp::new(app("Key realm=\"shop\"")).await;
    let res = test.request(Method::GET, "/me").send().await;
    assert_eq!(res.status(), 401);
    let sent: Vec<_> = res.headers().get_all("www-authenticate").iter().collect();
    assert_eq!(sent, ["Bearer", "Key realm=\"shop\""]);

    for wrong in ["Key realm=\"caf\u{e9}\"", "Key\r\nset-cookie: a=b"] {
        let error = app(wrong).into_router().await.err().unwrap();
        assert_eq!(
            error.problems(),
            [format!(
                "App::authenticator: the challenge {wrong:?} of `Custom(\"shop-key\")` cannot be \
                 sent in a header: use printable ASCII characters only"
            )]
        );
    }
}

#[tokio::test]
async fn secrets_are_read_at_start_and_never_printed() {
    let plain = Jwt::hs256(SECRET);
    assert_eq!(format!("{plain:?}"), "Jwt(..)");
    let setting = hworks::Setting::from(SECRET);
    assert!(!format!("{setting:?}").contains(SECRET));
    assert!(!format!("{:?}", Principal::new("u").claim("api_key", SECRET)).contains(SECRET));

    let from_environment = Jwt::hs256(Env("HWORKS_ACCESS_TEST_UNSET").or(SECRET));
    let app = TestApp::new(App::new().jwt(from_environment)).await;
    let res = app.as_user(Principal::new("u1")).call::<Me>(()).await;
    assert_eq!(res.status(), 200);
    let token = sign(
        Algorithm::HS256,
        SECRET,
        &json!({"sub": "u1", "exp": now() + 600}),
    );
    assert_eq!(
        get(&app, "/me", &format!("Bearer {token}")).await.status(),
        200
    );
    assert!(!format!("{:?}", app.services()).contains(SECRET));
}

#[tokio::test]
async fn an_authorization_header_is_for_the_token_alone() {
    let app = TestApp::new(App::new().jwt(Jwt::hs256(SECRET)).authenticator(ApiKeys)).await;
    for authorization in ["Basic dTpw", "ApiKey good", "Bearer", ""] {
        let send = async |path: &str| {
            app.request(Method::GET, path)
                .header("authorization", authorization)
                .header("x-api-key", "good")
                .send()
                .await
        };
        assert_eq!(send("/me").await.status(), 401, "{authorization:?}");
        let open = send("/open").await;
        assert_eq!(open.status(), 200, "{authorization:?}");
        assert_eq!(open.json()["id"], Value::Null, "{authorization:?}");
    }
}

#[tokio::test]
async fn token_times_have_no_leeway() {
    let app = app().await;
    for claims in [
        json!({"sub": "u1", "exp": now() - 2}),
        json!({"sub": "u1", "exp": now() + 600, "nbf": now() + 30}),
    ] {
        let token = sign(Algorithm::HS256, SECRET, &claims);
        let res = get(&app, "/me", &format!("Bearer {token}")).await;
        assert_eq!(res.status(), 401, "{claims}");
    }
}

#[request]
pub struct Note {
    pub text: String,
}

#[endpoint]
pub struct SaveNote;

impl Endpoint for SaveNote {
    type Request = Note;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/notes").roles(["editor"]);
    }

    async fn handle(&self, _: Note) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[tokio::test]
async fn the_body_is_read_only_after_sign_in_and_the_access_check() {
    let app = app().await;
    let jwt = app.services().get::<Jwt>().unwrap();
    let send = async |user: Option<Principal>| {
        let read = Arc::new(AtomicBool::new(false));
        let seen = read.clone();
        let body = Body::from_stream(stream::once(async move {
            seen.store(true, Ordering::SeqCst);
            Ok::<_, Infallible>(r#"{"text":"hi"}"#)
        }));
        let mut request = Request::post("/notes").header("content-type", "application/json");
        if let Some(user) = user {
            let token = jwt.issue(&user, Duration::from_secs(60)).unwrap();
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let request = request.body(body).unwrap();
        let response = app.router().oneshot(request).await.unwrap();
        (response.status().as_u16(), read.load(Ordering::SeqCst))
    };
    assert_eq!(send(None).await, (401, false));
    assert_eq!(send(Some(Principal::new("reader"))).await, (403, false));
    let editor = Principal::new("writer").role("editor");
    assert_eq!(send(Some(editor)).await, (204, true));
}

const MINUTE: Duration = Duration::from_secs(60);

fn signed(extra: Value) -> String {
    let mut claims = json!({"sub": "u1", "exp": now() + 600});
    let extra = extra.as_object().unwrap().clone();
    claims.as_object_mut().unwrap().extend(extra);
    format!("Bearer {}", sign(Algorithm::HS256, SECRET, &claims))
}

#[tokio::test]
async fn a_principal_never_writes_the_audience_or_issuer_of_its_token() {
    let principal = Principal::new("u1")
        .claim("aud", "elsewhere")
        .claim("iss", "someone");

    // The application's own token is accepted.
    let app = app().await;
    let res = app.as_user(principal.clone()).call::<Me>(()).await;
    assert_eq!(res.status(), 200);
    let jwt = app.services().get::<Jwt>().unwrap();
    let issued = jwt.verify(&jwt.issue(&principal, MINUTE).unwrap()).unwrap();
    assert_eq!(issued.claim_value("aud"), None);
    assert_eq!(issued.claim_value("iss"), None);

    let jwt = Jwt::hs256(SECRET).audience("api").issuer("shop");
    let issued = jwt.verify(&jwt.issue(&principal, MINUTE).unwrap()).unwrap();
    assert_eq!(issued.claim_value("aud"), Some(json!("api")));
    assert_eq!(issued.claim_value("iss"), Some(json!("shop")));
}

#[tokio::test]
async fn a_configured_audience_and_issuer_must_match() {
    let unset = Env("HWORKS_ACCESS_TEST_UNSET");
    let jwt = Jwt::hs256(SECRET)
        .audience(unset.or("api"))
        .issuer(unset.or("shop"));
    assert!(
        jwt.issue(&Principal::new("u1"), MINUTE).is_err(),
        "not read"
    );

    let app = TestApp::new(App::new().jwt(jwt)).await;
    let res = app.as_user(Principal::new("u1")).call::<Me>(()).await;
    assert_eq!(res.status(), 200);
    for (extra, status) in [
        (json!({"aud": "api", "iss": "shop"}), 200),
        (json!({"aud": ["other", "api"], "iss": "shop"}), 200),
        (json!({"aud": "other", "iss": "shop"}), 401),
        (json!({"aud": "api", "iss": "other"}), 401),
        (json!({"iss": "shop"}), 401),
        (json!({"aud": "api"}), 401),
    ] {
        let res = get(&app, "/me", &signed(extra.clone())).await;
        assert_eq!(res.status(), status, "{extra}");
    }

    let missing = App::new().jwt(Jwt::hs256(SECRET).audience(unset));
    let error = missing.into_router().await.unwrap_err();
    // The audience is no secret, so a fallback is suggested.
    let problem = "App::jwt: the environment variable `HWORKS_ACCESS_TEST_UNSET` is not set: set \
                   it, or give a fallback with Env(\"HWORKS_ACCESS_TEST_UNSET\").or(\"..\")";
    assert_eq!(error.problems(), [problem]);
}

#[tokio::test]
async fn a_token_for_an_audience_is_refused_when_none_is_configured() {
    let app = app().await;
    let res = get(&app, "/me", &signed(json!({"aud": "api"}))).await;
    assert_eq!(res.status(), 401);
    let res = get(&app, "/me", &signed(json!({"iss": "anyone"}))).await;
    assert_eq!(res.status(), 200);
}

#[endpoint]
pub struct Ledger;

impl Endpoint for Ledger {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/ledger")
            .roles(["staff"])
            .roles(["auditor", "owner"])
            .permissions(["read"])
            .permissions(["export", "read"]);
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[tokio::test]
async fn every_call_to_roles_and_permissions_is_a_rule_of_its_own() {
    let app = app().await;
    let user = |roles: &[&str], permission: &str| {
        let user = Principal::new("u1").permission(permission);
        roles.iter().fold(user, |user, role| user.role(*role))
    };
    for (roles, permission, status) in [
        (["staff", "auditor"], "read", 204),
        (["staff", "owner"], "read", 204),
        (["staff", "guest"], "read", 403),
        (["auditor", "owner"], "read", 403),
        (["staff", "auditor"], "export", 403),
    ] {
        let res = app
            .as_user(user(&roles, permission))
            .call::<Ledger>(())
            .await;
        assert_eq!(res.status(), status, "{roles:?} {permission}");
    }

    let meta = app.model().endpoints().iter().find(|e| e.name == "Ledger");
    let access = &meta.unwrap().access;
    assert_eq!(
        access.role_rules(),
        [vec!["staff"], vec!["auditor", "owner"]]
    );
    assert_eq!(access.permission_rules().len(), 2);
    assert_eq!(access.roles().unwrap(), ["staff", "auditor", "owner"]);
    assert_eq!(access.permissions().unwrap(), ["read", "export"]);
    assert_eq!(
        access.describe(),
        "roles: staff; roles: auditor, owner; permissions: read; permissions: export, read"
    );
}
