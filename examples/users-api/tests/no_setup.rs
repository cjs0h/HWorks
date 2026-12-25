//! It runs on SQLite with no setup. Only the two secrets, which have no fallback, are given.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

#[test]
fn starts_on_sqlite_with_only_its_secrets() {
    let folder =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("no-setup-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let mut process = Command::new(env!("CARGO_BIN_EXE_example-users-api"))
        .current_dir(&folder)
        .env_clear()
        // So that no port has to be free.
        .env("ADDRESS", "127.0.0.1:0")
        .env("JWT_SECRET", "a-test-secret-that-is-long-enough-for-hs256")
        .env("COOKIE_KEY", "a-test-cookie-key-that-is-long-enough-too")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Ends at the line, or when the application does.
    let log = BufReader::new(process.stderr.take().unwrap());
    let mut seen = String::new();
    let listening = log.lines().map_while(Result::ok).any(|line| {
        seen.push_str(&line);
        seen.push('\n');
        line.starts_with("HWorks: listening on ")
    });
    let database = folder.join("users.db").is_file();
    let _ = process.kill();
    let _ = process.wait();
    let _ = fs::remove_dir_all(&folder);

    assert!(listening, "not started: {seen}");
    assert!(database, "no users.db");
}
