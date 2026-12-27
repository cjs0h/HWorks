// The `make` commands for commands, jobs, events, processors, services and middleware, run as
// the binary. Nothing here compiles a generated project; `make_messaging_build.rs` does.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn folder(name: &str) -> PathBuf {
    let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("make-messaging")
        .join(name);
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    folder
}

fn hworks(folder: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-hworks"))
        .arg("hworks")
        .args(arguments)
        .current_dir(folder)
        .output()
        .unwrap()
}

#[track_caller]
fn succeeds(folder: &Path, arguments: &[&str]) -> String {
    let output = hworks(folder, arguments);
    assert!(
        output.status.success(),
        "{arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

// What `cargo hworks make <arguments>` printed.
#[track_caller]
fn make(project: &Path, arguments: &str) -> String {
    let arguments: Vec<&str> = std::iter::once("make")
        .chain(arguments.split_whitespace())
        .collect();
    succeeds(project, &arguments)
}

// Everything under `folder`, files and folders.
fn disk(folder: &Path) -> BTreeMap<PathBuf, String> {
    let mut found = BTreeMap::new();
    let mut pending = vec![folder.to_owned()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let holds = if path.is_dir() {
                pending.push(path.clone());
                "folder".to_owned()
            } else {
                fs::read_to_string(&path).unwrap()
            };
            found.insert(path.strip_prefix(folder).unwrap().to_owned(), holds);
        }
    }
    found
}

// Fails with a message that has `why` in it, and leaves the project alone.
#[track_caller]
fn refused(project: &Path, arguments: &str, why: &str) {
    let before = disk(project);
    let arguments: Vec<&str> = std::iter::once("make")
        .chain(arguments.split_whitespace())
        .collect();
    let output = hworks(project, &arguments);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{arguments:?} was accepted");
    assert!(error.contains(why), "{arguments:?}: {error}");
    assert_eq!(disk(project), before, "{arguments:?} changed the disk");
}

fn new_project(name: &str) -> PathBuf {
    let folder = folder(name);
    succeeds(&folder, &["new", "demo"]);
    folder.join("demo")
}

fn write(project: &Path, path: &str, content: &str) {
    let path = project.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

// A project laid out as a new one, with the root file given.
fn bare_project(name: &str, main: &str) -> PathBuf {
    let folder = folder(name);
    write(&folder, "Cargo.toml", "[package]\nname = \"demo\"\n");
    write(&folder, "src/main.rs", main);
    folder
}

#[track_caller]
fn has(project: &Path, path: &str, parts: &[&str]) {
    let text = fs::read_to_string(project.join(path)).unwrap();
    for part in parts {
        assert!(text.contains(part), "{path} lacks {part:?}:\n{text}");
    }
    for part in [
        concat!("todo", "!"),
        concat!("unimplemented", "!"),
        "unsafe {",
        "@@",
    ] {
        assert!(!text.contains(part), "{path} has {part:?}:\n{text}");
    }
}

const APP_TEST: &str = "        let app = crate::test_app().await;\n";

#[test]
fn a_command_has_its_handler_and_a_test_that_sends_it() {
    let project = new_project("command");

    let said = make(&project, "command SendNote to:email note:text? at:datetime");

    assert_eq!(
        said,
        "created src/commands/mod.rs\ncreated src/commands/send_note.rs\nchanged src/main.rs\n"
    );
    assert_eq!(
        fs::read_to_string(project.join("src/commands/send_note.rs")).unwrap(),
        r#"use hworks::prelude::*;
use hworks::sea_orm::entity::prelude::DateTimeUtc;

#[command]
pub struct SendNote {
    pub to: String,
    pub note: Option<String>,
    pub at: DateTimeUtc,
}

#[command_handler]
pub struct SendNoteHandler;

impl CommandHandler for SendNoteHandler {
    type Command = SendNote;

    async fn handle(&self, _: SendNote) -> Result<()> {
        hworks::tracing::info!("handling SendNote (to, note, at)");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[cfg_attr(not(feature = "database-tests"), ignore = "database-tests is off")]
    async fn is_handled() {
        let app = crate::test_app().await;
        let command = SendNote {
            to: "user1@example.com".to_owned(),
            note: None,
            at: "2030-01-01T03:04:05Z".parse().unwrap(),
        };

        app.bus().send(command).await.unwrap();
    }
}
"#
    );
    has(&project, "src/main.rs", &["mod commands;\n"]);
    has(&project, "src/commands/mod.rs", &["pub mod send_note;\n"]);
}

#[test]
fn a_result_or_a_stream_is_typed_and_never_made_up() {
    let project = new_project("result");

    make(
        &project,
        "command get_total order_id:bigint --result decimal",
    );
    make(&project, "command FindName user:int --result string?");
    make(&project, "command CountUp to:int --stream bigint");
    make(&project, "command TagNote note:ref:note");

    has(
        &project,
        "src/commands/get_total.rs",
        &[
            "#[command(result = Decimal)]",
            "Result<Decimal>",
            "hworks::StatusCode::NOT_IMPLEMENTED",
            "assert_eq!(error.status(), 501);",
            APP_TEST,
        ],
    );
    has(
        &project,
        "src/commands/find_name.rs",
        &[
            "#[command(result = Option<String>)]",
            "Ok(None)",
            "assert!(result.is_none());",
        ],
    );
    has(
        &project,
        "src/commands/count_up.rs",
        &[
            "#[command(stream = i64)]",
            "impl StreamHandler for CountUpHandler",
            "_out: Sender<i64>",
            "app.bus().stream(command)",
        ],
    );
    has(
        &project,
        "src/commands/tag_note.rs",
        &["pub note_id: i32,", "TagNote { note_id: 1 }"],
    );
}

#[test]
fn a_message_may_have_a_field_called_id() {
    let project = new_project("id");

    make(&project, "command Archive id:int");

    has(&project, "src/commands/archive.rs", &["pub id: i32,"]);
}

#[test]
fn a_job_is_queued_and_run_by_its_test() {
    let project = new_project("job");

    make(&project, "job SendWelcome user_id:int");

    has(
        &project,
        "src/jobs/send_welcome.rs",
        &[
            "#[command]\npub struct SendWelcome {\n    pub user_id: i32,\n}",
            "tracing::info!(\"handling SendWelcome (user_id)\")",
            "app.jobs().enqueue(command)",
            "app.run_jobs().await;",
            "result::<SendWelcome>(id)",
        ],
    );
}

#[test]
fn an_event_and_its_handlers() {
    let project = new_project("events");

    make(&project, "event OrderPlaced order_id:bigint note:string?");
    make(&project, "handler SendReceipt --event OrderPlaced");

    has(
        &project,
        "src/events/order_placed.rs",
        &[
            "#[event]\npub struct OrderPlaced {\n    pub order_id: i64,\n    pub note: Option<String>,\n}",
        ],
    );
    has(
        &project,
        "src/handlers/send_receipt.rs",
        &[
            "use crate::events::order_placed::OrderPlaced;",
            "#[event_handler]\npub struct SendReceipt;",
            "type Event = OrderPlaced;",
            "SendReceipt handles OrderPlaced (order_id, note)",
            "order_id: Default::default(),",
            "app.bus().publish(event).await.unwrap();",
        ],
    );

    // Events written by hand, one of them in a file that nothing declares yet.
    write(
        &project,
        "src/events/stock.rs",
        "use hworks::prelude::*;\n\n#[event]\npub struct Sold;\n\n#[event]\npub struct \
         Restocked {\n    pub shelf: Shelf,\n}\n",
    );
    make(&project, "handler CountSales --event Sold");
    let said = make(&project, "handler Refill --event Restocked");
    has(&project, "src/events/mod.rs", &["pub mod stock;"]);
    has(
        &project,
        "src/handlers/count_sales.rs",
        &["use crate::events::stock::Sold;", "let event = Sold;"],
    );
    // A test that could not be compiled is not written, and the developer is told.
    assert!(
        said.contains("next: write a test for `Refill`: none was written for `Restocked`"),
        "{said}"
    );
    assert!(said.contains("`shelf`"), "{said}");
    let refill = fs::read_to_string(project.join("src/handlers/refill.rs")).unwrap();
    assert!(!refill.contains("#[cfg(test)]"), "{refill}");

    write(
        &project,
        "src/events/hidden.rs",
        "use hworks::prelude::*;\n\n#[event]\nstruct Hidden;\n",
    );
    refused(
        &project,
        "handler Peek --event Hidden",
        "`Hidden` is not `pub`",
    );
}

#[test]
fn a_processor_of_each_kind() {
    let project = new_project("processors");

    let attached = make(&project, "processor TenantCheck");
    let after = make(&project, "processor AuditLog --post");
    make(&project, "processor Stamp --global");
    make(&project, "processor Measure --post --global");

    assert!(
        attached.contains(
            "next: in an endpoint's `configure`, add \
             `c.pre_processor::<crate::processors::tenant_check::TenantCheck>();`"
        ),
        "{attached}"
    );
    assert!(after.contains("c.post_processor::<"), "{after}");
    has(
        &project,
        "src/processors/tenant_check.rs",
        &[
            "#[allow(dead_code)]\n#[processor]",
            "impl<E: Endpoint> PreProcessor<E> for TenantCheck",
            "struct TenantCheckProbe;",
            ".pre_processor::<TenantCheck>()",
            "app.call::<TenantCheckProbe>(())",
        ],
    );
    has(
        &project,
        "src/processors/audit_log.rs",
        &[
            "impl<E: Endpoint> PostProcessor<E> for AuditLog",
            "ctx.result.is_ok()",
        ],
    );
    has(
        &project,
        "src/processors/stamp.rs",
        &["impl GlobalPreProcessor for Stamp", "GlobalPreContext<'_>"],
    );
    has(
        &project,
        "src/processors/measure.rs",
        &["impl GlobalPostProcessor for Measure", "ctx.status()"],
    );
    has(
        &project,
        "src/main.rs",
        &[
            ".global_pre_processor::<processors::stamp::Stamp>(Order::Before)\n",
            ".global_post_processor::<processors::measure::Measure>(Order::After)\n",
        ],
    );
    for global in ["stamp", "measure"] {
        let file = project.join(format!("src/processors/{global}.rs"));
        assert!(!fs::read_to_string(file).unwrap().contains("dead_code"));
    }
}

#[test]
fn a_processor_of_callers_joins_the_application_with_a_way_to_sign_in() {
    let project = new_project("callers");

    let said = make(&project, "processor ActiveOrg --caller");

    assert!(said.contains("next: set JWT_SECRET"), "{said}");
    has(
        &project,
        "src/processors/active_org.rs",
        &[
            "#[processor]\npub struct ActiveOrg;",
            "impl CallerProcessor for ActiveOrg",
            "const HEADER: &'static str = \"\";",
            ".caller_processor::<ActiveOrg>()",
            "\"/_probe/active_org\"",
        ],
    );
    has(
        &project,
        "src/main.rs",
        &[
            ".jwt(Jwt::hs256(Env(\"JWT_SECRET\")))\n",
            ".caller_processor::<processors::active_org::ActiveOrg>()\n",
        ],
    );
    let file = project.join("src/processors/active_org.rs");
    assert!(!fs::read_to_string(file).unwrap().contains("dead_code"));

    let before = disk(&project);
    make(&project, "processor ActiveOrg --caller");
    assert_eq!(disk(&project), before);
    for other in ["--post", "--global"] {
        refused(
            &project,
            &format!("processor Other --caller {other}"),
            "cannot be used with",
        );
    }
}

#[test]
fn a_service_and_a_middleware() {
    let project = new_project("service");

    make(&project, "service Billing");
    make(&project, "middleware LogCommands");

    has(
        &project,
        "src/services/billing.rs",
        &[
            "#[service]\npub struct Billing {\n    db: Db,\n}",
            "app.service::<Billing>();",
        ],
    );
    has(
        &project,
        "src/middleware/log_commands.rs",
        &[
            "#[command_middleware]\npub struct LogCommands;",
            "succeeded = outcome.succeeded()",
            "#[command(name = \"test.log_commands\")]",
        ],
    );
    has(
        &project,
        "src/main.rs",
        &[".command_middleware::<middleware::log_commands::LogCommands>()\n"],
    );
}

#[test]
fn an_application_of_another_shape_is_told_what_to_add() {
    let main = "use hworks::prelude::*;\n\nfn app() -> App {\n    let app = App::new();\n    \
                app\n}\n\nfn main() {}\n";
    let project = bare_project("shape", main);

    let processor = make(&project, "processor Stamp --global");
    let caller = make(&project, "processor Org --caller");
    let middleware = make(&project, "middleware Log");
    make(&project, "service Billing");

    assert!(
        caller.contains("next: add `.caller_processor::<processors::org::Org>()`"),
        "{caller}"
    );
    has(&project, "src/processors/org.rs", &["#[allow(dead_code)]"]);
    assert!(
        processor.contains(
            "next: add `.global_pre_processor::<processors::stamp::Stamp>(Order::Before)` to \
             the application that `app()` returns"
        ),
        "{processor}"
    );
    assert!(
        middleware.contains("next: add `.command_middleware::<middleware::log::Log>()`"),
        "{middleware}"
    );
    has(
        &project,
        "src/processors/stamp.rs",
        &["#[allow(dead_code)]"],
    );
    has(&project, "src/middleware/log.rs", &["#[allow(dead_code)]"]);
    // No database: no field for one.
    has(
        &project,
        "src/services/billing.rs",
        &["pub struct Billing;"],
    );
    refused(
        &project,
        "command A at:datetime",
        "field `at` needs hworks with a database",
    );
    refused(
        &project,
        "event A id_of:uuid",
        "field `id_of` needs hworks with a database",
    );
}

#[test]
fn an_application_without_discovery_has_what_is_made_registered() {
    let main = "use hworks::prelude::*;\n\npub fn app() -> App {\n    App::new()\n        \
                .without_discovery()\n}\n\nfn main() {}\n";
    let project = bare_project("by-hand", main);

    make(&project, "command Ping");
    make(&project, "event Pinged");
    make(&project, "handler OnPing --event Pinged");
    make(&project, "processor Stamp");
    make(&project, "middleware Log");

    has(
        &project,
        "src/main.rs",
        &[
            ".command_handler::<commands::ping::PingHandler>()",
            ".event_handler::<handlers::on_ping::OnPing>()",
            ".command_middleware::<middleware::log::Log>()",
        ],
    );
    has(
        &project,
        "src/processors/stamp.rs",
        &[".endpoint::<StampProbe>()"],
    );
    has(
        &project,
        "src/middleware/log.rs",
        &[".command_handler::<ProbeHandler>()"],
    );
}

#[test]
fn without_an_app_function_the_tests_make_an_application() {
    let project = bare_project("no-app", "fn main() {}\n");

    make(&project, "command Ping");
    make(&project, "processor Stamp");

    has(
        &project,
        "src/commands/ping.rs",
        &[
            "App::new()",
            ".without_discovery()",
            ".command_handler::<PingHandler>()",
        ],
    );
    has(
        &project,
        "src/processors/stamp.rs",
        &[".without_discovery()", ".endpoint::<StampProbe>()"],
    );
}

// One of each, as a developer would type them.
const EVERY: &[&str] = &[
    "command Ping",
    "job Sweep",
    "event Pinged",
    "handler OnPing --event Pinged",
    "processor Check",
    "processor Stamp --global",
    "service Billing",
    "middleware Log",
    "group Admin --roles admin,staff",
    "group Public --anonymous",
];

#[test]
fn every_test_starts_with_the_test_app_of_a_new_project() {
    let project = new_project("shared-start");
    for arguments in EVERY {
        make(&project, arguments);
    }
    make(&project, "resource Post title:string note:ref:note");
    make(&project, "auth");
    let mut tested = 0;
    for (file, text) in disk(&project) {
        let starts = text.matches("crate::test_app().await").count();
        assert_eq!(
            text.contains("TestApp::new("),
            file.ends_with("src/main.rs"),
            "{file:?}"
        );
        tested += starts;
    }
    assert_eq!(tested, 1 + EVERY.len() - 1 + 1 + 1);
}

#[test]
fn a_name_that_would_not_compile_is_refused() {
    let project = new_project("unnamed");
    for (arguments, why) in [
        ("command Command", "CommandHandler"),
        ("job Stream", "StreamHandler"),
        ("event Events", "`events` cannot be a module of `events`"),
        (
            "service Services",
            "`services` cannot be a module of `services`",
        ),
    ] {
        refused(&project, arguments, why);
    }
}

#[test]
fn a_second_run_changes_nothing_and_other_content_is_not_overwritten() {
    let project = new_project("twice");
    for arguments in EVERY {
        make(&project, arguments);
    }
    let before = disk(&project);
    for arguments in EVERY {
        make(&project, arguments);
        assert_eq!(disk(&project), before, "{arguments}");
    }
    for arguments in ["command Ping id:int", "event Pinged id:int"] {
        refused(&project, arguments, "nothing is overwritten");
    }
}

#[test]
fn a_dry_run_says_what_it_would_do_and_writes_nothing() {
    let project = new_project("dry");
    make(&project, "event Pinged");
    let before = disk(&project);

    for arguments in EVERY.iter().filter(|a| !a.starts_with("event")) {
        let said = make(&project, &format!("{arguments} --dry-run"));
        assert!(said.starts_with("would create src/"), "{arguments}: {said}");
    }
    let said = make(&project, "event Other --dry-run");
    assert_eq!(
        said,
        "would create src/events/other.rs\nwould change src/events/mod.rs\n"
    );
    assert_eq!(disk(&project), before);
}

#[test]
fn what_cannot_be_generated_is_refused_and_writes_nothing() {
    let project = new_project("refused");
    make(&project, "command Ping");
    make(&project, "job Sweep");
    make(&project, "event Pinged");

    let long = "A".repeat(65);
    for kind in [
        "command",
        "job",
        "event",
        "processor",
        "service",
        "middleware",
        "group",
    ] {
        for name in ["../x", "a-b", "type", "1a", "Pöst", long.as_str()] {
            refused(
                &project,
                &format!("{kind} {name}"),
                "cannot be used as a name",
            );
        }
        for name in ["Result", "Bus", "Probe", "EventHandler", "date"] {
            refused(
                &project,
                &format!("{kind} {name}"),
                "cannot be used as a name",
            );
        }
    }
    refused(
        &project,
        "handler Bus --event Pinged",
        "cannot be used as a name",
    );
    refused(
        &project,
        "handler X --event ../x",
        "cannot be used as a name",
    );
    refused(
        &project,
        "handler X --event Nothing",
        "there is no event `Nothing`",
    );
    refused(
        &project,
        "handler Pinged --event Pinged",
        "a name of its own",
    );
    refused(
        &project,
        "job Ping",
        "src/commands/ping.rs has a command named `Ping`",
    );
    refused(
        &project,
        "command Sweep",
        "src/jobs/sweep.rs has a command named `Sweep`",
    );
    for kind in ["command A", "job A", "event A"] {
        for (fields, why) in [
            ("x:str", "`str` is not a type"),
            ("x", "give it a type"),
            ("x:int x:int", "given twice"),
            ("X:int", "field \"X\""),
            ("x:string:unique", "field `x`: only a column of an entity"),
            ("x:ref:nothing", "there is no entity `nothing`"),
        ] {
            refused(&project, &format!("{kind} {fields}"), why);
        }
    }
    refused(
        &project,
        "command A --result str",
        "--result \"str\": `str` is not a type",
    );
    refused(
        &project,
        "command A --stream ref:note",
        "--stream \"ref:note\": give a type",
    );
    refused(&project, "command A --result int:unique", "give a type");
    refused(
        &project,
        "command A --result int --stream int",
        "cannot be used with",
    );

    // A module written inline cannot be given another.
    let main = project.join("src/main.rs");
    let text = fs::read_to_string(&main).unwrap();
    fs::write(&main, format!("{text}\nmod services {{}}\n")).unwrap();
    refused(&project, "service Billing", "add it by hand");

    let empty = folder("not-a-project");
    for arguments in EVERY {
        refused(&empty, arguments, "is not a project");
    }
}
