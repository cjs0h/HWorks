//! Starts the application, generates the TypeScript client from the document it serves, and
//! uses the client against it.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

const PASSWORD: &str = "a password for this test only";

struct Server {
    process: Child,
    folder: PathBuf,
    address: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn serve(folder: PathBuf) -> Server {
    let database = format!("sqlite:{}?mode=rwc", folder.join("users.db").display());
    let mut process = Command::new(env!("CARGO_BIN_EXE_example-users-api"))
        .env("ADDRESS", "127.0.0.1:0")
        // The address is read from the log.
        .env_remove("RUST_LOG")
        .env("DATABASE_URL", database)
        .env("DATA_DIR", folder.join("data"))
        .env("JWT_SECRET", "a-test-secret-that-is-long-enough-for-hs256")
        .env("COOKIE_KEY", "a-test-cookie-key-that-is-long-enough-too")
        .env("ADMIN_EMAIL", "root@example.com")
        .env("ADMIN_PASSWORD", PASSWORD)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut log = BufReader::new(process.stderr.take().unwrap());
    let mut seen = String::new();
    let address = loop {
        let mut line = String::new();
        assert_ne!(log.read_line(&mut line).unwrap(), 0, "not started: {seen}");
        if let Some(address) = line.trim().strip_prefix("HWorks: listening on ") {
            break address.to_owned();
        }
        seen.push_str(&line);
    };
    // Read to the end, so that a full pipe never holds the server up.
    thread::spawn(move || std::io::copy(&mut log, &mut std::io::sink()));
    Server {
        process,
        folder,
        address,
    }
}

fn get(server: &Server, path: &str) -> String {
    let mut stream = TcpStream::connect(&server.address).unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    body.to_owned()
}

#[track_caller]
fn run(command: &mut Command, folder: &Path) -> String {
    let output = command.current_dir(folder).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{command:?} failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

#[test]
#[ignore = "needs Node and fetches TypeScript"]
fn the_generated_client_works_against_the_application() {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("typescript-client");
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let server = serve(folder);
    let folder = &server.folder;

    fs::write(folder.join("openapi.json"), get(&server, "/openapi.json")).unwrap();
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut generate = Command::new(env!("CARGO"));
    generate
        .args(["run", "--quiet", "-p", "cargo-hworks", "--", "hworks"])
        .args(["client", "typescript", "--from"])
        .arg(folder.join("openapi.json"))
        .arg("--out")
        .arg(folder.join("api.ts"));
    run(&mut generate, &workspace);

    fs::write(folder.join("package.json"), r#"{ "type": "module" }"#).unwrap();
    fs::write(folder.join("client.ts"), include_str!("client.ts")).unwrap();
    let mut compile = Command::new("npx");
    compile
        .args(["--yes", "-p", "typescript@5", "tsc", "--strict"])
        .args(["--target", "es2022", "--lib", "es2022,dom"])
        .args(["--module", "nodenext", "--outDir", "out", "--rootDir", "."])
        .args(["client.ts", "api.ts"]);
    run(&mut compile, folder);

    let mut script = Command::new("node");
    script
        .arg("out/client.js")
        .env("BASE_URL", format!("http://{}", server.address))
        .env("ADMIN_EMAIL", "root@example.com")
        .env("ADMIN_PASSWORD", PASSWORD);
    assert_eq!(run(&mut script, folder), "ok\n");
    // The workers of the served application ran the welcome-mail job.
    let outbox = folder.join("data/outbox");
    for _ in 0..50 {
        if fs::read_dir(&outbox).is_ok_and(|mut mails| mails.next().is_some()) {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("no welcome mail in {}", outbox.display());
}
