#![forbid(unsafe_code)]
// Real sockets: how long `serve` puts up with a connection that says nothing, and which it
// closes to make room and when it ends.

use std::convert::Infallible;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::stream;
use hworks::axum::body::Body;
use hworks::axum::extract::Request;
use hworks::axum::response::sse::{Event, Sse};
use hworks::axum::response::{IntoResponse, Response};
use hworks::axum::routing::{get, post};
use hworks::http::{Method, StatusCode};
use hworks::prelude::*;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep, timeout};

const LIMIT: Duration = Duration::from_millis(500);
// Longer than any test waits.
const PATIENT: Duration = Duration::from_secs(60);
const PING: &[u8] = b"GET /ping HTTP/1.1\r\nhost: test\r\n\r\n";
const ENDLESS: &[u8] = b"GET /endless HTTP/1.1\r\nhost: test\r\n\r\n";
const UPGRADE: &[u8] =
    b"GET /raw HTTP/1.1\r\nhost: test\r\nconnection: upgrade\r\nupgrade: raw\r\n\r\n";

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

#[request]
pub struct Note {
    pub text: String,
}

#[endpoint]
pub struct Repeat;

impl Endpoint for Repeat {
    type Request = Note;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/repeat").allow_anonymous();
    }

    async fn handle(&self, req: Note) -> Result<String> {
        Ok(req.text)
    }
}

// Three events, each further apart than the limit.
async fn ticks() -> Sse<impl stream::Stream<Item = Result<Event, Infallible>>> {
    Sse::new(stream::unfold(1, |tick| async move {
        if tick > 3 {
            return None;
        }
        sleep(LIMIT + Duration::from_millis(200)).await;
        Some((Ok(Event::default().data(tick.to_string())), tick + 1))
    }))
}

// Events for as long as they are taken, holding `held` until then.
async fn endless<H: Send + 'static>(
    held: H,
) -> Sse<impl stream::Stream<Item = Result<Event, Infallible>>> {
    Sse::new(stream::unfold(held, |held| async move {
        sleep(Duration::from_millis(50)).await;
        Some((Ok(Event::default().data("on")), held))
    }))
}

// A response in two parts, the second a moment after the first.
async fn halves() -> Body {
    Body::from_stream(stream::unfold(0, |part| async move {
        sleep(Duration::from_millis(part)).await;
        match part {
            0 => Some((Ok::<_, Infallible>("two "), 1)),
            1 => Some((Ok("parts"), 2)),
            _ => None,
        }
    }))
}

// Takes the socket over, as a WebSocket does, and holds it until the client goes away.
async fn take_over(request: Request) -> Response {
    take_over_telling(request, Arc::default())
}

// The same, and says when it has done with the socket.
fn take_over_telling(mut request: Request, done: Arc<AtomicBool>) -> Response {
    let upgrade = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        let mut socket = TokioIo::new(upgrade.await.unwrap());
        let _ = socket.read_to_end(&mut Vec::new()).await;
        done.store(true, Ordering::SeqCst);
    });
    let headers = [("connection", "upgrade"), ("upgrade", "raw")];
    (StatusCode::SWITCHING_PROTOCOLS, headers).into_response()
}

struct Server {
    address: SocketAddr,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<(), hworks::StartupError>>,
}

async fn serve(app: App) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(app.serve_listener(listener, async {
        let _ = stopped.await;
    }));
    Server {
        address,
        stop,
        task,
    }
}

fn app() -> App {
    App::new()
        .header_read_timeout(LIMIT)
        // Every client here has the one address.
        .max_connections_per_address(usize::MAX)
        .route(Method::GET, "/ticks", |_| get(ticks))
        .route(Method::POST, "/plain", |_| {
            post(|body: String| async move { body })
        })
}

async fn connect(server: &Server, send: &[u8]) -> TcpStream {
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    stream.write_all(send).await.unwrap();
    stream
}

