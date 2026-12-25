//! The project's `Cargo.toml`.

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

/// Adds `name = value` to `[dependencies]`, `value` being TOML such as `"0.5"`, unless the
/// project depends on `name` already. When that cannot be done without disturbing the file, the
/// line is printed as a next step instead, and `false` returned.
#[allow(dead_code)] // for the generators that need a crate
pub(super) fn add_dependency(
    changes: &mut Changes,
    name: &str,
    value: &str,
) -> Result<bool, String> {
    let (text, old) = read(changes)?;
    let there = |table: &Table| {
        table
            .get("dependencies")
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
        let Some(Value::Table(dependencies)) = new.get_mut("dependencies") else {
            return false;
        };
        let added = dependencies.remove(name);
        if !old.contains_key("dependencies") && dependencies.is_empty() {
            new.remove("dependencies");
        }
        added.is_some() && new == old
    };
    match with_line(&text, &line).filter(|new| right(new)) {
        Some(new) => {
            changes.edit(FILE, new)?;
            Ok(true)
        }
        None => {
            changes.next_step(format!("add `{line}` to the dependencies in Cargo.toml"));
            Ok(false)
        }
    }
}

// Right under the `[dependencies]` header, or in a table of its own at the end.
#[allow(dead_code)]
fn with_line(text: &str, line: &str) -> Option<String> {
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut at = 0;
    for existing in text.split_inclusive('\n') {
        at += existing.len();
        let header = existing.split('#').next().unwrap_or_default().trim();
        if header == "[dependencies]" {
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
    Some(format!("{text}{gap}[dependencies]{newline}{line}{newline}"))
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
        let added = add_dependency(&mut changes, "argon2", "\"0.5\"").unwrap();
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
}
