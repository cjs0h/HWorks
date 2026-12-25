#![forbid(unsafe_code)]

// A client that stops sending, or sends too slowly, is let go, and how it splits what it sends
// changes nothing.

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{StreamExt, stream};
use hworks::axum::body::{Body, Bytes, to_bytes};
use hworks::axum::extract::Request;
use hworks::axum::response::Response;
use hworks::prelude::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, sleep, timeout};
use tower::ServiceExt;

const BOUNDARY: &str = "X-TEST";

#[request]
pub struct Note {
    pub text: String,
}

#[request(form)]
pub struct Files {
    pub upload: UploadStream,
}

#[endpoint]
pub struct PostNote;

impl Endpoint for PostNote {
    type Request = Note;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/note").allow_anonymous();
    }

    async fn handle(&self, r: Note) -> Result<String> {
        Ok(r.text)
    }
}

async fn read(mut upload: UploadStream, pause: Duration) -> Result<usize> {
    let mut bytes = 0;
    while let Some(mut part) = upload.next_part().await? {
        while let Some(chunk) = part.chunk().await? {
            bytes += chunk.len();
            sleep(pause).await;
        }
    }
    Ok(bytes)
}

#[endpoint]
pub struct Store;

impl Endpoint for Store {
    type Request = Files;
    type Response = usize;

    fn configure(c: &mut Config<Self>) {
        c.post("/store").allow_anonymous();
        c.max_body(1000);
    }

    async fn handle(&self, r: Files) -> Result<usize> {
        read(r.upload, Duration::ZERO).await
    }
}

#[endpoint]
pub struct Slow;

impl Endpoint for Slow {
    type Request = Files;
    type Response = usize;

    fn configure(c: &mut Config<Self>) {
        c.post("/slow").allow_anonymous();
    }

    async fn handle(&self, r: Files) -> Result<usize> {
        // Longer than a client may stay silent, before asking and between two askings.
        sleep(Duration::from_secs(100)).await;
        read(r.upload, Duration::from_secs(100)).await
    }
}

macro_rules! streaming {
    ($name:ident, $path:literal, $handle:ident) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = Files;
            type Response = usize;

            fn configure(c: &mut Config<Self>) {
                c.post($path).allow_anonymous();
            }

            async fn handle(&self, r: Files) -> Result<usize> {
                $handle(r.upload).await
            }
        }
    };
}

async fn all(upload: UploadStream) -> Result<usize> {
    read(upload, Duration::ZERO).await
}

// Waits only a little each time it asks, and asks again.
async fn hurried(mut upload: UploadStream) -> Result<usize> {
    let short = Duration::from_secs(5);
    for _ in 0..100 {
        let Ok(part) = timeout(short, upload.next_part()).await else {
            continue;
        };
        let Some(mut part) = part? else { break };
        for _ in 0..100 {
            if let Ok(chunk) = timeout(short, part.chunk()).await
                && chunk?.is_none()
            {
                break;
            }
        }
    }
    Err(ApiError::bad_request("gave up"))
}

// Asks once more after being told that the client is too slow.
async fn insistent(mut upload: UploadStream) -> Result<usize> {
    let first = upload.next_part().await.err();
    let first = first.ok_or_else(|| ApiError::bad_request("a part came"))?;
    assert_eq!(first.status(), 408);
    match upload.next_part().await {
        Err(again) => Err(again),
        Ok(_) => Err(ApiError::bad_request("the body came back")),
    }
}

// Gives up one read, and does something else for a long time before the next.
async fn distracted(mut upload: UploadStream) -> Result<usize> {
    let mut bytes = 0;
    if let Some(mut part) = upload.next_part().await? {
        assert!(
            timeout(Duration::from_secs(10), part.chunk())
                .await
                .is_err()
        );
        sleep(Duration::from_secs(100)).await;
        while let Some(chunk) = part.chunk().await? {
            bytes += chunk.len();
        }
    }
    Ok(bytes)
}

streaming!(Large, "/large", all);
streaming!(Hurried, "/hurried", hurried);
streaming!(Insistent, "/insistent", insistent);
streaming!(Distracted, "/distracted", distracted);

fn app() -> App {
    App::new()
        .without_discovery()
        .endpoint::<PostNote>()
        .endpoint::<Store>()
        .endpoint::<Slow>()
        .endpoint::<Large>()
        .endpoint::<Hurried>()
        .endpoint::<Insistent>()
        .endpoint::<Distracted>()
}

fn head(name: &str) -> String {
    format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"a\"\r\n\r\n"
    )
}

