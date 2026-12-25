#![forbid(unsafe_code)]

use std::time::Duration;

use hworks::http::{Method, StatusCode};
use hworks::prelude::*;
use hworks::schemars::SchemaGenerator;
use hworks::serde_json::{Value, json};
use hworks::{Env, Respond, SignInScheme, TestResponse};

const KEY: &str = "a-test-cookie-key-of-at-least-32-bytes";
const SECRET: &str = "a-test-secret-that-is-long-enough-for-hs256";
const NAME: &str = "__Host-hworks-auth";
// Made once with `KEY` and a lifetime of a hundred years.
const OLD_COOKIE: &str = "__Host-hworks-auth=KAOdaxOTEAS3ART8Mm2rch8-K7ln-0Q_BHpjJHpHEpwPzQU-\
    wCLrpqWwvk-7dw1WoNkhFb5YmrmrdJX9nPBb7E1EISESKxhicC7NZzfiTqCQaYx1bg0zffm9y6YpiQaP0iBoi7emqQTU\
    F8uSlXZhigGGvQKEeAFMCvRqnmN7Yr5fXW9MB0Dl23P95MVmJ_P5teL3V0sq";

#[request]
pub struct LoginRequest {
    pub user: String,
    #[serde(default)]
    pub padding: usize,
}

#[response]
pub struct Welcome {
    pub name: String,
}

#[endpoint]
pub struct Login {
    cookies: CookieAuth,
}

impl Endpoint for Login {
    type Request = LoginRequest;
    type Response = SignedIn<Welcome>;

    fn configure(c: &mut Config<Self>) {
        c.post("/login").allow_anonymous();
    }

    async fn handle(&self, req: LoginRequest) -> Result<SignedIn<Welcome>> {
        let mut who = Principal::new(&req.user)
            .role("admin")
            .role("staff")
            .permission("write")
            .claim("email", "ann@example.test")
            .claim("age", 30)
            .claim("team", json!({"name": "core"}));
        if req.padding > 0 {
            who = who.claim("padding", "x".repeat(req.padding));
        }
        Ok(self.cookies.sign_in(&who, Welcome { name: req.user }))
    }
}

#[endpoint]
pub struct Logout {
    cookies: CookieAuth,
}

impl Endpoint for Logout {
    type Request = ();
    type Response = SignedOut;

    fn configure(c: &mut Config<Self>) {
        c.post("/logout");
    }

    async fn handle(&self, _: ()) -> Result<SignedOut> {
        Ok(self.cookies.sign_out())
    }
}

#[request]
pub struct Claims {
    #[claim("email")]
    pub email: String,
    #[claim("age")]
    pub age: u32,
}

#[response]
pub struct Who {
    pub id: String,
    pub roles: Vec<String>,
    pub permissions: Vec<String>,
    pub team: Option<Value>,
    pub email: String,
    pub age: u32,
}

#[endpoint]
pub struct Me {
    user: Principal,
}

impl Endpoint for Me {
    type Request = Claims;
    type Response = Who;

    fn configure(c: &mut Config<Self>) {
        c.get("/me");
    }

    async fn handle(&self, req: Claims) -> Result<Who> {
        Ok(Who {
            id: self.user.id().to_owned(),
            roles: self.user.roles().to_vec(),
            permissions: self.user.permissions().to_vec(),
            team: self.user.claim_value("team"),
            email: req.email,
            age: req.age,
        })
    }
}

#[endpoint]
pub struct Open {
    user: Option<Principal>,
}

impl Endpoint for Open {
    type Request = ();
    type Response = Option<String>;

    fn configure(c: &mut Config<Self>) {
        c.get("/open").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<Option<String>> {
        Ok(self.user.as_ref().map(|user| user.id().to_owned()))
    }
}

#[request]
pub struct Credentials {
    #[header("cookie")]
    pub cookie: Option<String>,
    #[header("authorization")]
    pub authorization: Option<String>,
}

#[endpoint]
pub struct Echo;

impl Endpoint for Echo {
    type Request = Credentials;
    type Response = Vec<Option<String>>;

