//! What a command is going to write. Nothing reaches the disk before `write`, which writes all of
//! it or none, and every read sees what is planned.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use super::files::{Change, write_all};
use super::project::{self, Project};

struct Planned {
    name: String,
    before: Option<String>,
    content: String,
}

pub(super) struct Changes {
    pub project: Project,
    files: Vec<Planned>,
    notes: Vec<String>,
    // Set for a new project, which reads nothing from the disk.
    fresh: bool,
}

impl Changes {
    /// For the project in the current folder.
    pub fn open() -> Result<Self, String> {
        Ok(Self::of(Project::open()?))
    }

    /// For a project that does not exist yet: its files all come through `create`.
    pub fn start(folder: &Path) -> Self {
        Self::of(Project::planned(folder))
    }

    /// The same, taking no notice of what is in the folder. See `leave_out`.
    pub fn fresh(folder: &Path) -> Self {
        Self {
            fresh: true,
            ..Self::start(folder)
        }
    }

    /// Drops `file` from what will be written when it is planned to hold `content`, and says
    /// whether it did.
    pub fn leave_out(&mut self, file: &str, content: &str) -> bool {
        let count = self.files.len();
        self.files
            .retain(|planned| planned.name != file || planned.content != content);
        self.files.len() < count
    }

    fn of(project: Project) -> Self {
        Self {
            project,
            files: Vec::new(),
            notes: Vec::new(),
            fresh: false,
        }
    }

    fn planned(&self, file: &str) -> Option<usize> {
        self.files.iter().position(|planned| planned.name == file)
    }

    /// Whether something is at `file`, a path from the project folder such as `src/main.rs`.
    pub fn exists(&self, file: &str) -> Result<bool, String> {
        let path = self.project.path(file)?;
        Ok(self.planned(file).is_some() || !self.fresh && path.symlink_metadata().is_ok())
    }

    /// What `file` will hold, or `None` when it will not exist.
    pub fn read(&self, file: &str) -> Result<Option<String>, String> {
        if let Some(at) = self.planned(file) {
            return Ok(Some(self.files[at].content.clone()));
        }
        if !self.exists(file)? {
            return Ok(None);
        }
        project::read(&self.project.path(file)?).map(Some)
    }

    /// A Rust file that exists, and its items.
    pub fn parse(&self, file: &str) -> Result<(String, syn::File), String> {
        let path = self.project.path(file)?;
        let text = self
            .read(file)?
            .ok_or_else(|| format!("{path:?} is missing"))?;
        let parsed = project::parse(&path, &text)?;
        Ok((text, parsed))
    }

