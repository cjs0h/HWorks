//! Modules: their files and their `mod` lines. A path such as `["commands", "send_welcome"]`
//! starts at the crate root. Every part must be checked by the caller to be a snake_case
//! identifier.

use syn::ext::IdentExt;
use syn::spanned::Spanned;
use syn::{Item, ItemMod};

use super::chain;
use super::changes::Changes;

/// Makes `src/<path>.rs` with `content` and declares every module on the way that is not
/// declared yet, making the `mod.rs` files that are missing. Fails when the module has a file.
pub(super) fn add(changes: &mut Changes, path: &[&str], content: String) -> Result<String, String> {
    let content = chain::switched(changes, content)?;
    walk(changes, path, Leaf::File(content))
}

/// The same for a module that is a folder, with `content` in `src/<path>/mod.rs`.
pub(super) fn add_folder(
    changes: &mut Changes,
    path: &[&str],
    content: String,
) -> Result<String, String> {
    walk(changes, path, Leaf::Folder(content))
}

/// Declares every module on `path` and returns the file of the last one, which is made as an
/// empty `mod.rs` when the module has none.
#[allow(dead_code)] // for the generators that add to a module of their own
pub(super) fn ensure(changes: &mut Changes, path: &[&str]) -> Result<String, String> {
    walk(changes, path, Leaf::Any)
}

enum Leaf {
    File(String),
    Folder(String),
    #[allow(dead_code)]
    Any,
}

fn walk(changes: &mut Changes, path: &[&str], leaf: Leaf) -> Result<String, String> {
    let mut parent = changes.project.root.to_owned();
    let mut public = parent.ends_with("lib.rs");
    let mut folder = "src".to_owned();
    for (number, name) in path.iter().enumerate() {
        if number > 0 && path[number - 1] == *name {
            return Err(format!(
                "`{name}` cannot be a module of `{name}`: clippy refuses it, so choose another name"
            ));
        }
        let inner = format!("{folder}/{name}");
        let found = changes.project.path(&inner)?;
        if found.exists() && !found.is_dir() {
            return Err(format!("{found:?} is not a folder"));
        }
        let file = format!("{inner}.rs");
        let in_folder = format!("{inner}/mod.rs");
        let there = (changes.exists(&file)?, changes.exists(&in_folder)?);
        if there == (true, true) {
            return Err(format!("both {file} and {in_folder} exist: keep one"));
        }
        let existing = match there {
            (true, _) => Some(file.clone()),
            (_, true) => Some(in_folder.clone()),
            _ => None,
        };
        let last = number + 1 == path.len();
        let module = match (&leaf, existing) {
            // What a killed run left, as it would be written now.
            (Leaf::File(content), Some(taken))
                if last && taken == file && changes.holds(&taken, content)? =>
            {
                taken
            }
            (Leaf::Folder(content), Some(taken))
                if last && taken == in_folder && changes.holds(&taken, content)? =>
            {
                taken
            }
            (Leaf::File(_) | Leaf::Folder(_), Some(taken)) if last => {
                let taken = changes.project.path(&taken)?;
                return Err(format!("{taken:?} exists: nothing is overwritten"));
            }
            (Leaf::File(content), None) if last => {
                changes.create(&file, content.clone())?;
                file
            }
            (Leaf::Folder(content), None) if last => {
                changes.create(&in_folder, content.clone())?;
                in_folder
            }
            (_, Some(existing)) => existing,
            (_, None) => {
                changes.create(&in_folder, "")?;
                in_folder
            }
        };
        let (text, parsed) = changes.parse(&parent)?;
        if !declares(&parsed, name, &parent)? {
            changes.edit(&parent, declare(&text, &parsed, name, public))?;
        }
        parent = module;
        public = true;
        folder = inner;
    }
    Ok(parent)
}

fn modules(file: &syn::File) -> impl Iterator<Item = &ItemMod> {
    file.items.iter().filter_map(|item| match item {
        Item::Mod(module) => Some(module),
        _ => None,
    })
}

// Whether the module is already declared as a file of its own.
fn declares(file: &syn::File, name: &str, path: &str) -> Result<bool, String> {
    let Some(module) = modules(file).find(|module| module.ident.unraw() == name) else {
        return Ok(false);
    };
    if module.content.is_some() || module.attrs.iter().any(|a| a.path().is_ident("path")) {
        return Err(format!(
            "{path} declares `mod {name}` inline or with #[path]: add it by hand"
        ));
    }
    Ok(true)
}

