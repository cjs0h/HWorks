#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

use hworks::http::{Method, StatusCode};
use hworks::prelude::*;
use hworks::serde_json::{Value, json};
use hworks::{Authenticator, RequestHead, Respond, SignInScheme, TestResponse};
use tokio::sync::Barrier;
use tracing::field::{Field, Visit};
use tracing::{Event, Metadata, Subscriber, span};

const SECRET: &str = "a-test-secret-that-is-long-enough-for-hs256";
const MEMORY_LINE: &str = "kept in memory, and will not survive a restart: refresh tokens; set \
                           App::database(..) to keep them";

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod databases;

// `$behaviour(app)` against the memory store and against every database.
macro_rules! on_every_store {
    ($behaviour:ident) => {
        mod $behaviour {
            #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
            async fn memory() {
                super::$behaviour(super::app()).await;
            }

            #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
            use super::databases;

            #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
            async fn stored(url: String) {
                super::$behaviour(super::app().database(url)).await;
            }

            #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
            crate::databases::on_every_database!(stored);
        }
    };
}

#[request]
pub struct LoginRequest {
    pub user: String,
}

#[endpoint]
pub struct Login {
    tokens: Tokens,
}

impl Endpoint for Login {
    type Request = LoginRequest;
    type Response = TokenPair;

    fn configure(c: &mut Config<Self>) {
        c.post("/login").allow_anonymous();
    }

    async fn handle(&self, req: LoginRequest) -> Result<TokenPair> {
        self.tokens.issue(&Principal::new(req.user)).await
    }
}

#[endpoint]
pub struct Refresh {
    tokens: Tokens,
}

impl Endpoint for Refresh {
    type Request = TokenRequest;
    type Response = TokenPair;

    fn configure(c: &mut Config<Self>) {
        c.post("/auth/refresh").allow_anonymous();
    }

    async fn handle(&self, req: TokenRequest) -> Result<TokenPair> {
        let renewal = self.tokens.redeem(&req).await?;
        // Stands for looking the account up.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let who = Principal::new(renewal.user_id()).role("admin");
        renewal.issue(&who).await
    }
}

#[endpoint]
pub struct WrongPerson {
    tokens: Tokens,
}

impl Endpoint for WrongPerson {
    type Request = TokenRequest;
    type Response = TokenPair;

    fn configure(c: &mut Config<Self>) {
        c.post("/auth/wrong").allow_anonymous();
    }

    async fn handle(&self, req: TokenRequest) -> Result<TokenPair> {
        let renewal = self.tokens.redeem(&req).await?;
        renewal.issue(&Principal::new("mallory")).await
    }
}

#[response]
pub struct Who {
    pub id: String,
    pub roles: Vec<String>,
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
        Ok(Who {
            id: self.user.id().to_owned(),
            roles: self.user.roles().to_vec(),
        })
    }
}

#[endpoint]
pub struct Logout {
    tokens: Tokens,
    user: Principal,
}

impl Endpoint for Logout {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/logout");
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        self.tokens.revoke(self.user.id()).await?;
        Ok(NoContent)
    }
}

fn settings() -> RefreshTokens {
    RefreshTokens::new()
        .access_valid_for(Duration::from_secs(5 * 60))
        .refresh_valid_for(Duration::from_secs(4 * 60 * 60))
}

fn endpoints() -> App {
    App::new()
        .without_discovery()
        .endpoint::<Login>()
        .endpoint::<Refresh>()
        .endpoint::<WrongPerson>()
        .endpoint::<Me>()
        .endpoint::<Logout>()
}

fn app() -> App {
    endpoints()
        .jwt(Jwt::hs256(SECRET))
        .refresh_tokens(settings())
}

async fn login(app: &TestApp, user: &str) -> TokenPair {
    app.call::<Login>(LoginRequest { user: user.into() })
        .await
        .body()
}

async fn refresh(app: &TestApp, user_id: &str, token: &str) -> TestResponse<TokenPair> {
    app.call::<Refresh>(TokenRequest {
        user_id: user_id.into(),
        refresh_token: token.into(),
    })
    .await
}

fn refusal() -> Value {
    json!({
        "type": "about:blank",
        "title": "One or more fields are invalid",
        "status": 400,
        "code": "validation_failed",
        "errors": { "refresh_token": ["is not valid"] }
    })
}

#[track_caller]
fn assert_refused(response: TestResponse<TokenPair>) {
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.json(), refusal());
}

async fn me(app: &TestApp, access_token: &str) -> TestResponse<Value> {
    app.request(Method::GET, "/me")
        .header("authorization", format!("Bearer {access_token}"))
        .send()
        .await
}

