//! What the first version of this application found missing in the framework, each as the
//! smallest application that shows it.

use hworks::chrono::{DateTime, Utc};
use hworks::http::{Method, header};
use hworks::prelude::*;
use hworks::{BoxError, FileResponse};

const SECRET: &str = "a-test-secret-that-is-long-enough-for-hs256";

fn app() -> App {
    App::new().jwt(Jwt::hs256(SECRET))
}

#[response]
pub struct Moment {
    pub at: DateTime<Utc>,
}

#[endpoint]
pub struct Now;

impl Endpoint for Now {
    type Request = ();
    type Response = Moment;

    fn configure(c: &mut Config<Self>) {
        c.get("/now").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<Moment> {
        Ok(Moment { at: Utc::now() })
    }
}

#[tokio::test]
async fn a_response_may_hold_a_time() {
    let app = TestApp::new(app()).await;
    let before = Utc::now();
    assert!(app.call::<Now>(()).await.body().at >= before);
}

#[tokio::test]
async fn a_start_step_passes_an_api_error_on() {
    fn step() -> std::result::Result<(), BoxError> {
        Err(ApiError::conflict("taken"))?;
        Ok(())
    }
    let passed = step().unwrap_err();
    assert!(passed.to_string().contains("taken"), "{passed}");
}

#[service]
pub struct Repository;

#[tokio::test]
async fn a_test_gets_a_service_of_the_application() {
    let app = TestApp::new(app()).await;
    let _: Repository = app.service();
    assert!(app.services().get::<Repository>().is_some());
}

#[response]
pub struct Stamp {
    pub number: u32,
}

#[endpoint]
pub struct Charge;

impl Endpoint for Charge {
    type Request = ();
    type Response = Stamp;

    fn configure(c: &mut Config<Self>) {
        c.post("/charges").allow_anonymous().idempotent();
    }

    async fn handle(&self, _: ()) -> Result<Stamp> {
        Ok(Stamp { number: 1 })
    }
}

async fn charge(app: App) -> Option<String> {
    let app = TestApp::new(app).await;
    let res = app
        .request(Method::POST, "/charges")
        .header("idempotency-key", "one")
        .send()
        .await;
    res.header("idempotent-replayed").map(str::to_owned)
}

// Design 8.6: in the database when one is configured, to hold across restarts.
#[tokio::test]
async fn an_idempotency_key_outlives_the_application() {
    let file = std::env::temp_dir().join(format!("users-api-keys-{}.db", std::process::id()));
    let database = format!("sqlite:{}?mode=rwc", file.display());

    charge(app().database(database.as_str())).await;
    let again = charge(app().database(database.as_str())).await;

    let _ = std::fs::remove_file(file);
    assert_eq!(again.as_deref(), Some("true"));
}

#[endpoint]
pub struct Manifest;

impl Endpoint for Manifest {
    type Request = ();
    type Response = FileResponse;

    fn configure(c: &mut Config<Self>) {
        c.get("/manifest").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<FileResponse> {
        Ok(FileResponse::path(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/Cargo.toml"
        )))
    }
}

#[tokio::test]
async fn a_file_the_client_has_is_not_sent_again() {
    let app = TestApp::new(app()).await;
    let first = app.request(Method::GET, "/manifest").send().await;
    let tag = first.header("etag").expect("no ETag");

    let again = app
        .request(Method::GET, "/manifest")
        .header(header::IF_NONE_MATCH.as_str(), tag)
        .send()
        .await;

    assert_eq!(again.status(), 304);
}