// Sends the pieces, each after its wait, and then nothing, without ever ending the body.
async fn sent(path: &str, pieces: Vec<(u64, Vec<u8>)>, end: bool) -> (Response, Duration) {
    let app = TestApp::new(app()).await;
    let content_type = match path {
        "/note" => "application/json".to_owned(),
        _ => format!("multipart/form-data; boundary={BOUNDARY}"),
    };
    let pieces = stream::iter(pieces).then(|(wait, piece)| async move {
        sleep(Duration::from_secs(wait)).await;
        Ok::<_, std::io::Error>(Bytes::from(piece))
    });
    let body = if end {
        Body::from_stream(pieces)
    } else {
        Body::from_stream(pieces.chain(stream::pending()))
    };
    let request = Request::post(path)
        .header("content-type", content_type)
        .body(body)
        .unwrap();
    let started = Instant::now();
    let response = app.router().oneshot(request).await.unwrap();
    (response, started.elapsed())
}

fn stalled(response: &Response) {
    assert_eq!(response.status(), 408);
    assert_eq!(response.headers()["connection"], "close");
}

#[tokio::test(start_paused = true)]
async fn thirty_seconds_without_a_byte_ends_a_buffered_body() {
    for pieces in [vec![], vec![(0, b"{\"text\":".to_vec())]] {
        let (response, waited) = sent("/note", pieces, false).await;
        stalled(&response);
        assert_eq!(waited.as_secs(), 30);
    }
    // Each piece starts the silence again, so a client that is slow but steady is served.
    let spaces = " ".repeat(20_000);
    let pieces =
        ["{\"text\"", ":\"slow\"", "}"].map(|piece| (29, format!("{piece}{spaces}").into_bytes()));
    let (response, waited) = sent("/note", pieces.to_vec(), true).await;
    assert_eq!(response.status(), 200);
    assert_eq!(waited.as_secs(), 87);
}

#[tokio::test(start_paused = true)]
async fn thirty_seconds_without_a_byte_ends_an_upload_stream() {
    let start = head("upload").into_bytes();
    for pieces in [
        vec![],
        vec![(0, start.clone())],
        vec![(0, [start.clone(), b"abc".to_vec()].concat())],
        // After the last part, too.
        vec![(
            0,
            [
                start.clone(),
                format!("x\r\n--{BOUNDARY}--\r\n").into_bytes(),
            ]
            .concat(),
        )],
    ] {
        let (response, waited) = sent("/store", pieces, false).await;
        stalled(&response);
        assert_eq!(waited.as_secs(), 30);
    }
    let pieces = vec![
        (29, [start, vec![b'x'; 15_000]].concat()),
        (29, vec![b'x'; 15_000]),
        (29, format!("\r\n--{BOUNDARY}--\r\n").into_bytes()),
    ];
    let (response, _) = sent("/large", pieces, true).await;
    assert_eq!(response.status(), 200);
}

#[tokio::test(start_paused = true)]
async fn time_in_which_the_handler_does_not_ask_does_not_count() {
    let pieces = vec![
        (0, head("upload").into_bytes()),
        (0, vec![b'x'; 20_000]),
        (0, format!("\r\n--{BOUNDARY}--\r\n").into_bytes()),
    ];
    let (response, waited) = sent("/slow", pieces, true).await;
    assert_eq!(response.status(), 200);
    assert!(waited.as_secs() >= 200, "{waited:?}");
}

#[tokio::test]
async fn how_the_body_is_split_does_not_change_the_answer() {
    let whole = format!("{}x\r\n--{BOUNDARY}--\r\n", head("upload")).into_bytes();
    let tail = vec![b'.'; 1000];
    for (tail, status) in [(&tail[..0], 200), (&tail[..], 413)] {
        for pieces in [
            vec![(0, [&whole[..], tail].concat())],
            vec![(0, whole.clone()), (0, tail.to_vec())],
            [&whole[..], tail]
                .concat()
                .chunks(1)
                .map(|byte| (0, byte.to_vec()))
                .collect(),
        ] {
            let count = pieces.len();
            let (response, _) = sent("/store", pieces, true).await;
            assert_eq!(response.status(), status, "in {count} pieces");
        }
    }
}

async fn serve() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(app().serve_listener(listener, std::future::pending()));
    address
}