#[tokio::test]
async fn a_login_issues_a_pair_whose_access_token_signs_in() {
    let app = TestApp::new(app()).await;
    let response = app.call::<Login>(LoginRequest { user: "ann".into() }).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.header("cache-control"), Some("no-store"));
    let pair = response.body();
    assert_eq!(pair.user_id, "ann");
    assert_eq!(pair.refresh_token.len(), 64);
    assert!(pair.refresh_token.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_ne!(pair.refresh_token, login(&app, "ann").await.refresh_token);

    let who = me(&app, &pair.access_token).await;
    assert_eq!(who.json(), json!({ "id": "ann", "roles": [] }));
    assert_eq!(
        me(&app, &pair.refresh_token).await.status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn the_pair_reports_the_lifetimes_and_the_access_token_carries_its_own() {
    let replaced = RefreshTokens::new()
        .access_valid_for(Duration::from_secs(1))
        .refresh_valid_for(Duration::from_secs(1));
    let app = TestApp::new(app().refresh_tokens(replaced).refresh_tokens(settings())).await;
    let pair = login(&app, "ann").await;
    assert_eq!(pair.access_expires_in, 300);
    assert_eq!(pair.refresh_expires_in, 14_400);

    let claims = Jwt::hs256(SECRET).verify(&pair.access_token).unwrap();
    let time = |name| claims.claim_value(name).unwrap().as_u64().unwrap();
    assert_eq!(time("exp") - time("iat"), 300);
}

async fn a_refresh_token_works_once(app: App) {
    let app = TestApp::new(app).await;
    let first = login(&app, "ann").await;

    let second = refresh(&app, "ann", &first.refresh_token).await.body();
    assert_ne!(second.refresh_token, first.refresh_token);
    let who = me(&app, &second.access_token).await;
    assert_eq!(who.json(), json!({ "id": "ann", "roles": ["admin"] }));

    assert_refused(refresh(&app, "ann", &first.refresh_token).await);
    let third = refresh(&app, "ann", &second.refresh_token).await;
    assert_eq!(third.status(), StatusCode::OK);
}
on_every_store!(a_refresh_token_works_once);

// Whoever uses a stolen token first is signed out when its owner comes with it, and the reverse.
async fn a_used_token_that_comes_back_ends_its_sign_in_and_no_other(app: App) {
    let app = TestApp::new(app).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    let elsewhere = login(&app, "ann").await.refresh_token;
    for signing_out in [false, true] {
        let first = login(&app, "ann").await.refresh_token;
        let second = refresh(&app, "ann", &first).await.body().refresh_token;
        let third = refresh(&app, "ann", &second).await.body().refresh_token;

        // Used a moment ago, someone else's, or never issued.
        for (user, token) in [
            ("ann", second.as_str()),
            ("ben", &first),
            ("ann", &"0".repeat(64)),
        ] {
            assert_refused(refresh(&app, user, token).await);
            assert!(!tokens.sign_out(&held_by(user, token)).await.unwrap());
        }
        let fourth = refresh(&app, "ann", &third).await.body().refresh_token;

        if signing_out {
            assert!(!tokens.sign_out(&held_by("ann", &first)).await.unwrap());
        } else {
            assert_refused(refresh(&app, "ann", &first).await);
        }
        assert_refused(refresh(&app, "ann", &fourth).await);
    }
    let response = refresh(&app, "ann", &elsewhere).await;
    assert_eq!(response.status(), StatusCode::OK);
}
on_every_store!(a_used_token_that_comes_back_ends_its_sign_in_and_no_other);

// Sends `token` from 64 tasks at once, shared out among `apps`: one must win.
async fn redeem_at_once(apps: &[&TestApp], token: &str) {
    const CALLS: usize = 64;
    let barrier = Arc::new(Barrier::new(CALLS));
    let calls: Vec<_> = (0..CALLS)
        .map(|n| {
            let (app, barrier) = (apps[n % apps.len()].clone(), barrier.clone());
            let token = token.to_owned();
            tokio::spawn(async move {
                barrier.wait().await;
                refresh(&app, "ann", &token).await.status()
            })
        })
        .collect();
    let mut won = 0;
    for call in calls {
        match call.await.unwrap() {
            StatusCode::OK => won += 1,
            status => assert_eq!(status, StatusCode::BAD_REQUEST),
        }
    }
    assert_eq!(won, 1);
}

async fn of_many_redeems_at_once_exactly_one_wins(app: App) {
    let app = TestApp::new(app).await;
    for _ in 0..50 {
        let pair = login(&app, "ann").await;
        redeem_at_once(&[&app], &pair.refresh_token).await;
    }
}
on_every_store!(of_many_redeems_at_once_exactly_one_wins);

// `redeem` itself is what spends the token, not the replacing that follows it.
async fn of_many_redeems_of_one_token_only_one_gets_a_renewal(app: App) {
    let app = TestApp::new(app).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    for _ in 0..50 {
        let pair = tokens.issue(&Principal::new("ann")).await.unwrap();
        let barrier = Arc::new(Barrier::new(16));
        let calls: Vec<_> = (0..16)
            .map(|_| {
                let (tokens, barrier) = (tokens.clone(), barrier.clone());
                let request = TokenRequest {
                    user_id: "ann".into(),
                    refresh_token: pair.refresh_token.clone(),
                };
                tokio::spawn(async move {
                    barrier.wait().await;
                    tokens.redeem(&request).await
                })
            })
            .collect();
        let mut renewals = Vec::new();
        for call in calls {
            match call.await.unwrap() {
                Ok(renewal) => renewals.push(renewal),
                Err(error) => assert_eq!(error.status(), StatusCode::BAD_REQUEST, "{error:?}"),
            }
        }
        assert_eq!(renewals.len(), 1);
        // The renewals were never issued, and only so many may be left like that.
        tokens.revoke("ann").await.unwrap();
    }
}
on_every_store!(of_many_redeems_of_one_token_only_one_gets_a_renewal);

async fn revoke_ends_a_refresh_that_is_under_way(app: App) {
    let app = TestApp::new(app).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    let pair = login(&app, "ann").await;
    let request = TokenRequest {
        user_id: "ann".into(),
        refresh_token: pair.refresh_token,
    };

    let renewal = tokens.redeem(&request).await.unwrap();
    tokens.revoke("ann").await.unwrap();
    let error = renewal.issue(&Principal::new("ann")).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        error.errors().get("refresh_token"),
        Some(&["is not valid".to_owned()][..])
    );
}
on_every_store!(revoke_ends_a_refresh_that_is_under_way);

async fn nobody_refreshing_in_a_loop_keeps_a_session_after_revoke(app: App) {
    let app = TestApp::new(app).await;
    let users: Vec<_> = (0..50u64)
        .map(|n| {
            let app = app.clone();
            tokio::spawn(async move {
                let user = format!("u{n}");
                let mut token = login(&app, &user).await.refresh_token;
                let (client, id) = (app.clone(), user.clone());
                let stop = Arc::new(AtomicBool::new(false));
                let stopped = stop.clone();
                let refreshing = tokio::spawn(async move {
                    // Ends when refused, or long after the sign-out.
                    let mut after = 0;
                    while after < 5 {
                        after += usize::from(stopped.load(Ordering::SeqCst));
                        let response = refresh(&client, &id, &token).await;
                        if response.status() != StatusCode::OK {
                            assert_refused(response);
                            return false;
                        }
                        token = response.body().refresh_token;
                    }
                    true
                });
                tokio::time::sleep(Duration::from_millis(10 + n % 23)).await;
                let tokens = app.services().get::<Tokens>().unwrap();
                tokens.revoke(&user).await.unwrap();
                stop.store(true, Ordering::SeqCst);
                assert!(!refreshing.await.unwrap(), "{user} kept the session");
            })
        })
        .collect();
    for user in users {
        user.await.unwrap();
    }
}
on_every_store!(nobody_refreshing_in_a_loop_keeps_a_session_after_revoke);

async fn a_redeem_racing_revoke_never_leaves_a_working_token(app: App) {
    let app = TestApp::new(app).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    let request = |token: String| TokenRequest {
        user_id: "ann".into(),
        refresh_token: token,
    };
    for _ in 0..50 {
        let pair = tokens.issue(&Principal::new("ann")).await.unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let (theirs, start) = (tokens.clone(), barrier.clone());
        let old = request(pair.refresh_token.clone());
        let renewing = tokio::spawn(async move {
            start.wait().await;
            let renewal = theirs.redeem(&old).await?;
            renewal.issue(&Principal::new("ann")).await
        });
        barrier.wait().await;
        tokens.revoke("ann").await.unwrap();

        let mut held = vec![pair.refresh_token];
        match renewing.await.unwrap() {
            Ok(renewed) => held.push(renewed.refresh_token),
            // Never a failure of the store, such as a deadlock.
            Err(error) => assert_eq!(error.status(), StatusCode::BAD_REQUEST, "{error:?}"),
        }
        for token in held {
            assert!(tokens.redeem(&request(token)).await.is_err());
        }
    }
}
on_every_store!(a_redeem_racing_revoke_never_leaves_a_working_token);

async fn a_user_keeps_a_hundred_tokens_and_loses_the_oldest_first(app: App) {
    let app = TestApp::new(app).await;
    let ben = login(&app, "ben").await;
    let mut ann = Vec::new();
    for _ in 0..100 {
        ann.push(login(&app, "ann").await.refresh_token);
    }
    // Renewed, the first is no longer the oldest.
    let renewed = refresh(&app, "ann", &ann[0]).await.body().refresh_token;
    ann.push(login(&app, "ann").await.refresh_token);

    assert_refused(refresh(&app, "ann", &ann[1]).await);
    for (user, token) in [
        ("ann", &renewed),
        ("ann", &ann[2]),
        ("ann", &ann[100]),
        ("ben", &ben.refresh_token),
    ] {
        assert_eq!(refresh(&app, user, token).await.status(), StatusCode::OK);
    }
}
on_every_store!(a_user_keeps_a_hundred_tokens_and_loses_the_oldest_first);

async fn refreshes_that_never_finish_stop_at_the_cap(app: App) {
    let app = TestApp::new(app).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    let other = login(&app, "ben").await;
    for _ in 0..100 {
        let request = TokenRequest {
            user_id: "ann".into(),
            refresh_token: login(&app, "ann").await.refresh_token,
        };
        drop(tokens.redeem(&request).await.unwrap());
    }
    let ann = || app.call::<Login>(LoginRequest { user: "ann".into() });
    assert_eq!(ann().await.status(), StatusCode::TOO_MANY_REQUESTS);

    let response = refresh(&app, "ben", &other.refresh_token).await;
    assert_eq!(response.status(), StatusCode::OK);
    tokens.revoke("ann").await.unwrap();
    assert_eq!(ann().await.status(), StatusCode::OK);
}
on_every_store!(refreshes_that_never_finish_stop_at_the_cap);

async fn a_login_beside_a_refresh_at_the_cap_does_not_refuse_it(app: App) {
    let app = TestApp::new(app).await;
    for _ in 0..99 {
        login(&app, "ann").await;
    }
    let mut newest = login(&app, "ann").await.refresh_token;
    for _ in 0..50 {
        let other = app.clone();
        let logging_in = tokio::spawn(async move { login(&other, "ann").await.refresh_token });
        let renewed = refresh(&app, "ann", &newest).await;
        assert_eq!(renewed.status(), StatusCode::OK);
        newest = logging_in.await.unwrap();
    }
}
on_every_store!(a_login_beside_a_refresh_at_the_cap_does_not_refuse_it);

// The oldest session is the one the cap takes, here just as it is being renewed.
async fn a_renewal_that_succeeds_beside_a_login_gives_a_working_token(app: App) {
    let app = TestApp::new(app).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    let request = |token: String| TokenRequest {
        user_id: "ann".into(),
        refresh_token: token,
    };
    let mut sessions = VecDeque::new();
    for _ in 0..100 {
        let pair = tokens.issue(&Principal::new("ann")).await.unwrap();
        sessions.push_back(pair.refresh_token);
    }
    let mut renewed = 0;
    for _ in 0..50 {
        let oldest = request(sessions.pop_front().unwrap());
        let theirs = tokens.clone();
        let login = tokio::spawn(async move { theirs.issue(&Principal::new("ann")).await });
        let renewal = match tokens.redeem(&oldest).await {
            Ok(renewal) => renewal.issue(&Principal::new("ann")).await,
            Err(error) => Err(error),
        };
        sessions.push_back(login.await.unwrap().unwrap().refresh_token);
        if let Ok(pair) = renewal {
            let again = tokens.redeem(&request(pair.refresh_token)).await;
            let again = again.expect("the token of a renewal that succeeded");
            let pair = again.issue(&Principal::new("ann")).await.unwrap();
            sessions.push_back(pair.refresh_token);
            renewed += 1;
        }
        while sessions.len() > 100 {
            sessions.pop_front();
        }
    }
    assert!(renewed > 0);
}
on_every_store!(a_renewal_that_succeeds_beside_a_login_gives_a_working_token);

async fn a_user_id_over_255_bytes_is_refused(app: App) {
    let app = TestApp::new(app).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    let longest = "a".repeat(255);
    let pair = login(&app, &longest).await;

    let longer = "a".repeat(256);
    let response = app
        .call::<Login>(LoginRequest {
            user: longer.clone(),
        })
        .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_refused(refresh(&app, &longer, &pair.refresh_token).await);
    assert!(tokens.revoke(&longer).await.is_err());

    let response = refresh(&app, &longest, &pair.refresh_token).await;
    assert_eq!(response.status(), StatusCode::OK);
}
on_every_store!(a_user_id_over_255_bytes_is_refused);

fn held_by(user_id: &str, token: &str) -> TokenRequest {
    TokenRequest {
        user_id: user_id.into(),
        refresh_token: token.into(),
    }
}

async fn sign_out_ends_a_refresh_that_is_under_way(app: App) {
    let app = TestApp::new(app).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    let other = login(&app, "ann").await;
    let request = held_by("ann", &login(&app, "ann").await.refresh_token);

    let renewal = tokens.redeem(&request).await.unwrap();
    assert!(tokens.sign_out(&request).await.unwrap());

    let refused = renewal.issue(&Principal::new("ann")).await.unwrap_err();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert_refused(refresh(&app, "ann", &other.refresh_token).await);
    assert!(!tokens.sign_out(&request).await.unwrap(), "gone");
}
on_every_store!(sign_out_ends_a_refresh_that_is_under_way);

async fn sign_out_with_a_token_that_is_not_the_users_ends_nothing(app: App) {
    let app = TestApp::new(app).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    let ann = login(&app, "ann").await.refresh_token;
    let ben = login(&app, "ben").await.refresh_token;
    let long = "a".repeat(256);

    for (user, token) in [
        ("ben", ann.as_str()),
        ("ANN", &ann),
        (&long, &ann),
        ("ann", "never-issued"),
    ] {
        let signed_out = tokens.sign_out(&held_by(user, token)).await.unwrap();
        assert!(!signed_out, "{user}");
    }
    let successor = refresh(&app, "ann", &ann).await.body().refresh_token;
    assert!(!tokens.sign_out(&held_by("ann", &ann)).await.unwrap());

    for (user, token) in [("ann", successor), ("ben", ben)] {
        let response = refresh(&app, user, &token).await;
        assert_eq!(response.status(), StatusCode::OK);
    }
}
on_every_store!(sign_out_with_a_token_that_is_not_the_users_ends_nothing);

async fn sign_out_with_an_expired_token_ends_nothing(app: App) {
    let short = settings().refresh_valid_for(Duration::from_secs(2));
    let app = TestApp::new(app.refresh_tokens(short)).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    let old = login(&app, "ann").await.refresh_token;
    tokio::time::sleep(Duration::from_millis(2100)).await;
    let new = login(&app, "ann").await.refresh_token;

    assert!(!tokens.sign_out(&held_by("ann", &old)).await.unwrap());

    let response = refresh(&app, "ann", &new).await;
    assert_eq!(response.status(), StatusCode::OK);
}
on_every_store!(sign_out_with_an_expired_token_ends_nothing);

async fn end_sign_in_ends_that_one_and_leaves_the_others(app: App) {
    let app = TestApp::new(app).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    let phone = login(&app, "ann").await.refresh_token;
    let laptop = login(&app, "ann").await.refresh_token;
    let ben = login(&app, "ben").await.refresh_token;
    let long = "a".repeat(256);

    for (user, token) in [
        ("ben", phone.as_str()),
        ("ANN", &phone),
        (&long, &phone),
        ("ann", "never-issued"),
        ("ann", ""),
    ] {
        let ended = tokens.end_sign_in(&held_by(user, token)).await.unwrap();
        assert!(!ended, "{user} {token}");
    }

    // Also by a token that has been renewed since, and while its successor is redeemed.
    let renewed = refresh(&app, "ann", &phone).await.body().refresh_token;
    let request = held_by("ann", &renewed);
    let under_way = tokens.redeem(&request).await.unwrap();
    assert!(tokens.end_sign_in(&held_by("ann", &phone)).await.unwrap());
    assert!(under_way.issue(&Principal::new("ann")).await.is_err());
    assert!(!tokens.end_sign_in(&request).await.unwrap(), "gone");

    for (user, token) in [("ann", laptop), ("ben", ben)] {
        let response = refresh(&app, user, &token).await;
        assert_eq!(response.status(), StatusCode::OK, "{user}");
    }
}
on_every_store!(end_sign_in_ends_that_one_and_leaves_the_others);

fn at_once() -> RefreshTokens {
    settings().sign_out_at_once()
}

// Who the access token of `pair` signs in, if anyone.
async fn signed_in(app: &TestApp, pair: &TokenPair) -> bool {
    let res = me(app, &pair.access_token).await;
    if res.status() == StatusCode::UNAUTHORIZED {
        return false;
    }
    assert_eq!(res.json()["id"], pair.user_id);
    true
}

async fn an_access_token_ends_with_its_sign_in(app: App) {
    let app = TestApp::new(app.refresh_tokens(at_once())).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    let phone = login(&app, "ann").await;
    let laptop = login(&app, "ann").await;
    let ben = login(&app, "ben").await;

    // The one before the renewal is of the same sign-in, and goes on as well.
    let renewed = refresh(&app, "ann", &phone.refresh_token).await.body();
    for pair in [&phone, &renewed, &laptop, &ben] {
        assert!(signed_in(&app, pair).await);
    }

    let request = held_by("ann", &renewed.refresh_token);
    assert!(tokens.end_sign_in(&request).await.unwrap());
    for (pair, expected) in [(&phone, false), (&renewed, false), (&laptop, true)] {
        assert_eq!(signed_in(&app, pair).await, expected);
    }

    let tablet = login(&app, "ann").await;
    let request = held_by("ann", &tablet.refresh_token);
    assert!(tokens.sign_out(&request).await.unwrap());
    for pair in [&laptop, &tablet] {
        assert!(!signed_in(&app, pair).await);
    }

    let again = login(&app, "ann").await;
    tokens.revoke("ann").await.unwrap();
    assert!(!signed_in(&app, &again).await);
    assert!(signed_in(&app, &ben).await);
}
on_every_store!(an_access_token_ends_with_its_sign_in);

#[endpoint]
pub struct Claims {
    user: Option<Principal>,
}

impl Endpoint for Claims {
    type Request = ();
    type Response = Option<String>;

    fn configure(c: &mut Config<Self>) {
        c.get("/claims").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<Option<String>> {
        Ok(self.user.as_ref().map(|user| format!("{user:?}")))
    }
}

#[tokio::test]
async fn the_mark_of_a_sign_in_is_seen_by_nobody() {
    let app = TestApp::new(app().endpoint::<Claims>().refresh_tokens(at_once())).await;
    let pair = login(&app, "ann").await;
    let claims = async |token: &str| {
        app.request(Method::GET, "/claims")
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
            .json()
    };
    let seen = claims(&pair.access_token).await;
    assert!(seen.as_str().unwrap().contains("ann"), "{seen}");
    assert!(!seen.as_str().unwrap().contains("hworks"), "{seen}");

    // Whoever is signed out is a guest where guests may come.
    let tokens = app.services().get::<Tokens>().unwrap();
    tokens.revoke("ann").await.unwrap();
    assert_eq!(claims(&pair.access_token).await, Value::Null);

    // A mark that is no mark of ours names no sign-in.
    let jwt = Jwt::hs256(SECRET);
    for mark in [json!("made up"), json!(7), json!("")] {
        let who = Principal::new("ann").claim("hworks_sign_in", &mark);
        let token = jwt.issue(&who, Duration::from_secs(60)).unwrap();
        assert_eq!(claims(&token).await, Value::Null, "{mark}");
    }
    // One without is of nobody's sign-in here, such as another service's.
    let token = jwt.issue(&Principal::new("ann"), Duration::from_secs(60));
    assert!(claims(&token.unwrap()).await.is_string());
}

// The principal of another token may carry its mark into a new sign-in.
#[tokio::test]
async fn a_new_sign_in_gets_a_mark_of_its_own_or_none() {
    let jwt = Jwt::hs256(SECRET);
    let marked = Principal::new("ann").claim("hworks_sign_in", "of another");
    for (settings, expected) in [(settings(), false), (at_once(), true)] {
        let app = TestApp::new(app().refresh_tokens(settings)).await;
        let tokens = app.services().get::<Tokens>().unwrap();
        let pair = tokens.issue(&marked).await.unwrap();
        let mark = jwt.verify(&pair.access_token).unwrap();
        let mark = mark.claim_value("hworks_sign_in");
        assert_eq!(mark.is_some(), expected);
        assert_ne!(mark, Some(json!("of another")));
        // It tells nothing of the refresh token.
        let text = mark.map(|mark| mark.to_string()).unwrap_or_default();
        assert!(!text.contains(&pair.refresh_token[..32]));
        assert!(signed_in(&app, &pair).await);
        tokens.revoke("ann").await.unwrap();
        assert_eq!(signed_in(&app, &pair).await, !expected);
    }
}

#[tokio::test]
async fn an_access_token_never_says_it_outlives_its_sign_in() {
    let short = Duration::from_secs(2);
    let long = RefreshTokens::new()
        .access_valid_for(Duration::from_secs(300))
        .refresh_valid_for(short);
    for (settings, expected) in [(long, 300), (long.sign_out_at_once(), 2)] {
        let app = TestApp::new(app().refresh_tokens(settings)).await;
        let pair = login(&app, "ann").await;
        assert_eq!(pair.access_expires_in, expected);
        let claims = Jwt::hs256(SECRET).verify(&pair.access_token).unwrap();
        let time = |name| claims.claim_value(name).unwrap().as_u64().unwrap();
        assert_eq!(time("exp") - time("iat"), expected);
    }
}

// The caller of a test has no sign-in that could have ended.
#[tokio::test]
async fn a_test_calls_as_a_user_who_never_signed_in() {
    let app = TestApp::new(app().refresh_tokens(at_once())).await;
    let res = app.as_user(Principal::new("ann")).call::<Me>(()).await;
    assert_eq!(res.status(), StatusCode::OK);
}

// Either `sign_out` says true and nothing of the user's works, or it says false and the
// refreshed pair does.
async fn sign_out_racing_a_refresh_ends_it_or_says_no(app: App) {
    let app = TestApp::new(app).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    // How long signing out waits, in milliseconds: longer after each round it was in time and
    // shorter after each it was late, so that it keeps meeting the refresh.
    let mut wait = 0;
    let [mut refused, mut undone, mut late] = [0; 3];
    for _ in 0..50 {
        let bystander = login(&app, "ann").await.refresh_token;
        let token = login(&app, "ann").await.refresh_token;
        let refreshing = {
            let (app, token) = (app.clone(), token.clone());
            tokio::spawn(async move { refresh(&app, "ann", &token).await })
        };
        let leaving = {
            let (tokens, request) = (tokens.clone(), held_by("ann", &token));
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                tokens.sign_out(&request).await.unwrap()
            })
        };
        let renewed = refreshing.await.unwrap();
        let signed_out = leaving.await.unwrap();

        assert_refused(refresh(&app, "ann", &token).await);
        if signed_out {
            wait += 2;
            if renewed.status() == StatusCode::OK {
                undone += 1;
                let renewed = renewed.body().refresh_token;
                assert_refused(refresh(&app, "ann", &renewed).await);
            } else {
                refused += 1;
                assert_refused(renewed);
            }
            assert_refused(refresh(&app, "ann", &bystander).await);
        } else {
            late += 1;
            wait = wait.saturating_sub(2);
            assert_eq!(renewed.status(), StatusCode::OK);
            for token in [renewed.body().refresh_token, bystander] {
                let response = refresh(&app, "ann", &token).await;
                assert_eq!(response.status(), StatusCode::OK);
            }
        }
        tokens.revoke("ann").await.unwrap();
    }
    println!("true: {refused} refreshes refused, {undone} ended after; false: {late}");
    assert!((1..50).contains(&late), "{late}");
}
on_every_store!(sign_out_racing_a_refresh_ends_it_or_says_no);

