//! Where the project is, and which file is its crate root.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use super::files::within;

pub(super) struct Project {
    /// The folder with `Cargo.toml`, canonical for a project that exists.
    pub folder: PathBuf,
    /// The crate root that holds the modules: `src/main.rs` or `src/lib.rs`.
    pub root: &'static str,
}

impl Project {
    /// The project in the current folder.
    pub fn open() -> Result<Self, String> {
        let folder = env::current_dir()
            .and_then(|folder| folder.canonicalize())
            .map_err(|error| format!("cannot find the current folder: {error}"))?;
        let missing = || {
            format!(
                "{folder:?} is not a project: run this where Cargo.toml and src/main.rs or \
                 src/lib.rs are"
            )
        };
        if !folder.join("Cargo.toml").is_file() {
            return Err(missing());
        }
        let mut project = Self {
            folder: folder.clone(),
            root: "",
        };
        let mut roots = Vec::new();
        for root in ["src/lib.rs", "src/main.rs"] {
            let path = project.path(root)?;
            if path.is_file() {
                roots.push((root, parse(&path, &read(&path)?)?));
            }
        }
        // The one that already declares the features, or else the library.
        let chosen = roots.iter().find(|(_, file)| {
            file.items
                .iter()
                .any(|item| matches!(item, syn::Item::Mod(module) if module.ident == "features"))
        });
        project.root = chosen.or(roots.first()).ok_or_else(missing)?.0;
        Ok(project)
    }

    /// A project that is still to be written into `folder`, with a `src/main.rs`.
    pub fn planned(folder: &Path) -> Self {
        Self {
            folder: folder.to_owned(),
            root: "src/main.rs",
        }
    }

    /// Where a file of the project really is, `file` being relative to its folder, with `/`.
    /// A link that leads out of the folder, or out of `src` from inside it, is refused.
    pub fn path(&self, file: &str) -> Result<PathBuf, String> {
        let mut root = self.folder.clone();
        let mut at = self.folder.clone();
        for (number, part) in file.split('/').enumerate() {
            at = within(&root, &at, part)?;
            if number == 0 && part == "src" {
                root = at.clone();
            }
        }
        Ok(at)
    }
}

pub(super) fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| format!("cannot read {path:?}: {error}"))
}

pub(super) fn parse(path: &Path, text: &str) -> Result<syn::File, String> {
    syn::parse_file(text)
        .map_err(|error| format!("cannot parse {path:?}: {error}: fix it and run this again"))
}
