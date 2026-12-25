#![forbid(unsafe_code)]
#![cfg(unix)]

// A stream handler that ignores a failed send, in a real process: each test runs this program
// again as a server and watches it from outside.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hworks::prelude::*;

#[command(stream = u32)]
pub struct Spin;

#[command_handler]
pub struct SpinHandler;

impl StreamHandler for SpinHandler {
    type Command = Spin;

    async fn handle(&self, _: Spin, out: Sender<u32>) -> Result<()> {
        loop {
            let _ = out.send(1).await;
        }
    }
}

#[endpoint]
pub struct ReadOne {
    bus: Bus,
}

impl Endpoint for ReadOne {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/one").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        let mut items = self.bus.stream(Spin).await?;
        items.next().await;
        Ok(NoContent)
    }
}

// The variable that tells `server_process` to serve.
const SERVER: &str = "HWORKS_BUS_SERVER";

#[test]
#[ignore = "the server process of the tests in this file"]
fn server_process() {
    if std::env::var_os(SERVER).is_none() {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let app = App::new()
        .without_discovery()
        .endpoint::<ReadOne>()
        .command_handler::<SpinHandler>()
        .shutdown_grace(Duration::from_secs(2));
    runtime.block_on(app.serve("127.0.0.1:0")).unwrap();
}

struct Server(Child, SocketAddr);

impl Server {
    fn start() -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "server_process", "--ignored", "--nocapture"])
            .env(SERVER, "1")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(child.stderr.take().unwrap()).lines();
        let address = log
            .by_ref()
            .map(|line| line.unwrap())
            .find_map(|line| {
                line.strip_prefix("HWorks: listening on ")
                    .map(|address| address.parse().unwrap())
            })
            .expect("the server did not start");
        std::thread::spawn(move || log.for_each(drop));
        Self(child, address)
    }

    fn read_one(&self) -> String {
        let mut stream = TcpStream::connect(self.1).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .write_all(
                b"POST /one HTTP/1.1\r\nhost: x\r\nconnection: close\r\ncontent-length: 0\r\n\r\n",
            )
            .unwrap();
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        response
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn abandoned_streams_do_not_freeze_a_server() {
    let server = Server::start();
    // As many as there are worker threads, and then more.
    for request in 1..=6 {
        let response = server.read_one();
        assert!(
            response.starts_with("HTTP/1.1 204"),
            "request {request}: {response:?}"
        );
    }
}

#[test]
fn an_abandoned_stream_does_not_keep_the_process_alive() {
    let mut server = Server::start();
    assert!(server.read_one().starts_with("HTTP/1.1 204"));
    let kill = Command::new("kill")
        .args(["-TERM", &server.0.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let asked = Instant::now();
    while server.0.try_wait().unwrap().is_none() {
        assert!(
            asked.elapsed() < Duration::from_secs(10),
            "the process is still running after it was asked to stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(server.0.wait().unwrap().success());
}