    fn configure(c: &mut Config<Self>) {
        c.get("/echo");
    }

    async fn handle(&self, req: Credentials) -> Result<Vec<Option<String>>> {
        Ok(vec![req.cookie, req.authorization])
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
    Staff at "/staff": |c| c.roles(["staff"]);
    Writers at "/writers": |c| c.permissions(["write"]);
    Adults at "/adults": |c| c.policy(|user| {
        user.claim_value("age").and_then(|age| age.as_u64()).is_some_and(|age| age >= 18)
    });
);

#[request]
pub struct Times {
    #[claim("iat")]
    pub iat: u64,
    #[claim("exp")]
    pub exp: u64,
}

#[endpoint]
pub struct Issued;

impl Endpoint for Issued {
    type Request = Times;
    type Response = (u64, u64);

    fn configure(c: &mut Config<Self>) {
        c.get("/issued");
    }

    async fn handle(&self, req: Times) -> Result<(u64, u64)> {
        Ok((req.iat, req.exp))
    }
}

fn cookies() -> CookieAuth {
    CookieAuth::new(KEY).valid_for(Duration::from_secs(600))
}

async fn app() -> TestApp {
    TestApp::new(App::new().cookie_auth(cookies())).await
}

fn set_cookie<T>(res: &TestResponse<T>) -> String {
    res.header("set-cookie")
        .expect("a Set-Cookie header")
        .to_owned()
}

// What a browser sends back: `name=value`.
async fn sign_in(app: &TestApp) -> String {
    let res = app
        .call::<Login>(LoginRequest {
            user: "ann".into(),
            padding: 0,
        })
        .await;
    assert_eq!(res.status(), 200);
    set_cookie(&res).split(';').next().unwrap().to_owned()
}

async fn get(app: &TestApp, path: &str, cookie: &str) -> TestResponse<Value> {
    app.request(Method::GET, path)
        .header("cookie", cookie)
        .send()
        .await
}

async fn assert_not_signed_in(app: &TestApp, cookie: &str, what: &str) {
    let res = get(app, "/me", cookie).await;
    assert_eq!(res.status(), 401, "{what}");
    assert_eq!(res.header("www-authenticate"), None, "{what}");
    let res = get(app, "/open", cookie).await;
    assert_eq!(res.status(), 200, "{what}");
    assert_eq!(res.json(), Value::Null, "{what}");
}

#[tokio::test]
async fn signing_in_sets_a_cookie_that_opens_protected_endpoints() {
    let app = app().await;
    let res = app
        .call::<Login>(LoginRequest {
            user: "ann".into(),
            padding: 0,
        })
        .await;
    assert_eq!(res.body().name, "ann");
    assert_eq!(res.header("content-type"), Some("application/json"));
    assert_eq!(res.header("cache-control"), Some("no-store"));

    let cookie = sign_in(&app).await;
    let res = get(&app, "/me", &cookie).await;
    assert_eq!(res.status(), 200);
    assert_eq!(
        res.json(),
        json!({
            "id": "ann",
            "roles": ["admin", "staff"],
            "permissions": ["write"],
            "team": {"name": "core"},
            "email": "ann@example.test",
            "age": 30,
        })
    );
    assert_eq!(get(&app, "/open", &cookie).await.json(), "ann");
}

#[tokio::test]
async fn the_cookie_is_found_among_other_cookies() {
    let app = app().await;
    let cookie = sign_in(&app).await;
    for header in [
        format!("theme=dark; {cookie}; a=b"),
        format!("name=Zoë;{cookie}"),
        format!("{NAME}=junk; {cookie}"),
    ] {
        assert_eq!(
            get(&app, "/me", &header).await.status(),
            200,
            "{header:.20}"
        );
    }
    let split = app
        .request(Method::GET, "/me")
        .header("cookie", "theme=dark")
        .header("cookie", &cookie)
        .send()
        .await;
    assert_eq!(split.status(), 200);
}

#[tokio::test]
async fn the_cookie_is_encrypted_and_never_the_same_twice() {
    let app = app().await;
    let first = sign_in(&app).await;
    let second = sign_in(&app).await;
    assert_ne!(first, second);
    for clear in ["ann", "admin", "example"] {
        assert!(!first.contains(clear), "{clear}");
    }
}

#[tokio::test]
async fn a_damaged_cookie_is_not_signed_in() {
    let app = app().await;
    let cookie = sign_in(&app).await;
    let start = NAME.len() + 1;
    for at in start..cookie.len() {
        let mut changed = cookie.clone();
        let other = if &cookie[at..=at] == "A" { "B" } else { "A" };
        changed.replace_range(at..=at, other);
        assert_eq!(
            get(&app, "/me", &changed).await.status(),
            401,
            "changed at {at}"
        );
    }
    let long = format!("{NAME}={}", "A".repeat(10_000));
    for (what, bad) in [
        ("cut short", &cookie[..cookie.len() - 4]),
        ("lengthened", &format!("{cookie}AAAA")),
        ("empty", &format!("{NAME}=")),
        ("too short for a nonce", &format!("{NAME}=AAAA")),
        ("not base64", &format!("{NAME}=!!!!")),
        ("far too long", &long),
        ("no cookie of ours", "theme=dark"),
    ] {
        assert_not_signed_in(&app, bad, what).await;
    }
}

#[tokio::test]
async fn a_cookie_made_with_another_key_is_not_signed_in() {
    let app = app().await;
    let other = CookieAuth::new("another-cookie-key-of-the-same-length-00")
        .valid_for(Duration::from_secs(600));
    let other = TestApp::new(App::new().cookie_auth(other)).await;
    assert_not_signed_in(&app, &sign_in(&other).await, "another key").await;
}

#[tokio::test]
async fn a_cookie_is_bound_to_its_name() {
    let insecure = TestApp::new(App::new().cookie_auth(cookies().insecure())).await;
    let cookie = sign_in(&insecure).await;
    assert_eq!(get(&insecure, "/me", &cookie).await.status(), 200);
    let renamed = format!("__Host-{cookie}");
    assert_not_signed_in(&app().await, &renamed, "renamed").await;
}

#[tokio::test]
async fn an_expired_cookie_is_not_signed_in() {
    let short = CookieAuth::new(KEY).valid_for(Duration::from_secs(2));
    let app = TestApp::new(App::new().cookie_auth(short)).await;
    let cookie = sign_in(&app).await;
    assert_eq!(get(&app, "/me", &cookie).await.status(), 200);
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert_not_signed_in(&app, &cookie, "expired").await;
}

#[tokio::test]
async fn the_cookie_has_safe_attributes() {
    let res = app()
        .await
        .call::<Login>(LoginRequest {
            user: "ann".into(),
            padding: 0,
        })
        .await;
    let cookie = set_cookie(&res);
    let (pair, attributes) = cookie.split_once("; ").unwrap();
    assert!(pair.starts_with("__Host-hworks-auth="), "{pair}");
    assert_eq!(
        attributes,
        "Path=/; HttpOnly; SameSite=Lax; Max-Age=600; Secure"
    );

    let insecure = TestApp::new(App::new().cookie_auth(cookies().insecure())).await;
    let res = insecure
        .call::<Login>(LoginRequest {
            user: "ann".into(),
            padding: 0,
        })
        .await;
    let cookie = set_cookie(&res);
    let (pair, attributes) = cookie.split_once("; ").unwrap();
    assert!(pair.starts_with("hworks-auth="), "{pair}");
    assert_eq!(attributes, "Path=/; HttpOnly; SameSite=Lax; Max-Age=600");
}

#[tokio::test]
async fn signing_out_clears_the_cookie() {
    let app = app().await;
    let cookie = sign_in(&app).await;
    let res = app
        .request(Method::POST, "/logout")
        .header("cookie", &cookie)
        .send()
        .await;
    assert_eq!(res.status(), 204);
    assert_eq!(res.bytes(), b"");
    assert_eq!(res.header("cache-control"), Some("no-store"));
    let cleared = set_cookie(&res);
    assert_eq!(
        cleared,
        "__Host-hworks-auth=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0; Secure"
    );
    assert_not_signed_in(&app, cleared.split(';').next().unwrap(), "signed out").await;

    let insecure = TestApp::new(App::new().cookie_auth(cookies().insecure())).await;
    let res = insecure
        .as_user(Principal::new("u"))
        .call::<Logout>(())
        .await;
    assert_eq!(
        set_cookie(&res),
        "hworks-auth=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0"
    );
}

#[tokio::test]
async fn roles_permissions_and_policies_apply() {
    let app = app().await;
    let cases = [
        ("/staff", Principal::new("u").role("staff"), 204),
        ("/staff", Principal::new("u").role("guest"), 403),
        ("/staff", Principal::new("u").claim("roles", ["staff"]), 403),
        ("/writers", Principal::new("u").permission("write"), 204),
        ("/writers", Principal::new("u").permission("read"), 403),
        ("/adults", Principal::new("u").claim("age", 18), 204),
        ("/adults", Principal::new("u").claim("age", 17), 403),
    ];
    for (path, user, expected) in cases {
        let res = app
            .as_user(user.clone())
            .request(Method::GET, path)
            .send()
            .await;
        assert_eq!(res.status(), expected, "{path} {user:?}");
    }
    let res = app.as_user(Principal::new("u")).call::<Me>(claims()).await;
    assert_eq!(
        res.status(),
        403,
        "a required claim the cookie does not hold"
    );
}

fn claims() -> Claims {
    Claims {
        email: String::new(),
        age: 0,
    }
}

#[tokio::test]
async fn as_user_sends_a_real_cookie() {
    let app = app().await;
    let user = Principal::new("bea")
        .claim("email", "bea@example.test")
        .claim("age", 41);
    let res = app.as_user(user).call::<Me>(claims()).await;
    assert_eq!(res.body().id, "bea");
    assert_eq!(res.body().email, "bea@example.test");
    assert_eq!(res.body().age, 41);

    let res = app
        .as_user(Principal::new("bea"))
        .call::<Echo>(Credentials {
            cookie: None,
            authorization: None,
        })
        .await;
    let sent = res.body();
    let cookie = sent[0].clone().expect("a cookie");
    assert!(cookie.starts_with("__Host-hworks-auth="), "{cookie}");
    assert_eq!(sent[1], None);
    assert_eq!(get(&app, "/open", &cookie).await.json(), "bea");
}

#[tokio::test]
async fn as_user_keeps_the_cookies_the_test_set() {
    let app = app().await;
    let res = app
        .as_user(Principal::new("bea"))
        .request(Method::GET, "/echo")
        .header("cookie", "theme=dark")
        .send()
        .await;
    assert_eq!(res.status(), 200);
    let cookie = res.json()[0].as_str().unwrap().to_owned();
    assert!(
        cookie.starts_with("theme=dark; __Host-hworks-auth="),
        "{cookie}"
    );
}

#[tokio::test]
async fn the_issue_and_expiry_times_are_claims_as_in_a_token() {
    let token = only::<Issued>().jwt(Jwt::hs256(SECRET));
    let cookie = only::<Issued>().cookie_auth(cookies());
    for (app, lifetime) in [(token, 3600), (cookie, 600)] {
        let app = TestApp::new(app).await;
        let res = app
            .as_user(Principal::new("u").claim("exp", 1).claim("iat", 1))
            .call::<Issued>(Times { iat: 0, exp: 0 })
            .await;
        let (iat, exp) = res.body();
        assert!(iat > 1_700_000_000, "{iat}");
        assert_eq!(exp - iat, lifetime);
    }
}

#[tokio::test]
async fn a_cookie_made_by_an_earlier_run_is_still_accepted() {
    let res = get(&app().await, "/me", OLD_COOKIE).await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.json()["id"], "old");
}

#[tokio::test]
async fn every_byte_of_the_key_counts() {
    let auth = |end: &str| {
        let key = format!("{}{end}", "k".repeat(32));
        App::new().cookie_auth(CookieAuth::new(key).valid_for(Duration::from_secs(600)))
    };
    let one = TestApp::new(auth("one")).await;
    let two = TestApp::new(auth("two")).await;
    assert_not_signed_in(&two, &sign_in(&one).await, "the same first 32 bytes").await;
}

#[tokio::test]
async fn the_cookie_is_marked_sensitive() {
    let app = app().await;
    let login = app
        .call::<Login>(LoginRequest {
            user: "ann".into(),
            padding: 0,
        })
        .await;
    assert!(login.headers()["set-cookie"].is_sensitive());
    let logout = app.as_user(Principal::new("u")).call::<Logout>(()).await;
    assert!(logout.headers()["set-cookie"].is_sensitive());
}

#[tokio::test]
async fn an_authorization_header_does_not_matter_without_tokens() {
    let app = app().await;
    let cookie = sign_in(&app).await;
    let res = app
        .request(Method::GET, "/me")
        .header("authorization", "Basic cHJveHk6cHJveHk=")
        .header("cookie", cookie)
        .send()
        .await;
    assert_eq!(res.status(), 200);
    assert_eq!(app.model().sign_in(), [SignInScheme::Cookie(NAME.into())]);
}

#[tokio::test]
async fn with_both_methods_an_authorization_header_decides_alone() {
    let app = App::new().jwt(Jwt::hs256(SECRET)).cookie_auth(cookies());
    let app = TestApp::new(app).await;
    assert_eq!(
        app.model().sign_in(),
        [SignInScheme::Bearer, SignInScheme::Cookie(NAME.into())]
    );
    let cookie = sign_in(&app).await;
    assert_eq!(get(&app, "/me", &cookie).await.status(), 200);

    let jwt = app.services().get::<Jwt>().unwrap();
    let token = jwt
        .issue(&Principal::new("bea"), Duration::from_secs(60))
        .unwrap();
    let with = async |authorization: &str, path: &str| {
        app.request(Method::GET, path)
            .header("authorization", authorization)
            .header("cookie", &cookie)
            .send()
            .await
    };
    assert_eq!(
        with(&format!("Bearer {token}"), "/open").await.json(),
        "bea"
    );
    for authorization in ["Bearer broken", "Basic dTpw", ""] {
        let res = with(authorization, "/me").await;
        assert_eq!(res.status(), 401, "{authorization:?}");
        assert_eq!(
            res.header("www-authenticate"),
            Some("Bearer"),
            "{authorization:?}"
        );
        let res = with(authorization, "/open").await;
        assert_eq!(res.json(), Value::Null, "{authorization:?}");
    }
}

#[tokio::test]
async fn an_oversized_principal_is_refused_with_a_500() {
    let app = app().await;
    let login = async |padding| {
        app.call::<Login>(LoginRequest {
            user: "ann".into(),
            padding,
        })
        .await
    };
    let res = login(2500).await;
    assert_eq!(res.status(), 200);
    let cookie = set_cookie(&res);
    assert!(cookie.len() > 3000 && cookie.len() <= 4096);
    let pair = cookie.split(';').next().unwrap();
    assert_eq!(get(&app, "/me", pair).await.status(), 200);

    let res = login(3000).await;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(res.header("set-cookie"), None);
    assert_eq!(res.problem().detail, None);
    assert!(!res.text().contains("cookie"), "{}", res.text());
}

#[test]
fn the_responses_document_their_body_and_are_never_stored() {
    let doc = <SignedIn<Welcome> as Respond>::doc();
    assert_eq!(doc.status, StatusCode::OK);
    assert_eq!(doc.content_type, Some("application/json"));
    assert!(!doc.storable);
    assert_eq!(doc.headers[0].0, "Set-Cookie");
    let mut generator = SchemaGenerator::default();
    let schema = doc.schema.unwrap()(&mut generator);
    assert_eq!(schema, generator.subschema_for::<Welcome>());

    let doc = <SignedOut as Respond>::doc();
    assert_eq!(doc.status, StatusCode::NO_CONTENT);
    assert!(doc.schema.is_none());
    assert!(!doc.storable);
}

fn only<E: Endpoint>() -> App {
    App::new().without_discovery().endpoint::<E>()
}

async fn start_problems(app: App) -> Vec<String> {
    app.into_router().await.unwrap_err().problems().to_vec()
}

#[test]
fn a_cookie_needs_a_lifetime() {
    let no_lifetime = "App::cookie_auth: `CookieAuth` has no lifetime: add \
                       .valid_for(Duration::from_secs(..)) of at least one second";
    for auth in [
        CookieAuth::new(KEY),
        CookieAuth::new(KEY).valid_for(Duration::from_millis(999)),
    ] {
        let app = only::<Me>().cookie_auth(auth).assemble();
        assert_eq!(app.problems(), [no_lifetime]);
    }
}

const SHORT_KEY: &str = "App::cookie_auth: the key is shorter than 32 bytes: give \
                         CookieAuth::new a long random one";

#[tokio::test]
async fn a_short_key_in_the_code_is_listed_with_every_other_problem() {
    for short in ["", &KEY[..31]] {
        let auth = CookieAuth::new(short).valid_for(Duration::from_secs(60));
        let app = only::<Me>()
            .cookie_auth(auth.clone())
            .jwt(Jwt::hs256(Env("HWORKS_COOKIE_TEST_NO_SECRET")));
        assert_eq!(
            only::<Me>().cookie_auth(auth).assemble().problems(),
            [SHORT_KEY]
        );
        let problems = start_problems(app).await;
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[0], SHORT_KEY);
        assert!(problems[1].starts_with("App::jwt: "), "{problems:?}");
    }
}

