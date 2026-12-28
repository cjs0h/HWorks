// `cargo hworks new` and `add`, run as the binary. Nothing here compiles a generated project;
// `scaffold_build.rs` does.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn folder(name: &str) -> PathBuf {
    let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("scaffold-fast")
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

fn succeeds(folder: &Path, arguments: &[&str]) -> String {
    let output = hworks(folder, arguments);
    assert!(
        output.status.success(),
        "{arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

// Everything under `folder`: what files hold, where links point, and the folders.
fn disk(folder: &Path) -> BTreeMap<PathBuf, String> {
    let mut found = BTreeMap::new();
    let mut pending = vec![folder.to_owned()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let kind = path.symlink_metadata().unwrap().file_type();
            let holds = if kind.is_symlink() {
                format!("link to {:?}", fs::read_link(&path).unwrap())
            } else if kind.is_dir() {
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

// Fails with a message that has `why` in it, and leaves everything under `watched` alone.
fn refused(watched: &Path, folder: &Path, arguments: &[&str], why: &str) {
    let before = disk(watched);
    let output = hworks(folder, arguments);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{arguments:?} was accepted");
    assert!(error.contains(why), "{arguments:?}: {error}");
    assert_eq!(disk(watched), before, "{arguments:?} changed the disk");
}

fn write(folder: &Path, path: &str, content: &str) {
    let path = folder.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn read(folder: &Path, path: &str) -> String {
    fs::read_to_string(folder.join(path)).unwrap()
}

const MAIN: &str = "#![forbid(unsafe_code)]\n\nfn main() {}\n";

// The least `add` runs in.
fn project(name: &str, main: &str) -> PathBuf {
    let folder = folder(name);
    write(&folder, "Cargo.toml", "[package]\nname = \"p\"\n");
    write(&folder, "src/main.rs", main);
    folder
}

const SWITCH: &str =
    "#[cfg_attr(not(feature = \"database-tests\"), ignore = \"database-tests is off\")]";

const APP: &str = r#"use hworks::prelude::*;

pub fn app() -> App {
    App::new()
}

fn main() {}
"#;

// An endpoint that is open to everyone, for reading.
const OPEN: &str =
    "            .allow_anonymous()\n            .throttle(300, Duration::from_secs(60));";

fn route_literal(source: &str, method: &str) -> String {
    let (_, rest) = source.split_once(&format!("c.{method}(")).unwrap();
    let (literal, _) = rest.rsplit_once("\n    }\n\n    async fn").unwrap();
    let literal = literal
        .strip_suffix(".allow_anonymous();")
        .or_else(|| literal.strip_suffix(';'))
        .unwrap();
    let literal = literal.strip_suffix(')').unwrap();
    syn::parse_str::<syn::LitStr>(literal).unwrap().value()
}

#[test]
fn new_writes_a_project_for_each_database() {
    for (db, url) in [
        (
            None,
            r#".database(Env("DATABASE_URL").or("sqlite:app.db?mode=rwc"))"#,
        ),
        (
            Some("sqlite"),
            r#".database(Env("DATABASE_URL").or("sqlite:app.db?mode=rwc"))"#,
        ),
        (Some("postgres"), r#".database(Env("DATABASE_URL"))"#),
        (Some("mysql"), r#".database(Env("DATABASE_URL"))"#),
    ] {
        let folder = folder(&format!("new-{db:?}"));
        let mut arguments = vec!["new", "my-api"];
        arguments.extend(db.iter().flat_map(|db| ["--db", db]));

        let out = succeeds(&folder, &arguments);

        assert!(out.contains("using hworks from \""), "{out}");
        let project = folder.join("my-api");
        let written: Vec<String> = disk(&project)
            .into_iter()
            .filter(|(_, holds)| holds != "folder")
            .map(|(path, _)| path.to_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            written,
            [
                ".gitignore",
                "Cargo.toml",
                "src/entities/mod.rs",
                "src/entities/note.rs",
                "src/features/mod.rs",
                "src/features/notes/list.rs",
                "src/features/notes/mod.rs",
                "src/main.rs",
            ]
        );
        let main = read(&project, "src/main.rs");
        assert!(main.starts_with("#![forbid(unsafe_code)]\n"), "{main}");
        assert!(main.contains(url), "{main}");
        let (tests_on, told) = match db {
            None | Some("sqlite") => (r#".database("sqlite::memory:")"#, None),
            Some(_) => (r#".test_database(Env("TEST_DATABASE_URL"))"#, db),
        };
        assert!(
            main.contains(&format!("\n            {tests_on}\n")),
            "{main}"
        );
        let next = out.lines().find(|line| line.contains("TEST_DATABASE_URL"));
        assert_eq!(next.is_some(), told.is_some(), "{out}");
        if let (Some(next), Some(db)) = (next, told) {
            assert!(next.contains(&format!(" {db}://")), "{next}");
        }
        assert!(main.contains(r#".sync_schema("my_api::entities::*")"#));
        assert!(main.contains(r#".openapi("my-api", "0.1.0")"#));
        let example = read(&project, "src/features/notes/list.rs");
        contains_all(
            &project,
            "src/features/notes/list.rs",
            &["c.get(\"/notes\")\n", OPEN],
        );
        assert!(example.contains(&format!("    #[tokio::test]\n    {SWITCH}\n")));

        let manifest = read(&project, "Cargo.toml");
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../hworks");
        let checkout = checkout.canonicalize().unwrap();
        let driver = db.unwrap_or("sqlite");
        let dependency = |feature| {
            format!(
                "hworks = {{ path = \"{}\", features = [\"{feature}\"] }}",
                checkout.display()
            )
        };
        let (main_dependencies, tests) = manifest
            .split_once("[dev-dependencies]")
            .unwrap_or((&manifest, ""));
        assert!(main_dependencies.contains("name = \"my-api\""));
        assert!(
            main_dependencies.contains(&dependency(driver)),
            "{manifest}"
        );
        if driver == "sqlite" {
            assert_eq!(tests, "");
        } else {
            assert_eq!(tests, format!("\n{}\n", dependency("sqlite")));
        }
        let ignored = read(&project, ".gitignore");
        for pattern in ["/target", "*.hworks-lock"] {
            assert!(ignored.lines().any(|line| line == pattern), "{ignored}");
        }
    }
}

#[test]
fn new_takes_sqlite_for_the_tests_of_another_database() {
    let folder = folder("new-test-db");
    let in_memory = r#".test_database(Env("TEST_DATABASE_URL").or("sqlite::memory:"))"#;
    for db in ["postgres", "mysql"] {
        let name = format!("{db}-api");
        let out = succeeds(&folder, &["new", &name, "--db", db, "--test-db", "sqlite"]);
        // Nothing to set first.
        assert!(!out.contains("TEST_DATABASE_URL"), "{out}");
        contains_all(&folder.join(&name), "src/main.rs", &[in_memory]);
        contains_all(&folder.join(&name), "Cargo.toml", &["[dev-dependencies]"]);
    }
    for (db, tests, takes) in [
        ("sqlite", "postgres", "--test-db takes sqlite"),
        ("mysql", "postgres", "--test-db takes mysql or sqlite"),
    ] {
        let arguments = ["new", "odd", "--db", db, "--test-db", tests];
        refused(&folder, &folder, &arguments, takes);
    }
}

#[test]
fn tests_with_a_database_can_be_switched_off_where_the_project_has_the_feature() {
    let switched = |folder: &Path, file: &str| {
        let source = read(folder, file);
        let tests = source.matches("#[tokio::test]").count();
        assert!(tests > 0, "{file}");
        let off = source
            .matches(&format!("#[tokio::test]\n    {SWITCH}\n"))
            .count()
            + source
                .matches(&format!("#[tokio::test]\n{SWITCH}\n"))
                .count();
        assert!(off == 0 || off == tests, "{file}:\n{source}");
        off > 0
    };
    let commands = [
        "entity Tag name:string:unique",
        "resource Post title:string",
        "endpoint users/get",
        "service Billing",
        "command SendWelcome",
        "processor Timing",
        "auth",
    ];
    let files = [
        "src/features/posts/create.rs",
        "src/features/posts/list.rs",
        "src/features/users/get.rs",
        "src/services/billing.rs",
        "src/commands/send_welcome.rs",
        "src/processors/timing.rs",
        "src/features/auth/tests.rs",
    ];
    let outer = folder("switch");
    succeeds(&outer, &["new", "with"]);
    succeeds(&outer, &["new", "without"]);
    let (with, without) = (outer.join("with"), outer.join("without"));
    let manifest = read(&without, "Cargo.toml");
    let (head, rest) = manifest.split_once("[features]").unwrap();
    let (_, tail) = rest.split_once("[dependencies]").unwrap();
    write(
        &without,
        "Cargo.toml",
        &format!("{head}[dependencies]{tail}"),
    );
    for command in commands {
        make(&with, command);
        make(&without, command);
    }
    for file in files {
        assert!(switched(&with, file), "{file}");
        assert!(!switched(&without, file), "{file}");
    }

    // One that starts without the database of the application runs either way.
    let main = read(&with, "src/main.rs");
    let own = main.replace("App::new()", "App::new()\n        .without_discovery()");
    write(&with, "src/main.rs", &own);
    make(&with, "processor Tracing");
    assert!(!switched(&with, "src/processors/tracing.rs"));
}

#[test]
fn new_depends_on_the_hworks_folder_it_is_given() {
    let folder = folder("new-path");
    // A path that a manifest has to escape.
    write(&folder, "o\"dd\\name/Cargo.toml", "");

    let out = succeeds(&folder, &["new", "demo", "--hworks-path", "o\"dd\\name"]);

    assert!(out.contains("using hworks from "), "{out}");
    let full = folder.join("o\"dd\\name").canonicalize().unwrap();
    let escaped = full
        .to_str()
        .unwrap()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let manifest = read(&folder, "demo/Cargo.toml");
    assert!(
        manifest.contains(&format!("hworks = {{ path = \"{escaped}\", ")),
        "{manifest}"
    );
}

#[test]
fn new_names_the_workspace_that_has_to_list_the_project() {
    // Outside this workspace, which the other folders of these tests are in.
    let outer = std::env::temp_dir().join(format!("hworks-workspace-{}", std::process::id()));
    let _ = fs::remove_dir_all(&outer);
    fs::create_dir_all(&outer).unwrap();
    let outer = outer.canonicalize().unwrap();

    // Not a workspace: only the words are there.
    let package = "# [workspace]\n[package]\nname = \"p\"\nworkspace = \"..\"\n";
    write(&outer, "plain/Cargo.toml", package);
    let out = succeeds(&outer.join("plain"), &["new", "demo"]);
    assert!(!out.contains("members"), "{out}");

    for (name, header) in [
        ("table", "[workspace]"),
        ("sub-table", "  [ workspace.package ] # shared"),
    ] {
        let manifest = format!("{header}\n");
        write(&outer, &format!("{name}/Cargo.toml"), &manifest);
        // A nearer manifest that is no workspace does not hide the one above it.
        write(&outer, &format!("{name}/tools/Cargo.toml"), package);

        let out = succeeds(&outer.join(name).join("tools"), &["new", "demo"]);

        let said: Vec<&str> = out.lines().filter(|l| l.contains("members")).collect();
        let file = outer.join(name).join("Cargo.toml");
        let expected = format!("{file:?} is a workspace: add \"tools/demo\" to its `members`");
        assert_eq!(said, [expected], "{out}");
        assert_eq!(read(&outer, &format!("{name}/Cargo.toml")), manifest);
    }

    fs::remove_dir_all(&outer).unwrap();
}

#[test]
fn a_new_project_listens_where_listen_addr_says() {
    let folder = folder("new-listen");

    succeeds(&folder, &["new", "demo"]);

    let main = read(&folder, "demo/src/main.rs");
    let serve = r#"app().serve(Env("LISTEN_ADDR").or("127.0.0.1:3000")).await?;"#;
    assert!(main.contains(serve), "{main}");
}

#[test]
fn new_takes_an_empty_folder() {
    let folder = folder("new-empty");
    fs::create_dir(folder.join("demo")).unwrap();

    succeeds(&folder, &["new", "demo"]);

    assert!(folder.join("demo/src/main.rs").is_file());
}

#[test]
fn new_refuses_what_it_should() {
    let folder = folder("new-refused");
    let long = "a".repeat(65);
    for name in [
        "",
        "1demo",
        "_demo",
        "a/b",
        "../demo",
        "/tmp/demo",
        ".",
        "a b",
        "a.b",
        "démo",
        "a\nb",
        long.as_str(),
    ] {
        refused(&folder, &folder, &["new", name], "is not a project name");
    }
    for name in ["type", "self", "gen", "test", "std", "tokio", "hworks"] {
        refused(&folder, &folder, &["new", name], "is a reserved name");
    }
    refused(
        &folder,
        &folder,
        &["new", "demo", "--db", "oracle"],
        "invalid value",
    );
    refused(
        &folder,
        &folder,
        &["new", "demo", "--hworks-path", "nowhere"],
        "is not the folder of a crate",
    );

    write(&folder, "full/kept", "kept");
    write(&folder, "file", "kept");
    for name in ["full", "file"] {
        refused(&folder, &folder, &["new", name], "is not an empty folder");
    }
}

#[cfg(unix)]
#[test]
fn new_does_not_write_through_a_link() {
    let outer = folder("new-link");
    let inner = outer.join("inner");
    fs::create_dir_all(outer.join("elsewhere")).unwrap();
    fs::create_dir_all(&inner).unwrap();
    std::os::unix::fs::symlink(outer.join("elsewhere"), inner.join("demo")).unwrap();
    std::os::unix::fs::symlink(outer.join("nothing"), inner.join("gone")).unwrap();

    for name in ["demo", "gone"] {
        refused(&outer, &inner, &["new", name], "is not an empty folder");
    }
}

#[test]
fn add_writes_the_endpoint_and_each_mod_line_once() {
    // Comments, a commented-out line, carriage returns and no newline at the end.
    let main = "//! mod features;\r\n#![forbid(unsafe_code)]\r\n\r\nmod entities; // kept\r\n\
                // mod features;\r\n\r\nfn   main( ) { let _ = \"mod features;\"; }";
    let folder = project("add-lines", main);

    let out = succeeds(&folder, &["add", "users/create", "--method", "post"]);

    assert!(
        out.contains("created src/features/users/create.rs"),
        "{out}"
    );
    let with_features = main.replace(
        "mod entities; // kept\r\n",
        "mod entities; // kept\r\nmod features;\r\n",
    );
    assert_eq!(read(&folder, "src/main.rs"), with_features);
    assert_eq!(read(&folder, "src/features/mod.rs"), "pub mod users;\n");
    assert_eq!(
        read(&folder, "src/features/users/mod.rs"),
        "pub mod create;\n"
    );
    let created = read(&folder, "src/features/users/create.rs");
    for part in [
        "pub struct CreateUserRequest {}",
        "pub struct CreateUserResponse {}",
        "pub struct CreateUser;",
        "c.post(\"/users\");",
        ".as_user(Principal::new(\"u1\"))",
    ] {
        assert!(created.contains(part), "{part}: {created}");
    }

    succeeds(&folder, &["add", "users/get", "--route", "/users/{id}"]);

    assert_eq!(read(&folder, "src/main.rs"), with_features);
    assert_eq!(read(&folder, "src/features/mod.rs"), "pub mod users;\n");
    assert_eq!(
        read(&folder, "src/features/users/mod.rs"),
        "pub mod create;\npub mod get;\n"
    );
}

#[test]
fn add_puts_a_mod_line_in_its_place_and_keeps_the_rest() {
    let folder = project("add-sorted", "mod features;\n\nfn main() {}\n");
    let features = "// Features.\npub(crate) mod accounts;\n#[cfg(unix)]\npub mod zoo;\n\n\
                    pub fn keep() {}\n";
    write(&folder, "src/features/mod.rs", features);
    write(&folder, "src/features/users/mod.rs", "");
    // A module in a file of its own name, with its modules in the folder beside it.
    write(&folder, "src/features/accounts.rs", "pub fn keep() {}");

    succeeds(&folder, &["add", "users/list"]);
    succeeds(&folder, &["add", "accounts/close"]);

    assert_eq!(
        read(&folder, "src/features/mod.rs"),
        features.replace("#[cfg(unix)]", "pub mod users;\n#[cfg(unix)]")
    );
    assert_eq!(
        read(&folder, "src/features/users/mod.rs"),
        "pub mod list;\n"
    );
    assert_eq!(
        read(&folder, "src/features/accounts.rs"),
        "pub fn keep() {}\npub mod close;\n"
    );
    assert!(folder.join("src/features/accounts/close.rs").is_file());
    assert!(!folder.join("src/features/accounts/mod.rs").exists());
}

#[test]
fn add_declares_the_modules_in_the_library() {
    let folder = project("add-library", MAIN);
    write(&folder, "src/lib.rs", "pub fn kept() {}\n");

    succeeds(&folder, &["add", "users/create"]);

    assert_eq!(read(&folder, "src/main.rs"), MAIN);
    assert_eq!(
        read(&folder, "src/lib.rs"),
        "pub fn kept() {}\npub mod features;\n"
    );
}

#[test]
fn add_names_the_type_and_the_route_from_the_path() {
    let folder = project("add-names", MAIN);

    succeeds(&folder, &["add", "orders/items/list"]);
    succeeds(
        &folder,
        &[
            "add",
            "orders/items/remove",
            "--method",
            "delete",
            "--name",
            "DropItem",
        ],
    );

    let list = read(&folder, "src/features/orders/items/list.rs");
    assert!(list.contains("pub struct ListOrderItems;"), "{list}");
    assert!(list.contains("c.get(\"/orders/items\");"), "{list}");
    let remove = read(&folder, "src/features/orders/items/remove.rs");
    assert!(remove.contains("pub struct DropItem;"), "{remove}");
    assert!(remove.contains("pub struct DropItemRequest {}"), "{remove}");
    assert!(remove.contains("c.delete(\"/orders/items\");"), "{remove}");
}

#[test]
fn add_says_that_the_endpoint_needs_a_signed_in_user() {
    let folder = project("add-sign-in", MAIN);

    let signed = succeeds(&folder, &["add", "users/create"]);
    let open = succeeds(&folder, &["add", "users/get", "--anonymous"]);

    let said: Vec<&str> = signed.lines().filter(|l| l.contains("signed-in")).collect();
    assert_eq!(said.len(), 1, "{signed}");
    assert!(said[0].contains("--anonymous"), "{signed}");
    assert!(!open.contains("signed-in"), "{open}");
    let open = read(&folder, "src/features/users/get.rs");
    assert!(open.contains(OPEN), "{open}");
    assert!(!open.contains("as_user"), "{open}");
}

#[test]
fn add_makes_the_route_parameters_fields() {
    let folder = project("add-parameters", MAIN);

    succeeds(
        &folder,
        &[
            "add",
            "users/files",
            "--route",
            "/users/{user_id}/files/{*path}",
        ],
    );

    let source = read(&folder, "src/features/users/files.rs");
    assert!(source.contains("    pub user_id: String,\n    pub path: String,\n"));
    assert!(source.contains("user_id: String::from(\"1\"),"), "{source}");
    assert!(source.contains("path: String::from(\"1\"),"), "{source}");
}

#[test]
fn add_writes_the_route_as_a_string_literal() {
    let folder = project("add-literal", MAIN);
    let route = "/café/$&;=:@!%20+*()~|^[]\u{202e}\u{301}@@name@@/{id}";

    succeeds(&folder, &["add", "users/get", "--route", route]);

    let source = read(&folder, "src/features/users/get.rs");
    syn::parse_file(&source).unwrap();
    assert_eq!(route_literal(&source, "get"), route);
    // A character that reorders what an editor shows is written as an escape.
    assert!(!source.contains('\u{202e}'), "{source}");
}

#[test]
fn the_test_replaces_the_settings_the_application_makes() {
    let database = r#".database("sqlite::memory:")"#;
    let jwt = ".jwt(Jwt::hs256(";
    let cookie = ".cookie_auth(";
    let cases = [
        (APP.to_owned(), vec![jwt]),
        (
            APP.replace("App::new()", r#"App::new().database(Env("DATABASE_URL"))"#),
            vec![database, jwt],
        ),
        (
            APP.replace(
                "App::new()",
                r#"App::new().jwt(Jwt::hs256(Env("JWT_SECRET")))"#,
            ),
            vec![jwt],
        ),
        (
            APP.replace("App::new()", "App::new().cookie_auth(cookies())"),
            vec![cookie],
        ),
        (
            format!(
                "\u{feff}{}",
                APP.replace("App::new()", r#"App::new().database("x")"#)
            ),
            vec![database, jwt],
        ),
        // Only what the application does counts, not what its tests or comments do.
        (
            format!("{APP}// .jwt(\nmod tests {{ fn t() {{ app().database(1).jwt(2); }} }}\n"),
            vec![jwt],
        ),
    ];
    for (number, (main, expected)) in cases.into_iter().enumerate() {
        let folder = project(&format!("add-settings-{number}"), &main);

        let out = succeeds(&folder, &["add", "users/create"]);

        let source = read(&folder, "src/features/users/create.rs");
        assert!(source.contains("crate::app()"), "{source}");
        for setting in [database, jwt, cookie] {
            assert_eq!(
                source.contains(setting),
                expected.contains(&setting),
                "{number} {setting}: {source}"
            );
        }
        // An application that cannot sign anyone in is given the way to, or it would not start.
        let signs_in = main.lines().any(|line| {
            !line.starts_with("//") && !line.starts_with("mod tests") && line.contains("_auth(")
                || line.contains("App::new().jwt(")
        });
        let added = read(&folder, "src/main.rs");
        let call = r#".jwt(Jwt::hs256(Env("JWT_SECRET")))"#;
        let calls = usize::from(main.contains(call) || !signs_in);
        assert_eq!(added.matches(call).count(), calls, "{number}: {added}");
        let but_the_module = added.replace("mod features;\n", "");
        assert_eq!(but_the_module == main, signs_in, "{number}: {added}");
        assert_eq!(out.contains("JWT_SECRET"), !signs_in, "{number}: {out}");
    }
}

const TEST_APP: &str = "let app = crate::test_app().await;";

const POSTGRES: &str = "[package]\nname = \"p\"\n\n[dependencies]\n\
                        hworks = { version = \"1\", features = [\"postgres\"] }\n";

fn with_database(tests: &str) -> String {
    let app = APP.replace("App::new()", r#"App::new().database(Env("DATABASE_URL"))"#);
    format!("{app}{tests}")
}

#[test]
fn a_test_starts_with_the_test_app_of_the_project() {
    let shared = "\n#[cfg(test)]\npub async fn test_app() -> TestApp {\n    \
                  TestApp::new(app().jwt(secret())).await\n}\n";
    let folder = project("add-test-app", &with_database(shared));
    write(&folder, "Cargo.toml", POSTGRES);

    let out = succeeds(&folder, &["add", "users/create"]);
    succeeds(&folder, &["add", "users/get", "--anonymous"]);

    for file in ["create", "get"] {
        let source = read(&folder, &format!("src/features/users/{file}.rs"));
        assert!(source.contains(TEST_APP), "{source}");
        assert!(!source.contains("TestApp::new("), "{source}");
    }
    assert_eq!(read(&folder, "Cargo.toml"), POSTGRES);
    let main = read(&folder, "src/main.rs");
    assert!(
        main.contains(r#".jwt(Jwt::hs256(Env("JWT_SECRET")))"#),
        "{main}"
    );
    assert!(!out.contains("test_app"), "{out}");
}

#[test]
fn a_test_app_of_another_shape_is_not_called() {
    for (number, tests) in [
        "fn test_app() -> TestApp { start() }\n",
        "async fn test_app(name: &str) -> TestApp { start(name) }\n",
        "async fn test_app() -> App { app() }\n",
    ]
    .into_iter()
    .enumerate()
    {
        let folder = project(
            &format!("add-other-test-app-{number}"),
            &with_database(tests),
        );
        succeeds(&folder, &["add", "users/get", "--anonymous"]);
        let source = read(&folder, "src/features/users/get.rs");
        assert!(source.contains("crate::app()"), "{source}");
        assert!(!source.contains("test_app"), "{source}");
    }
}

#[test]
fn a_test_is_signed_only_where_it_has_to_be() {
    let secret = "a-test-secret";
    let folder = project("add-unsigned", APP);
    let out = succeeds(&folder, &["add", "users/get", "--anonymous"]);
    let open = read(&folder, "src/features/users/get.rs");
    assert!(open.contains("TestApp::new(crate::app()).await;"), "{open}");
    assert!(!out.contains("next:"), "{out}");

    let out = succeeds(&folder, &["add", "users/create"]);
    let signed = read(&folder, "src/features/users/create.rs");
    assert!(signed.contains(secret), "{signed}");
    let told: Vec<&str> = out.lines().filter(|line| line.contains(secret)).collect();
    assert_eq!(told.len(), 1, "{out}");
    assert!(told[0].contains("src/features/users/get.rs"), "{out}");
    let out = succeeds(&folder, &["add", "users/delete"]);
    assert!(!out.contains(secret), "{out}");

    let own = APP.replace("App::new()", "App::new().authenticator(keys())");
    let folder = project("add-authenticator", &own);
    succeeds(&folder, &["add", "users/get", "--anonymous"]);
    succeeds(&folder, &["add", "users/create"]);
    assert!(!read(&folder, "src/features/users/get.rs").contains(secret));
    assert!(read(&folder, "src/features/users/create.rs").contains(secret));

    let unsigned = "async fn test_app() -> TestApp { TestApp::new(app()).await }\n";
    let folder = project("add-unsigned-test-app", &format!("{APP}{unsigned}"));
    let out = succeeds(&folder, &["add", "users/create"]);
    let told = out
        .lines()
        .any(|line| line.contains("`test_app()`") && line.contains(secret));
    assert!(told, "{out}");
}

#[test]
fn without_sqlite_the_tests_run_on_the_database_of_the_project() {
    for (db, url) in [("postgres", " postgres://"), ("mysql", " mysql://")] {
        let folder = project(&format!("add-{db}"), &with_database(""));
        let manifest = POSTGRES.replace("postgres", db);
        write(&folder, "Cargo.toml", &manifest);

        let out = succeeds(&folder, &["add", "users/create"]);
        make(&folder, "service Billing");

        let told = |line: &str| line.contains("TEST_DATABASE_URL") && line.contains(url);
        assert_eq!(out.lines().filter(|line| told(line)).count(), 1, "{out}");
        for file in ["src/features/users/create.rs", "src/services/billing.rs"] {
            let source = read(&folder, file);
            assert!(!source.contains("sqlite"), "{source}");
            assert!(
                source.contains(r#".test_database(Env("TEST_DATABASE_URL"))"#),
                "{source}"
            );
        }
        assert_eq!(read(&folder, "Cargo.toml"), manifest);
    }
}

#[test]
fn without_an_app_function_the_test_makes_its_own_application() {
    for (number, main) in [
        MAIN,
        "fn app() -> axum::Router {\n    todo()\n}\nfn main() {}\n",
        "mod tests { pub fn app() -> App {} }\nfn main() {}\n",
    ]
    .into_iter()
    .enumerate()
    {
        let folder = project(&format!("add-own-app-{number}"), main);

        succeeds(&folder, &["add", "users/create"]);
        succeeds(&folder, &["add", "users/get", "--anonymous"]);

        let signed = read(&folder, "src/features/users/create.rs");
        assert!(signed.contains(".without_discovery()"), "{signed}");
        assert!(signed.contains(".endpoint::<CreateUser>()"), "{signed}");
        assert!(signed.contains(".jwt(Jwt::hs256("), "{signed}");
        let open = read(&folder, "src/features/users/get.rs");
        assert!(open.contains(".endpoint::<GetUser>()"), "{open}");
        assert!(
            !open.contains("crate::app()") && !open.contains(".jwt("),
            "{open}"
        );
    }
}

// Groups as a developer writes them, beside those of `make group`.
const GROUPS: &str = r#"use hworks::prelude::*;

pub struct Staff;

impl EndpointGroup for Staff {
    fn configure<E: Endpoint>(c: &mut Config<E>) {
        c.prefix("/staff/").roles(["staff", "admin"]).tag("Staff");
    }
}

pub struct Reports;

impl hworks::EndpointGroup for Reports {
    fn configure<E: Endpoint>(config: &mut Config<E>) {
        config.prefix("/reports/{year}").permissions(["reports.read"]);
        config.group::<crate::groups::Staff>();
    }
}

pub struct Adults;

impl EndpointGroup for Adults {
    fn configure<E: Endpoint>(c: &mut Config<E>) {
        c.allow_anonymous();
        c.policy(|caller| caller.id() == "7");
    }
}

pub struct Members;

impl EndpointGroup for Members {
    fn configure<E: Endpoint>(c: &mut Config<E>) {
        c.group::<Lobby>().require_sign_in();
    }
}

pub struct Keyed;

impl EndpointGroup for Keyed {
    fn configure<E: Endpoint>(c: &mut Config<E>) {
        c.sign_in_by::<Jwt>();
    }
}

pub struct Lobby;

impl EndpointGroup for Lobby {
    fn configure<E: Endpoint>(c: &mut Config<E>) {
        c.allow_anonymous();
    }
}

pub struct Named;

impl EndpointGroup for Named {
    fn configure<E: Endpoint>(c: &mut Config<E>) {
        c.prefix(crate::PREFIX);
        if crate::STRICT {
            c.roles(["admin"]);
        }
    }
}
"#;

fn with_groups(name: &str) -> PathBuf {
    let folder = project(name, MAIN);
    write(&folder, "src/groups/mod.rs", GROUPS);
    folder
}

#[test]
fn make_group_writes_what_its_options_say() {
    let folder = project("group", MAIN);

    let out = make(&folder, "group BackOffice --roles admin,staff");
    make(&folder, "group Public --anonymous");
    make(&folder, "group Shop --prefix /shops/{shop}/");
    make(&folder, "group Audited --prefix / --roles auditor");

    assert!(out.contains("--in-group BackOffice"), "{out}");
    assert_eq!(
        read(&folder, "src/groups/mod.rs"),
        "pub mod audited;\npub mod back_office;\npub mod public;\npub mod shop;\n"
    );
    contains_all(
        &folder,
        "src/groups/back_office.rs",
        &[
            "impl EndpointGroup for BackOffice {",
            "c.prefix(\"/back-office\").roles([\"admin\", \"staff\"]);",
            "assert_eq!(stranger.status(), 401);",
            "assert_eq!(other.status(), 403);",
            "Principal::new(\"u1\").role(\"admin\")",
        ],
    );
    contains_all(
        &folder,
        "src/groups/public.rs",
        &[
            "use std::time::Duration;",
            "c.prefix(\"/public\")\n            .allow_anonymous()\n            \
             .throttle(30, Duration::from_secs(60));",
        ],
    );
    contains_all(
        &folder,
        "src/groups/shop.rs",
        &["c.prefix(\"/shops/{shop}\");", "shop: String,"],
    );
    contains_all(
        &folder,
        "src/groups/audited.rs",
        &["c.roles([\"auditor\"]);"],
    );
}

#[test]
fn make_group_refuses_what_would_not_start() {
    let folder = project("group-refused", MAIN);
    for (options, why) in [
        ("--prefix admin", "the prefix \"admin\" must start with `/`"),
        ("--prefix /{*rest}", "cannot hold `*`"),
        ("--prefix /{Shop}", "cannot be a field"),
        ("--prefix /{a}/{a}", "cannot be a field"),
        ("--prefix /a?b", "cannot hold"),
        ("--prefix /", "nothing to share"),
        ("--roles admin --anonymous", "cannot be used with"),
        ("--roles admin,", "a role has letters"),
        ("--roles a\"b", "a role has letters"),
    ] {
        make_refused(&folder, &format!("group Admin {options}"), why);
    }
    make_refused(&folder, "group Duration --anonymous", "`Duration`");
    make_refused(&folder, "group EndpointGroup", "cannot be used as a name");
}

#[test]
fn add_puts_the_endpoint_in_the_group() {
    let folder = with_groups("in-group");
    make(&folder, "group Admin --roles admin,staff");
    make(&folder, "group Public --anonymous");
    make(&folder, "group Shop --prefix /shops/{shop}");

    let closed = succeeds(
        &folder,
        &[
            "add",
            "accounts/list",
            "--in-group",
            "Admin",
            "--route",
            "/",
        ],
    );
    let open = succeeds(&folder, &["add", "news/list", "--in-group", "public"]);
    let opened = succeeds(
        &folder,
        &[
            "add",
            "shelves/open",
            "--route",
            "/shelves/{id}",
            "--in-group",
            "Shop",
            "--anonymous",
        ],
    );

    assert!(closed.contains("its group `Admin` lets in"), "{closed}");
    contains_all(
        &folder,
        "src/features/accounts/list.rs",
        &[
            "use hworks::prelude::*;\n\nuse crate::groups::admin::Admin;\n\n#[request]",
            "c.group::<Admin>().get(\"/\");",
            ".as_user(Principal::new(\"u1\").role(\"admin\"))",
        ],
    );
    assert!(open.contains("open to everyone, as its group"), "{open}");
    let news = read(&folder, "src/features/news/list.rs");
    assert!(news.contains("c.group::<Public>().get(\"/news\");"));
    // The group says both for it.
    for absent in ["allow_anonymous", "throttle", "as_user", "Duration"] {
        assert!(!news.contains(absent), "{absent}: {news}");
    }
    // The group is not open: the endpoint is, and says so itself.
    assert!(!opened.contains("its group"), "{opened}");
    contains_all(
        &folder,
        "src/features/shelves/open.rs",
        &[
            "pub shop: String,\n    pub id: String,\n",
            "c.group::<Shop>()\n            .get(\"/shelves/{id}\")\n            .allow_anonymous()",
            "shop: String::from(\"1\"),",
        ],
    );
}

#[test]
fn add_reads_groups_that_were_written_by_hand() {
    let folder = with_groups("in-group-read");
    let add = |action: &str, group: &str| {
        let path = format!("things/{action}");
        succeeds(&folder, &["add", &path, "--in-group", group])
    };

    let nested = add("report", "Reports");
    let policy = add("adult", "Adults");
    let members = add("member", "Members");
    let named = add("named", "Named");

    assert!(!nested.contains("next: check"), "{nested}");
    contains_all(
        &folder,
        "src/features/things/report.rs",
        &[
            "use crate::groups::Reports;",
            "pub year: String,",
            ".role(\"staff\")",
            ".permission(\"reports.read\")",
        ],
    );
    assert!(policy.contains("its group `Adults` lets in"), "{policy}");
    let check = "next: check the request and the test of `AdultThing`: what `policy` in \
                 src/groups/mod.rs asks of them could not be told";
    assert!(policy.contains(check), "{policy}");
    // Closed again inside the open group that it joins.
    assert!(members.contains("its group `Members` lets in"), "{members}");
    assert!(!members.contains("next: check"), "{members}");
    let check = "what `prefix` and a statement that is not a chain of calls in";
    assert!(named.contains(check), "{named}");
}

#[test]
fn add_refuses_a_group_it_cannot_join() {
    let folder = with_groups("in-group-refused");
    make(&folder, "group Shop --prefix /shops/{shop}");
    make(&folder, "group Admin --roles admin");
    for (arguments, why) in [
        (
            vec!["add", "a/b", "--in-group", "Nobody"],
            "there is no group `Nobody` under src/groups/: add it with `cargo hworks make group \
             Nobody`",
        ),
        (
            vec!["add", "a/b", "--in-group", "../x"],
            "cannot be used as a name",
        ),
        (
            vec!["add", "a/b", "--in-group", "Admin", "--anonymous"],
            "the group `Admin` has an access rule, which --anonymous cannot lift",
        ),
        (
            vec!["add", "a/b", "--in-group", "Members", "--anonymous"],
            "the group `Members` has an access rule",
        ),
        (
            vec!["add", "a/b", "--in-group", "Keyed", "--anonymous"],
            "the group `Keyed` has an access rule",
        ),
        (
            vec!["add", "a/b", "--in-group", "Shop", "--route", "/b/{shop}"],
            "has the parameter `shop`, which the prefix \"/shops/{shop}\" of the group `Shop` has",
        ),
        (
            vec!["add", "a/b", "--in-group", "Admin", "--name", "Admin"],
            "would have a type named like its group `Admin`",
        ),
    ] {
        refused(&folder, &folder, &arguments, why);
    }
}

#[test]
fn add_refuses_bad_names_routes_and_type_names() {
    let folder = project("add-refused-input", MAIN);
    for path in [
        "create",
        "a/b/c/d/e/f/g/h/i",
        "Users/create",
        "users/Create",
        "users/create-one",
        "users/1st",
        "users/_x",
        "users/mod",
        "users/type",
        "users/gen",
        "users/self",
        "users/hworks",
        "std/create",
        "users/../create",
        "users//create",
        "/users/create",
        "users/create/",
        "users/créer",
    ] {
        let arguments = ["add", path];
        let why = if path.split('/').count() < 2 || path.split('/').count() > 8 {
            "give <feature>/<action>"
        } else {
            "cannot name a module"
        };
        refused(&folder, &folder, &arguments, why);
    }
    for (route, why) in [
        ("users", "must start with `/`"),
        ("", "must start with `/`"),
        ("/a\"b", "cannot hold"),
        ("/a'b", "cannot hold"),
        ("/a\\b", "cannot hold"),
        ("/a\nb", "cannot hold"),
        ("/a\u{1}b", "cannot hold"),
        ("/a b", "cannot hold"),
        ("/a?b=1", "cannot hold"),
        ("/a#b", "cannot hold"),
        ("/a<b>", "cannot hold"),
        ("/:id", "is not valid"),
        ("/{id", "is not valid"),
        ("/{*rest}/x", "is not valid"),
        ("/{Id}", "cannot be a field"),
        ("/{type}", "cannot be a field"),
        ("/{}", "is not valid"),
        ("/{id}/{id}", "cannot be a field"),
        ("/{{id}}", "cannot be a field"),
    ] {
        let arguments = ["add", "users/get", "--route", route];
        refused(&folder, &folder, &arguments, why);
    }
    for name in [
        "createUser",
        "Create_User",
        "Create User",
        "1User",
        "Self",
        "Config",
        "Result",
        "X;fn",
        "",
    ] {
        let arguments = ["add", "users/get", "--name", name];
        refused(&folder, &folder, &arguments, "cannot name the endpoint");
    }
    refused(
        &folder,
        &folder,
        &["add", "users/get", "--method", "head"],
        "invalid value",
    );
}

#[test]
fn add_refuses_outside_a_project() {
    let empty = folder("add-nothing");
    refused(&empty, &empty, &["add", "users/get"], "is not a project");

    write(&empty, "src/main.rs", MAIN);
    refused(&empty, &empty, &["add", "users/get"], "is not a project");

    let manifest_only = folder("add-manifest-only");
    write(&manifest_only, "Cargo.toml", "[workspace]\n");
    write(&manifest_only, "src/other.rs", "");
    let arguments = ["add", "users/get"];
    refused(
        &manifest_only,
        &manifest_only,
        &arguments,
        "is not a project",
    );
}

#[test]
fn add_refuses_to_touch_what_is_there() {
    for (name, path, content, why) in [
        (
            "file",
            "src/features/users/get.rs",
            "kept",
            "nothing is overwritten",
        ),
        (
            "folder",
            "src/features/users/get/mod.rs",
            "",
            "nothing is overwritten",
        ),
        ("twice", "src/features/users.rs", "", "keep one"),
        (
            "inline",
            "src/features/mod.rs",
            "mod users {}",
            "add it by hand",
        ),
        (
            "elsewhere",
            "src/features/mod.rs",
            "#[path = \"x.rs\"]\nmod users;",
            "add it by hand",
        ),
        ("broken", "src/features/mod.rs", "mod (", "cannot parse"),
        ("not-a-folder", "src/features", "", "is not a folder"),
    ] {
        let folder = project(&format!("add-taken-{name}"), MAIN);
        write(&folder, path, content);
        if name == "twice" {
            write(&folder, "src/features/users/mod.rs", "");
        }
        refused(&folder, &folder, &["add", "users/get"], why);
    }

    let folder = project("add-broken-root", "fn main( {");
    refused(&folder, &folder, &["add", "users/get"], "cannot parse");
}

#[cfg(unix)]
#[test]
fn add_does_not_follow_a_link_out_of_src() {
    use std::os::unix::fs::symlink;

    for (name, link, target) in [
        ("source", "src", "elsewhere"),
        ("features", "src/features", "elsewhere"),
        ("group", "src/features/users", "elsewhere"),
        ("modules", "src/features/mod.rs", "elsewhere/mod.rs"),
        ("action", "src/features/users/get.rs", "elsewhere/get.rs"),
        ("root", "src/main.rs", "elsewhere/mod.rs"),
    ] {
        let outer = folder(&format!("add-link-{name}"));
        let inner = outer.join("project");
        write(&inner, "Cargo.toml", "");
        write(&outer, "elsewhere/mod.rs", "");
        write(&outer, "elsewhere/main.rs", MAIN);
        if name != "source" && name != "root" {
            write(&inner, "src/main.rs", MAIN);
        }
        let link = inner.join(link);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(outer.join(target), link).unwrap();

        refused(&outer, &inner, &["add", "users/get"], "leads out of");
    }
}

#[cfg(unix)]
#[test]
fn add_follows_a_link_that_stays_in_src() {
    let folder = project("add-link-inside", "mod features;\nfn main() {}\n");
    write(&folder, "src/real/mod.rs", "");
    std::os::unix::fs::symlink("real", folder.join("src/features")).unwrap();

    succeeds(&folder, &["add", "users/get"]);

    assert_eq!(read(&folder, "src/real/mod.rs"), "pub mod users;\n");
    assert!(folder.join("src/real/users/get.rs").is_file());
}

// The last file to be written is the crate root, in a folder that takes nothing new.
#[cfg(unix)]
#[test]
fn add_that_fails_halfway_leaves_nothing_behind() {
    use std::os::unix::fs::PermissionsExt;

    for existing in [false, true] {
        let folder = project(&format!("add-halfway-{existing}"), MAIN);
        fs::create_dir(folder.join("src/features")).unwrap();
        if existing {
            write(&folder, "src/features/mod.rs", "// kept\n");
        }
        let source = folder.join("src");
        fs::set_permissions(&source, fs::Permissions::from_mode(0o555)).unwrap();

        refused(&folder, &folder, &["add", "users/get"], "cannot write");

        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn make_endpoint_is_add_and_a_dry_run_writes_nothing() {
    let main = "mod features;\n\nfn main() {}\n";
    let added = project("make-add", main);
    let made = project("make-endpoint", main);
    let arguments = ["users/create", "--method", "post", "--route", "/users"];

    let before = disk(&made);
    for command in [&["make", "endpoint"][..], &["add"]] {
        let dry = succeeds(&made, &[command, &arguments, &["--dry-run"]].concat());

        assert_eq!(
            dry.lines().take(3).collect::<Vec<_>>(),
            [
                "would create src/features/mod.rs",
                "would create src/features/users/create.rs",
                "would create src/features/users/mod.rs",
            ]
        );
        assert!(dry.contains("signed-in"), "{dry}");
        assert_eq!(disk(&made), before, "a dry run wrote something");
    }

    let by_add = succeeds(&added, &[&["add"][..], &arguments].concat());
    let by_make = succeeds(&made, &[&["make", "endpoint"][..], &arguments].concat());

    assert_eq!(by_add, by_make);
    assert_eq!(disk(&added), disk(&made));
    // The same endpoint is there already; another one in its place is not written.
    refused(
        &made,
        &made,
        &[
            "make",
            "endpoint",
            "--dry-run",
            "users/create",
            "--method",
            "put",
        ],
        "nothing is overwritten",
    );
}

const MANIFEST: &str = "[package]\nname = \"p\"\n\n[dependencies]\n\
                        hworks = { version = \"1\", features = [\"sqlite\"] }\n";

const WITH_DATABASE: &str = r#"use hworks::prelude::*;

mod entities;

pub fn app() -> App {
    App::new()
        .database("sqlite::memory:")
        .sync_schema("p::entities::*")
}

fn main() {}
"#;

// What the generators of the database run in: a project with one entity, as `new` leaves it.
fn database_project(name: &str) -> PathBuf {
    let folder = project(name, WITH_DATABASE);
    write(&folder, "Cargo.toml", MANIFEST);
    write(&folder, "src/entities/mod.rs", "");
    folder
}

fn make(folder: &Path, command: &str) -> String {
    let arguments: Vec<&str> = command.split_whitespace().collect();
    succeeds(folder, &[&["make"][..], &arguments].concat())
}

#[track_caller]
fn make_refused(folder: &Path, command: &str, why: &str) {
    let arguments: Vec<&str> = command.split_whitespace().collect();
    refused(folder, folder, &[&["make"][..], &arguments].concat(), why);
}

fn contains_all(folder: &Path, file: &str, parts: &[&str]) {
    let text = read(folder, file);
    for part in parts {
        assert!(text.contains(part), "{file} has no {part:?}:\n{text}");
    }
}

// The one file of `src/migrations` whose name ends with `_<name>.rs`.
fn migration(folder: &Path, name: &str) -> String {
    let found: Vec<String> = fs::read_dir(folder.join("src/migrations"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|file| file.ends_with(&format!("_{name}.rs")))
        .collect();
    assert_eq!(found.len(), 1, "{name}: {found:?}");
    format!("src/migrations/{}", found[0])
}

#[test]
fn make_entity_writes_each_field() {
    let folder = database_project("entity");

    make(&folder, "entity Author name:string:unique");
    let out = make(
        &folder,
        "entity blog_post body:text? author:ref:author editor:ref?:author mail:email rating:float \
         --id bigint --timestamps",
    );

    assert!(out.contains("created src/entities/blog_post.rs"), "{out}");
    contains_all(
        &folder,
        "src/entities/blog_post.rs",
        &[
            "#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]",
            "#[sea_orm(table_name = \"blog_post\")]",
            "pub id: i64,",
            "#[sea_orm(column_type = \"Text\")]\n    pub body: Option<String>,",
            "pub author_id: i32,",
            "relation_enum = \"Author\"",
            "pub editor: BelongsTo<Option<super::author::Entity>>,",
            "#[sea_orm(column_type = \"String(StringLen::N(254))\")]\n    pub mail: String,",
            "pub created_at: DateTimeUtc,",
            "async fn before_save<C>",
        ],
    );
    contains_all(
        &folder,
        "src/entities/mod.rs",
        &["pub mod author;\npub mod blog_post;"],
    );
    assert!(!folder.join("src/migrations").exists());
}

#[test]
fn make_entity_takes_an_id_of_each_type() {
    let folder = database_project("entity-ids");
    for (id, wanted, hook) in [
        ("int", "#[sea_orm(primary_key)]\n    pub id: i32,", false),
        ("bigint", "#[sea_orm(primary_key)]\n    pub id: i64,", false),
        (
            "uuid",
            "#[sea_orm(primary_key, auto_increment = false)]\n    pub id: Uuid,",
            true,
        ),
        (
            "string",
            "#[sea_orm(primary_key, auto_increment = false)]\n    pub id: String,",
            false,
        ),
    ] {
        make(&folder, &format!("entity by_{id} a:int --id {id}"));
        // A reference has the type of what it points to.
        make(&folder, &format!("entity to_{id} it:ref:by_{id}"));

        let entity = read(&folder, &format!("src/entities/by_{id}.rs"));
        assert!(entity.contains(wanted), "{entity}");
        let made = "if insert && self.id.is_not_set() {\n            \
                    self.id = sea_orm::Set(Uuid::now_v7());";
        assert_eq!(entity.contains(made), hook, "{entity}");
        let reference = wanted.rsplit(' ').next().unwrap();
        contains_all(
            &folder,
            &format!("src/entities/to_{id}.rs"),
            &[&format!("pub it_id: {reference}")],
        );
    }
    // The only one of them SQLite does not count.
    make_refused(&folder, "entity Tiny a:int --id smallint", "--id: SQLite");
    write(
        &folder,
        "Cargo.toml",
        &MANIFEST.replace("sqlite", "postgres"),
    );
    make(&folder, "entity Tiny a:int --id smallint");
    contains_all(&folder, "src/entities/tiny.rs", &["pub id: i16,"]);
}

// Written by hand: an id the application makes, an enum of the project, a hash of hworks and a
// key that takes its rows along.
const PERSON: &str = r#"use hworks::PasswordHash;
use hworks::sea_orm;
use hworks::sea_orm::entity::prelude::*;

use crate::language::Language;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "person")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    #[sea_orm(column_type = "String(StringLen::N(254))", unique)]
    pub email: String,
    pub password_hash: Option<PasswordHash>,
    pub language: Language,
    pub created_at: DateTimeUtc,
}

impl ActiveModelBehavior for ActiveModel {}
"#;

const LETTER: &str = r#"use hworks::sea_orm;
use hworks::sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "letter")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub person_id: Uuid,
    #[sea_orm(primary_key, auto_increment = false)]
    pub number: i16,
    pub sent_at: Option<DateTimeUtc>,
    #[sea_orm(belongs_to, from = "person_id", to = "id", on_delete = "Cascade")]
    pub person: HasOne<super::person::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
"#;

const LANGUAGE: &str = r#"#[dto]
#[derive(Clone, Copy, Debug, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(2))")]
pub enum Language {
    #[sea_orm(string_value = "ar")]
    Ar,
    #[sea_orm(string_value = "en")]
    En,
}
"#;

#[test]
fn make_migration_reads_ids_and_types_the_developer_chose() {
    let folder = database_project("own-types");
    write(&folder, "src/entities/person.rs", PERSON);
    write(&folder, "src/entities/letter.rs", LETTER);
    write(&folder, "src/language.rs", LANGUAGE);

    make(&folder, "migration first");

    contains_all(
        &folder,
        &migration(&folder, "create_person"),
        &[
            ".col(pk_uuid(\"id\"))",
            ".col(string_len_uniq(\"email\", 254))",
            ".col(string_null(\"password_hash\"))",
            ".col(string_len(\"language\", 2))",
            ".col(timestamp_with_time_zone(\"created_at\"))",
        ],
    );
    contains_all(
        &folder,
        &migration(&folder, "create_letter"),
        &[
            ".col(uuid(\"person_id\"))",
            ".col(small_integer(\"number\"))",
            ".primary_key(Index::create().col(\"person_id\").col(\"number\"))",
            ".from(\"letter\", \"person_id\")",
            ".to(\"person\", \"id\")",
            ".on_delete(ForeignKeyAction::Cascade)",
        ],
    );
    // What it wrote is all there is.
    let before = disk(&folder);
    let out = make(&folder, "migration second");
    assert!(out.contains("nothing was written"), "{out}");
    assert_eq!(disk(&folder), before);

    // A column of the entity that is another one than in the migration is seen, the key too.
    for (old, new, names) in [
        ("pub id: Uuid", "pub id: i32", "`id`"),
        ("pub language: Language", "pub language: i32", "`language`"),
    ] {
        write(&folder, "src/entities/person.rs", &PERSON.replace(old, new));
        make_refused(&folder, "migration third", names);
    }
}

#[test]
fn make_migration_names_the_line_of_a_type_it_cannot_tell() {
    let folder = database_project("untold");
    let odd = PERSON.replace("Language,\n", "Tongue,\n");
    write(&folder, "src/entities/person.rs", &odd);

    let out = make(&folder, "migration first");

    assert!(
        out.contains("src/entities/person.rs:16: the column of `language: Tongue` is not known"),
        "{out}"
    );
    assert!(out.contains("#[sea_orm(column_type = \"..\")]"), "{out}");

    write(
        &folder,
        "src/entities/person.rs",
        &odd.replace(
            "    pub language",
            "    #[sea_orm(column_type = \"custom(\\\"citext\\\")\")]\n    pub language",
        ),
    );
    make(&folder, "migration first");
    contains_all(
        &folder,
        &migration(&folder, "create_person"),
        &[".col(custom(\"language\", \"citext\"))"],
    );
}

#[test]
fn a_column_the_database_of_the_project_or_of_its_tests_lacks_is_refused() {
    let folder = folder("lacking");
    for (name, arguments) in [
        ("on-postgres", &["--db", "postgres"][..]),
        (
            "tested-on-sqlite",
            &["--db", "postgres", "--test-db", "sqlite"],
        ),
        ("on-mysql", &["--db", "mysql"]),
        ("on-sqlite", &[]),
    ] {
        succeeds(&folder, &[&["new", name], arguments].concat());
    }
    let tags = "entity Post tags:array:string";
    make(&folder.join("on-postgres"), tags);
    make_refused(
        &folder.join("tested-on-sqlite"),
        tags,
        "the tests of this project run on SQLite",
    );
    make_refused(&folder.join("on-mysql"), tags, "`tags`: MySQL has no");
    make_refused(&folder.join("on-sqlite"), tags, "`tags`: SQLite has no");

    // What a key can be on differs too, and how much a column holds.
    for (field, on_mysql, on_postgres) in [
        ("a:text:unique", false, true),
        ("a:json:unique", false, false),
        ("a:jsonb:unique", false, true),
        ("a:string:20000", false, true),
        ("a:string:800:unique", false, true),
        ("a:decimal:20,4:unique", true, true),
    ] {
        let command = format!("entity Keyed {field} --dry-run");
        for (project, taken) in [("on-mysql", on_mysql), ("on-postgres", on_postgres)] {
            match taken {
                true => drop(make(&folder.join(project), &command)),
                false => make_refused(&folder.join(project), &command, "`a`"),
            }
        }
    }
    make_refused(
        &folder.join("on-sqlite"),
        "entity Keyed a:decimal:20,4",
        "15 digits",
    );
    // A type that comes with a feature of its own.
    let on_postgres = folder.join("on-postgres");
    make_refused(&on_postgres, "entity Host at:inet", "feature `ipnetwork`");
    make_refused(&on_postgres, "command Ping at:inet", "feature `ipnetwork`");
    let manifest = read(&on_postgres, "Cargo.toml");
    let with = manifest.replacen(
        "[\"postgres\"",
        "[\"postgres\", \"ipnetwork\", \"pgvector\"",
        1,
    );
    write(&on_postgres, "Cargo.toml", &with);
    make(&on_postgres, "entity Host at:inet");
    let out = make(&on_postgres, "entity Page about:vector:3");
    assert!(out.contains("CREATE EXTENSION vector"), "{out}");
}

#[test]
fn make_resource_asks_the_client_for_an_id_that_nobody_else_makes() {
    let folder = database_project("resource-ids");
    make(
        &folder,
        "resource Country name:string --id string --anonymous",
    );
    make(&folder, "resource Owner name:string --id uuid --anonymous");
    // The application makes this one, and its entity does not.
    write(
        &folder,
        "src/entities/person.rs",
        &PERSON.replace("    pub password_hash: Option<PasswordHash>,\n", ""),
    );
    write(&folder, "src/language.rs", LANGUAGE);
    make(&folder, "resource Person --anonymous");

    contains_all(
        &folder,
        "src/features/countries/create.rs",
        &[
            "#[validate(length(min = 1, max = 255))]",
            "function = super::in_a_path",
            "pub id: String,",
            "id: Set(req.id),",
            "async fn refuses_a_taken_id()",
        ],
    );
    let owner = read(&folder, "src/features/owners/create.rs");
    assert!(!owner.contains("id: Set("), "{owner}");
    contains_all(
        &folder,
        "src/features/people/create.rs",
        &[
            "id: Set(Uuid::now_v7()),",
            "pub language: crate::language::Language,",
            "language: crate::language::Language::Ar,",
        ],
    );
    for (resource, id) in [
        ("countries", "String"),
        ("owners", "Uuid"),
        ("people", "Uuid"),
    ] {
        for endpoint in ["get", "update", "delete"] {
            let file = format!("src/features/{resource}/{endpoint}.rs");
            contains_all(&folder, &file, &[&format!("pub id: {id},")]);
        }
    }
}

#[test]
fn make_resource_leaves_what_it_cannot_make_up_to_the_developer() {
    let folder = database_project("resource-own");
    write(
        &folder,
        "src/entities/person.rs",
        &PERSON.replace("    pub password_hash: Option<PasswordHash>,\n", ""),
    );
    write(
        &folder,
        "src/language.rs",
        "#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, FromJsonQueryResult)]\n\
         pub struct Language {\n    pub name: String,\n}\n",
    );

    let out = make(&folder, "resource Person --anonymous");

    assert!(
        out.contains("next: add `#[dto]` to `crate::language::Language`"),
        "{out}"
    );
    assert!(
        out.contains("next: fill in `value_of_person_language` in src/features/people/mod.rs"),
        "{out}"
    );
    contains_all(
        &folder,
        "src/features/people/mod.rs",
        &["fn value_of_person_language(n: u32) -> crate::language::Language {"],
    );
    contains_all(
        &folder,
        "src/features/people/create.rs",
        &["language: test_rows::value_of_person_language(1),"],
    );

    // What no endpoint can be made for says so, and why.
    for (old, new, why) in [
        ("pub id: Uuid", "pub code: Uuid", "called `code`"),
        ("pub id: Uuid", "pub id: Date", "`id` is a `Date`"),
        (
            "    pub email",
            "    #[sea_orm(primary_key)]\n    pub email",
            "several columns",
        ),
        ("pub email: String", "pub email: u64", "no `u64` on SQLite"),
    ] {
        let entity = PERSON
            .replace("    pub password_hash: Option<PasswordHash>,\n", "")
            .replace("column_type = \"String(StringLen::N(254))\", ", "")
            .replace(old, new);
        write(&folder, "src/entities/odd.rs", &entity);
        make_refused(&folder, "resource Odd", why);
    }
}

#[test]
fn the_first_migration_brings_the_migrator_and_wires_it() {
    let folder = database_project("migrations");
    make(&folder, "entity Author name:string");

    let out = make(&folder, "migration AddAnIndex --empty");

    assert!(out.contains("cargo hworks migrate"), "{out}");
    let first = migration(&folder, "add_an_index");
    contains_all(
        &folder,
        &first,
        &[
            "impl MigrationTrait for Migration",
            "// Change the schema here",
        ],
    );
    contains_all(
        &folder,
        "src/main.rs",
        &[
            "mod migrations;",
            ".migrations::<migrations::Migrator>()\n}",
        ],
    );

    // The tables `sync_schema` made so far get theirs with the `Migrator`.
    contains_all(
        &folder,
        &migration(&folder, "create_author"),
        &[".if_not_exists()", "string(\"name\")"],
    );
    // Its table holds rows from before, which `down` must not take.
    let adopted = read(&folder, &migration(&folder, "create_author"));
    assert!(!adopted.contains("drop_table"), "{adopted}");
    // So does one written by hand since, ahead of the first migration that needs it.
    write(
        &folder,
        "src/entities/tag.rs",
        "#[sea_orm(table_name = \"tags\")]\npub struct Model {\n    #[sea_orm(primary_key)]\n    \
         pub id: i32,\n    pub label: String,\n}\n",
    );
    let main = read(&folder, "src/entities/mod.rs");
    write(
        &folder,
        "src/entities/mod.rs",
        &format!("{main}pub mod tag;\n"),
    );

    make(
        &folder,
        "entity Post author:ref:author tag:ref:tag views:int?",
    );

    contains_all(
        &folder,
        &migration(&folder, "create_tags"),
        &[".if_not_exists()", ".table(\"tags\")"],
    );
    contains_all(
        &folder,
        &migration(&folder, "create_post"),
        &[
            "pk_auto(\"id\")",
            "integer(\"author_id\")",
            "integer_null(\"views\")",
            "ForeignKey::create()",
            // To the table of the entity, which is not always its module.
            ".to(\"tags\", \"id\")",
            "drop_table",
        ],
    );
    let migrator = read(&folder, "src/migrations/mod.rs");
    let at = |name: &str| migrator.rfind(name).unwrap();
    assert!(at("create_author::Migration") < at("add_an_index::Migration"));
    assert!(at("create_tags::Migration") < at("create_post::Migration"));
    assert_eq!(
        read(&folder, "src/main.rs").matches(".migrations").count(),
        1
    );
}

#[test]
fn a_first_migration_with_a_name_of_its_own_writes_only_the_tables() {
    let folder = database_project("first-named");
    make(&folder, "entity Author name:string");

    let out = make(&folder, "migration add_summary_to_post");

    assert!(out.contains("_create_author.rs"), "{out}");
    assert!(
        out.contains("no migration `add_summary_to_post` was needed"),
        "{out}"
    );
    migration(&folder, "create_author");
    // `mod.rs` and the one table.
    let written = fs::read_dir(folder.join("src/migrations")).unwrap().count();
    assert_eq!(written, 2);
    contains_all(
        &folder,
        "src/main.rs",
        &[".migrations::<migrations::Migrator>()"],
    );
}

#[test]
fn the_migration_of_a_table_may_be_the_first_one_asked_for() {
    let folder = database_project("first-create");
    make(&folder, "entity Author name:string");

    make(&folder, "migration create_author");

    let first = migration(&folder, "create_author");
    contains_all(&folder, &first, &[".if_not_exists()"]);
}

#[test]
fn make_resource_writes_endpoints_that_follow_its_options() {
    let folder = database_project("resource");

    let out = make(
        &folder,
        "resource OrderLine code:string:unique note:text? --public-read",
    );

    assert!(out.contains("JWT_SECRET"), "{out}");
    contains_all(
        &folder,
        "src/main.rs",
        &[".jwt(Jwt::hs256(Env(\"JWT_SECRET\")))"],
    );
    let at = "src/features/order_lines";
    contains_all(
        &folder,
        &format!("{at}/get.rs"),
        &["c.get(\"/order-lines/{id}\")\n", OPEN],
    );
    contains_all(
        &folder,
        &format!("{at}/list.rs"),
        &[
            "c.get(\"/order-lines\")\n",
            OPEN,
            "#[validate(range(min = 1, max = 100))]",
            "unwrap_or(20)",
        ],
    );
    for (file, route) in [
        ("create", "c.post(\"/order-lines\");"),
        ("update", "c.put(\"/order-lines/{id}\");"),
        ("delete", "c.delete(\"/order-lines/{id}\");"),
    ] {
        contains_all(
            &folder,
            &format!("{at}/{file}.rs"),
            &[route, "needs_a_signed_in_user"],
        );
    }
    contains_all(
        &folder,
        &format!("{at}/mod.rs"),
        &["pub struct OrderLineResponse", "StatusCode::CONFLICT"],
    );

    // Anyone may do everything, so no one needs to sign in.
    let folder = database_project("resource-open");
    let out = make(
        &folder,
        "resource Tag label:string --anonymous --only list,create",
    );
    assert!(!out.contains("JWT_SECRET"), "{out}");
    assert!(!read(&folder, "src/main.rs").contains(".jwt("));
    let at = folder.join("src/features/tags");
    let mut files: Vec<_> = fs::read_dir(&at)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    assert_eq!(files, ["create.rs", "list.rs", "mod.rs"]);
}

#[test]
fn an_endpoint_that_is_open_to_everyone_limits_how_often_one_address_calls_it() {
    let folder = database_project("open-throttled");
    make(&folder, "resource Tag label:string --anonymous");
    make(&folder, "resource Post title:string --public-read");
    for method in ["get", "post", "put", "patch", "delete"] {
        let path = format!("open/{method}_it");
        let arguments = ["add", &path, "--method", method, "--anonymous"];
        succeeds(&folder, &arguments);
    }
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    for (sources, expected) in [
        (folder.join("src"), 5 + 2 + 5),
        (examples.join("users-api/src"), 4),
        (examples.join("remote-orders/shop/src"), 2),
    ] {
        let open: Vec<_> = disk(&sources)
            .into_iter()
            .filter(|(_, source)| source.contains(".allow_anonymous()"))
            .collect();
        assert_eq!(open.len(), expected, "{sources:?}");
        for (file, source) in open {
            assert!(source.contains(".throttle("), "{file:?}:\n{source}");
        }
    }

    for (file, throttled) in [
        ("tags/list", Some(300)),
        ("tags/create", Some(30)),
        ("tags/delete", Some(30)),
        ("open/get_it", Some(300)),
        ("open/patch_it", Some(30)),
        ("posts/list", Some(300)),
        ("posts/create", None),
    ] {
        let source = read(&folder, &format!("src/features/{file}.rs"));
        let throttle =
            throttled.map(|calls| format!(".throttle({calls}, Duration::from_secs(60))"));
        match throttle {
            Some(throttle) => assert!(source.contains(&throttle), "{file}:\n{source}"),
            None => assert!(!source.contains("Duration"), "{file}:\n{source}"),
        }
    }
}

#[test]
fn make_resource_reads_the_fields_of_an_entity_that_is_there() {
    let folder = database_project("resource-read");
    make(&folder, "entity Author name:string");
    make(
        &folder,
        "entity Post mail:email site:url? body:text total:decimal author:ref:author --timestamps",
    );
    let entity = read(&folder, "src/entities/post.rs");

    make(&folder, "resource Post");

    assert_eq!(read(&folder, "src/entities/post.rs"), entity);
    contains_all(
        &folder,
        "src/features/posts/create.rs",
        &[
            "#[validate(email, length(max = 254))]",
            "pub mail: String,",
            "#[validate(url, length(max = 2048))]",
            "pub site: Option<String>,",
            "#[validate(length(min = 1, max = 16000))]",
            "pub body: String,",
            "pub total: Decimal,",
            "custom(function = super::fits_decimal_11_4",
            "pub author_id: i32,",
        ],
    );
    let create = read(&folder, "src/features/posts/create.rs");
    assert!(!create.contains("created_at"), "{create}");
    // The framework refuses a NUL in any string of a request.
    assert!(!create.contains("no_nul"), "{create}");
    contains_all(
        &folder,
        "src/features/posts/mod.rs",
        &[
            "pub created_at: DateTimeUtc,",
            "author::Entity::find_by_id",
            // 15 digits, four of them after the point.
            "value.round_dp(4) == *value",
            "Decimal::from(10_i64.pow(11))",
        ],
    );
}

// Without the documentation, /docs is a path like any other.
#[test]
fn a_resource_does_not_take_the_path_of_the_documentation() {
    let folder = database_project("documented");
    let documented = WITH_DATABASE.replace(".sync_schema(", ".openapi(\"p\", \"1\").sync_schema(");
    write(&folder, "src/main.rs", &documented);
    for name in ["Doc", "docs"] {
        make_refused(&folder, &format!("resource {name} a:int"), "/docs");
    }
    for command in ["docs/show", "api/spec --route /openapi.json"] {
        make_refused(
            &folder,
            &format!("endpoint {command} --method get"),
            "hworks serves",
        );
    }
    make_refused(&folder, "endpoint docs/show", "hworks serves");
    make(
        &folder,
        "endpoint manual/create --method post --route /docs",
    );
    write(&folder, "src/main.rs", WITH_DATABASE);
    make(&folder, "resource Doc a:int");
}

#[test]
fn a_bad_generator_command_writes_nothing() {
    let folder = database_project("generator-refusals");
    for (command, why) in [
        ("entity 1Post a:int", "\"1Post\""),
        ("entity type a:int", "\"type\""),
        ("entity ../x a:int", "\"../x\""),
        ("entity Post a:what", "`a`"),
        ("entity Post a:int a:int", "`a`"),
        ("entity Post Bad:int", "Bad"),
        ("entity Post id:int", "`id`"),
        ("entity Post id:ref:author", "`id`"),
        ("entity Post author:ref:author", "no entity `author`"),
        ("entity Post created_at:datetime --timestamps", "created_at"),
        ("migration a-b", "a-b"),
        ("migration ../x", "../x"),
        ("resource List a:int", "\"List\""),
        // Names the files of a resource use themselves, and the path of the documentation.
        ("resource Refused a:int", "\"Refused\""),
        ("resource fits_decimal_11_4 a:int", "fits_decimal_11_4"),
        ("entity Post err:int", "`err`"),
        ("resource Post", "give the fields"),
        ("resource Post id:int", "`id`"),
        ("resource Account password:string", "`password`"),
        ("resource Account post_:string", "post_"),
        ("resource Session token_hash:string", "`token_hash`"),
    ] {
        make_refused(&folder, command, why);
    }

    write(
        &folder,
        "src/entities/odd.rs",
        "pub struct Model {\n    #[sea_orm(primary_key)]\n    pub id: i32,\n    pub size: u128,\n}\n",
    );
    write(
        &folder,
        "src/entities/quiet.rs",
        "pub struct Model {\n    #[sea_orm(primary_key)]\n    pub id: i32,\n    \
         #[serde(skip_serializing)]\n    pub internal: String,\n}\n",
    );
    make_refused(&folder, "resource Odd", "`size`");
    make_refused(&folder, "resource Quiet", "`internal`");
    make_refused(&folder, "resource Odd a:int", "give no fields");
    make_refused(&folder, "resource Odd --timestamps", "give no fields");
    make_refused(&folder, "entity Odd a:int", "nothing is overwritten");

    // Without a database, or without an application to test against.
    let bare = project("generator-bare", APP);
    make_refused(&bare, "entity Post a:int", "needs hworks with a database");
    make_refused(&bare, "migration a", "needs hworks with a database");
    make_refused(&bare, "resource Post a:int", "needs hworks with a database");
    write(&bare, "Cargo.toml", MANIFEST);
    make_refused(&bare, "resource Post a:int", ".database(..)");
    let none = folder.join("src");
    refused(
        &folder,
        &none,
        &["make", "entity", "Post", "a:int"],
        "is not a project",
    );
}

#[test]
fn a_generator_run_twice_changes_nothing_the_second_time() {
    let folder = database_project("twice");
    for command in [
        "entity Author name:string",
        "resource Post title:string author:ref:author",
    ] {
        make(&folder, command);
        let before = disk(&folder);
        make(&folder, command);
        assert_eq!(disk(&folder), before, "{command}");
    }
    // What is asked for is in the way only when it is something else.
    make_refused(&folder, "entity Author name:int", "nothing is overwritten");
    make_refused(&folder, "resource Post title:int", "exists and says");
    // A migration that is still as it was made is the one asked for again.
    make(&folder, "migration a --empty");
    let before = disk(&folder);
    make(&folder, "migration a --empty");
    assert_eq!(disk(&folder), before);
    let out = make(&folder, "resource Tag label:string --dry-run");

    assert!(
        out.contains("would create src/features/tags/create.rs"),
        "{out}"
    );
    assert!(out.contains("would change src/migrations/mod.rs"), "{out}");
    assert_eq!(disk(&folder), before);
}

// Every type the generators take, in every way they take it.
const EVERY_TYPE: &str = "resource Thing a:string b:string?:unique c:string:unique notes:text \
     more:text? e:int e2:int:unique f:int?:unique g:bigint h:float? i:decimal i2:decimal?:unique \
     k:bool k2:bool? l:uuid m:uuid?:unique n:datetime n2:datetime:unique o:datetime?:unique \
     p:date q:date?:unique r:json s:json? t:email:unique u:email?:unique t2:email? v:url \
     w:url?:unique v2:url:unique owner:ref:author:unique editor:ref:author? --timestamps";

#[test]
fn what_the_generators_make_leaves_nothing_to_add() {
    for engine in ["sqlite", "mysql"] {
        let folder = database_project(&format!("named-{engine}"));
        write(&folder, "Cargo.toml", &MANIFEST.replace("sqlite", engine));
        for command in [
            "migration begin",
            "resource Author name:string:unique",
            EVERY_TYPE,
            "entity Post title:string:unique author:ref:author --timestamps",
            "auth",
            "entity Memo body:text writer:ref:user",
        ] {
            make(&folder, command);
        }
        let before = disk(&folder);

        let out = make(&folder, "migration again");

        assert!(out.contains("nothing was written"), "{engine}: {out}");
        assert_eq!(disk(&folder), before, "{engine}");
        make(&folder, "migration blank --empty");
        contains_all(
            &folder,
            &migration(&folder, "blank"),
            &["// Change the schema here"],
        );
    }
}

#[test]
fn a_field_added_to_an_entity_gets_a_migration() {
    let folder = database_project("gained");
    make(&folder, "entity Author name:string");
    make(&folder, "entity Post title:string");
    make(&folder, "migration begin");
    let entity = "src/entities/post.rs";
    let add = |fields: &str| {
        let text = read(&folder, entity);
        let end = text.find("\n}\n\nimpl ActiveModelBehavior").unwrap();
        let (head, tail) = text.split_at(end);
        write(&folder, entity, &format!("{head}\n{fields}{tail}"));
    };
    add(
        "    #[sea_orm(column_type = \"String(StringLen::N(9))\", unique)]\n    \
         pub code: Option<String>,\n    #[sea_orm(indexed, default_value = 0)]\n    \
         pub rank: i32,\n    pub author_id: Option<i32>,\n    \
         #[sea_orm(belongs_to, from = \"author_id\", to = \"id\", on_delete = \"SetNull\")]\n    \
         pub author: BelongsTo<Option<super::author::Entity>>,",
    );

    let out = make(&folder, "migration gain");

    assert!(
        out.contains("added to the table `post`: code, rank, author_id"),
        "{out}"
    );
    let gain = migration(&folder, "gain");
    contains_all(
        &folder,
        &gain,
        &[
            "add_column(string_len_null(\"code\", 9))",
            "if !manager.has_column(\"post\", \"code\").await? {",
            "if !manager.has_index(\"post\", \"idx-post-rank\").await? {",
            "drop_column(\"rank\")",
            "\"idx-post-code\"",
            "\"idx-post-rank\"",
            "REFERENCES \\\"author\\\" (\\\"id\\\") ON DELETE SET NULL",
            "create_foreign_key",
            "drop_foreign_key",
        ],
    );
    let out = make(&folder, "migration more");
    assert!(out.contains("nothing was written"), "{out}");

    // The command that builds on the entity brings the migration too.
    add("    pub summary: Option<String>,");
    let out = make(&folder, "resource Post");
    assert!(out.contains("added to the table `post`: summary"), "{out}");
    migration(&folder, "add_summary_to_post");

    // What cannot be done without losing or guessing is left to the developer.
    let written = read(&folder, entity);
    for (from, to, why) in [
        (
            "pub title: String,",
            "pub title: String,\n    pub views: i32,",
            "would have no value",
        ),
        (
            "    pub summary: Option<String>,\n",
            "",
            "no longer has the column `summary`",
        ),
        (
            "pub rank: i32,",
            "pub rank: i64,",
            "the column `rank` is not as",
        ),
        // Also one whose migration may drop it to add it again.
        (
            "pub author_id: Option<i32>,",
            "pub author_id: Option<i64>,",
            "the column `author_id` is not as",
        ),
        (
            "pub summary: Option<String>,",
            "#[sea_orm(indexed)]\n    pub summary: Option<String>,",
            "no migration makes the index of `summary`",
        ),
    ] {
        assert!(written.contains(from), "{written}");
        write(&folder, entity, &written.replacen(from, to, 1));
        let before = disk(&folder);
        make_refused(&folder, "migration change", why);
        make_refused(&folder, "migration change", "src/entities/post.rs:");
        assert_eq!(disk(&folder), before);
    }
}
