#![forbid(unsafe_code)]
// SIGTERM to a process of its own, while an idempotent request is running.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hworks::prelude::*;

const SERVER: &str = "HWORKS_IDEMPOTENCY_SERVER";

#[endpoint]
pub struct Charge;

impl Endpoint for Charge {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/charge").allow_anonymous().idempotent();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        println!("charging");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let done = std::env::var_os(SERVER).expect("this is the server process");
        std::fs::write(done, "charged").map_err(ApiError::internal)?;
        Ok("charged".into())
    }
}

#[tokio::test]
#[ignore = "the server process of the tests in this file"]
async fn server_process() {
    if std::env::var_os(SERVER).is_some() {
        App::new().serve("127.0.0.1:0").await.unwrap();
    }
}

const HEAD: &str =
    "POST /charge HTTP/1.1\r\nhost: test\r\nidempotency-key: k\r\ncontent-length: 2\r\n";

// A server process and one client of it.
struct Server {
    process: Child,
    log: Box<dyn Iterator<Item = String>>,
    output: Box<dyn Iterator<Item = String>>,
    // What `handle` writes last.
    done: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::fs::remove_file(&self.done);
    }
}

fn lines(stream: impl Read + 'static) -> Box<dyn Iterator<Item = String>> {
    Box::new(BufReader::new(stream).lines().map(Result::unwrap))
}

impl Server {
    fn start(name: &str) -> (Self, TcpStream) {
        let done = std::env::temp_dir().join(format!("hworks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&done);
        let mut process = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "server_process", "--ignored", "--nocapture"])
            .env(SERVER, &done)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut server = Self {
            log: lines(process.stderr.take().unwrap()),
            output: lines(process.stdout.take().unwrap()),
            process,
            done,
        };
        let address = server
            .log
            .find_map(|line| Some(line.split_once("listening on ")?.1.to_owned()))
            .expect("the server did not start");
        let client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        (server, client)
    }

    fn wait_for_handle(&mut self) {
        let started = self.output.any(|line| line.ends_with("charging"));
        assert!(started, "`handle` did not start");
    }

    fn terminate(&mut self) -> Instant {
        let pid = self.process.id().to_string();
        let killed = Command::new("kill").args(["-TERM", &pid]).status();
        assert!(killed.unwrap().success());
        let signalled = Instant::now();
        self.log
            .find(|line| line.contains("shutting down"))
            .expect("the server did not react");
        signalled
    }

    fn exits(&mut self, signalled: Instant) {
        assert!(self.process.wait().unwrap().success());
        assert!(signalled.elapsed() < Duration::from_secs(10));
    }

    fn assert_handle_ended(&self) {
        let done = std::fs::read_to_string(&self.done);
        assert_eq!(done.expect("the process left before `handle`"), "charged");
    }
}

#[test]
fn a_connected_client_gets_its_response_before_the_process_exits() {
    let (mut server, mut client) = Server::start("connected");
    write!(client, "{HEAD}\r\n{{}}").unwrap();
    server.wait_for_handle();
    let signalled = server.terminate();
    assert!(!server.done.exists(), "`handle` had already ended");

    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.contains("200 OK"), "{response}");
    assert!(response.ends_with("\"charged\""), "{response}");
    server.exits(signalled);
}

#[test]
fn the_process_waits_for_handle_when_its_client_has_left() {
    let (mut server, mut client) = Server::start("left");
    write!(client, "{HEAD}\r\n{{}}").unwrap();
    server.wait_for_handle();
    drop(client);
    // Long enough for the server to see that the connection is gone.
    std::thread::sleep(Duration::from_millis(200));
    let signalled = server.terminate();
    assert!(!server.done.exists(), "`handle` had already ended");

    server.exits(signalled);
    server.assert_handle_ended();
}

#[test]
fn a_request_still_arriving_at_the_signal_is_waited_for_too() {
    let (mut server, mut client) = Server::start("arriving");
    write!(client, "{HEAD}expect: 100-continue\r\n\r\n").unwrap();
    // The server asks for the body once it is reading it.
    let mut line = String::new();
    let mut answer = BufReader::new(client.try_clone().unwrap());
    answer.read_line(&mut line).unwrap();
    assert!(line.contains("100 Continue"), "{line}");
    let signalled = server.terminate();
    // Long enough for the wait on tasks to find none.
    std::thread::sleep(Duration::from_millis(300));

    client.write_all(b"{}").unwrap();
    server.wait_for_handle();
    drop((client, answer));
    server.exits(signalled);
    server.assert_handle_ended();
}