    /// The files directly in `folder`, those that exist and those that are planned.
    pub fn files_in(&self, folder: &str) -> Result<Vec<String>, String> {
        let prefix = format!("{folder}/");
        let mut found: Vec<String> = self
            .files
            .iter()
            .map(|planned| planned.name.clone())
            .filter(|name| {
                name.strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.contains('/'))
            })
            .collect();
        let path = self.project.path(folder)?;
        if path.is_dir() {
            let failed = |error| format!("cannot list {path:?}: {error}");
            for entry in fs::read_dir(&path).map_err(failed)? {
                let entry = entry.map_err(failed)?;
                let kind = entry.file_type().map_err(failed)?;
                if let Some(name) = entry.file_name().to_str()
                    && kind.is_file()
                {
                    found.push(format!("{prefix}{name}"));
                }
            }
        }
        found.sort();
        found.dedup();
        Ok(found)
    }

    /// A new file, laid out by rustfmt when it is Rust. A file that holds just that already, as
    /// a killed run can leave it, is kept; anything else in its place is an error.
    pub fn create(&mut self, file: &str, content: impl Into<String>) -> Result<(), String> {
        let content = content.into();
        if self.exists(file)? {
            if self.holds(file, &content)? {
                return Ok(());
            }
            let path = self.project.path(file)?;
            return Err(format!("{path:?} exists: nothing is overwritten"));
        }
        self.files.push(Planned {
            name: file.to_owned(),
            before: None,
            content: self.laid_out(file, content),
        });
        Ok(())
    }

    /// Whether `file` is on the disk and holds what `create` would write there.
    pub fn holds(&self, file: &str, content: &str) -> Result<bool, String> {
        if self.planned(file).is_some() || !self.exists(file)? {
            return Ok(false);
        }
        let path = self.project.path(file)?;
        let content = self.laid_out(file, content.to_owned());
        Ok(path.is_file() && project::read(&path)? == content)
    }

    fn laid_out(&self, file: &str, content: String) -> String {
        match content {
            code if file.ends_with(".rs") => self.formatted(&code).unwrap_or(code),
            other => other,
        }
    }

    /// New content for a file that exists. It may only add lines to what is there.
    pub fn edit(&mut self, file: &str, content: String) -> Result<(), String> {
        let path = self.project.path(file)?;
        let now = self
            .read(file)?
            .ok_or_else(|| format!("{path:?} is missing"))?;
        let at = self.planned(file);
        if at.is_none_or(|at| self.files[at].before.is_some()) && !only_adds_lines(&now, &content) {
            return Err(format!("{path:?} can only be given new lines"));
        }
        self.replace(file, now, content);
        Ok(())
    }

    /// New content for a file that exists, which may also lay out its code anew: nothing but
    /// white space of what is there may go.
    pub fn reshape(&mut self, file: &str, content: String) -> Result<(), String> {
        let path = self.project.path(file)?;
        let now = self
            .read(file)?
            .ok_or_else(|| format!("{path:?} is missing"))?;
        if !only_adds_code(&now, &content) {
            return Err(format!("{path:?} can only be given new code"));
        }
        self.replace(file, now, content);
        Ok(())
    }

    /// `code` as `cargo fmt` would leave it in the project, or `None` without a rustfmt that
    /// takes it.
    pub fn formatted(&self, code: &str) -> Option<String> {
        // Generated lines are as long as the names in them, so their layout is left to rustfmt,
        // which reads the code from its input. It makes a line out of nothing.
        if code.is_empty() {
            return Some(String::new());
        }
        let rustfmt = std::env::var_os("RUSTFMT").unwrap_or_else(|| "rustfmt".into());
        let mut command = Command::new(rustfmt);
        command
            .args(["--edition", "2024", "--emit", "stdout", "--quiet"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // The project's own rustfmt.toml is found from there.
        if self.project.folder.is_dir() {
            command.current_dir(&self.project.folder);
        }
        let mut child = command.spawn().ok()?;
        child.stdin.take()?.write_all(code.as_bytes()).ok()?;
        let output = child.wait_with_output().ok()?;
        let text = String::from_utf8(output.stdout).ok()?;
        (output.status.success() && !text.is_empty()).then_some(text)
    }

    fn replace(&mut self, file: &str, now: String, content: String) {
        match self.planned(file) {
            Some(at) => self.files[at].content = content,
            None => self.files.push(Planned {
                name: file.to_owned(),
                before: Some(now),
                content,
            }),
        }
    }

    /// A line to print after the files.
    pub fn note(&mut self, line: impl Into<String>) {
        self.notes.push(line.into());
    }

    /// The lines `finish` prints after the files.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// The same, unless the line is there.
    pub fn note_once(&mut self, line: &str) {
        if !self.notes.iter().any(|note| note == line) {
            self.note(line);
        }
    }

    /// Something the developer still has to do.
    pub fn next_step(&mut self, step: impl AsRef<str>) {
        self.note(format!("next: {}", step.as_ref()));
    }

    // New files first, a `mod.rs` after the other ones and the deepest first, then the edits,
    // the crate root last: a run that is killed leaves files nothing declares rather than a
    // `mod` line without its file.
    fn in_writing_order(&self) -> Vec<&Planned> {
        let mut order: Vec<&Planned> = self.files.iter().collect();
        order.sort_by_key(|planned| {
            let depth = planned.name.matches('/').count();
            (
                planned.before.is_some(),
                planned.name == self.project.root,
                planned.name.ends_with("/mod.rs"),
                usize::MAX - depth,
            )
        });
        order
    }

    /// Whether there is nothing to write.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn write(&self) -> Result<(), String> {
        let changes = self
            .in_writing_order()
            .into_iter()
            .map(|planned| {
                Ok(Change {
                    path: self.project.path(&planned.name)?,
                    content: planned.content.clone(),
                    before: planned.before.clone(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        write_all(&changes)
    }

    // The disk as a run killed after `count` files leaves it, the next one half written.
    #[cfg(test)]
    fn killed_after(&self, count: usize) {
        let order = self.in_writing_order();
        for planned in &order[..count] {
            let path = self.project.path(&planned.name).unwrap();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, &planned.content).unwrap();
        }
        if let Some(planned) = order.get(count) {
            let path = self.project.path(&planned.name).unwrap();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut name = path.file_name().unwrap().to_owned();
            name.push(".hworks-new");
            let half = &planned.content.as_bytes()[..planned.content.len() / 2];
            fs::write(path.with_file_name(name), half).unwrap();
        }
    }

    /// Writes, unless it is a dry run, and says what was done or would be.
    pub fn finish(self, dry_run: bool) -> Result<(), String> {
        if !dry_run {
            self.write()?;
        }
        let mut files: Vec<&Planned> = self.files.iter().collect();
        files.sort_by_key(|planned| (planned.before.is_some(), &planned.name));
        for planned in files {
            let verb = match (dry_run, planned.before.is_some()) {
                (false, false) => "created",
                (false, true) => "changed",
                (true, false) => "would create",
                (true, true) => "would change",
            };
            println!("{verb} {}", planned.name);
        }
        for note in &self.notes {
            println!("{note}");
        }
        Ok(())
    }
}

fn only_adds_code(old: &str, new: &str) -> bool {
    let code = |text: &str| -> Vec<char> { text.chars().filter(|c| !c.is_whitespace()).collect() };
    let mut new = code(new).into_iter();
    code(old).into_iter().all(|c| new.any(|added| added == c))
}

fn only_adds_lines(old: &str, new: &str) -> bool {
    let mut new = new.lines();
    old.lines().all(|line| new.any(|added| added == line))
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use clap::Parser;

    use super::*;
    use crate::scaffold::{auth, resource};

    pub(in crate::scaffold) fn scratch(name: &str) -> PathBuf {
        static MADE: AtomicUsize = AtomicUsize::new(0);
        let number = MADE.fetch_add(1, Ordering::Relaxed);
        let process = std::process::id();
        let folder = std::env::temp_dir().join(format!("hworks-unit-{name}-{process}-{number}"));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        folder.canonicalize().unwrap()
    }

    #[test]
    fn reads_see_the_plan_and_nothing_is_written_before_write() {
        let folder = scratch("plan");
        fs::create_dir(folder.join("src")).unwrap();
        fs::write(folder.join("src/main.rs"), "fn main() {}\n").unwrap();
        let mut changes = Changes::start(&folder);

        changes.create("src/a/b.rs", "b").unwrap();
        changes
            .edit("src/main.rs", "mod a;\nfn main() {}\n".to_owned())
            .unwrap();

        assert_eq!(changes.read("src/a/b.rs").unwrap().as_deref(), Some("b"));
        assert_eq!(changes.read("src/a/c.rs").unwrap(), None);
        assert!(changes.create("src/a/b.rs", "again").is_err());
        assert!(changes.create("src/main.rs", "again").is_err());
        assert!(!folder.join("src/a").exists());
        changes.write().unwrap();
        assert_eq!(fs::read_to_string(folder.join("src/a/b.rs")).unwrap(), "b");
        assert_eq!(
            fs::read_to_string(folder.join("src/main.rs")).unwrap(),
            "mod a;\nfn main() {}\n"
        );
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn files_are_written_before_what_declares_them() {
        let folder = scratch("order");
        fs::create_dir_all(folder.join("src/b")).unwrap();
        fs::write(folder.join("src/main.rs"), "").unwrap();
        fs::write(folder.join("src/b/mod.rs"), "").unwrap();
        let mut changes = Changes::start(&folder);
        changes.edit("src/main.rs", "mod a;\n".to_owned()).unwrap();
        for file in [
            "src/a/mod.rs",
            "src/a.txt",
            "src/a/c/mod.rs",
            "src/a/c/d.txt",
        ] {
            changes.create(file, "").unwrap();
        }
        changes.edit("src/b/mod.rs", "mod e;\n".to_owned()).unwrap();

        let order: Vec<&str> = changes
            .in_writing_order()
            .iter()
            .map(|planned| planned.name.as_str())
            .collect();

        assert_eq!(
            order,
            [
                "src/a/c/d.txt",
                "src/a.txt",
                "src/a/c/mod.rs",
                "src/a/mod.rs",
                "src/b/mod.rs",
                "src/main.rs",
            ]
        );
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn what_a_killed_run_left_is_not_in_the_way() {
        let folder = scratch("left");
        fs::write(folder.join("same"), "a\n").unwrap();
        fs::write(folder.join("other"), "b\n").unwrap();
        fs::write(folder.join("Cargo.toml"), "x\n").unwrap();
        // A second file that was not yet put in the place of the first.
        fs::write(folder.join("Cargo.toml.hworks-new"), "x\ny").unwrap();
        let mut changes = Changes::start(&folder);

        changes.create("same", "a\n").unwrap();
        assert!(changes.create("other", "a\n").is_err());
        changes.edit("Cargo.toml", "x\ny\n".to_owned()).unwrap();
        changes.write().unwrap();

        assert_eq!(
            fs::read_to_string(folder.join("Cargo.toml")).unwrap(),
            "x\ny\n"
        );
        assert!(!folder.join("Cargo.toml.hworks-new").exists());
        assert_eq!(fs::read_to_string(folder.join("other")).unwrap(), "b\n");
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn code_that_is_laid_out_anew_keeps_all_of_itself() {
        assert!(only_adds_code("a(b) // c\n", "a(b)\n    .d() // c\n"));
        assert!(!only_adds_code("a(b) // c\n", "a(b)\n    .d()\n"));
        assert!(!only_adds_code("a(bc)", "a(cb)"));
    }

    #[test]
    fn a_file_that_exists_only_gets_new_lines() {
        let folder = scratch("lines");
        fs::write(folder.join("Cargo.toml"), "a\nb\n").unwrap();
        let mut changes = Changes::start(&folder);

        for content in ["a\n", "b\na\n", "a\nc\n", "ax\nb\n"] {
            assert!(
                changes.edit("Cargo.toml", content.to_owned()).is_err(),
                "{content:?}"
            );
        }
        changes.edit("Cargo.toml", "a\nc\nb\n".to_owned()).unwrap();
        assert!(changes.edit("Cargo.toml", "a\nb\n".to_owned()).is_err());
        fs::remove_dir_all(folder).unwrap();
    }

    // A project with a database and migrations, as `new` and `make migration` leave it.
    fn project() -> PathBuf {
        let folder = scratch("killed");
        for (file, content) in [
            (
                "Cargo.toml",
                "[package]\nname = \"p\"\n\n[dependencies]\nhworks = { version = \"0.1\", \
                 features = [\"sqlite\"] }\n",
            ),
            (
                "src/main.rs",
                "mod entities;\nmod features;\nmod migrations;\n\npub fn app() -> App {\n    \
                 App::new()\n        .database(Env(\"DATABASE_URL\"))\n        \
                 .migrations::<migrations::Migrator>()\n}\n\nfn main() {}\n",
            ),
            ("src/entities/mod.rs", ""),
            ("src/features/mod.rs", ""),
            (
                "src/migrations/mod.rs",
                "pub struct Migrator;\n\nimpl MigratorTrait for Migrator {\n    \
                 fn migrations() -> Vec<Box<dyn MigrationTrait>> {\n        vec![\n        \
                 ]\n    }\n}\n",
            ),
        ] {
            let path = folder.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        folder
    }

    // Every file below `folder`, the second of a migration's name apart.
    fn tree(folder: &Path) -> BTreeMap<String, String> {
        let mut found = BTreeMap::new();
        let mut pending = vec![folder.to_owned()];
        while let Some(next) = pending.pop() {
            for entry in fs::read_dir(next).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                    continue;
                }
                let name = path.strip_prefix(folder).unwrap().display().to_string();
                // A half written migration keeps its name of that second.
                if name.ends_with(".hworks-new") {
                    continue;
                }
                found.insert(
                    unstamped(&name),
                    unstamped(&fs::read_to_string(path).unwrap()),
                );
            }
        }
        found
    }

    fn unstamped(text: &str) -> String {
        let mut text = text.to_owned();
        while let Some(at) = text.match_indices("m2").map(|(at, _)| at).find(|&at| {
            text.get(at + 1..at + 9)
                .is_some_and(|day| day.bytes().all(|b| b.is_ascii_digit()))
        }) {
            text.replace_range(at..at + 16, "migration");
        }
        text
    }

    #[test]
    fn the_same_command_completes_what_a_killed_run_left() {
        #[derive(clap::Parser)]
        struct Line {
            #[command(flatten)]
            resource: resource::NewResource,
        }
        let post = Line::parse_from(["make", "Post", "title:string", "body:text?"]).resource;
        let auth: &dyn Fn(&mut Changes) -> Result<(), String> = &auth::plan;
        let resource: &dyn Fn(&mut Changes) -> Result<(), String> =
            &|changes| resource::plan(&post, changes);
        for plan in [auth, resource] {
            let whole = project();
            let mut changes = Changes::start(&whole);
            plan(&mut changes).unwrap();
            let count = changes.files.len();
            changes.write().unwrap();
            let expected = tree(&whole);
            for killed in [1, count / 2, count - 1] {
                let folder = project();
                let mut changes = Changes::start(&folder);
                plan(&mut changes).unwrap();
                changes.killed_after(killed);

                let mut again = Changes::start(&folder);
                plan(&mut again)
                    .unwrap_or_else(|why| panic!("killed after {killed} of {count}: {why}"));
                again.write().unwrap();

                assert_eq!(tree(&folder), expected, "killed after {killed} of {count}");
                fs::remove_dir_all(folder).unwrap();
            }
            fs::remove_dir_all(whole).unwrap();
        }
    }
}