async fn logins_at_once_leave_a_user_within_the_cap(app: App) {
    let app = TestApp::new(app).await;
    let calls: Vec<_> = (0..150)
        .map(|_| {
            let app = app.clone();
            tokio::spawn(async move { login(&app, "ann").await.refresh_token })
        })
        .collect();
    let mut usable = 0;
    let mut tokens = Vec::new();
    for call in calls {
        tokens.push(call.await.unwrap());
    }
    let service = app.services().get::<Tokens>().unwrap();
    for token in tokens {
        let request = TokenRequest {
            user_id: "ann".into(),
            refresh_token: token,
        };
        usable += usize::from(service.redeem(&request).await.is_ok());
    }
    // Logins that trim at the same moment may each take one more than needed.
    assert!((50..=100).contains(&usable), "{usable}");
}
on_every_store!(logins_at_once_leave_a_user_within_the_cap);

async fn an_expired_or_unknown_token_is_refused(app: App) {
    let short = settings().refresh_valid_for(Duration::from_secs(1));
    let app = TestApp::new(app.refresh_tokens(short)).await;
    let pair = login(&app, "ann").await;
    assert_refused(refresh(&app, "ann", "never-issued").await);
    assert_refused(refresh(&app, "ann", "").await);

    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_refused(refresh(&app, "ann", &pair.refresh_token).await);
}
on_every_store!(an_expired_or_unknown_token_is_refused);

