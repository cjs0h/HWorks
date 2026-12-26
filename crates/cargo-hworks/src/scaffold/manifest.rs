//! The project's `Cargo.toml`.

use std::fs;

use toml::{Table, Value};

use super::changes::Changes;

const FILE: &str = "Cargo.toml";

/// Whether the project's hworks comes with a database. A dependency that says so elsewhere, as one
/// of a workspace does, is taken at its word.
pub(super) fn has_database(changes: &Changes) -> Result<bool, String> {
    let hworks = hworks(changes)?;
    let inherited = hworks
        .as_ref()
        .and_then(|hworks| hworks.get("workspace"))
        .and_then(Value::as_bool);
    Ok(inherited == Some(true)
        || ["sqlite", "postgres", "mysql"]
            .iter()
            .any(|db| enables(hworks.as_ref(), db)))
}

/// Whether the project's database is MySQL or MariaDB.
pub(super) fn uses_mysql(changes: &Changes) -> Result<bool, String> {
    Ok(enables(hworks(changes)?.as_ref(), "mysql"))
}

fn hworks(changes: &Changes) -> Result<Option<Value>, String> {
    let manifest = read(changes)?.1;
    Ok(manifest
        .get("dependencies")
        .and_then(|dependencies| dependencies.get("hworks"))
        .cloned())
}

fn enables(hworks: Option<&Value>, feature: &str) -> bool {
    hworks
        .and_then(|hworks| hworks.get("features"))
        .and_then(Value::as_array)
        .is_some_and(|features| features.iter().any(|f| f.as_str() == Some(feature)))
}

fn read(changes: &Changes) -> Result<(String, Table), String> {
    let text = changes
        .read(FILE)?
        .ok_or_else(|| "the project has no Cargo.toml".to_owned())?;
    let table = text
        .parse()
        .map_err(|error| format!("cannot parse Cargo.toml: {error}"))?;
    Ok((text, table))
}

pub(super) fn tests_lack_sqlite(changes: &Changes) -> Result<bool, String> {
    let manifest = read(changes)?.1;
    let of = |table: &Table, name: &str| table.get(name)?.get("hworks").cloned();
    let Some(hworks) = of(&manifest, "dependencies") else {
        return Ok(false);
    };
    let tests = of(&manifest, "dev-dependencies");
    if enables(Some(&hworks), "sqlite") || enables(tests.as_ref(), "sqlite") {
        return Ok(false);
    }
    if hworks.get("workspace").and_then(Value::as_bool) != Some(true) {
        return Ok(true);
    }
    let shared = changes.project.folder.ancestors().find_map(|folder| {
        let text = fs::read_to_string(folder.join(FILE)).ok()?;
        let workspace = text.parse::<Table>().ok()?.remove("workspace")?;
        workspace.get("dependencies")?.get("hworks").cloned()
    });
    Ok(shared.is_some_and(|shared| !enables(Some(&shared), "sqlite")))
}

pub(super) fn add_sqlite_to_tests(changes: &mut Changes) -> Result<bool, String> {
    let manifest = read(changes)?.1;
    let there = manifest
        .get("dev-dependencies")
        .is_some_and(|tests| tests.get("hworks").is_some());
    let source = match hworks(changes)? {
        Some(Value::String(version)) => Some(format!("version = {}", toml_string(&version))),
        Some(Value::Table(hworks)) => source(&hworks),
        _ => None,
    };
    match source.filter(|_| !there) {
        Some(source) => add_dependency(
            changes,
            "dev-dependencies",
            "hworks",
            &format!("{{ {source}, features = [\"sqlite\"] }}"),
        ),
        None => {
            changes.next_step(
                "the tests run on SQLite in memory: give hworks the feature `sqlite` in \
                 [dev-dependencies]",
            );
            Ok(false)
        }
    }
}

