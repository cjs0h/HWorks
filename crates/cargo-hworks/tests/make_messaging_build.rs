// Compiles and tests projects that `make command`, `job`, `event`, `handler`, `processor`,
// `service`, `middleware` and `group` have written into. They are made in the temporary folder, outside
// this workspace, and share the target folder of `scaffold_build.rs`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("hworks-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[track_caller]
fn run(program: &str, folder: &Path, arguments: &[&str]) -> String {
    let output = Command::new(program)
        .args(arguments)
        .current_dir(folder)
        // Without the variables a generated application reads.
        .env_remove("DATABASE_URL")
        .env_remove("JWT_SECRET")
        .env_remove("COOKIE_KEY")
        .env("TEST_DATABASE_URL", "sqlite::memory:")
        .env(
            "CARGO_TARGET_DIR",
            Path::new(env!("CARGO_TARGET_TMPDIR")).join("scaffold"),
        )
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{arguments:?}: {text}");
    text
}

#[track_caller]
fn hworks(folder: &Path, arguments: &str) -> String {
    let arguments: Vec<&str> = std::iter::once("hworks")
        .chain(arguments.split_whitespace())
        .collect();
    run(env!("CARGO_BIN_EXE_cargo-hworks"), folder, &arguments)
}

#[track_caller]
fn builds_cleanly(project: &Path, tests: usize) {
    let out = run(env!("CARGO"), project, &["test"]);
    let expected = format!("test result: ok. {tests} passed; 0 failed; 0 ignored");
    assert!(out.contains(&expected), "{out}");
    run(
        env!("CARGO"),
        project,
        &["clippy", "--all-targets", "--", "-D", "warnings"],
    );
    run(env!("CARGO"), project, &["fmt", "--check"]);
}

// Each has a test, but the events.
const EVERY: &[&str] = &[
    "command Ping",
    "command GetName user:int --result string",
    "command MaybeName user:int --result int?",
    "command CountUp to:int --stream bigint",
    "job SendWelcome user_id:int",
    "event Pinged",
    "event Unheard id_of:int",
    "handler OnPing --event Pinged",
    "processor TenantCheck",
    "processor AuditLog --post",
    "processor Stamp --global",
    "processor Measure --post --global",
    "service Billing",
    "middleware LogCommands",
    "group Admin --roles admin,staff",
    "group Public --anonymous",
    "group Shop --prefix /shops/{shop}",
    "group Audited --prefix / --roles auditor",
    "processor ActiveOrg --caller",
];

#[test]
#[ignore = "compiles generated projects"]
fn every_generator_on_every_database() {
    for db in ["sqlite", "postgres", "mysql"] {
        let folder = Folder::new(&format!("messaging-{db}"));
        let name = format!("messaging-{db}");
        hworks(&folder.0, &format!("new {name} --db {db}"));
        let project = folder.0.join(name);

        for arguments in EVERY {
            hworks(&project, &format!("make {arguments}"));
        }
        // Every type of field, names long enough for rustfmt to wrap, and a reference.
        hworks(
            &project,
            "make command Everything text_of:string long_text:text mail:email link:url int_of:int \
             big:bigint real:float money:decimal? flag:bool key:uuid at:datetime day:date? \
             extra:json note:ref:note",
        );
        hworks(
            &project,
            "make job RebuildTheSearchIndexOfEveryCustomerAccountNightly \
             the_identifier_of_the_account_to_rebuild:bigint",
        );
        hworks(
            &project,
            "make event MoneyReceived amount:decimal key:uuid at:datetime day:date extra:json? \
             note:ref:note",
        );
        hworks(&project, "make handler Book --event MoneyReceived");
        hworks(&project, "make command When --result datetime");
        hworks(&project, "make command Perhaps --result json?");
        hworks(
            &project,
            "make processor CheckThatTheTenantOfTheRequestIsStillPayingItsBills --global",
        );
        hworks(
            &project,
            "make middleware MeasureHowLongEveryCommandOfTheApplicationTakesToRun",
        );
        hworks(
            &project,
            "make service TheAccountingOfEverythingThatWasEverSoldToAnyone",
        );

        // The example endpoint's test, and one of each file but the three events.
        builds_cleanly(&project, 1 + (EVERY.len() - 2) + 8);
        if db == "sqlite" {
            // What only tests define is no endpoint of the application.
            let routes = hworks(&project, "routes");
            assert!(routes.contains("ListNotes"), "{routes}");
            assert!(!routes.contains("Probe"), "{routes}");

            // The tests made so far still run once `app()` asks who is calling.
            hworks(&project, "make resource Post title:string");
            run(env!("CARGO"), &project, &["test"]);
            let routes = hworks(&project, "routes");
            assert!(routes.contains("CreatePost"), "{routes}");
        }
    }
}

fn follow_the_step(project: &Path, out: &str) -> usize {
    let Some(step) = out.lines().find(|line| line.contains("`crate::app()`")) else {
        return 0;
    };
    let (call, rest) = step
        .strip_prefix("next: add `")
        .and_then(|step| step.split_once("` to `crate::app()` in the tests of "))
        .unwrap();
    let files: Vec<&str> = rest.split_once(": ").unwrap().0.split(", ").collect();
    for file in &files {
        let path = project.join(file);
        let text = fs::read_to_string(&path).unwrap();
        let signed = text.replace("crate::app()", &format!("crate::app(){call}"));
        fs::write(path, signed).unwrap();
    }
    run(env!("CARGO"), project, &["fmt"]);
    files.len()
}

#[test]
#[ignore = "compiles generated projects"]
fn every_generator_on_projects_of_another_shape() {
    let hworks_crate = concat!(env!("CARGO_MANIFEST_DIR"), "/../hworks");
    // No database and no discovery, and no `app()` at all.
    let without_discovery = "use hworks::prelude::*;\n\npub fn app() -> App {\n    App::new()\n        \
         .without_discovery()\n        .openapi(\"a project without a database\", \"0.1.0\")\n}\n\n\
         #[tokio::main]\nasync fn main() -> Result<(), Box<dyn std::error::Error>> {\n    \
         app().serve(\"127.0.0.1:3000\").await?;\n    Ok(())\n}\n";
    for (name, main) in [
        ("messaging-by-hand", without_discovery),
        ("messaging-no-app", "fn main() {}\n"),
    ] {
        let folder = Folder::new(name);
        let project = folder.0.join(name);
        fs::create_dir_all(project.join("src")).unwrap();
        let manifest = format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nhworks = {{ path = {hworks_crate:?} }}\n\
             tokio = {{ version = \"1\", features = [\"macros\", \"rt-multi-thread\"] }}\n"
        );
        fs::write(project.join("Cargo.toml"), manifest).unwrap();
        fs::write(project.join("src/main.rs"), main).unwrap();

        let mut told = 0;
        for arguments in EVERY {
            let out = hworks(&project, &format!("make {arguments}"));
            told += follow_the_step(&project, &out);
        }
        assert_eq!(told, if main == without_discovery { 7 } else { 0 });

        // The events have none.
        builds_cleanly(&project, EVERY.len() - 2);
    }
}
