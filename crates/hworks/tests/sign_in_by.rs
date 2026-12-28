#![forbid(unsafe_code)]
//! Which way to sign in an endpoint takes.

use std::time::Duration;

use hworks::http::Method;
use hworks::prelude::*;
use hworks::serde_json::{Value, json};
use hworks::{Authenticator, CookieAuth, RequestHead, SignInScheme, TestResponse};

const SECRET: &str = "a-test-secret-that-is-long-enough-for-hs256";
const COOKIE_KEY: &str = "a-test-cookie-key-that-is-long-enough";

fn from_header(head: &RequestHead, name: &str) -> Result<Option<Principal>> {
    match head.headers.get(name).and_then(|value| value.to_str().ok()) {
        Some("down") => Err(ApiError::internal("the key store is away")),
        Some("wrong") | None => Ok(None),
        Some(id) => Ok(Some(Principal::new(id))),
    }
}

macro_rules! by_header {
    ($name:ident, $header:literal, $named:literal, $challenge:expr) => {
        pub struct $name;

        impl Authenticator for $name {
            const HEADER: &'static str = $header;
            const ONLY_WHERE_NAMED: bool = $named;

            fn scheme(&self) -> SignInScheme {
                SignInScheme::Custom(stringify!($name).into())
            }

            fn applies(&self, head: &RequestHead) -> bool {
                head.headers.contains_key($header)
            }

            async fn authenticate(&self, head: &RequestHead) -> Result<Option<Principal>> {
                from_header(head, $header)
            }

            fn challenge(&self) -> Option<&'static str> {
                $challenge
            }
        }
    };
}

by_header!(ApiKeys, "x-api-key", true, Some("Key realm=\"api\""));
by_header!(Partners, "x-partner", false, None);

pub struct Keyed;

impl EndpointGroup for Keyed {
    fn configure<E: Endpoint>(c: &mut Config<E>) {
        c.prefix("/v1").sign_in_by::<ApiKeys>();
    }
}

pub struct KeysOrTokens;

impl EndpointGroup for KeysOrTokens {
    fn configure<E: Endpoint>(c: &mut Config<E>) {
        c.sign_in_by::<Jwt>().sign_in_by::<ApiKeys>();
    }
}

pub struct Public;

impl EndpointGroup for Public {
    fn configure<E: Endpoint>(c: &mut Config<E>) {
        c.allow_anonymous();
    }
}

macro_rules! endpoints {
    ($($name:ident at $path:literal: |$c:ident| $rules:expr;)*) => {
        $(
            #[endpoint]
            pub struct $name {
                user: Option<Principal>,
            }

            impl Endpoint for $name {
                type Request = ();
                type Response = Option<String>;

                fn configure($c: &mut Config<Self>) {
                    $c.get($path);
                    $rules;
                }

                async fn handle(&self, _: ()) -> Result<Option<String>> {
                    Ok(self.user.as_ref().map(|user| user.id().to_owned()))
                }
            }
        )*
    };
}

endpoints!(
    Plain at "/plain": |c| c.summary("Names no way to sign in");
    Open at "/open": |c| c.allow_anonymous();
    Orders at "/orders": |c| c.group::<Keyed>();
    Either at "/either": |c| c.group::<KeysOrTokens>();
    Narrowed at "/narrowed": |c| c.group::<KeysOrTokens>().sign_in_by::<Jwt>().sign_in_by::<CookieAuth>();
    ByCookie at "/by-cookie": |c| c.sign_in_by::<CookieAuth>();
    Closed at "/closed": |c| c.group::<Public>().sign_in_by::<ApiKeys>().roles(["admin"]);
    Nothing at "/nothing": |c| c.group::<Keyed>().sign_in_by::<Jwt>();
    Both at "/both": |c| c.allow_anonymous().sign_in_by::<Jwt>();
    Lifted at "/lifted": |c| c.group::<Keyed>().allow_anonymous();
);

fn bare() -> App {
    App::new().without_discovery()
}

fn app() -> App {
    bare()
        .jwt(Jwt::hs256(SECRET))
        .cookie_auth(CookieAuth::new(COOKIE_KEY).valid_for(Duration::from_secs(600)))
        .authenticator(ApiKeys)
        .authenticator(Partners)
        .openapi("shop", "1")
        .endpoint::<Plain>()
        .endpoint::<Open>()
        .endpoint::<Orders>()
        .endpoint::<Either>()
        .endpoint::<Narrowed>()
        .endpoint::<ByCookie>()
        .endpoint::<Closed>()
}