// Reads until what has arrived ends with `end`.
async fn answer(stream: &mut TcpStream, end: &str) -> String {
    let mut got = Vec::new();
    while !got.ends_with(end.as_bytes()) {
        let mut chunk = [0; 1024];
        let read = timeout(Duration::from_secs(5), stream.read(&mut chunk));
        let read = read.await.expect("no answer").unwrap();
        assert_ne!(read, 0, "closed after {:?}", String::from_utf8_lossy(&got));
        got.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8(got).unwrap()
}

// Waits for the server to close the connection, and says how long that took.
async fn closed(mut stream: TcpStream) -> (String, Duration) {
    let from = Instant::now();
    let mut got = String::new();
    timeout(Duration::from_secs(5), stream.read_to_string(&mut got))
        .await
        .expect("the connection was left open")
        .unwrap();
    (got, from.elapsed())
}

fn at_the_limit(waited: Duration) {
    assert!(waited > LIMIT - Duration::from_millis(100), "{waited:?}");
    assert!(waited < LIMIT + Duration::from_secs(2), "{waited:?}");
}

#[tokio::test]
async fn a_request_head_that_stops_arriving_closes_the_connection() {
    let server = serve(app()).await;
    for sent in ["", "GET /"] {
        let stream = connect(&server, sent.as_bytes()).await;
        let (got, waited) = closed(stream).await;
        assert_eq!(got, "", "{sent:?}");
        at_the_limit(waited);
    }
}

#[tokio::test]
async fn a_slow_but_steady_request_succeeds() {
    let server = serve(app()).await;
    let mut stream = connect(&server, b"").await;
    let head = [
        "POST /repeat HTTP/1.1\r\n",
        "host: test\r\n",
        "content-type: application/json\r\n",
        "content-length: 15\r\n",
        "\r\n",
    ];
    for part in head {
        sleep(LIMIT / 10).await;
        stream.write_all(part.as_bytes()).await.unwrap();
    }
    // The limit is for the head: the body as a whole takes longer than that.
    for part in [r#"{"te"#, r#"xt":"#, r#""slo"#, r#"w"}"#] {
        sleep(LIMIT / 2).await;
        stream.write_all(part.as_bytes()).await.unwrap();
    }
    let got = answer(&mut stream, "\"slow\"").await;
    assert!(got.starts_with("HTTP/1.1 200"), "{got}");
}

#[tokio::test]
async fn an_idle_kept_alive_connection_is_closed() {
    let server = serve(app().keep_alive_timeout(LIMIT)).await;
    for then in ["", "GET /"] {
        let mut stream = connect(&server, PING).await;
        answer(&mut stream, "\"pong\"").await;
        sleep(LIMIT / 2).await;
        stream.write_all(PING).await.unwrap();
        answer(&mut stream, "\"pong\"").await;

        stream.write_all(then.as_bytes()).await.unwrap();
        let (got, waited) = closed(stream).await;
        assert_eq!(got, "", "{then:?}");
        at_the_limit(waited);
    }
}

#[tokio::test]
async fn a_kept_alive_connection_outlasts_the_time_for_a_request_head() {
    let server = serve(app().keep_alive_timeout(LIMIT * 3)).await;
    let mut stream = connect(&server, PING).await;
    answer(&mut stream, "\"pong\"").await;
    sleep(LIMIT * 2).await;
    stream.write_all(PING).await.unwrap();
    answer(&mut stream, "\"pong\"").await;
    let (_, waited) = closed(stream).await;
    assert!(waited > LIMIT * 2, "{waited:?}");

    // A head that has started to arrive has only the time for a head.
    let server = serve(app().keep_alive_timeout(Duration::from_secs(60))).await;
    let mut stream = connect(&server, PING).await;
    answer(&mut stream, "\"pong\"").await;
    stream.write_all(b"GET /").await.unwrap();
    at_the_limit(closed(stream).await.1);
}

#[tokio::test]
async fn a_kept_alive_connection_is_kept_for_75_seconds_by_default() {
    let server = serve(app()).await;
    let mut stream = connect(&server, PING).await;
    answer(&mut stream, "\"pong\"").await;
    tokio::time::pause();
    silent_for(&stream, 74).await;
    sleep(Duration::from_secs(2)).await;
    assert_eq!(rest(&mut stream).await, "");
}

#[tokio::test]
async fn an_open_event_stream_is_not_cut() {
    let server = serve(app()).await;
    let mut stream = connect(&server, b"GET /ticks HTTP/1.1\r\nhost: test\r\n\r\n").await;
    // The last chunk of the response.
    let got = answer(&mut stream, "\r\n0\r\n\r\n").await;
    for tick in 1..=3 {
        assert!(got.contains(&format!("data: {tick}\n")), "{got}");
    }
}

#[tokio::test]
async fn silent_and_idle_connections_do_not_delay_shutdown() {
    // The default limit and grace period, both far longer than this test waits.
    let server = serve(App::new()).await;
    let silent = connect(&server, b"").await;
    let mut idle = connect(&server, PING).await;
    answer(&mut idle, "\"pong\"").await;

    server.stop.send(()).unwrap();
    timeout(Duration::from_secs(2), server.task)
        .await
        .expect("shutdown is held up")
        .unwrap()
        .unwrap();
    assert_eq!(closed(silent).await.0, "");
    assert_eq!(closed(idle).await.0, "");
    assert!(TcpStream::connect(server.address).await.is_err());
}

// The server has not so much as looked at it.
async fn unanswered(stream: &mut TcpStream) -> bool {
    timeout(LIMIT, stream.read(&mut [0; 1])).await.is_err()
}

#[tokio::test]
async fn connections_past_the_cap_wait_while_none_is_idle() {
    let app = app()
        .header_read_timeout(PATIENT)
        .route(Method::GET, "/raw", |_| get(take_over))
        .route(Method::GET, "/endless", |_| get(|| endless(())))
        .max_connections(2);
    let server = serve(app).await;

    // One connection is being answered, the other has stopped being HTTP.
    let mut streaming = connect(&server, ENDLESS).await;
    answer(&mut streaming, "data: on\n\n\r\n").await;
    let mut upgraded = connect(&server, UPGRADE).await;
    let got = answer(&mut upgraded, "\r\n\r\n").await;
    assert!(got.starts_with("HTTP/1.1 101"), "{got}");

    let mut waiting = connect(&server, PING).await;
    assert!(unanswered(&mut waiting).await, "answered past the cap");
    assert!(unanswered(&mut waiting).await, "answered past the cap");
    drop(upgraded);
    answer(&mut waiting, "\"pong\"").await;

    // That one is now idle, and makes room.
    let mut next = connect(&server, PING).await;
    answer(&mut next, "\"pong\"").await;
    assert_eq!(closed(waiting).await.0, "");
    drop(streaming);

    // Full or not, the cap does not hold up shutting down.
    server.stop.send(()).unwrap();
    timeout(Duration::from_secs(2), server.task)
        .await
        .expect("shutdown is held up")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn at_the_cap_the_connection_idle_longest_makes_room() {
    let server = serve(app().header_read_timeout(PATIENT).max_connections(3)).await;
    let mut held = Vec::new();
    for _ in 0..3 {
        let mut stream = connect(&server, PING).await;
        answer(&mut stream, "\"pong\"").await;
        sleep(Duration::from_millis(100)).await;
        held.push(stream);
    }
    sleep(Duration::from_millis(500)).await;
    // The first to connect asks again, and the second is then the longest idle.
    held[0].write_all(PING).await.unwrap();
    answer(&mut held[0], "\"pong\"").await;

    let mut newcomer = connect(&server, PING).await;
    answer(&mut newcomer, "\"pong\"").await;
    assert_eq!(closed(held.remove(1)).await.0, "");
    for mut stream in held {
        stream.write_all(PING).await.unwrap();
        answer(&mut stream, "\"pong\"").await;
    }
}

// Every place is taken by a client that sends a small request now and then, and takes the
// place back whenever it loses it.
#[tokio::test]
async fn clients_that_hold_every_place_with_a_request_now_and_then_shut_no_one_out() {
    let server = serve(app().header_read_timeout(PATIENT).max_connections(5)).await;
    let address = server.address;
    let holders: Vec<_> = (0..5)
        .map(|n| {
            tokio::spawn(async move {
                sleep(Duration::from_millis(300 * n)).await;
                loop {
                    let Ok(mut stream) = TcpStream::connect(address).await else {
                        return;
                    };
                    while stream.write_all(PING).await.is_ok() {
                        let mut got = [0; 512];
                        if !matches!(stream.read(&mut got).await, Ok(1..)) {
                            break;
                        }
                        sleep(Duration::from_millis(1500)).await;
                    }
                }
            })
        })
        .collect();
    sleep(Duration::from_secs(2)).await;

    for _ in 0..3 {
        let mut newcomer = connect(&server, PING).await;
        let answered = timeout(Duration::from_secs(1), answer(&mut newcomer, "\"pong\""));
        answered.await.expect("shut out");
    }
    holders.iter().for_each(|holder| holder.abort());
}

// Far more than the places, all waiting ahead of the newcomer.
#[tokio::test]
async fn a_queue_of_silent_connections_holds_no_one_up_for_long() {
    let server = serve(app().header_read_timeout(PATIENT).max_connections(5)).await;
    let mut silent = Vec::new();
    for _ in 0..40 {
        silent.push(connect(&server, b"").await);
    }
    let mut newcomer = connect(&server, PING).await;
    let answered = timeout(Duration::from_secs(2), answer(&mut newcomer, "\"pong\""));
    answered.await.expect("held up");
}

// Tells when it is dropped.
struct Gone(Arc<AtomicBool>);

impl Drop for Gone {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn nothing_is_left_open_when_the_stop_steps_run() {
    let stream_gone = Arc::new(AtomicBool::new(false));
    let socket_gone = Arc::new(AtomicBool::new(false));
    let (saw, seen) = oneshot::channel();
    let gone = (stream_gone.clone(), socket_gone.clone());
    let (of_stream, of_socket) = (stream_gone.clone(), socket_gone.clone());
    let app = app()
        .shutdown_grace(LIMIT)
        .route(Method::GET, "/endless", move |_| {
            get(move || endless(Gone(of_stream.clone())))
        })
        .route(Method::GET, "/raw", move |_| {
            get(move |request: Request| async move { take_over_telling(request, of_socket) })
        })
        .on_stop(move |_| async move {
            let _ = saw.send((gone.0.load(Ordering::SeqCst), gone.1.load(Ordering::SeqCst)));
            Ok(())
        });
    let server = serve(app).await;

    // Neither ends by itself, nor minds the server stopping.
    let mut streaming = connect(&server, ENDLESS).await;
    answer(&mut streaming, "data: on\n\n\r\n").await;
    let mut upgraded = connect(&server, UPGRADE).await;
    answer(&mut upgraded, "\r\n\r\n").await;

    let from = Instant::now();
    server.stop.send(()).unwrap();
    timeout(Duration::from_secs(5), server.task)
        .await
        .expect("shutdown is held up")
        .unwrap()
        .unwrap();
    // Both had the grace period.
    assert!(from.elapsed() >= LIMIT, "{:?}", from.elapsed());
    assert_eq!(seen.await.unwrap(), (true, true), "closed: stream, socket");
    for mut client in [streaming, upgraded] {
        let mut rest = Vec::new();
        // An end or a reset, not silence.
        let ended = timeout(Duration::from_secs(1), client.read_to_end(&mut rest)).await;
        ended.expect("left open").ok();
    }
}

#[test]
fn a_cap_of_nothing_is_a_mistake() {
    let app = App::new().max_connections(0).max_connections_per_address(0);
    let problems = app.assemble().problems().to_vec();
    assert_eq!(
        problems,
        [
            "App::max_connections: `serve` needs at least 1",
            "App::max_connections_per_address: `serve` needs at least 1",
        ]
    );
}

// With Nagle's algorithm the second part waits for the client to acknowledge the first, which a
// client that has nothing to say puts off for 40 ms or more.
#[tokio::test]
async fn the_second_part_of_a_response_is_not_held_back() {
    let server = serve(app().route(Method::GET, "/halves", |_| get(halves))).await;
    let mut stream = connect(&server, b"").await;
    let mut took = Vec::new();
    for _ in 0..30 {
        let from = Instant::now();
        let request = b"GET /halves HTTP/1.1\r\nhost: test\r\n\r\n";
        stream.write_all(request).await.unwrap();
        answer(&mut stream, "\r\n0\r\n\r\n").await;
        took.push(from.elapsed());
    }
    // The first few are acknowledged at once however the server writes.
    took.sort();
    assert!(took[took.len() / 2] < Duration::from_millis(25), "{took:?}");
}

#[request(form)]
pub struct Files {
    pub upload: UploadStream,
}

#[endpoint]
pub struct Distracted;

impl Endpoint for Distracted {
    type Request = Files;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/distracted").allow_anonymous();
    }

    async fn handle(&self, files: Files) -> Result<String> {
        let mut upload = files.upload;
        let mut all = Vec::new();
        if let Some(mut part) = upload.next_part().await? {
            // Gives up one read, and does something else for longer than any clock runs.
            assert!(
                timeout(Duration::from_secs(10), part.chunk())
                    .await
                    .is_err()
            );
            sleep(Duration::from_secs(100)).await;
            while let Some(chunk) = part.chunk().await? {
                all.extend_from_slice(&chunk);
            }
        }
        Ok(String::from_utf8_lossy(&all).into_owned())
    }
}

// Sends the head of a request with the start of its body, and waits until the body is asked for.
async fn reading(server: &Server, path: &str, headers: &str, start: &str) -> TcpStream {
    let head = format!(
        "POST {path} HTTP/1.1\r\nhost: test\r\nconnection: close\r\nexpect: 100-continue\r\n\
         {headers}\r\n\r\n{start}"
    );
    let mut stream = connect(server, head.as_bytes()).await;
    stream.set_nodelay(true).unwrap();
    let go_on = answer(&mut stream, "\r\n\r\n").await;
    assert_eq!(go_on, "HTTP/1.1 100 Continue\r\n\r\n");
    stream
}

// A paused clock jumps to the next timer as soon as nothing is ready, whatever is on its way
// through a socket. It stands while something blocks, so this lets that arrive.
async fn settle() {
    let settle = || std::thread::sleep(Duration::from_millis(5));
    tokio::task::spawn_blocking(settle).await.unwrap();
}

async fn send(stream: &mut TcpStream, piece: &[u8]) {
    stream.write_all(piece).await.unwrap();
    settle().await;
}

// Lets a paused clock go on for so many seconds, in which the server says nothing.
async fn silent_for(stream: &TcpStream, seconds: u64) {
    sleep(Duration::from_secs(seconds)).await;
    settle().await;
    let read = stream.try_read(&mut [0; 1]).map_err(|error| error.kind());
    assert_eq!(read, Err(ErrorKind::WouldBlock), "within {seconds} seconds");
}

// Everything up to the end of the connection, which is due by now. A paused clock stands until
// it has arrived, however long that takes on a busy machine.
async fn rest(stream: &mut TcpStream) -> String {
    let (arrived, waiting) = std::sync::mpsc::channel::<()>();
    let limit = Duration::from_secs(10);
    let late = tokio::task::spawn_blocking(move || waiting.recv_timeout(limit));
    let mut got = String::new();
    tokio::select! {
        read = stream.read_to_string(&mut got) => read.unwrap(),
        _ = late => panic!("the connection was left open"),
    };
    drop(arrived);
    got
}

#[tokio::test]
async fn a_body_that_stalls_is_answered_408_after_30_seconds() {
    let server = serve(app()).await;
    for path in ["/plain", "/repeat"] {
        let headers = "content-type: application/json\r\ncontent-length: 100";
        let mut stream = reading(&server, path, headers, "{").await;
        tokio::time::pause();
        silent_for(&stream, 29).await;
        sleep(Duration::from_secs(2)).await;
        let got = rest(&mut stream).await;
        assert!(got.starts_with("HTTP/1.1 408 "), "{path}: {got}");
        assert!(got.contains("application/problem+json"), "{path}: {got}");
        tokio::time::resume();
    }
}

#[tokio::test]
async fn a_body_that_trickles_in_is_cut_and_a_steady_one_is_not() {
    let server = serve(app()).await;
    // Never silent for long: a byte every 7 seconds, which is cut after 30.
    let mut stream = reading(&server, "/plain", "content-length: 12", "").await;
    tokio::time::pause();
    for _ in 0..4 {
        silent_for(&stream, 7).await;
        send(&mut stream, b"a").await;
    }
    silent_for(&stream, 1).await;
    sleep(Duration::from_secs(2)).await;
    let got = rest(&mut stream).await;
    assert!(got.starts_with("HTTP/1.1 408 "), "{got}");
    tokio::time::resume();

    // And 800 bytes a second, for a minute.
    let mut stream = reading(&server, "/plain", "content-length: 48000", "").await;
    tokio::time::pause();
    for _ in 0..12 {
        silent_for(&stream, 5).await;
        send(&mut stream, &[b'a'; 4000]).await;
    }
    let got = rest(&mut stream).await;
    assert!(got.starts_with("HTTP/1.1 200 "), "{got}");
}

#[tokio::test]
async fn an_endpoint_keeps_the_only_clocks_on_its_body() {
    let server = serve(app()).await;
    let head = "--B\r\nContent-Disposition: form-data; name=\"upload\"; filename=\"a\"\r\n\r\n";
    let pieces = [(0, head), (20, "abc"), (105, "\r\n--B--\r\n")];
    let headers = format!(
        "content-type: multipart/form-data; boundary=B\r\ncontent-length: {}",
        pieces.iter().map(|(_, piece)| piece.len()).sum::<usize>()
    );
    let mut stream = reading(&server, "/distracted", &headers, "").await;
    tokio::time::pause();
    for (wait, piece) in pieces {
        sleep(Duration::from_secs(wait)).await;
        send(&mut stream, piece.as_bytes()).await;
    }
    let got = rest(&mut stream).await;
    assert!(got.starts_with("HTTP/1.1 200 "), "{got}");
    assert!(got.ends_with("\"abc\""), "{got}");
}
