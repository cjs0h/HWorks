// The list `HWORKS_COMMAND=routes` writes, held against the router of the same application.
//
// As in `commands.rs`, each test runs itself again in a child process that has the variables.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hworks::http::Method;
use hworks::prelude::*;
use hworks::serde_json::{self, Value, json};
use hworks::{CacheSettings, Phase, UploadStream, Versioning};

const CHILD: &str = "HWORKS_TEST_CHILD";
// Never set by anything.
const UNSET: &str = "HWORKS_TEST_UNSET";

#[endpoint]
pub struct Open;

impl Endpoint for Open {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        // Kept by no cache, so not listed as cached.
        c.get("/")
            .allow_anonymous()
            .unversioned()
            .cache_with(CacheSettings::no_store());
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[request]
pub struct OneRequest {
    pub id: String,
}

#[endpoint]
pub struct SignedInOnly;

impl Endpoint for SignedInOnly {
    type Request = OneRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/things/{id}")
            .cache(Duration::from_secs(60))
            .output_cache(Duration::from_secs(60))
            .throttle(10, Duration::from_secs(1));
    }

    async fn handle(&self, _: OneRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[endpoint]
pub struct Ruled;

impl Endpoint for Ruled {
    type Request = OneRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.delete("/things/{id}")
            .roles(["admin", "owner"])
            .roles(["staff"])
            .permissions(["things.delete"])
            .policy(|_| true)
            .sign_in_by::<Jwt>()
            .idempotent()
            .max_body(100)
            .version(2)
            .deprecate_at(3);
    }

    async fn handle(&self, _: OneRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[request(form)]
pub struct PictureRequest {
    pub file: UploadedFile,
}

#[endpoint]
pub struct Picture;

impl Endpoint for Picture {
    type Request = PictureRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/pictures");
    }

    async fn handle(&self, _: PictureRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[request(form)]
pub struct VideoRequest {
    pub name: String,
    pub parts: UploadStream,
}

#[endpoint]
pub struct Video;

impl Endpoint for Video {
    type Request = VideoRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.put("/videos/{*name}").unversioned();
    }

    async fn handle(&self, _: VideoRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[request]
pub struct LogoRequest {
    pub image: RawBody,
}

#[endpoint]
pub struct Logo;

impl Endpoint for Logo {
    type Request = LogoRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.put("/logo").accepts(["image/png", "image/*"]);
    }

    async fn handle(&self, _: LogoRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[request(form)]
pub struct NoteRequest {
    pub text: String,
}

#[endpoint]
pub struct Note;

impl Endpoint for Note {
    type Request = NoteRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.patch("/notes");
    }

    async fn handle(&self, _: NoteRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[response]
pub struct Tick {
    pub at: u32,
}

pub struct Live;

impl EndpointGroup for Live {
    fn configure<E: Endpoint>(c: &mut Config<E>) {
        c.allow_anonymous();
    }
}

#[endpoint]
pub struct Ticks;

impl Endpoint for Ticks {
    type Request = ();
    type Response = EventStream<Tick>;

    fn configure(c: &mut Config<Self>) {
        c.get("/ticks").group::<Live>();
    }

    async fn handle(&self, _: ()) -> Result<EventStream<Tick>> {
        Ok(EventStream::from_stream(
            "tick",
            futures_util::stream::empty(),
        ))
    }
}

// Set by anything that only a real start may run.
static STARTED: AtomicBool = AtomicBool::new(false);

fn started() {
    STARTED.store(true, Ordering::SeqCst);
}

// Every endpoint above is discovered. Every setting is unset.
fn app() -> App {
    App::new()
        .route_prefix("/api")
        .versioning(Versioning::new().default_version(1))
        .jwt(Jwt::hs256(Env(UNSET)))
        .require_setting("App::mail", Env(UNSET))
        .openapi("Things", "1.0.0")
        .on_start(Phase::BeforeServices, |_| async {
            started();
            Ok(())
        })
        .provide(Phase::AfterServices, |_| async {
            started();
            Ok(7u8)
        })
        .background(|_| async { started() })
}

fn rerun(test: &str, variables: &[(&str, &str)]) -> Output {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture"])
        .env(CHILD, "1")
        .env_remove("HWORKS_COMMAND")
        .env_remove("HWORKS_OUT")
        .env_remove("HWORKS_REPORT")
        .envs(variables.iter().copied())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // A filter that matches nothing succeeds too.
    assert!(text.contains("running 1 test"), "{text}");
    output
}

fn entry(method: &str, path: &str, endpoint: &str, changes: Value) -> Value {
    let mut entry = json!({
        "method": method,
        "path": path,
        "endpoint": endpoint,
        "groups": [],
        "access": {
            "anonymous": false,
            "roles": [],
            "permissions": [],
            "policy": false,
            "sign_in_by": null,
        },
        "version": 1,
        "deprecated_at": null,
        "cache": false,
        "output_cache": false,
        "throttle": false,
        "idempotent": false,
        "max_body": null,
        "form": false,
        "upload": false,
        "accepts": null,
        "event_stream": false,
    });
    for (name, value) in changes.as_object().unwrap() {
        entry[name] = value.clone();
    }
    entry
}

fn anonymous() -> Value {
    json!({
        "anonymous": true,
        "roles": [],
        "permissions": [],
        "policy": false,
        "sign_in_by": null,
    })
}

fn listed() -> PathBuf {
    let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("routes");
    fs::create_dir_all(&folder).unwrap();
    folder.join(format!("{}.json", std::process::id()))
}

#[test]
fn the_list_is_the_endpoints_the_router_serves() {
    if std::env::var_os(CHILD).is_some() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let app = app();
        // There is no database there, which a command that went to it would find out.
        #[cfg(feature = "postgres")]
        let app = app.database("postgres://nobody@127.0.0.1:1/none");
        // Returns without listening, though the address is free.
        runtime.block_on(app.serve("127.0.0.1:0")).unwrap();
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });
        assert!(!STARTED.load(Ordering::SeqCst));
        return;
    }
    let out = listed();
    let _ = fs::remove_file(&out);
    let output = rerun(
        "the_list_is_the_endpoints_the_router_serves",
        &[
            ("HWORKS_COMMAND", "routes"),
            ("HWORKS_OUT", out.to_str().unwrap()),
        ],
    );
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(!log.contains("listening on"), "{log}");
    let routes: Value = serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();

    // By path and then method, with nothing of the framework's own such as `/openapi.json`.
    let expected = json!([
        entry(
            "GET",
            "/api",
            "Open",
            json!({"access": anonymous(), "version": null})
        ),
        entry(
            "PUT",
            "/api/v1/logo",
            "Logo",
            json!({"accepts": ["image/png", "image/*"]})
        ),
        entry("PATCH", "/api/v1/notes", "Note", json!({"form": true})),
        entry(
            "POST",
            "/api/v1/pictures",
            "Picture",
            json!({"form": true, "upload": true})
        ),
        entry(
            "GET",
            "/api/v1/things/{id}",
            "SignedInOnly",
            json!({"cache": true, "output_cache": true, "throttle": true})
        ),
        entry(
            "GET",
            "/api/v1/ticks",
            "Ticks",
            json!({"groups": ["Live"], "access": anonymous(), "event_stream": true})
        ),
        entry(
            "DELETE",
            "/api/v2/things/{id}",
            "Ruled",
            json!({
                "access": {
                    "anonymous": false,
                    "roles": [["admin", "owner"], ["staff"]],
                    "permissions": [["things.delete"]],
                    "policy": true,
                    "sign_in_by": ["Jwt"],
                },
                "version": 2,
                "deprecated_at": 3,
                "idempotent": true,
                "max_body": 100,
            })
        ),
        entry(
            "PUT",
            "/api/videos/{*name}",
            "Video",
            json!({"version": null, "form": true, "upload": true})
        ),
    ]);
    assert_eq!(routes, expected, "{routes:#}");
}

// Every listed route is one the application answers.
#[tokio::test]
async fn every_listed_route_is_served() {
    let app = TestApp::new(
        app()
            .jwt(Jwt::hs256("test-secret-that-is-long-enough-for-hs256"))
            .require_setting("App::mail", "set"),
    )
    .await;
    let endpoints = app.model().endpoints();
    assert_eq!(endpoints.len(), 8);
    for endpoint in endpoints {
        let path = endpoint.path.replace("{id}", "1").replace("{*name}", "a/b");
        let method: Method = endpoint.method.clone();
        let status = app.request(method, &path).send().await.status();
        assert!(
            status != 404 && status != 405,
            "{} {path}: {status}",
            endpoint.method
        );
    }
}