// Also one whose id differs only as a database's text comparison would overlook.
async fn another_users_token_is_refused_and_stays_usable_by_its_owner(app: App) {
    let app = TestApp::new(app).await;
    let ann = login(&app, "ann").await;
    let ben = login(&app, "ben").await;

    for other in ["ben", "nobody", "ANN", "ann ", "\u{e4}nn"] {
        assert_refused(refresh(&app, other, &ann.refresh_token).await);
    }

    for (user, pair) in [("ann", ann), ("ben", ben)] {
        let response = refresh(&app, user, &pair.refresh_token).await;
        assert_eq!(response.status(), StatusCode::OK);
    }
}
on_every_store!(another_users_token_is_refused_and_stays_usable_by_its_owner);

async fn revoke_ends_every_refresh_token_of_that_user_and_no_other(app: App) {
    let app = TestApp::new(app).await;
    let ann = [login(&app, "ann").await, login(&app, "ann").await];
    let others = [
        ("ben", login(&app, "ben").await),
        ("Ann", login(&app, "Ann").await),
    ];

    let response = app.as_user(Principal::new("ann")).call::<Logout>(()).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    for pair in &ann {
        assert_refused(refresh(&app, "ann", &pair.refresh_token).await);
    }
    for (user, pair) in others {
        let response = refresh(&app, user, &pair.refresh_token).await;
        assert_eq!(response.status(), StatusCode::OK, "{user}");
    }

    let again = login(&app, "ann").await;
    let response = refresh(&app, "ann", &again.refresh_token).await;
    assert_eq!(response.status(), StatusCode::OK);
}
on_every_store!(revoke_ends_every_refresh_token_of_that_user_and_no_other);

