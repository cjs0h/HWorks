#![forbid(unsafe_code)]
// The router of `into_router` inside an application's own axum router, served by `axum::serve`.

use std::future::IntoFuture;
use std::net::SocketAddr;
use std::time::Duration;

use hworks::axum::Router;
use hworks::axum::routing::{get, post};
use hworks::http::{HeaderName, HeaderValue};
use hworks::prelude::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower_http::set_header::SetResponseHeaderLayer;

const SECRET: &str = "an-example-secret-of-32-bytes-or-more";

#[endpoint]
pub struct Me {
    user: Principal,
}

impl Endpoint for Me {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/me");
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(self.user.id().to_owned())
    }
}

#[request]
pub struct Note {
    pub text: String,
}

#[endpoint]
pub struct Publish;

impl Endpoint for Publish {
    type Request = Note;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/publish").roles(["admin"]);
    }

    async fn handle(&self, note: Note) -> Result<String> {
        Ok(note.text)
    }
}

// Sends `head` and `body` as they are, and reads until the server closes.
async fn call(address: SocketAddr, head: &str, headers: &str, body: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = format!("{head} HTTP/1.1\r\nhost: t\r\nconnection: close\r\n{headers}\r\n{body}");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut got = String::new();
    stream.read_to_string(&mut got).await.unwrap();
    got
}

#[tokio::test]
async fn an_axum_application_keeps_the_guards_of_the_router_it_merges() {
    let jwt = Jwt::hs256(SECRET);
    let token = |principal: Principal| {
        let token = jwt.issue(&principal, Duration::from_secs(60)).unwrap();
        format!("authorization: Bearer {token}\r\n")
    };
    let user = token(Principal::new("u1"));
    let admin = token(Principal::new("a1").role("admin"));

    let api = App::new().jwt(jwt.clone()).into_router().await.unwrap();
    let application = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/echo", post(|body: String| async move { body }))
        .merge(api)
        .layer(SetResponseHeaderLayer::overriding(
            HeaderName::from_static("x-layered"),
            HeaderValue::from_static("yes"),
        ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(hworks::axum::serve(listener, application).into_future());

    let json =
        |length: usize| format!("content-type: application/json\r\ncontent-length: {length}\r\n");
    let note = r#"{"text":"hi"}"#;
    // The limit is checked against what the request says, so none of it need be sent.
    let too_large = json(2 * 1024 * 1024 + 1);
    for (head, headers, body, status, answer) in [
        ("GET /health", String::new(), "", 200, "ok"),
        (
            "POST /echo",
            "content-length: 3\r\n".to_owned(),
            "abc",
            200,
            "abc",
        ),
        ("GET /me", user.clone(), "", 200, "\"u1\""),
        ("GET /me", String::new(), "", 401, ""),
        (
            "POST /publish",
            admin.clone() + &json(note.len()),
            note,
            200,
            "\"hi\"",
        ),
        ("PUT /publish", String::new(), "", 405, ""),
        ("POST /publish", json(note.len()), note, 401, ""),
        (
            "POST /publish",
            user.clone() + &json(note.len()),
            note,
            403,
            "",
        ),
        ("POST /publish", admin.clone() + &json(1), "{", 400, ""),
        ("POST /publish", admin.clone() + &too_large, "", 413, ""),
    ] {
        let got = call(address, head, &headers, body).await;
        assert!(
            got.starts_with(&format!("HTTP/1.1 {status} ")),
            "{head}: {got}"
        );
        assert!(got.contains("\r\nx-layered: yes\r\n"), "{head}: {got}");
        if status == 200 {
            assert!(got.ends_with(&format!("\r\n\r\n{answer}")), "{head}: {got}");
        } else {
            let problem = "content-type: application/problem+json\r\n";
            assert!(got.contains(problem), "{head}: {got}");
        }
    }
    server.abort();
}
