//! No route table, a short `main.rs`, one endpoint to a file, and a new endpoint is one new file
//! and one `mod` line.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const EXAMPLE: &str = env!("CARGO_MANIFEST_DIR");

fn sources(folder: &Path, found: &mut Vec<(PathBuf, String)>) {
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, found);
        } else {
            let text = fs::read_to_string(&path).unwrap();
            found.push((path, text));
        }
    }
}

#[test]
fn main_is_short_and_there_is_no_route_table() {
    let main = include_str!("../src/main.rs");
    assert!(main.lines().count() <= 20, "{} lines", main.lines().count());

    let mut files = Vec::new();
    sources(&Path::new(EXAMPLE).join("src"), &mut files);
    let mut endpoints = 0;
    for (path, text) in files {
        assert!(!text.contains(".route("), "{}", path.display());
        let of = |mark: &str| text.lines().filter(|l| l.trim().starts_with(mark)).count();
        let here = of("#[endpoint]");
        assert!(here <= 1, "{} holds {here} endpoints", path.display());
        // Each is implemented in the file that declares it.
        assert_eq!(of("impl Endpoint for "), here, "{}", path.display());
        endpoints += here;
    }
    assert!(endpoints >= 13, "{endpoints}");
}

// The new file, with its own test.
const COUNT_USERS: &str = r#"use hworks::prelude::*;

use crate::entities::user;

#[response]
pub struct UserCount {
    pub total: u64,
}

#[endpoint]
pub struct CountUsers {
    db: Db,
}

impl Endpoint for CountUsers {
    type Request = ();
    type Response = UserCount;

    fn configure(c: &mut Config<Self>) {
        c.get("/users/count").roles(["admin"]);
    }

    async fn handle(&self, _: ()) -> Result<UserCount> {
        let total = user::Entity::find().count(&self.db).await?;
        Ok(UserCount { total })
    }
}

#[cfg(test)]
mod tests {
    use hworks::http::Method;

    use super::*;
    use crate::tests::{admin, start};

    #[tokio::test]
    async fn the_added_endpoint_is_served_and_documented() {
        let app = start().await;
        let res = app.as_user(admin()).call::<CountUsers>(()).await;
        assert_eq!(res.body().total, 1);
        let res = app.request(Method::GET, "/openapi.json").send().await;
        assert!(res.json()["paths"]["/users/count"]["get"].is_object());
    }
}
"#;

fn copy(from: &Path, to: &Path) {
    let mut files = Vec::new();
    sources(from, &mut files);
    for (path, text) in files {
        let path = to.join(path.strip_prefix(from).unwrap());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

#[test]
#[ignore = "builds a copy of the application"]
fn a_new_endpoint_is_one_file_and_one_mod_line() {
    let root = Path::new(EXAMPLE).join("../..").canonicalize().unwrap();
    let target = Path::new(env!("CARGO_TARGET_TMPDIR")).parent().unwrap();
    // The copy lies as the example does, for the one file a test reads from the framework.
    let workspace = Path::new(env!("CARGO_TARGET_TMPDIR")).join("one-more-endpoint");
    let _ = fs::remove_dir_all(&workspace);
    let example = workspace.join("examples/users-api");
    copy(&Path::new(EXAMPLE).join("src"), &example.join("src"));
    let schema = "crates/hworks/tests/fixtures/openapi-3.1-schema.json";
    fs::create_dir_all(workspace.join(schema).parent().unwrap()).unwrap();
    fs::copy(root.join(schema), workspace.join(schema)).unwrap();
    fs::copy(root.join("Cargo.lock"), example.join("Cargo.lock")).unwrap();
    let hworks = format!("path = {:?}", root.join("crates/hworks"));
    let manifest = include_str!("../Cargo.toml")
        // Before `version.workspace`, which it contains.
        .replace("rust-version.workspace = true\n", "")
        .replace("version.workspace = true", "version = \"0.1.0\"")
        .replace("edition.workspace = true", "edition = \"2024\"")
        .replace("publish.workspace = true\n", "")
        .replace("workspace = true, features", &format!("{hworks}, features"))
        .replace(
            "jsonschema.workspace = true",
            "jsonschema = { version = \"0.67\", default-features = false }",
        );
    let manifest = format!("{manifest}\n[workspace]\n");
    fs::write(example.join("Cargo.toml"), manifest).unwrap();

    // The whole change: one file and one line.
    let users = example.join("src/features/users");
    fs::write(users.join("count.rs"), COUNT_USERS).unwrap();
    let modules = fs::read_to_string(users.join("mod.rs")).unwrap();
    let with_one_more = modules.replace("pub mod delete;\n", "pub mod count;\npub mod delete;\n");
    assert_eq!(with_one_more.lines().count(), modules.lines().count() + 1);
    fs::write(users.join("mod.rs"), with_one_more).unwrap();

    let output = Command::new(env!("CARGO"))
        .args(["test", "--offline", "--bin", "example-users-api"])
        .args(["--", "the_added_endpoint", "--test-threads=8"])
        .current_dir(&example)
        .env("CARGO_TARGET_DIR", target)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
