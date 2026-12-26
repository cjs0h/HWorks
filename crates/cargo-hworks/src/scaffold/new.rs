use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use clap::{Args, ValueEnum};

use super::chain;
use super::changes::Changes;
use super::manifest::toml_string;
use super::names::is_identifier;
use super::render;

#[derive(Args)]
pub struct New {
    #[arg(help = "Folder and package name of the project")]
    name: String,
    #[arg(long, value_enum, default_value_t = Database::Sqlite)]
    db: Database,
    #[arg(
        long,
        value_enum,
        value_name = "DB",
        help = "What the tests run on: the database of --db unless set, or sqlite"
    )]
    test_db: Option<Database>,
    #[arg(
        long,
        value_name = "dir",
        help = "Depend on the hworks crate in this folder"
    )]
    hworks_path: Option<PathBuf>,
    #[arg(long, help = "Add accounts with sign-in, as `make auth` does")]
    auth: bool,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Database {
    Sqlite,
    Postgres,
    Mysql,
}

impl Database {
    fn feature(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
        }
    }
}

const MANIFEST: &str = include_str!("templates/manifest.tmpl");
const MAIN: &str = include_str!("templates/main.tmpl");
const ENTITY: &str = include_str!("templates/note.tmpl");
const EXAMPLE: &str = include_str!("templates/list.tmpl");

// Names cargo refuses, and those of the two crates the project depends on.
const TAKEN: &[&str] = &[
    "alloc",
    "argon2", // what `hworks` hashes passwords with
    "build",
    "core",
    "deps",
    "examples",
    "hworks",
    "incremental",
    "proc-macro",
    "proc_macro",
    "std",
    "test",
    "tokio",
];

fn check_name(name: &str) -> Result<(), String> {
    let allowed = name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !allowed {
        return Err(format!(
            "{name:?} is not a project name: start with a letter and use ASCII letters, digits, \
             `-` and `_`, at most 64 characters"
        ));
    }
    if TAKEN.contains(&name) || !is_identifier(&name.replace('-', "_")) {
        return Err(format!("`{name}` is a reserved name: choose another"));
    }
    Ok(())
}

pub fn new_project(args: &New) -> Result<(), String> {
    let (changes, used) = plan(args)?;
    let name = args.name.as_str();
    let folder = changes.project.folder.clone();
    let verb = if changes.is_empty() {
        // Everything is there as it would be written.
        "nothing to write for"
    } else {
        "created"
    };
    changes.write()?;
    println!("{verb} {name}");
    println!("{used}");
    for note in changes.notes() {
        println!("{note}");
    }
    warn_of_a_workspace(&folder);
    Ok(())
}

// The new project's files, and the line that says which hworks they depend on.
fn plan(args: &New) -> Result<(Changes, String), String> {
    let name = args.name.as_str();
    check_name(name)?;
    // A checkout has the crate beside this one; an installed tool does not.
    let beside = Path::new(env!("CARGO_MANIFEST_DIR")).join("../hworks");
    let (source, used) = hworks_source(args.hworks_path.as_deref(), &beside)?;
    let folder = env::current_dir()
        .map_err(|error| format!("cannot find the current folder: {error}"))?
        .join(name);

    // Before the plan, which looks below the folder.
    if folder.symlink_metadata().is_ok_and(|found| !found.is_dir()) {
        return Err(taken(&folder));
    }

    let crate_name = name.replace('-', "_");
    let feature = args.db.feature();
    let test_db = args.test_db.unwrap_or(args.db);
    if test_db != args.db && test_db != Database::Sqlite {
        return Err(format!(
            "the tests of a project on {feature} cannot run on {}: --test-db takes {feature}{}",
            test_db.feature(),
            if args.db == Database::Sqlite {
                ""
            } else {
                " or sqlite"
            }
        ));
    }
    let in_memory = r#".or("sqlite::memory:")"#;
    let (tests, url, test_database) = match args.db {
        Database::Sqlite => (
            String::new(),
            r#".or("sqlite:app.db?mode=rwc")"#,
            r#".database("sqlite::memory:")"#.to_owned(),
        ),
        // SQLite is there in any case, for a run without a server.
        Database::Postgres | Database::Mysql => (
            format!("\n[dev-dependencies]\nhworks = {{ {source}, features = [\"sqlite\"] }}\n"),
            "",
            format!(
                r#".test_database(Env("TEST_DATABASE_URL"){})"#,
                if test_db == Database::Sqlite {
                    in_memory
                } else {
                    ""
                }
            ),
        ),
    };
    let manifest = render(
        MANIFEST,
        &[
            ("name", name),
            ("hworks", &source),
            ("db", feature),
            ("tests", &tests),
        ],
    );
    let main = render(
        MAIN,
        &[
            ("url", url),
            ("crate", &crate_name),
            ("name", name),
            ("tests", &test_database),
        ],
    );

    let files: [(&str, &str); 8] = [
        ("Cargo.toml", &manifest),
        (".gitignore", "/target\n*.db\n*.db-*\n*.hworks-lock\n.env\n"),
        ("src/main.rs", &main),
        ("src/entities/mod.rs", "pub mod note;\n"),
        ("src/entities/note.rs", ENTITY),
        ("src/features/mod.rs", "pub mod notes;\n"),
        ("src/features/notes/mod.rs", "pub mod list;\n"),
        ("src/features/notes/list.rs", EXAMPLE),
    ];
    let mut changes = Changes::fresh(&folder);
    for (file, content) in files {
        changes.create(file, content)?;
    }
    if args.auth {
        super::auth::plan(&mut changes)?;
    }
    if test_db != Database::Sqlite {
        changes.next_step(chain::server_for_tests(test_db == Database::Mysql));
    }
    check_target(&folder, &mut changes)?;
    Ok((changes, used))
}

