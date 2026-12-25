// What an application does when `HWORKS_COMMAND` asks for a job instead of serving.
//
// The variable belongs to the process and setting it in a running one needs `unsafe`, so each
// test runs itself again in a child process that starts with it.

use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hworks::prelude::*;
use hworks::{Phase, StartOptions, StartupError};
use serde_json::Value;

const CHILD: &str = "HWORKS_TEST_CHILD";
// Never set by anything.
const UNSET: &str = "HWORKS_TEST_UNSET";

fn is_child() -> bool {
    std::env::var_os(CHILD).is_some()
}

#[track_caller]
fn rerun(test: &str, variables: &[(&str, &str)]) -> Output {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture"])
        .env(CHILD, "1")
        .env_remove("HWORKS_COMMAND")
        .env_remove("HWORKS_OUT")
        .env_remove("HWORKS_RELEASE")
        .env_remove("HWORKS_REPORT")
        .envs(variables.iter().copied())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{}", all(&output));
    // A filter that matches nothing succeeds too.
    assert!(text.contains("running 1 test"), "{text}");
    output
}

fn all(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn file(name: &str) -> PathBuf {
    let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("commands");
    fs::create_dir_all(&folder).unwrap();
    let file = folder.join(name);
    let _ = fs::remove_file(&file);
    file
}

fn block_on<T>(work: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(work)
}

#[derive(Clone)]
struct Clock;

#[endpoint]
struct Time {
    _clock: Clock,
}

impl Endpoint for Time {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/time").version(1).allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[endpoint]
struct Secret;

impl Endpoint for Secret {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/time").version(2);
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[endpoint]
struct Contradiction;

impl Endpoint for Contradiction {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/contradiction").allow_anonymous().roles(["admin"]);
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

// Set by anything that only a real start may run.
static STARTED: AtomicBool = AtomicBool::new(false);

fn started() {
    STARTED.store(true, Ordering::SeqCst);
}

// Every setting is unset and the database does not exist.
fn app() -> App {
    let app = App::new()
        .without_discovery()
        .endpoint::<Time>()
        .endpoint::<Secret>()
        .jwt(Jwt::hs256(Env(UNSET)))
        .require_setting("App::mail", Env(UNSET))
        .openapi("Clock", "1.0.0")
        .openapi_release("first", 1)
        .service_with(|_| async {
            started();
            Ok(Clock)
        })
        .on_start(Phase::BeforeServices, |_| async {
            started();
            Ok(())
        })
        .provide(Phase::AfterServices, |_| async {
            started();
            Ok(7u8)
        })
        .background(|_| async { started() })
        .on_stop(|_| async {
            started();
            Ok(())
        });
    #[cfg(feature = "postgres")]
    let app = app.database("postgres://nobody@127.0.0.1:1/none");
    app
}

fn expected(release: Option<&str>) -> Value {
    app().assemble().model().openapi_document(release).unwrap()
}

fn written(path: &PathBuf) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn a_command_listens_to_nothing_and_starts_nothing() {
    if is_child() {
        block_on(async {
            // A start that listened would fail on an address that is taken, and one that
            // served a listener it was given would not return.
            let taken = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = taken.local_addr().unwrap();
            app().serve(address).await.unwrap();
            app()
                .serve_with_shutdown(address, std::future::pending())
                .await
                .unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            app()
                .serve_listener(listener, std::future::pending())
                .await
                .unwrap();
            // Nor is the address read, which a start would refuse.
            app().serve(Env(UNSET)).await.unwrap();
            app()
                .serve_with_shutdown(Env(UNSET), std::future::pending())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        });
        assert!(!STARTED.load(Ordering::SeqCst));
        return;
    }
    let out = file("nothing.json");
    let output = rerun(
        "a_command_listens_to_nothing_and_starts_nothing",
        &[
            ("HWORKS_COMMAND", "openapi"),
            ("HWORKS_OUT", out.to_str().unwrap()),
        ],
    );
    assert!(!all(&output).contains("listening on"), "{}", all(&output));
    // Written with no setting read and no database there, as the application serves it.
    assert_eq!(written(&out), expected(None));
}

#[test]
fn openapi_writes_a_release_and_refuses_what_it_has_not() {
    if is_child() {
        let result = block_on(app().serve("127.0.0.1:0"));
        match std::env::var("HWORKS_RELEASE").unwrap().as_str() {
            "first" => result.unwrap(),
            _ => {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("no release `second`"), "{error}");
                assert!(error.contains("App::openapi_release"), "{error}");
                let none = App::new().without_discovery().serve("127.0.0.1:0");
                let error = block_on(none).unwrap_err().to_string();
                assert!(
                    error.contains("add App::openapi(title, version)"),
                    "{error}"
                );
            }
        }
        return;
    }
    for release in ["first", "second"] {
        let out = file(&format!("{release}.json"));
        rerun(
            "openapi_writes_a_release_and_refuses_what_it_has_not",
            &[
                ("HWORKS_COMMAND", "openapi"),
                ("HWORKS_OUT", out.to_str().unwrap()),
                ("HWORKS_RELEASE", release),
            ],
        );
        assert_eq!(out.exists(), release == "first");
        if release == "first" {
            assert_eq!(written(&out), expected(Some("first")));
            assert_ne!(written(&out), expected(None));
        }
    }
}

#[test]
fn a_structural_problem_stops_a_command() {
    if is_child() {
        let broken = || app().endpoint::<Contradiction>();
        let serve: StartupError = block_on(broken().serve("127.0.0.1:0")).unwrap_err();
        let router = block_on(broken().into_router()).unwrap_err();
        for error in [serve, router] {
            let error = error.to_string();
            assert!(error.contains("`Contradiction`"), "{error}");
            assert!(error.contains("remove allow_anonymous()"), "{error}");
        }
        assert!(!STARTED.load(Ordering::SeqCst));
        return;
    }
    let out = file("broken.json");
    for command in ["openapi", "migrate"] {
        rerun(
            "a_structural_problem_stops_a_command",
            &[
                ("HWORKS_COMMAND", command),
                ("HWORKS_OUT", out.to_str().unwrap()),
            ],
        );
    }
    assert!(!out.exists());
}

#[test]
fn an_unknown_command_is_an_error_and_nothing_is_served() {
    if is_child() {
        let command = std::env::var("HWORKS_COMMAND").unwrap();
        let serve = block_on(app().serve("127.0.0.1:0")).unwrap_err();
        let router = block_on(app().into_router()).unwrap_err();
        for error in [serve, router] {
            let error = error.to_string();
            let expected = if command == "openapi" {
                "needs HWORKS_OUT"
            } else {
                "is not a command"
            };
            assert!(error.contains(expected), "{error}");
        }
        assert!(!STARTED.load(Ordering::SeqCst));
        return;
    }
    for command in ["serve", "Migrate", "", "openapi"] {
        let output = rerun(
            "an_unknown_command_is_an_error_and_nothing_is_served",
            &[("HWORKS_COMMAND", command)],
        );
        assert!(!all(&output).contains("listening on"), "{}", all(&output));
    }
}

#[test]
fn into_router_ends_the_process_once_the_job_is_done() {
    if is_child() {
        // No line end, so it is only seen if the output is flushed on the way out.
        print!("half a line");
        let _ = block_on(app().into_router());
        panic!("into_router() returned");
    }
    let out = file("router.json");
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "into_router_ends_the_process_once_the_job_is_done",
            "--exact",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("HWORKS_COMMAND", "openapi")
        .env("HWORKS_OUT", &out)
        .env_remove("HWORKS_RELEASE")
        .env_remove("HWORKS_REPORT")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", all(&output));
    assert!(all(&output).contains("half a line"), "{}", all(&output));
    assert!(!all(&output).contains("returned"), "{}", all(&output));
    assert_eq!(written(&out), expected(None));
}

#[test]
fn a_start_that_cannot_run_the_command_refuses() {
    // Nothing here keeps it from starting but the variable.
    let ready = || {
        App::new()
            .without_discovery()
            .endpoint::<Time>()
            .service(Clock)
            .background(|_| async { started() })
            .on_start(Phase::BeforeServices, |_| async {
                started();
                Ok(())
            })
    };
    if is_child() {
        for testing in [false, true] {
            let options = StartOptions {
                background: true,
                testing,
            };
            let Err(error) = block_on(ready().assemble().start(options)) else {
                panic!("the application started");
            };
            let error = error.to_string();
            assert!(error.contains("HWORKS_COMMAND is set"), "{error}");
            assert!(error.contains("App::serve"), "{error}");
            assert!(error.contains("App::into_router"), "{error}");
        }
        assert!(!STARTED.load(Ordering::SeqCst));
        return;
    }
    for command in ["migrate", "openapi", "nonsense", ""] {
        rerun(
            "a_start_that_cannot_run_the_command_refuses",
            &[("HWORKS_COMMAND", command)],
        );
    }
}

#[test]
fn a_test_app_ignores_the_command() {
    if is_child() {
        block_on(async {
            let app = App::new()
                .without_discovery()
                .endpoint::<Time>()
                .service(Clock);
            let app = TestApp::new(app).await;
            let response = app
                .request(hworks::http::Method::GET, "/v1/time")
                .send()
                .await;
            assert_eq!(response.status(), 204);
        });
        return;
    }
    for command in ["nonsense", "migrate"] {
        rerun(
            "a_test_app_ignores_the_command",
            &[("HWORKS_COMMAND", command)],
        );
    }
}

#[cfg(feature = "sqlite")]
#[test]
fn migrate_reads_only_the_database_setting() {
    if is_child() {
        block_on(async {
            let database = std::env::var("HWORKS_TEST_DATABASE").unwrap();
            app().database(database).serve("127.0.0.1:0").await.unwrap();
            assert!(!STARTED.load(Ordering::SeqCst));

            let none = App::new().without_discovery().serve("127.0.0.1:0");
            let error = none.await.unwrap_err().to_string();
            assert!(error.contains("add App::database(..)"), "{error}");

            let unset = app().database(Env(UNSET)).serve("127.0.0.1:0");
            let error = unset.await.unwrap_err().to_string();
            assert!(
                error.contains("App::database") && error.contains(UNSET),
                "{error}"
            );
        });
        return;
    }
    let database = file("migrate.db");
    let url = format!("sqlite:{}?mode=rwc", database.display());
    let output = rerun(
        "migrate_reads_only_the_database_setting",
        &[
            ("HWORKS_COMMAND", "migrate"),
            ("HWORKS_TEST_DATABASE", &url),
        ],
    );
    assert!(database.exists());
    assert!(all(&output).contains("nothing to do"), "{}", all(&output));
}

#[cfg(not(any(feature = "sqlite", feature = "postgres", feature = "mysql")))]
#[test]
fn migrate_needs_a_database_feature() {
    if is_child() {
        let error = block_on(app().serve("127.0.0.1:0")).unwrap_err();
        let error = error.to_string();
        assert!(error.contains("turn on the sqlite, postgres or mysql feature"));
        return;
    }
    rerun(
        "migrate_needs_a_database_feature",
        &[("HWORKS_COMMAND", "migrate")],
    );
}