#[tokio::test]
async fn a_renewal_cannot_be_issued_to_someone_else() {
    capture_logs();
    let app = TestApp::new(app()).await;
    let pair = login(&app, "ann").await;
    let response = app
        .call::<WrongPerson>(TokenRequest {
            user_id: "ann".into(),
            refresh_token: pair.refresh_token.clone(),
        })
        .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!response.text().contains("Renewal"), "{}", response.text());
    let lines = logged();
    assert!(
        lines.iter().any(|line| line.contains("Renewal::issue")),
        "{lines:?}"
    );
    assert_refused(refresh(&app, "ann", &pair.refresh_token).await);
}

#[tokio::test]
async fn a_token_is_not_printed_and_its_response_may_not_be_stored() {
    let app = TestApp::new(app()).await;
    let pair = login(&app, "ann").await;
    let request = TokenRequest {
        user_id: "ann".into(),
        refresh_token: pair.refresh_token.clone(),
    };
    for text in [format!("{pair:?}"), format!("{request:#?}")] {
        assert!(text.contains("ann"), "{text}");
        assert!(!text.contains(&pair.refresh_token), "{text}");
        assert!(!text.contains(&pair.access_token), "{text}");
    }
    assert!(!<TokenPair as Respond>::doc().storable);
    let endpoints = app.model().endpoints();
    for name in ["Login", "Refresh"] {
        let endpoint = endpoints.iter().find(|e| e.name == name).unwrap();
        assert!(!endpoint.response.doc.storable, "{name}");
    }
}