#[tokio::test]
async fn the_key_must_be_set_and_long_enough() {
    let lifetime = Duration::from_secs(60);
    let missing = CookieAuth::new(Env("HWORKS_COOKIE_TEST_UNSET")).valid_for(lifetime);
    assert_eq!(
        start_problems(only::<Me>().cookie_auth(missing)).await,
        [
            "App::cookie_auth: the environment variable `HWORKS_COOKIE_TEST_UNSET` is not set: \
             set it to a value of at least 32 bytes"
        ]
    );
    let short = CookieAuth::new(Env("HWORKS_COOKIE_TEST_UNSET").or(&KEY[..31])).valid_for(lifetime);
    assert_eq!(
        start_problems(only::<Me>().cookie_auth(short)).await,
        [format!(
            "the start step that provides `CookieAuth` failed: {SHORT_KEY}"
        )]
    );
    let exact = CookieAuth::new(&KEY[..32]).valid_for(lifetime);
    TestApp::new(App::new().cookie_auth(exact)).await;
    let fallback = CookieAuth::new(Env("HWORKS_COOKIE_TEST_UNSET").or(KEY)).valid_for(lifetime);
    let fallback = TestApp::new(App::new().cookie_auth(fallback)).await;
    let cookie = sign_in(&fallback).await;
    assert_eq!(get(&app().await, "/me", &cookie).await.status(), 200);
}

