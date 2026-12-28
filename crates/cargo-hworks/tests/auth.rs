// `cargo hworks make auth` and `new --auth`, run as the binary. Nothing here compiles a generated
// project; `auth_build.rs` does.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn folder(name: &str) -> PathBuf {
    let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("auth-fast")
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

// Everything under `folder`: what files hold, and the folders.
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

// Fails with a message that has `why` in it, and leaves everything under `folder` alone.
fn refused(folder: &Path, arguments: &[&str], why: &str) {
    let before = disk(folder);
    let output = hworks(folder, arguments);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{arguments:?} was accepted");
    assert!(error.contains(why), "{arguments:?}: {error}");
    assert_eq!(disk(folder), before, "{arguments:?} changed the disk");
}

const CREATED: [&str; 10] = [
    "src/entities/user.rs",
    "src/features/auth/login.rs",
    "src/features/auth/logout.rs",
    "src/features/auth/logout_all.rs",
    "src/features/auth/me.rs",
    "src/features/auth/mod.rs",
    "src/features/auth/password.rs",
    "src/features/auth/refresh.rs",
    "src/features/auth/register.rs",
    "src/features/auth/tests.rs",
];

const CHANGED: [&str; 3] = ["src/entities/mod.rs", "src/features/mod.rs", "src/main.rs"];

const START: &str = "next: the application now needs JWT_SECRET, 32 bytes or more, to start: run \
                     `export JWT_SECRET=$(openssl rand -hex 32)`, then `cargo run`";

#[test]
fn make_auth_adds_accounts_to_a_project_and_only_once() {
    let folder = folder("make");
    succeeds(&folder, &["new", "demo"]);
    let project = folder.join("demo");
    let before = disk(&project);

    let out = succeeds(&project, &["make", "auth"]);

    let lines: Vec<&str> = out.lines().collect();
    let files: Vec<String> = CREATED
        .iter()
        .map(|file| format!("created {file}"))
        .chain(CHANGED.iter().map(|file| format!("changed {file}")))
        .collect();
    assert_eq!(lines[..files.len()], files[..]);
    assert!(lines[files.len()..].contains(&START), "{out}");

    // Every file that was there still holds each of its lines, in order.
    let after = disk(&project);
    for (file, old) in &before {
        let mut new = after[file].lines();
        assert!(
            old.lines().all(|line| new.any(|added| added == line)),
            "{file:?}"
        );
    }
    let main = &after[Path::new("src/main.rs")];
    for added in [
        "        .jwt(Jwt::hs256(Env(\"JWT_SECRET\")))\n",
        "        .refresh_tokens(crate::features::auth::refresh_tokens())\n",
        "        .users::<crate::entities::user::Entity>()\n",
    ] {
        assert!(main.contains(added), "{added}: {main}");
    }
    let settings = &after[Path::new("src/features/auth/mod.rs")];
    assert!(
        settings.contains(".sign_in_valid_for(Duration::from_secs(90 * 24 * 60 * 60))"),
        "{settings}"
    );
    // The accounts and the hashing are HWorks': the project needs no crate of its own.
    assert_eq!(
        after[Path::new("Cargo.toml")],
        before[Path::new("Cargo.toml")]
    );

    refused(
        &project,
        &["make", "auth"],
        "already calls `.refresh_tokens(..)`",
    );
}

#[test]
fn a_dry_run_says_what_it_would_do_and_writes_nothing() {
    let folder = folder("dry");
    succeeds(&folder, &["new", "demo"]);
    let project = folder.join("demo");
    let before = disk(&project);

    let out = succeeds(&project, &["make", "auth", "--dry-run"]);

    for file in CREATED {
        assert!(out.contains(&format!("would create {file}\n")), "{out}");
    }
    for file in CHANGED {
        assert!(out.contains(&format!("would change {file}\n")), "{out}");
    }
    assert_eq!(disk(&project), before);
}

#[test]
fn a_new_project_gets_the_same_accounts_in_one_step() {
    let folder = folder("new");

    let out = succeeds(&folder, &["new", "demo", "--auth"]);

    assert!(out.starts_with("created demo\nusing hworks "), "{out}");
    assert!(out.contains(START), "{out}");
    succeeds(&folder, &["new", "plain"]);
    succeeds(&folder.join("plain"), &["make", "auth"]);
    let mut two_steps = disk(&folder.join("plain"));
    // The projects differ by their names alone.
    for content in two_steps.values_mut() {
        *content = content.replace("plain", "demo");
    }
    assert_eq!(disk(&folder.join("demo")), two_steps);

    // As a killed run would be repeated: what is there as it would be written is not in the way.
    let before = disk(&folder);
    let out = succeeds(&folder, &["new", "demo", "--auth"]);
    assert!(out.starts_with("nothing to write for demo\n"), "{out}");
    assert_eq!(disk(&folder), before);
    let password = folder.join("demo/src/features/auth/password.rs");
    fs::remove_file(&password).unwrap();
    succeeds(&folder, &["new", "demo", "--auth"]);
    assert_eq!(disk(&folder), before);
    fs::write(&password, "// mine\n").unwrap();
    refused(&folder, &["new", "demo", "--auth"], "exists and is not");
}

// The generators of endpoints give `app()` its `.jwt(..)` first.
#[test]
fn accounts_come_after_a_resource_that_needs_a_user() {
    let folder = folder("resource");
    succeeds(&folder, &["new", "demo"]);
    let project = folder.join("demo");
    succeeds(&project, &["make", "resource", "Post", "title:string"]);

    let out = succeeds(&project, &["make", "auth"]);

    assert!(out.contains(START), "{out}");
    let main = &disk(&project)[Path::new("src/main.rs")];
    assert_eq!(main.matches(".jwt(").count(), 2, "{main}");
    assert_eq!(main.matches(".refresh_tokens(").count(), 1, "{main}");
}

#[test]
fn a_project_with_migrations_gets_one_for_the_user_table() {
    let folder = folder("migrations");
    succeeds(&folder, &["new", "demo"]);
    let project = folder.join("demo");
    succeeds(&project, &["make", "migration", "begin"]);

    let out = succeeds(&project, &["make", "auth"]);

    assert!(out.contains("`cargo hworks migrate`"), "{out}");
    let after = disk(&project);
    let (file, migration) = after
        .iter()
        .find(|(file, _)| file.to_string_lossy().ends_with("_create_user.rs"))
        .unwrap();
    assert!(migration.contains("\"password_hash\""), "{migration}");
    let stem = file.file_stem().unwrap().to_str().unwrap();
    let migrator = &after[Path::new("src/migrations/mod.rs")];
    assert!(
        migrator.contains(&format!("Box::new({stem}::Migration),")),
        "{migrator}"
    );
}

#[test]
fn what_cannot_be_done_leaves_the_disk_as_it_was() {
    let empty = folder("outside");
    refused(&empty, &["make", "auth"], "is not a project");
    refused(&empty, &["new", "argon2", "--auth"], "reserved name");

    let folder = folder("kept");
    succeeds(&folder, &["new", "demo"]);
    let project = folder.join("demo");
    fs::create_dir(project.join("src/features/auth")).unwrap();
    fs::write(project.join("src/features/auth/password.rs"), "// mine\n").unwrap();

    refused(&project, &["make", "auth"], "exists");
}