thread_local! {
    static LOGGED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

// Keeps what each thread logs, so tests do not see one another's lines.
struct Capture;

impl Subscriber for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, event: &Event<'_>) {
        struct Line(String);
        impl Visit for Line {
            fn record_debug(&mut self, _: &Field, value: &dyn fmt::Debug) {
                self.0.push_str(&format!("{value:?}"));
            }
        }
        let mut line = Line(String::new());
        event.record(&mut line);
        LOGGED.with_borrow_mut(|lines| lines.push(line.0));
    }

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

fn capture_logs() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| tracing::subscriber::set_global_default(Capture).unwrap());
    LOGGED.with_borrow_mut(Vec::clear);
}

fn logged() -> Vec<String> {
    LOGGED.with_borrow(Vec::clone)
}

#[tokio::test]
async fn the_memory_store_is_announced_once_and_no_token_is_logged() {
    capture_logs();
    let app = TestApp::new(app()).await;
    let first = login(&app, "ann").await;
    let second = refresh(&app, "ann", &first.refresh_token).await.body();
    assert_refused(refresh(&app, "ann", &first.refresh_token).await);

    let lines = logged();
    let announced = lines.iter().filter(|line| *line == MEMORY_LINE).count();
    assert_eq!(announced, 1, "{lines:?}");
    for secret in [
        &first.refresh_token,
        &first.access_token,
        &second.refresh_token,
        &second.access_token,
    ] {
        assert!(!lines.iter().any(|line| line.contains(secret.as_str())));
    }

    capture_logs();
    TestApp::new(App::new().without_discovery().jwt(Jwt::hs256(SECRET))).await;
    let lines = logged();
    assert!(!lines.is_empty());
    assert!(!lines.iter().any(|line| line == MEMORY_LINE), "{lines:?}");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn with_a_database_nothing_is_said_to_be_in_memory() {
    capture_logs();
    TestApp::new(app().database("sqlite::memory:")).await;
    let lines = logged();
    assert!(!lines.is_empty());
    assert!(
        !lines.iter().any(|line| line.contains("in memory,")),
        "{lines:?}"
    );
}

fn problems(app: App) -> Vec<String> {
    app.assemble().problems().to_vec()
}

struct OtherBearer;

impl Authenticator for OtherBearer {
    fn scheme(&self) -> SignInScheme {
        SignInScheme::Bearer
    }

    fn applies(&self, _: &RequestHead) -> bool {
        false
    }

    async fn authenticate(&self, _: &RequestHead) -> Result<Option<Principal>> {
        Ok(None)
    }
}

#[test]
fn check_17_refresh_tokens_need_jwt() {
    let without = || App::new().without_discovery().refresh_tokens(settings());
    for app in [
        without(),
        without().authenticator(OtherBearer),
        without().service(Jwt::hs256(SECRET)),
    ] {
        assert_eq!(
            problems(app),
            ["App::refresh_tokens needs token sign-in: call App::jwt(Jwt::hs256(..))"]
        );
    }
}

#[test]
fn check_19_both_lifetimes_must_be_at_least_a_second() {
    let message = |name| {
        format!(
            "App::refresh_tokens: a lifetime is missing or under one second: call \
             RefreshTokens::{name}(..) with at least one second"
        )
    };
    let access = || message("access_valid_for");
    let refresh = || message("refresh_valid_for");
    let hour = Duration::from_secs(3600);
    let second = Duration::from_secs(1);
    let short = Duration::from_millis(999);
    for (settings, expected) in [
        (RefreshTokens::new(), vec![access(), refresh()]),
        (RefreshTokens::new().access_valid_for(hour), vec![refresh()]),
        (RefreshTokens::new().refresh_valid_for(hour), vec![access()]),
        (
            settings()
                .access_valid_for(Duration::ZERO)
                .refresh_valid_for(Duration::ZERO),
            vec![access(), refresh()],
        ),
        (settings().access_valid_for(short), vec![access()]),
        (settings().refresh_valid_for(short), vec![refresh()]),
        (
            settings()
                .access_valid_for(second)
                .refresh_valid_for(second),
            vec![],
        ),
    ] {
        assert_eq!(problems(app().refresh_tokens(settings)), expected);
    }
}

#[test]
fn a_sign_in_must_last_as_long_as_its_first_refresh_token() {
    let first = Duration::from_secs(4 * 60 * 60);
    let limited = |longest| problems(app().refresh_tokens(settings().sign_in_valid_for(longest)));
    assert_eq!(limited(first), [""; 0]);
    assert_eq!(
        limited(first - Duration::from_millis(1)),
        [
            "App::refresh_tokens: a sign-in would end before its first refresh token does: call \
             RefreshTokens::sign_in_valid_for(..) with no less than refresh_valid_for(..)"
        ]
    );
}

#[test]
fn check_6_a_tokens_field_needs_refresh_tokens() {
    let app = App::new()
        .without_discovery()
        .endpoint::<Login>()
        .jwt(Jwt::hs256(SECRET));
    assert_eq!(
        problems(app),
        [
            "`Login`: nothing provides `Tokens` for the field `tokens`: turn refresh tokens on \
             with App::refresh_tokens"
        ]
    );
}

#[tokio::test]
async fn the_application_does_not_start_with_a_problem() {
    capture_logs();
    let error = endpoints()
        .refresh_tokens(RefreshTokens::new())
        .into_router()
        .await
        .unwrap_err();
    let text = error.to_string();
    for part in [
        "App::jwt",
        "access_valid_for",
        "refresh_valid_for",
        "App::refresh_tokens",
    ] {
        assert!(text.contains(part), "{text}");
    }
}

// What only a database can show.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod shared_database {
    #[cfg(feature = "mysql")]
    use hworks::sea_orm::sqlx;
    use hworks::sea_orm::{ConnectionTrait, Statement};
    use hworks::{Running, StartOptions};

    use super::*;

    async fn start(app: App, testing: bool, background: bool) -> Result<Running, String> {
        let options = StartOptions {
            testing,
            background,
        };
        app.assemble()
            .start(options)
            .await
            .map_err(|error| error.to_string())
    }

    async fn two_instances_of_one_application(url: String) {
        let one = TestApp::new(app().database(url.as_str())).await;
        let two = TestApp::new(app().database(url.as_str())).await;

        let first = login(&one, "ann").await;
        let second = refresh(&two, "ann", &first.refresh_token).await;
        assert_eq!(second.status(), StatusCode::OK);
        assert_refused(refresh(&one, "ann", &first.refresh_token).await);
        for _ in 0..50 {
            let pair = login(&one, "ann").await;
            redeem_at_once(&[&one, &two], &pair.refresh_token).await;
        }

        let pair = login(&one, "ann").await;
        let request = TokenRequest {
            user_id: "ann".into(),
            refresh_token: pair.refresh_token,
        };
        let here = one.services().get::<Tokens>().unwrap();
        let there = two.services().get::<Tokens>().unwrap();
        let renewal = here.redeem(&request).await.unwrap();
        there.revoke("ann").await.unwrap();
        assert!(renewal.issue(&Principal::new("ann")).await.is_err());
    }
    crate::databases::on_every_database!(two_instances_of_one_application);

    async fn a_missing_table_stops_the_start_and_names_the_command(url: String) {
        let plain = || app().database(url.as_str());
        let error = start(plain(), false, false).await.err().unwrap();
        for part in ["`hworks_refresh_tokens`", "cargo hworks migrate"] {
            assert!(error.contains(part), "{error}");
        }
        // Made once, left alone the second time, then only looked for.
        for app in [
            plain().migrate_on_start(),
            plain().migrate_on_start(),
            plain(),
        ] {
            start(app, false, false).await.unwrap();
        }
    }
    crate::databases::on_every_database!(a_missing_table_stops_the_start_and_names_the_command);

    // Whether a sign-in goes on is not known then, so its token opens nothing.
    async fn nobody_gets_in_when_the_sign_ins_cannot_be_read(url: String) {
        let app = app().endpoint::<Claims>().refresh_tokens(at_once());
        let app = TestApp::new(app.database(url)).await;
        let pair = login(&app, "ann").await;
        assert!(signed_in(&app, &pair).await);
        let db = app.services().get::<Db>().unwrap();
        let drop = "DROP TABLE hworks_refresh_tokens";
        db.execute_unprepared(drop).await.unwrap();

        assert_eq!(me(&app, &pair.access_token).await.status(), 500);
        // Also where nobody has to sign in. Who sends no token is not looked up.
        let open = || app.request(Method::GET, "/claims");
        let bearer = format!("Bearer {}", pair.access_token);
        let res = open().header("authorization", bearer).send().await;
        assert_eq!(res.status(), 500);
        assert!(!res.text().contains("hworks_refresh_tokens"));
        assert_eq!(open().send().await.status(), 200);
    }
    super::databases::on_every_database!(nobody_gets_in_when_the_sign_ins_cannot_be_read);

    async fn rows(db: &Db) -> i64 {
        let count = Statement::from_string(
            db.get_database_backend(),
            "SELECT COUNT(*) FROM hworks_refresh_tokens",
        );
        let row = db.query_one_raw(count).await.unwrap().unwrap();
        row.try_get_by_index(0).unwrap()
    }

    async fn expired_rows_are_swept_in_the_background(url: String) {
        let short = settings().refresh_valid_for(Duration::from_secs(1));
        let app = app().refresh_tokens(short).database(url);
        let running = start(app, true, true).await.unwrap();
        let tokens = running.services().get::<Tokens>().unwrap();
        let db = running.services().get::<Db>().unwrap();
        for user in ["ann", "ann", "ben"] {
            let _ = tokens.issue(&Principal::new(user)).await.unwrap();
        }
        assert_eq!(rows(&db).await, 3);

        let started = std::time::Instant::now();
        while rows(&db).await > 0 {
            assert!(started.elapsed() < Duration::from_secs(10), "not swept");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        running.shutdown().await;
    }
    crate::databases::on_every_database!(expired_rows_are_swept_in_the_background);

    async fn the_cap_holds_in_the_table(url: String) {
        let app = TestApp::new(app().database(url)).await;
        for _ in 0..130 {
            login(&app, "ann").await;
        }
        login(&app, "ben").await;
        let db = app.services().get::<Db>().unwrap();
        assert_eq!(rows(&db).await, 101);
    }
    crate::databases::on_every_database!(the_cap_holds_in_the_table);

    // Runs `setting` on every connection the pool opens, and checks that it did.
    #[cfg(feature = "mysql")]
    async fn with_session(url: &str, setting: &'static str, value: (&'static str, &str)) -> App {
        let mut options = hworks::sea_orm::ConnectOptions::new(url);
        options.map_sqlx_mysql_pool_opts(move |pool| {
            pool.after_connect(move |connection, _| {
                Box::pin(async move {
                    sqlx::Executor::execute(connection, setting).await?;
                    Ok(())
                })
            })
        });
        let test = TestApp::new(app().database(options.clone())).await;
        let db = test.services().get::<Db>().unwrap();
        let pool = db.get_mysql_connection_pool();
        let mut held = Vec::new();
        for _ in 0..pool.options().get_max_connections() {
            let mut connection = pool.acquire().await.unwrap();
            let found: String = sqlx::query_scalar(value.0)
                .fetch_one(&mut *connection)
                .await
                .unwrap();
            assert_eq!(found, value.1);
            held.push(connection);
        }
        assert!(held.len() > 1);
        app().database(options)
    }

    // MySQL's default is REPEATABLE READ, which the other tests run under.
    #[cfg(feature = "mysql")]
    async fn read_committed(url: String) {
        let app = || {
            with_session(
                &url,
                "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
                ("SELECT @@SESSION.transaction_isolation", "READ-COMMITTED"),
            )
        };
        nobody_refreshing_in_a_loop_keeps_a_session_after_revoke(app().await).await;
        a_redeem_racing_revoke_never_leaves_a_working_token(app().await).await;
        a_renewal_that_succeeds_beside_a_login_gives_a_working_token(app().await).await;
        logins_at_once_leave_a_user_within_the_cap(app().await).await;
    }

    // Without strict mode an id too long for the column would be cut, not refused.
    #[cfg(feature = "mysql")]
    async fn not_strict(url: String) {
        let app = with_session(
            &url,
            "SET SESSION sql_mode = ''",
            ("SELECT @@SESSION.sql_mode", ""),
        );
        a_user_id_over_255_bytes_is_refused(app.await).await;
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    #[ignore = "needs a MySQL server: set HWORKS_TEST_MYSQL_URL"]
    async fn mysql_under_read_committed() {
        databases::run(databases::Engine::Mysql, read_committed).await;
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    #[ignore = "needs a MariaDB server: set HWORKS_TEST_MARIADB_URL"]
    async fn mariadb_under_read_committed() {
        databases::run(databases::Engine::MariaDb, read_committed).await;
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    #[ignore = "needs a MySQL server: set HWORKS_TEST_MYSQL_URL"]
    async fn mysql_without_strict_mode() {
        databases::run(databases::Engine::Mysql, not_strict).await;
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    #[ignore = "needs a MariaDB server: set HWORKS_TEST_MARIADB_URL"]
    async fn mariadb_without_strict_mode() {
        databases::run(databases::Engine::MariaDb, not_strict).await;
    }
}
