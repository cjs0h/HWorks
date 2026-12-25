#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};

use fixture_alpha::{Line, OrderRequest, Size};
use fixture_beta as _;
use hworks::prelude::*;

const BINARY: &str = env!("CARGO_BIN_EXE_fixture-app");

fn app() -> App {
    App::new().jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"))
}

async fn endpoints(app: App) -> Vec<String> {
    let app = TestApp::new(app).await;
    app.model()
        .endpoints()
        .iter()
        .map(|e| format!("{} {} {}", e.path, e.crate_name, e.name))
        .collect()
}

#[tokio::test]
async fn endpoints_of_linked_crates_are_discovered() {
    assert_eq!(
        endpoints(app()).await,
        [
            "/alpha fixture_alpha fixture_alpha::Ping",
            "/alpha/orders/{id} fixture_alpha PlaceOrder",
            "/beta fixture_beta fixture_beta::features::ping::Ping",
            "/beta/me fixture_beta WhoAmI",
        ]
    );
}

#[tokio::test]
async fn discover_in_tells_the_crates_apart() {
    assert_eq!(
        endpoints(app().discover_in(["fixture_alpha"])).await,
        [
            "/alpha fixture_alpha Ping",
            "/alpha/orders/{id} fixture_alpha PlaceOrder",
        ]
    );
    assert_eq!(
        endpoints(app().discover_in(["fixture-beta"])).await,
        ["/beta fixture_beta Ping", "/beta/me fixture_beta WhoAmI",]
    );
    assert!(endpoints(app().discover_in(["elsewhere"])).await.is_empty());
    assert!(endpoints(app().without_discovery()).await.is_empty());
    assert_eq!(
        endpoints(app().without_discovery().endpoint::<fixture_alpha::Ping>()).await,
        ["/alpha fixture_alpha Ping"]
    );
}

#[tokio::test]
async fn discovered_endpoints_work_with_only_hworks_in_their_crates() {
    let app = TestApp::new(app()).await;
    let buyer = app.as_user(Principal::new("ann"));
    let order = |sku: &str| OrderRequest {
        id: 6,
        tenant: Some("t".into()),
        buyer: String::new(),
        lines: vec![Line {
            sku: sku.into(),
            size: Size::Large,
        }],
    };
    let res = buyer
        .call::<fixture_alpha::PlaceOrder>(order("ABC-1"))
        .await;
    assert_eq!(res.status(), 201, "{}", res.text());
    let body = res.body();
    assert_eq!((body.id, body.buyer.as_str(), body.lines), (7, "ann", 1));

    let res = buyer.call::<fixture_alpha::PlaceOrder>(order("x")).await;
    assert_eq!(
        res.problem().errors["lines[0].sku"],
        ["has the wrong format"]
    );
    let res = app.call::<fixture_alpha::PlaceOrder>(order("ABC-1")).await;
    assert_eq!(res.status(), 401);
}

fn listed(arguments: &[&str]) -> Vec<String> {
    let output = Command::new(BINARY).args(arguments).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_binary_finds_the_endpoints_of_the_crates_it_links() {
    assert_eq!(
        listed(&[]),
        [
            "GET /alpha fixture_alpha fixture_alpha::Ping",
            "POST /alpha/orders/{id} fixture_alpha PlaceOrder",
            "GET /beta fixture_beta fixture_beta::features::ping::Ping",
            "GET /beta/me fixture_beta WhoAmI",
            "GET /health fixture_app Health",
        ]
    );
    assert_eq!(
        listed(&["list", "fixture_beta", "fixture_app"]),
        [
            "GET /beta fixture_beta Ping",
            "GET /beta/me fixture_beta WhoAmI",
            "GET /health fixture_app Health",
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_served_binary_logs_its_endpoints_and_stops_on_sigterm() {
    let mut server = Command::new(BINARY)
        .arg("serve")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut log = BufReader::new(server.stderr.take().unwrap());
    let mut seen = String::new();
    let address = loop {
        let mut line = String::new();
        assert_ne!(
            log.read_line(&mut line).unwrap(),
            0,
            "no address in: {seen}"
        );
        seen.push_str(&line);
        if let Some(address) = line.trim().strip_prefix("HWorks: listening on ") {
            break address.to_owned();
        }
    };
    for line in [
        "HWorks: GET /alpha -> fixture_alpha::Ping (anonymous)",
        "HWorks: POST /alpha/orders/{id} -> PlaceOrder (signed in)",
        "HWorks: GET /health -> Health (anonymous)",
    ] {
        assert!(seen.contains(line), "{seen}");
    }

    let mut stream = TcpStream::connect(&address).unwrap();
    stream
        .write_all(b"GET /beta HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.ends_with("\"beta\""), "{response}");

    let kill = Command::new("kill")
        .args(["-TERM", &server.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let mut rest = String::new();
    log.read_to_string(&mut rest).unwrap();
    assert!(server.wait().unwrap().success(), "{rest}");
    assert!(rest.contains("HWorks: shutting down"), "{rest}");
}
