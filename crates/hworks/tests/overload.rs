#![forbid(unsafe_code)]
// A server process of its own that is short of file descriptors.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use hworks::prelude::*;

#[endpoint]
pub struct Ping;

impl Endpoint for Ping {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/ping").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok("pong".into())
    }
}

#[endpoint]
pub struct OpenFile;

impl Endpoint for OpenFile {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/file").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        std::fs::File::open("/dev/null")?;
        Ok("opened".into())
    }
}

#[tokio::test]
#[ignore = "the server process of the tests in this file"]
async fn server_process() {
    let Ok(kind) = std::env::var("HWORKS_OVERLOAD_SERVER") else {
        return;
    };
    // Every client here has the one address.
    let mut app = App::new().max_connections_per_address(usize::MAX);
    // Files of the application's own, which leave it 16 descriptors.
    let mut own = Vec::new();
    if kind == "crowded" {
        while let Ok(file) = std::fs::File::open("/dev/null") {
            own.push(file);
        }
        own.truncate(own.len() - 16);
    }
    if kind.starts_with("logged") {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .init();
    }
    if kind == "logged and capped" {
        app = app.max_connections(1000);
    }
    app.serve("127.0.0.1:0").await.unwrap();
    drop(own);
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// The server's log, read aside so that waiting for a line can give up.
fn lines(from: ChildStderr) -> Receiver<String> {
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(from).lines().map_while(Result::ok) {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    receive
}

fn line_with(log: &Receiver<String>, part: &str) -> String {
    loop {
        let line = log.recv_timeout(Duration::from_secs(10)).expect(part);
        if line.contains(part) {
            return line;
        }
    }
}

// A server process started by a shell that sets its limit on open files first.
fn start(limit: &str, kind: &str) -> (Server, Receiver<String>) {
    let child = Command::new("sh")
        .args(["-c", &format!("ulimit {limit}; exec \"$0\" \"$@\"")])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "server_process", "--ignored", "--nocapture"])
        .env("HWORKS_OVERLOAD_SERVER", kind)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut server = Server(child);
    let log = lines(server.0.stderr.take().unwrap());
    (server, log)
}

fn address(log: &Receiver<String>) -> String {
    let line = line_with(log, "listening on ");
    line.split_once("listening on ").unwrap().1.to_owned()
}

// What a request for `path` on a connection of its own is answered.
fn get(address: &str, path: &str) -> String {
    let mut client = TcpStream::connect(address).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nhost: test\r\nconnection: close\r\n\r\n");
    client.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).expect("no answer");
    answer
}

// Connections that say nothing.
fn silent(address: &str, how_many: usize) -> Vec<TcpStream> {
    (0..how_many)
        .map(|_| TcpStream::connect(address).unwrap())
        .collect()
}

// The processor time a process has used, in the hundredths of a second that Linux counts.
#[cfg(target_os = "linux")]
fn ticks(process: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{process}/stat")).unwrap();
    let (_, fields) = stat.rsplit_once(')').unwrap();
    let times = fields.split_whitespace().skip(11).take(2);
    times.map(|time| time.parse::<u64>().unwrap()).sum()
}

#[test]
fn running_out_of_descriptors_neither_ends_nor_spins_the_server() {
    let (mut server, log) = start("-n 64", "crowded");
    let address = address(&log);

    // More than the process may hold open: the rest wait in the system's queue.
    let held = silent(&address, 100);
    line_with(&log, "cannot accept");

    #[cfg(target_os = "linux")]
    let before = ticks(server.0.id());
    thread::sleep(Duration::from_secs(2));
    assert!(server.0.try_wait().unwrap().is_none(), "the server ended");
    // A loop that spins would use about 200 in this time.
    #[cfg(target_os = "linux")]
    {
        let used = ticks(server.0.id()) - before;
        assert!(used < 50, "{used}");
    }
    let again = log
        .try_iter()
        .filter(|l| l.contains("cannot accept"))
        .count();
    assert!(
        (1..=3).contains(&again),
        "logged {again} times in 2 seconds"
    );

    drop(held);
    let answer = get(&address, "/ping");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}

#[test]
fn the_soft_limit_on_open_files_is_raised_to_the_hard_one() {
    let (server, log) = start("-S -n 64", "plain");
    let address = address(&log);

    let _held = silent(&address, 100);
    let answer = get(&address, "/file");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    // Asked of the system: clients see nothing of it, as idle connections make room for them.
    if cfg!(target_os = "linux") {
        let limits = std::fs::read_to_string(format!("/proc/{}/limits", server.0.id())).unwrap();
        let line = limits.lines().find(|l| l.starts_with("Max open files"));
        let mut numbers = line.unwrap().split_whitespace().skip(3);
        let (soft, hard) = (numbers.next(), numbers.next());
        assert_eq!(soft, hard, "{limits}");
    }
}

#[test]
fn no_more_connections_are_taken_than_leave_the_application_its_files() {
    for (kind, level) in [("logged and capped", "WARN"), ("logged", "INFO")] {
        let (_server, log) = start("-n 256", kind);
        let line = line_with(&log, "at most 64 connections");
        assert!(line.contains(level), "{line}");
        let how = "the process may open 256 files, and a connection can need two. Raise the limit";
        assert!(line.contains(how), "{line}");
        let address = address(&log);

        // More than the process may hold open: handlers still have files to open.
        let _held = silent(&address, 300);
        let answer = get(&address, "/file");
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    }
}