#[test]
fn a_cookie_field_needs_the_setting() {
    let app = only::<Login>().assemble();
    assert_eq!(
        app.problems(),
        [
            "`Login`: nothing provides `CookieAuth` for the field `cookies`: turn cookie \
             sign-in on with App::cookie_auth(CookieAuth::new(..).valid_for(..))"
        ]
    );
}

#[tokio::test]
async fn calling_cookie_auth_again_replaces_the_settings() {
    let first = CookieAuth::new("short");
    let app = TestApp::new(App::new().cookie_auth(first).cookie_auth(cookies())).await;
    assert_eq!(app.model().sign_in(), [SignInScheme::Cookie(NAME.into())]);
    let other = TestApp::new(App::new().cookie_auth(cookies())).await;
    let cookie = sign_in(&app).await;
    assert_eq!(get(&other, "/me", &cookie).await.status(), 200);

    let mixed = only::<Me>()
        .cookie_auth(cookies())
        .cookie_auth(cookies().insecure())
        .assemble();
    assert_eq!(
        mixed.problems(),
        ["App::cookie_auth was called with and without CookieAuth::insecure(): call it once"]
    );
}

#[test]
fn the_key_is_never_printed() {
    let printed = format!("{:?}", cookies());
    assert_eq!(printed, "CookieAuth(..)");
}
