#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

use fixture_alpha::{Greet, Visited};
use fixture_beta::{Farewell, Left};
use hworks::StatusCode;
use hworks::prelude::*;

fn app() -> App {
    App::new().jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"))
}

fn greet() -> Greet {
    Greet { name: "ann".into() }
}

fn farewell() -> Farewell {
    Farewell { name: "ann".into() }
}

#[tokio::test]
async fn handlers_of_linked_crates_are_discovered() {
    let app = TestApp::new(app()).await;
    let bus = app.bus();
    assert_eq!(bus.send(greet()).await.unwrap(), "hello ann from alpha 1");
    let answer = bus.send(farewell()).await.unwrap();
    assert_eq!(answer, "goodbye ann from beta");
    bus.publish(Visited { id: 1 }).await.unwrap();
    bus.publish(Left { id: 1 }).await.unwrap();
    assert!(fixture_alpha::visited(1));
    assert!(fixture_beta::left(1));
}

#[tokio::test]
async fn discover_in_limits_handlers_as_it_limits_endpoints() {
    let app = TestApp::new(app().discover_in(["fixture_alpha"])).await;
    let bus = app.bus();
    assert!(bus.send(greet()).await.is_ok());
    let error = bus.send(farewell()).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    bus.publish(Visited { id: 2 }).await.unwrap();
    bus.publish(Left { id: 2 }).await.unwrap();
    assert!(fixture_alpha::visited(2));
    assert!(!fixture_beta::left(2));
}

#[tokio::test]
async fn without_discovery_handlers_are_added_by_hand() {
    let app = TestApp::new(app().without_discovery()).await;
    assert!(app.bus().send(greet()).await.is_err());
    app.bus().publish(Visited { id: 3 }).await.unwrap();
    assert!(!fixture_alpha::visited(3));

    let app = self::app()
        .without_discovery()
        .command_handler::<fixture_alpha::GreetHandler>()
        .event_handler::<fixture_alpha::OnVisited>();
    let app = TestApp::new(app).await;
    assert!(app.bus().send(greet()).await.is_ok());
    app.bus().publish(Visited { id: 4 }).await.unwrap();
    assert!(fixture_alpha::visited(4));
}

#[test]
fn a_served_binary_logs_what_each_handler_handles() {
    let mut server = Command::new(env!("CARGO_BIN_EXE_fixture-app"))
        .arg("serve")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut wanted = vec![
        "HWorks: command Greet -> GreetHandler",
        "HWorks: command Farewell -> FarewellHandler",
        "HWorks: event Visited -> OnVisited",
        "HWorks: event Left -> OnLeft",
    ];
    let mut seen = String::new();
    for line in BufReader::new(server.stderr.take().unwrap()).lines() {
        let line = line.unwrap();
        wanted.retain(|wanted| line != *wanted);
        seen.push_str(&line);
        seen.push('\n');
        if line.starts_with("HWorks: listening on ") {
            break;
        }
    }
    server.kill().unwrap();
    server.wait().unwrap();
    assert!(wanted.is_empty(), "{wanted:?} not in: {seen}");
}