fn source(hworks: &Table) -> Option<String> {
    const KEYS: [&str; 9] = [
        "version",
        "path",
        "git",
        "branch",
        "tag",
        "rev",
        "registry",
        "package",
        "workspace",
    ];
    let said: Vec<String> = KEYS
        .iter()
        .filter_map(|&key| match hworks.get(key)? {
            Value::String(text) => Some(format!("{key} = {}", toml_string(text))),
            Value::Boolean(yes) => Some(format!("{key} = {yes}")),
            _ => None,
        })
        .collect();
    (!said.is_empty()).then(|| said.join(", "))
}

pub(super) fn toml_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Adds `name = value` to the table `to`, such as `dependencies`, `value` being TOML such as
/// `"0.5"`, unless `name` is there already. When that cannot be done without disturbing the file,
/// the line is printed as a next step instead, and `false` returned.
fn add_dependency(
    changes: &mut Changes,
    to: &str,
    name: &str,
    value: &str,
) -> Result<bool, String> {
    let (text, old) = read(changes)?;
    let there = |table: &Table| {
        table
            .get(to)
            .and_then(Value::as_table)
            .and_then(|dependencies| dependencies.get(name))
            .cloned()
    };
    if there(&old).is_some() {
        return Ok(true);
    }
    let line = format!("{name} = {value}");
    // The file must read as before, with the one dependency more.
    let right = |new: &str| {
        let Ok(mut new) = new.parse::<Table>() else {
            return false;
        };
        let Some(Value::Table(dependencies)) = new.get_mut(to) else {
            return false;
        };
        let added = dependencies.remove(name);
        if !old.contains_key(to) && dependencies.is_empty() {
            new.remove(to);
        }
        added.is_some() && new == old
    };
    match with_line(&text, to, &line).filter(|new| right(new)) {
        Some(new) => {
            changes.edit(FILE, new)?;
            Ok(true)
        }
        None => {
            changes.next_step(format!("add `{line}` to [{to}] in Cargo.toml"));
            Ok(false)
        }
    }
}