// Adds the `mod` line and leaves every other byte alone. It goes where rustfmt would sort it
// among the other modules, or at the end.
fn declare(text: &str, file: &syn::File, name: &str, public: bool) -> String {
    // A byte order mark stays first, and the lines and columns of `syn` do not count it.
    let (mark, text) = match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text),
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let offset = |count: usize| {
        lines
            .iter()
            .take(count)
            .map(|line| line.len())
            .sum::<usize>()
    };
    // Only a line of its own is a safe place: the rest of a shared line may open a block.
    let alone = |line: usize, column: usize, after: bool| {
        lines.get(line - 1).is_some_and(|line| {
            let mut letters = line.chars();
            let before: String = letters.by_ref().take(column).collect();
            let rest = letters.as_str().trim();
            if after {
                rest.is_empty() || rest.starts_with("//")
            } else {
                before.trim().is_empty()
            }
        })
    };
    let others = || modules(file).filter(|module| module.content.is_none());
    let later = others()
        .find(|module| module.ident.unraw().to_string().as_str() > name)
        .map(|module| module.span().start())
        .filter(|start| alone(start.line, start.column, false))
        .map(|start| offset(start.line - 1));
    let last = others()
        .last()
        .map(|module| module.span().end())
        .filter(|end| alone(end.line, end.column, true))
        .map(|end| offset(end.line));
    let at = later.or(last).unwrap_or(text.len());

    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let (head, tail) = text.split_at(at);
    let gap = if head.is_empty() || head.ends_with('\n') {
        ""
    } else {
        newline
    };
    let visibility = if public { "pub " } else { "" };
    format!("{mark}{head}{gap}{visibility}mod {name};{newline}{tail}")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::scaffold::changes::tests::scratch;

    #[test]
    fn a_byte_order_mark_stays_first() {
        for (there, declared) in [
            ("\u{feff}mod zebra;\n", "\u{feff}mod ant;\nmod zebra;\n"),
            ("\u{feff}mod aa;\n", "\u{feff}mod aa;\nmod ant;\n"),
            (
                "\u{feff}// mine\nfn main() {}\n",
                "\u{feff}// mine\nfn main() {}\nmod ant;\n",
            ),
            ("\u{feff}", "\u{feff}mod ant;\n"),
        ] {
            let file = syn::parse_file(there).unwrap();
            assert_eq!(declare(there, &file, "ant", false), declared, "{there:?}");
        }
    }

    #[test]
    fn a_module_is_not_put_in_one_of_its_own_name() {
        let folder = scratch("inception");
        let mut changes = Changes::start(&folder);
        changes.create("src/main.rs", "fn main() {}\n").unwrap();

        let error = add(&mut changes, &["events", "events"], String::new()).unwrap_err();

        assert!(error.contains("events"), "{error}");
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_path_of_modules_is_declared_once() {
        let folder = scratch("modules");
        let mut changes = Changes::start(&folder);
        changes
            .create("src/main.rs", "mod features;\n\nfn main() {}\n")
            .unwrap();

        let command = add(&mut changes, &["commands", "send_welcome"], "a".to_owned()).unwrap();
        add(&mut changes, &["commands", "archive"], "b".to_owned()).unwrap();
        let features = ensure(&mut changes, &["features"]).unwrap();
        ensure(&mut changes, &["features"]).unwrap();
        let users = add_folder(
            &mut changes,
            &["features", "users"],
            "pub mod get;\n".to_owned(),
        );
        add(&mut changes, &["features", "users", "get"], "c".to_owned()).unwrap();

        assert_eq!(command, "src/commands/send_welcome.rs");
        assert_eq!(features, "src/features/mod.rs");
        assert_eq!(users.unwrap(), "src/features/users/mod.rs");
        let read = |file: &str| changes.read(file).unwrap().unwrap();
        assert_eq!(
            read("src/main.rs"),
            "mod commands;\nmod features;\n\nfn main() {}\n"
        );
        assert_eq!(
            read("src/commands/mod.rs"),
            "pub mod archive;\npub mod send_welcome;\n"
        );
        assert_eq!(read("src/features/mod.rs"), "pub mod users;\n");
        assert_eq!(read("src/features/users/mod.rs"), "pub mod get;\n");
        assert!(add(&mut changes, &["commands", "archive"], "again".to_owned()).is_err());
        // The same content is what the module holds already.
        assert!(add(&mut changes, &["commands", "archive"], "b".to_owned()).is_err());
        assert!(add_folder(&mut changes, &["commands"], "again".to_owned()).is_err());
        fs::remove_dir_all(folder).unwrap();
    }
}
