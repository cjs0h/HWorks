#![forbid(unsafe_code)]
// The address `serve` is given.

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};

use hworks::prelude::*;
use hworks::{Phase, Setting, StartupError};
use tokio::net::TcpListener;

const UNSET: &str = "HWORKS_LISTEN_TEST_UNSET";
const SET: &str = "HWORKS_LISTEN_TEST_ADDRESS";

fn bare() -> App {
    App::new().without_discovery()
}

// Serves until it listens.
async fn listen(address: impl Into<Setting>) -> Result<(), StartupError> {
    bare().serve_with_shutdown(address, async {}).await
}

async fn problem(address: impl Into<Setting>) -> String {
    let error = listen(address).await.unwrap_err();
    assert_eq!(error.problems().len(), 1, "{error}");
    error.problems()[0].clone()
}

#[tokio::test]
async fn a_missing_variable_is_a_problem_like_any_other() {
    let app = bare()
        .jwt(Jwt::hs256(Env("HWORKS_LISTEN_TEST_SECRET")))
        .on_start(Phase::BeforeServices, |_| async {
            Err("a start step ran".into())
        });
    let error = app.serve(Env(UNSET)).await.unwrap_err();
    let [jwt, serve] = error.problems() else {
        panic!("{error}");
    };
    assert!(jwt.starts_with("App::jwt: "), "{jwt}");
    assert_eq!(
        serve,
        "App::serve: the environment variable `HWORKS_LISTEN_TEST_UNSET` is not set: set it, \
         or give a fallback with Env(\"HWORKS_LISTEN_TEST_UNSET\").or(\"..\")"
    );
}

#[tokio::test]
async fn what_is_not_an_address_is_said_where_it_came_from() {
    // A variable that every test has, and that holds no address.
    let version = problem(Env("CARGO_PKG_VERSION")).await;
    let expected = "App::serve: the environment variable `CARGO_PKG_VERSION` is not an address \
                    to listen on, such as 127.0.0.1:3000: ";
    assert!(version.starts_with(expected), "{version}");
    assert!(!version.contains(env!("CARGO_PKG_VERSION")), "{version}");

    let fallback = problem(Env(UNSET).or("127.0.0.1")).await;
    let expected = "App::serve: the fallback of Env(\"HWORKS_LISTEN_TEST_UNSET\") is not";
    assert!(fallback.starts_with(expected), "{fallback}");

    let given = problem("127.0.0.1:99999").await;
    assert!(
        given.starts_with("App::serve: the value given is not"),
        "{given}"
    );
}

#[tokio::test]
async fn names_socket_addresses_and_fallbacks_are_listened_on() {
    listen("localhost:0").await.unwrap();
    listen(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    listen(Env(UNSET).or("127.0.0.1:0")).await.unwrap();

    // The fallback is what is used: that port is taken.
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = taken.local_addr().unwrap().to_string();
    let refused = problem(Env(UNSET).or(address)).await;
    assert!(refused.starts_with("cannot listen: "), "{refused}");
}

#[tokio::test]
#[ignore = "the server process of the test in this file"]
async fn server_process() {
    if std::env::var_os(SET).is_some() {
        bare().serve(Env(SET)).await.unwrap();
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
fn the_address_is_read_from_the_environment() {
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "server_process", "--ignored", "--nocapture"])
        .env(SET, "127.0.0.1:0")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut server = Server(child);
    let log = BufReader::new(server.0.stderr.take().unwrap());
    // Ends without the line if the server does not start.
    let mut lines = log.lines().map_while(Result::ok);
    assert!(lines.any(|line| line.contains("listening on 127.0.0.1:")));
}