fn problems(app: App) -> Vec<String> {
    app.assemble().problems().to_vec()
}

// A credential of each kind, as the headers of a request.
struct Credentials {
    token: (&'static str, String),
    cookie: (&'static str, String),
}

impl Credentials {
    fn of(app: &TestApp) -> Self {
        let jwt = app.services().get::<Jwt>().unwrap();
        let minute = Duration::from_secs(60);
        let token = jwt.issue(&Principal::new("token"), minute).unwrap();
        let cookies = app.services().get::<CookieAuth>().unwrap();
        let (_, cookie) = cookies.test_header(&Principal::new("cookie")).unwrap();
        Self {
            token: ("authorization", format!("Bearer {token}")),
            cookie: ("cookie", cookie.to_str().unwrap().to_owned()),
        }
    }
}

const KEY: (&str, &str) = ("x-api-key", "key");
const PARTNER: (&str, &str) = ("x-partner", "partner");

async fn send(app: &TestApp, path: &str, headers: &[(&str, &str)]) -> TestResponse<Value> {
    let request = app.request(Method::GET, path);
    let request = headers.iter().fold(request, |request, (name, value)| {
        request.header(name, value)
    });
    request.send().await
}

#[tokio::test]
async fn an_endpoint_takes_only_the_ways_it_names() {
    let app = TestApp::new(app()).await;
    let Credentials { token, cookie } = Credentials::of(&app);
    let (token, cookie) = ((token.0, &*token.1), (cookie.0, &*cookie.1));

    for (path, takes) in [
        ("/v1/orders", vec![KEY]),
        ("/either", vec![token, KEY]),
        // Both the group and the endpoint name the token alone.
        ("/narrowed", vec![token]),
        ("/by-cookie", vec![cookie]),
    ] {
        for credential in [token, cookie, KEY, PARTNER] {
            let res = send(&app, path, &[credential]).await;
            let expected = if takes.contains(&credential) {
                200
            } else {
                401
            };
            assert_eq!(res.status(), expected, "{path} {}", credential.0);
        }
        assert_eq!(send(&app, path, &[]).await.status(), 401, "{path}");
    }
}

#[tokio::test]
async fn a_way_that_has_to_be_named_opens_nothing_else() {
    let app = TestApp::new(app()).await;
    let Credentials { token, cookie } = Credentials::of(&app);
    for (credential, id) in [
        ((token.0, &*token.1), "token"),
        ((cookie.0, &*cookie.1), "cookie"),
        (PARTNER, "partner"),
    ] {
        assert_eq!(send(&app, "/plain", &[credential]).await.json(), id);
    }
    assert_eq!(send(&app, "/plain", &[KEY]).await.status(), 401);

    // Nor does it say who a guest is, or fail their request.
    for key in ["key", "down"] {
        let res = send(&app, "/open", &[("x-api-key", key)]).await;
        assert_eq!((res.status().as_u16(), res.json()), (200, Value::Null));
    }
    assert_eq!(send(&app, "/open", &[PARTNER]).await.json(), "partner");
}

#[tokio::test]
async fn a_credential_of_another_kind_counts_for_nothing() {
    let app = TestApp::new(app()).await;
    let Credentials { token, cookie } = Credentials::of(&app);
    let (token, cookie) = ((token.0, &*token.1), (cookie.0, &*cookie.1));
    let broken = ("authorization", "Bearer broken");

    // Whichever kind the endpoint takes decides, also beside a token that would go first.
    for beside in [token, broken, cookie] {
        let res = send(&app, "/v1/orders", &[beside, KEY]).await;
        assert_eq!(res.json(), "key", "{}", beside.0);
    }
    for beside in [token, broken, KEY] {
        let res = send(&app, "/by-cookie", &[beside, cookie]).await;
        assert_eq!(res.json(), "cookie", "{}", beside.0);
    }
    // Where both are taken a bad token is not rescued by the key.
    let res = send(&app, "/either", &[broken, KEY]).await;
    assert_eq!(res.status(), 401);
    assert_eq!(send(&app, "/either", &[token, KEY]).await.json(), "token");
}

#[tokio::test]
async fn a_401_names_the_ways_of_its_endpoint() {
    let app = TestApp::new(app()).await;
    for (path, expected) in [
        ("/plain", vec!["Bearer"]),
        ("/v1/orders", vec!["Key realm=\"api\""]),
        ("/either", vec!["Bearer", "Key realm=\"api\""]),
        ("/by-cookie", vec![]),
    ] {
        let res = send(&app, path, &[]).await;
        assert_eq!(res.status(), 401, "{path}");
        let sent: Vec<_> = res.headers().get_all("www-authenticate").iter().collect();
        assert_eq!(sent, expected, "{path}");
    }
}

#[tokio::test]
async fn a_public_group_is_closed_by_it() {
    let app = TestApp::new(app()).await;
    assert_eq!(send(&app, "/closed", &[]).await.status(), 401);
    // Signed in, but not an admin: the other rules still count.
    assert_eq!(send(&app, "/closed", &[KEY]).await.status(), 403);
}

#[tokio::test]
async fn the_caller_of_a_test_gets_in_everywhere() {
    let app = TestApp::new(app()).await;
    let ann = app.as_user(Principal::new("ann"));
    for path in ["/v1/orders", "/either", "/narrowed", "/by-cookie", "/plain"] {
        assert_eq!(send(&ann, path, &[]).await.json(), "ann", "{path}");
    }
}

#[tokio::test]
async fn the_document_and_the_list_say_what_each_endpoint_takes() {
    let app = TestApp::new(app()).await;
    let document = app.model().openapi_document(None).unwrap();
    let security = |path: &str| document["paths"][path]["get"]["security"].clone();
    assert_eq!(
        security("/plain"),
        json!([{"Partners": []}, {"bearer": []}, {"cookie": []}])
    );
    assert_eq!(security("/open"), json!([]));
    assert_eq!(security("/v1/orders"), json!([{"ApiKeys": []}]));
    assert_eq!(
        security("/either"),
        json!([{"ApiKeys": []}, {"bearer": []}])
    );
    assert_eq!(security("/narrowed"), json!([{"bearer": []}]));
    assert_eq!(security("/by-cookie"), json!([{"cookie": []}]));

    let access = |name: &str| {
        let mut endpoints = app.model().endpoints().iter();
        endpoints
            .find(|e| e.name == name)
            .unwrap()
            .access
            .describe()
    };
    assert_eq!(access("Plain"), "signed in");
    assert_eq!(access("Either"), "signed in by Jwt or ApiKeys");
    assert_eq!(access("Closed"), "signed in by ApiKeys; roles: admin");
}

#[test]
fn an_endpoint_that_nobody_could_enter_is_refused() {
    let with_both = || bare().jwt(Jwt::hs256(SECRET)).authenticator(ApiKeys);
    assert_eq!(
        problems(with_both().endpoint::<Nothing>()),
        [
            "`Nothing` has no way left to sign in: what it and its groups name in sign_in_by has \
          nothing in common"
        ]
    );
    assert_eq!(
        problems(bare().authenticator(ApiKeys).endpoint::<Plain>()),
        [
            "`Plain` requires a signed-in user, but every sign-in method of the application is \
          ONLY_WHERE_NAMED: name one with c.sign_in_by, or add c.allow_anonymous()"
        ]
    );
    // Once, however many endpoints name it.
    let nothing_there = bare().endpoint::<Orders>().endpoint::<Either>();
    let missing = |name: &str, call: &str| {
        format!(
            "sign_in_by::<{name}>() names a sign-in method that the application does not have: \
             add {call}"
        )
    };
    let mut found = problems(nothing_there);
    found.sort();
    assert_eq!(
        found,
        [
            missing("ApiKeys", "App::authenticator(..)"),
            missing("Jwt", "App::jwt(Jwt::hs256(..))"),
        ]
    );
    assert_eq!(
        problems(bare().jwt(Jwt::hs256(SECRET)).endpoint::<ByCookie>()),
        [missing("CookieAuth", "App::cookie_auth(..)")]
    );
}

#[test]
fn a_guest_and_a_way_to_sign_in_exclude_each_other() {
    let app = || bare().jwt(Jwt::hs256(SECRET)).authenticator(ApiKeys);
    assert_eq!(
        problems(app().endpoint::<Both>()),
        [
            "`Both` calls allow_anonymous() together with sign_in_by: remove allow_anonymous() \
             or the access rule"
        ]
    );
    let lifted = problems(app().endpoint::<Lifted>());
    assert!(
        lifted[0].starts_with("`Lifted` has allow_anonymous() together with sign_in_by"),
        "{lifted:?}"
    );
}
