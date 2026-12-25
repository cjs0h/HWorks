//! A C library that a test preloads into a process of its own, as to move that process's clock.
//! It needs `cc`, and Linux.
//!
//! ```ignore
//! #[cfg(target_os = "linux")]
//! mod preload;
//! ```

use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::Command;

pub struct Preload {
    folder: PathBuf,
    library: PathBuf,
}

impl Preload {
    // Builds `source`, with `flags` besides, in a folder that is created new, with a random name
    // and only this user's: what is preloaded from it is run. The folder goes with the value,
    // which must so live for as long as what it is loaded into.
    pub fn build(source: &str, flags: &[&str]) -> Self {
        let mut name = [0; 8];
        getrandom::fill(&mut name).unwrap();
        let folder = format!("hworks-preload-{:016x}", u64::from_le_bytes(name));
        let folder = std::env::temp_dir().join(folder);
        DirBuilder::new().mode(0o700).create(&folder).unwrap();
        let library = folder.join("preload.so");
        let built = Self { folder, library };
        let from = built.file("preload.c");
        std::fs::write(&from, source).unwrap();
        let compiled = Command::new("cc")
            .args(["-shared", "-fPIC"])
            .args(flags)
            .arg("-o")
            .args([&built.library, &from])
            .arg("-ldl")
            .status()
            .expect("a C compiler named `cc`");
        assert!(compiled.success());
        built
    }

    // A file of the folder, as for what the library reads.
    pub fn file(&self, name: &str) -> PathBuf {
        self.folder.join(name)
    }

    // Loads the library into the process that `command` starts.
    pub fn load<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        command.env("LD_PRELOAD", &self.library)
    }
}

impl Drop for Preload {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}