// cargo refuses to build a project inside a workspace that does not list it.
fn warn_of_a_workspace(folder: &Path) {
    let around = folder
        .ancestors()
        .skip(1)
        .map(|above| (above, above.join("Cargo.toml")));
    if let Some((above, manifest)) = around
        .into_iter()
        .find(|(_, manifest)| is_workspace(manifest))
    {
        let member = folder.strip_prefix(above).unwrap_or(folder);
        println!("{manifest:?} is a workspace: add {member:?} to its `members`");
    }
}

// Whether the manifest has a `[workspace]` table, or one of its sub-tables.
fn is_workspace(manifest: &Path) -> bool {
    fs::read_to_string(manifest).is_ok_and(|text| {
        text.lines().any(|line| {
            line.trim_start()
                .strip_prefix('[')
                .and_then(|header| header.split_once(']'))
                .is_some_and(|(table, _)| {
                    table.split('.').next().map(str::trim) == Some("workspace")
                })
        })
    })
}

// Nothing there, or a folder, not a link to one, that holds no more than what a killed run of
// the same command left. That is taken out of the plan.
fn check_target(folder: &Path, changes: &mut Changes) -> Result<(), String> {
    let free = match folder.symlink_metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => true,
        Err(error) => return Err(format!("cannot look at {folder:?}: {error}")),
        Ok(found) => found.is_dir() && left_over(folder, "", changes)?,
    };
    if free { Ok(()) } else { Err(taken(folder)) }
}

fn taken(folder: &Path) -> String {
    format!("{folder:?} exists and is not an empty folder")
}

// Whether each file below `folder`, `prefix` being where that is in the project, is planned as
// it is.
fn left_over(folder: &Path, prefix: &str, changes: &mut Changes) -> Result<bool, String> {
    let failed = |error| format!("cannot read {folder:?}: {error}");
    for entry in fs::read_dir(folder).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let kind = entry.file_type().map_err(failed)?;
        let Ok(name) = entry.file_name().into_string() else {
            return Ok(false);
        };
        let name = format!("{prefix}{name}");
        let planned = if kind.is_dir() {
            left_over(&entry.path(), &format!("{name}/"), changes)?
        } else if kind.is_file() && name.ends_with(".hworks-new") {
            // A file a killed run was writing.
            true
        } else {
            kind.is_file()
                && fs::read_to_string(entry.path())
                    .is_ok_and(|content| changes.leave_out(&name, &content))
        };
        if !planned {
            return Ok(false);
        }
    }
    Ok(true)
}

// The dependency as the manifest writes it, and the line that says which one it is.
// The release of hworks that a new project asks the registry for. This command has a version of its
// own.
const HWORKS_VERSION: &str = "0.2.2";

fn hworks_source(given: Option<&Path>, beside: &Path) -> Result<(String, String), String> {
    let folder = match given {
        Some(folder) => folder,
        None if beside.join("Cargo.toml").is_file() => beside,
        None => {
            let version = HWORKS_VERSION;
            return Ok((
                format!("version = \"{version}\""),
                format!("using hworks {version} from the registry"),
            ));
        }
    };
    let folder = folder
        .canonicalize()
        .ok()
        .filter(|folder| folder.join("Cargo.toml").is_file())
        .ok_or_else(|| format!("{folder:?} is not the folder of a crate"))?;
    let text = folder
        .to_str()
        .ok_or_else(|| format!("{folder:?} is not valid UTF-8, so a manifest cannot name it"))?;
    Ok((
        format!("path = {}", toml_string(text)),
        format!("using hworks from {folder:?}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_the_crate_beside_it_the_released_version_is_used() {
        let nowhere = Path::new(env!("CARGO_MANIFEST_DIR")).join("no-such-crate");
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../hworks/Cargo.toml");
        let manifest: toml::Table = std::fs::read_to_string(manifest).unwrap().parse().unwrap();
        let version = manifest["package"]["version"].as_str().unwrap();

        let (dependency, used) = hworks_source(None, &nowhere).unwrap();

        assert_eq!(dependency, format!("version = \"{version}\""));
        assert_eq!(used, format!("using hworks {version} from the registry"));
    }
}