// Right under the header of the table, or in a table of its own at the end.
fn with_line(text: &str, table: &str, line: &str) -> Option<String> {
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut at = 0;
    for existing in text.split_inclusive('\n') {
        at += existing.len();
        let header = existing.split('#').next().unwrap_or_default().trim();
        if header == format!("[{table}]") {
            let (head, tail) = text.split_at(at);
            let gap = if head.ends_with('\n') { "" } else { newline };
            return Some(format!("{head}{gap}{line}{newline}{tail}"));
        }
    }
    let gap = if text.is_empty() || text.ends_with('\n') {
        newline.to_owned()
    } else {
        newline.repeat(2)
    };
    Some(format!("{text}{gap}[{table}]{newline}{line}{newline}"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::scaffold::changes::tests::scratch;

    fn added(manifest: &str) -> (bool, String) {
        let folder = scratch("manifest");
        fs::write(folder.join(FILE), manifest).unwrap();
        let mut changes = Changes::start(&folder);
        let added = add_dependency(&mut changes, "dependencies", "argon2", "\"0.5\"").unwrap();
        let text = changes.read(FILE).unwrap().unwrap();
        fs::remove_dir_all(folder).unwrap();
        (added, text)
    }

    #[test]
    fn a_dependency_is_added_without_disturbing_the_rest() {
        let manifest = "# mine\n[package]\nname = \"a\"\n\n[dependencies] # kept\nhworks = \"1\"\n";
        let (ok, text) = added(manifest);
        assert!(ok);
        assert_eq!(
            text,
            manifest.replace("# kept\n", "# kept\nargon2 = \"0.5\"\n")
        );
        assert_eq!(added(&text), (true, text.clone()));

        let (ok, text) = added("[package]\r\nname = \"a\"");
        assert!(ok);
        assert_eq!(
            text,
            "[package]\r\nname = \"a\"\r\n\r\n[dependencies]\r\nargon2 = \"0.5\"\r\n"
        );
    }

    #[test]
    fn a_manifest_of_another_shape_is_left_alone() {
        for manifest in [
            "dependencies = { hworks = \"1\" }\n",
            "dependencies.hworks = \"1\"\n",
            // A header only in looks: a line under it would land inside the string.
            "[package]\ndescription = \"\"\"\n[dependencies]\n\"\"\"\n",
        ] {
            assert_eq!(added(manifest), (false, manifest.to_owned()), "{manifest}");
        }
    }

    fn sqlite(root: Option<&str>, manifest: &str) -> (bool, String, Vec<String>) {
        let folder = scratch("sqlite");
        let project = folder.join("api");
        fs::create_dir(&project).unwrap();
        if let Some(root) = root {
            fs::write(folder.join(FILE), root).unwrap();
        }
        fs::write(project.join(FILE), manifest).unwrap();
        let mut changes = Changes::start(&project);
        let lack = tests_lack_sqlite(&changes).unwrap();
        if lack {
            let added = add_sqlite_to_tests(&mut changes).unwrap();
            assert_ne!(added, tests_lack_sqlite(&changes).unwrap(), "{manifest}");
        }
        let text = changes.read(FILE).unwrap().unwrap();
        fs::remove_dir_all(folder).unwrap();
        (lack, text, changes.notes().to_vec())
    }

    #[test]
    fn tests_have_sqlite_where_a_dependency_says_so() {
        for (manifest, lack) in [
            ("[package]\nname = \"a\"\n", false),
            (
                "[dependencies]\nhworks = { version = \"1\", features = [\"sqlite\"] }\n",
                false,
            ),
            (
                "[dependencies]\nhworks = \"1\"\n\n[dev-dependencies]\n\
                 hworks = { version = \"1\", features = [\"sqlite\"] }\n",
                false,
            ),
            ("[dependencies]\nhworks = \"1\"\n", true),
            (
                "[dependencies]\nhworks = { version = \"1\", features = [\"mysql\"] }\n",
                true,
            ),
            (
                "[dependencies]\nhworks = { workspace = true, features = [\"sqlite\"] }\n",
                false,
            ),
        ] {
            assert_eq!(sqlite(None, manifest).0, lack, "{manifest}");
        }
        let inherits = "[dependencies]\nhworks.workspace = true\n";
        assert!(!sqlite(None, inherits).0, "no workspace to ask");
        for (features, lack) in [("sqlite", false), ("postgres", true)] {
            let root = format!(
                "[workspace.dependencies]\nhworks = {{ version = \"1\", features = [{features:?}] }}\n"
            );
            assert_eq!(sqlite(Some(&root), inherits).0, lack, "{features}");
        }
    }

    #[test]
    fn sqlite_is_added_to_the_tests_alone() {
        let root = "[workspace.dependencies]\nhworks = \"1\"\n";
        for (given, expected) in [
            ("\"1\"", "version = \"1\""),
            (
                "{ version = \"1\", features = [\"postgres\"], default-features = false }",
                "version = \"1\"",
            ),
            (
                "{ git = \"https://example.com/a\", tag = \"v1\", features = [\"mysql\"] }",
                "git = \"https://example.com/a\", tag = \"v1\"",
            ),
            ("{ path = \"../a \\\"b\\\"\" }", "path = \"../a \\\"b\\\"\""),
            ("{ workspace = true }", "workspace = true"),
        ] {
            let manifest = format!("[dependencies]\nhworks = {given}\n");
            let line = format!("hworks = {{ {expected}, features = [\"sqlite\"] }}\n");
            let (lack, text, notes) = sqlite(Some(root), &manifest);
            assert!(lack && notes.is_empty(), "{given}: {notes:?}");
            assert_eq!(text, format!("{manifest}\n[dev-dependencies]\n{line}"));

            let other = "[dev-dependencies]\nother = \"2\"\n";
            let (_, text, _) = sqlite(Some(root), &format!("{manifest}\n{other}"));
            assert_eq!(
                text,
                format!("{manifest}\n[dev-dependencies]\n{line}other = \"2\"\n")
            );
        }
    }

    #[test]
    fn a_test_dependency_that_is_there_is_left_alone() {
        let manifest = "[dependencies]\nhworks = \"1\"\n\n[dev-dependencies]\nhworks = \"1\"\n";
        let (lack, text, notes) = sqlite(None, manifest);
        assert!(lack);
        assert_eq!(text, manifest);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("the feature `sqlite` in [dev-dependencies]"));
    }
}
