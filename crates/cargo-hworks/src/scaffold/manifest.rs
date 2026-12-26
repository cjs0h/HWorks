//! The project's `Cargo.toml`.

use std::fs;

use toml::{Table, Value};

use super::changes::Changes;
use super::columns::Engine;

const FILE: &str = "Cargo.toml";

/// Whether the project's hworks comes with a database. A dependency that says so elsewhere, as one
/// of a workspace does, is taken at its word.
pub(super) fn has_database(changes: &Changes) -> Result<bool, String> {
    let hworks = hworks(changes)?;
    Ok(hworks.as_ref().is_some_and(inherits)
        || ["sqlite", "postgres", "mysql"]
            .iter()
            .any(|db| enables(hworks.as_ref(), db)))
}

/// Whether the project's database is MySQL or MariaDB.
pub(super) fn uses_mysql(changes: &Changes) -> Result<bool, String> {
    Ok(enables(hworks(changes)?.as_ref(), "mysql"))
}

/// The databases the project is for. SQLite next to another one is there for the tests, or for a
/// start without a server, and does not decide what an entity may hold.
pub(super) fn engines(changes: &Changes) -> Result<Vec<Engine>, String> {
    let hworks = hworks(changes)?;
    let mut engines = Engine::ALL.to_vec();
    engines.retain(|engine| enables(hworks.as_ref(), engine.feature()));
    if engines.len() > 1 {
        engines.retain(|engine| *engine != Engine::Sqlite);
    }
    Ok(engines)
}

/// Whether the project's hworks has a feature of this name.
pub(super) fn hworks_has(changes: &Changes, feature: &str) -> Result<bool, String> {
    Ok(enables(hworks(changes)?.as_ref(), feature))
}

/// Whether the project itself has a feature of this name.
pub(super) fn has_feature(changes: &Changes, name: &str) -> Result<bool, String> {
    let manifest = read(changes)?.1;
    let features = manifest.get("features").and_then(Value::as_table);
    Ok(features.is_some_and(|features| features.contains_key(name)))
}

fn hworks(changes: &Changes) -> Result<Option<Value>, String> {
    let manifest = read(changes)?.1;
    let hworks = manifest
        .get("dependencies")
        .and_then(|dependencies| dependencies.get("hworks"));
    Ok(hworks.map(|hworks| with_shared(changes, hworks)))
}

// The dependency with the features that the workspace gives it, when it comes from there.
fn with_shared(changes: &Changes, hworks: &Value) -> Value {
    let mut hworks = hworks.clone();
    let features = |hworks: &Value| {
        let features = hworks.get("features").and_then(Value::as_array);
        features.cloned().unwrap_or_default()
    };
    if inherits(&hworks)
        && let Some(shared) = shared(changes)
        && let Some(own) = hworks.as_table_mut()
    {
        let mut all = features(&Value::Table(own.clone()));
        all.extend(features(&shared));
        own.insert("features".to_owned(), Value::Array(all));
    }
    hworks
}

fn inherits(hworks: &Value) -> bool {
    hworks.get("workspace").and_then(Value::as_bool) == Some(true)
}

// The hworks of the workspace around the project.
fn shared(changes: &Changes) -> Option<Value> {
    changes.project.folder.ancestors().find_map(|folder| {
        let text = fs::read_to_string(folder.join(FILE)).ok()?;
        let workspace = text.parse::<Table>().ok()?.remove("workspace")?;
        workspace.get("dependencies")?.get("hworks").cloned()
    })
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
    if !inherits(&hworks) {
        return Ok(true);
    }
    Ok(shared(changes).is_some_and(|shared| !enables(Some(&shared), "sqlite")))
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

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::scaffold::changes::tests::scratch;

    fn lacks_sqlite(root: Option<&str>, manifest: &str) -> bool {
        let folder = scratch("sqlite");
        let project = folder.join("api");
        fs::create_dir(&project).unwrap();
        if let Some(root) = root {
            fs::write(folder.join(FILE), root).unwrap();
        }
        fs::write(project.join(FILE), manifest).unwrap();
        let lack = tests_lack_sqlite(&Changes::start(&project)).unwrap();
        fs::remove_dir_all(folder).unwrap();
        lack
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
            assert_eq!(lacks_sqlite(None, manifest), lack, "{manifest}");
        }
        let inherits = "[dependencies]\nhworks.workspace = true\n";
        assert!(!lacks_sqlite(None, inherits), "no workspace to ask");
        for (features, lack) in [("sqlite", false), ("postgres", true)] {
            let root = format!(
                "[workspace.dependencies]\nhworks = {{ version = \"1\", features = [{features:?}] }}\n"
            );
            assert_eq!(lacks_sqlite(Some(&root), inherits), lack, "{features}");
        }
    }

    #[test]
    fn a_feature_of_the_project_is_one_it_declares_itself() {
        for (manifest, there) in [
            ("[package]\nname = \"a\"\n", false),
            (
                "[dependencies]\nhworks = { version = \"1\", features = [\"x\"] }\n",
                false,
            ),
            ("[features]\ny = [\"x\"]\n", false),
            ("[features]\nx = []\n", true),
        ] {
            let folder = scratch("feature");
            fs::write(folder.join(FILE), manifest).unwrap();
            assert_eq!(
                has_feature(&Changes::start(&folder), "x").unwrap(),
                there,
                "{manifest}"
            );
            fs::remove_dir_all(folder).unwrap();
        }
    }
}
