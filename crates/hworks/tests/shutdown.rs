#![forbid(unsafe_code)]
// A signal to a process of its own.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hworks::Tasks;
use hworks::prelude::*;

#[request]
pub struct Note {
    pub text: String,
}

#[endpoint]
pub struct Save {
    tasks: Tasks,
}

impl Endpoint for Save {
    type Request = Note;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/notes").allow_anonymous();
    }

    async fn handle(&self, req: Note) -> Result<NoContent> {
        self.tasks.spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            println!("saved {}", req.text);
        });
        Ok(NoContent)
    }
}

#[tokio::test]
#[ignore = "the server process of the tests in this file"]
async fn server_process() {
    if std::env::var_os("HWORKS_SHUTDOWN_SERVER").is_some() {
        App::new().serve("127.0.0.1:0").await.unwrap();
    }
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn work_started_by_a_draining_request_is_finished() {
    drains_and_stops("-TERM");
}

#[test]
fn ctrl_c_stops_the_server_as_sigterm_does() {
    drains_and_stops("-INT");
}

// Signals a server that is handling a request: it finishes that and what it started, and ends.
fn drains_and_stops(signal: &str) {
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "server_process", "--ignored", "--nocapture"])
        .env("HWORKS_SHUTDOWN_SERVER", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut server = Server(child);
    let mut log = BufReader::new(server.0.stderr.take().unwrap())
        .lines()
        .map(Result::unwrap);
    let address = log
        .find_map(|line| Some(line.split_once("listening on ")?.1.to_owned()))
        .expect("the server did not start");

    let body = r#"{"text":"the draft"}"#;
    let mut client = TcpStream::connect(address).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        client,
        "POST /notes HTTP/1.1\r\nhost: test\r\ncontent-type: application/json\r\n\
         content-length: {}\r\nexpect: 100-continue\r\n\r\n",
        body.len()
    )
    .unwrap();
    // The server asks for the body once the request is being handled.
    let mut answer = BufReader::new(client.try_clone().unwrap());
    let mut line = String::new();
    answer.read_line(&mut line).unwrap();
    assert!(line.contains("100 Continue"), "{line}");

    let pid = server.0.id().to_string();
    let killed = Command::new("kill").args([signal, &pid]).status();
    assert!(killed.unwrap().success());
    let signalled = Instant::now();
    log.find(|line| line.contains("shutting down"))
        .expect("the server did not react");
    // Long enough for the wait on tasks to find none.
    std::thread::sleep(Duration::from_millis(300));

    client.write_all(body.as_bytes()).unwrap();
    let mut response = String::new();
    answer.read_to_string(&mut response).unwrap();
    assert!(response.contains("204 No Content"), "{response}");
    drop((client, answer));

    let mut output = String::new();
    let mut stdout = server.0.stdout.take().unwrap();
    stdout.read_to_string(&mut output).unwrap();
    assert!(server.0.wait().unwrap().success(), "{output}");
    assert!(output.contains("saved the draft"), "{output}");
    assert!(signalled.elapsed() < Duration::from_secs(20));
}