#[tokio::test]
async fn the_connection_of_a_silent_client_is_closed() {
    let address = serve().await;
    for (path, content_type) in [
        ("/note", "application/json".to_owned()),
        (
            "/store",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        ),
    ] {
        let mut connection = TcpStream::connect(address).await.unwrap();
        let request = format!(
            "POST {path} HTTP/1.1\r\nhost: test\r\ncontent-type: {content_type}\r\n\
             content-length: 500\r\n\r\n{{"
        );
        connection.write_all(request.as_bytes()).await.unwrap();
        // Time stands still but for this jump, past the wait for the next byte.
        tokio::time::pause();
        let mut answer = Vec::new();
        connection.read_to_end(&mut answer).await.unwrap();
        tokio::time::resume();
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 408"), "{path}: {answer}");
        assert!(answer.contains("connection: close"), "{path}: {answer}");
    }
}

#[tokio::test(start_paused = true)]
async fn the_answer_to_a_body_that_stopped_says_so() {
    let start = head("upload").into_bytes();
    let (response, _) = sent("/store", vec![(0, start)], false).await;
    stalled(&response);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("took too long to arrive"));
}

// Every one of these keeps sending, so no silence is ever long.
#[tokio::test(start_paused = true)]
async fn a_body_that_trickles_is_ended_although_it_never_stops() {
    let start = head("upload").into_bytes();
    let trickled =
        |wait, piece: &[u8]| std::iter::repeat_n((wait, piece.to_vec()), 40).collect::<Vec<_>>();
    // A part's headers, a byte at a time.
    let headers = start.iter().map(|byte| (5, vec![*byte])).collect();
    for (what, path, pieces) in [
        ("a JSON body", "/note", trickled(20, b" ")),
        (
            "the data of a part",
            "/large",
            [vec![(0, start.clone())], trickled(20, b"x")].concat(),
        ),
        ("the headers of a part", "/large", headers),
        // Nothing but empty frames, which are not something sent.
        ("empty frames of a JSON body", "/note", trickled(10, b"")),
        (
            "empty frames of a part",
            "/large",
            [vec![(0, start.clone())], trickled(10, b"")].concat(),
        ),
    ] {
        let (response, waited) = sent(path, pieces, false).await;
        assert_eq!(response.status(), 408, "{what}");
        assert_eq!(response.headers()["connection"], "close", "{what}");
        assert_eq!(waited.as_secs(), 30, "{what}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_client_earns_a_second_with_every_five_hundred_bytes() {
    // 1000 bytes a second: a long body, which is waited for longer than 30 seconds in all.
    let mut steady = vec![(0, head("upload").into_bytes())];
    steady.extend(std::iter::repeat_n((1, vec![b'x'; 1000]), 100));
    steady.push((0, format!("\r\n--{BOUNDARY}--\r\n").into_bytes()));
    let (response, waited) = sent("/large", steady, true).await;
    assert_eq!(response.status(), 200);
    assert_eq!(waited.as_secs(), 100);
    // 400 bytes a second: 30 seconds and what it earns are gone at about 150.
    let mut slow = vec![(0, head("upload").into_bytes())];
    slow.extend(std::iter::repeat_n((1, vec![b'x'; 400]), 400));
    let (response, waited) = sent("/large", slow, false).await;
    stalled(&response);
    assert!((145..=151).contains(&waited.as_secs()), "{waited:?}");
}

// However much was sent, a minute is all that a client has in hand.
#[tokio::test(start_paused = true)]
async fn what_was_sent_early_does_not_buy_more_than_a_minute() {
    let mut pieces = vec![(0, head("upload").into_bytes())];
    pieces.push((0, vec![b'x'; 1_000_000]));
    pieces.extend(std::iter::repeat_n((1, vec![b'x'; 20]), 200));
    let (response, waited) = sent("/large", pieces, false).await;
    stalled(&response);
    assert!((60..=65).contains(&waited.as_secs()), "{waited:?}");
}

#[tokio::test(start_paused = true)]
async fn the_clocks_belong_to_the_body_and_not_to_one_read() {
    let start = head("upload").into_bytes();
    for pieces in [vec![], vec![(0, start)]] {
        let (response, waited) = sent("/hurried", pieces, false).await;
        stalled(&response);
        assert_eq!(waited.as_secs(), 30);
    }
    let (response, _) = sent("/insistent", vec![], false).await;
    stalled(&response);
}

#[tokio::test(start_paused = true)]
async fn a_read_that_was_given_up_does_not_keep_the_clock_running() {
    let pieces = vec![
        (0, head("upload").into_bytes()),
        (20, b"abc".to_vec()),
        (15, format!("\r\n--{BOUNDARY}--\r\n").into_bytes()),
    ];
    let (response, _) = sent("/distracted", pieces, true).await;
    assert_eq!(response.status(), 200);
}
