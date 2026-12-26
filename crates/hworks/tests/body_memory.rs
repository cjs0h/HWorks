#![forbid(unsafe_code)]

// Request bodies that are still arriving take only so much memory together.

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::future::join_all;
use futures_util::{FutureExt, StreamExt, stream};
use hworks::axum::Router;
use hworks::axum::body::{Body, Bytes};
use hworks::axum::extract::{ConnectInfo, Request};
use hworks::axum::response::Response;
use hworks::prelude::*;
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tower::ServiceExt;

const MIB: usize = 1024 * 1024;

#[request]
pub struct Note {
    pub text: String,
}

#[endpoint]
pub struct PostNote;

impl Endpoint for PostNote {
    type Request = Note;
    type Response = usize;

    fn configure(c: &mut Config<Self>) {
        c.post("/note").allow_anonymous();
    }

    async fn handle(&self, r: Note) -> Result<usize> {
        Ok(r.text.len())
    }
}

#[request(form)]
pub struct Files {
    pub upload: UploadStream,
}

// Holds little of a body, however large it may be.
#[endpoint]
pub struct Streamed;

impl Endpoint for Streamed {
    type Request = Files;
    type Response = usize;

    fn configure(c: &mut Config<Self>) {
        c.post("/streamed").allow_anonymous().max_body(1 << 40);
    }

    async fn handle(&self, r: Files) -> Result<usize> {
        let mut upload = r.upload;
        let mut bytes = 0;
        while let Some(mut part) = upload.next_part().await? {
            while let Some(chunk) = part.chunk().await? {
                bytes += chunk.len();
            }
        }
        Ok(bytes)
    }
}

async fn router(limit: impl FnOnce(App) -> App) -> Router {
    let app = App::new().without_discovery();
    let app = limit(app.endpoint::<PostNote>().endpoint::<Streamed>());
    app.into_router().await.unwrap()
}

fn request(path: &str, address: &str, content_type: &str, body: Body) -> Request {
    let address: SocketAddr = address.parse().unwrap();
    let request = Request::post(path)
        .header("content-type", content_type)
        .extension(ConnectInfo(address));
    request.body(body).unwrap()
}

fn note(length: usize) -> Bytes {
    format!("{{\"text\":\"{}\"}}", "a".repeat(length)).into()
}

async fn whole(router: &Router, address: &str, length: usize) -> Response {
    let pieces = note(length);
    let pieces: Vec<_> = pieces
        .chunks(16 * 1024)
        .map(Bytes::copy_from_slice)
        .collect();
    let body = Body::from_stream(stream::iter(
        pieces.into_iter().map(Ok::<_, std::io::Error>),
    ));
    let request = request("/note", address, "application/json", body);
    router.clone().oneshot(request).await.unwrap()
}

// Sends this much of a body at once and then nothing more.
fn slow(router: &Router, address: &str, length: usize) -> JoinHandle<Response> {
    let sent = stream::iter([Ok::<_, std::io::Error>(note(length).slice(..length))]);
    let body = Body::from_stream(sent.chain(stream::pending()));
    let request = request("/note", address, "application/json", body);
    let answer = router.clone().oneshot(request);
    tokio::spawn(async move { answer.await.unwrap() })
}

// Those that are answered already, while the others are still being waited for.
fn refused(slow: &mut Vec<JoinHandle<Response>>) -> Vec<Response> {
    let (done, waiting) = slow.drain(..).partition(JoinHandle::is_finished);
    *slow = waiting;
    let done: Vec<JoinHandle<Response>> = done;
    done.into_iter()
        .map(|answer| answer.now_or_never().unwrap().unwrap())
        .collect()
}

#[tokio::test(start_paused = true)]
async fn slow_bodies_of_one_address_take_64_mib_unless_set() {
    let router = router(|app| app).await;
    let mut bodies: Vec<_> = (0..60)
        .map(|n| slow(&router, &format!("192.0.2.1:{}", n + 1), 3 * MIB / 2))
        .collect();
    sleep(Duration::from_secs(1)).await;
    let answers = refused(&mut bodies);
    // Of each body 64 KiB is not counted.
    assert_eq!((bodies.len(), answers.len()), (44, 16));
    for answer in answers {
        assert_eq!(answer.status(), 503);
        assert_eq!(answer.headers()["retry-after"], "1");
        assert_eq!(answer.headers()["connection"], "close");
    }

    // Small bodies of that address and large ones of others are served.
    assert_eq!(
        whole(&router, "192.0.2.1:99", 32 * 1024).await.status(),
        200
    );
    assert_eq!(
        whole(&router, "192.0.2.1:99", 3 * MIB / 2).await.status(),
        503
    );
    assert_eq!(
        whole(&router, "192.0.2.2:1", 3 * MIB / 2).await.status(),
        200
    );

    // A body gives back what it took when it is given up, here for being too slow.
    let ended = join_all(bodies).await;
    assert!(ended.iter().all(|r| r.as_ref().unwrap().status() == 408));
    assert_eq!(
        whole(&router, "192.0.2.1:99", 3 * MIB / 2).await.status(),
        200
    );
}

#[tokio::test(start_paused = true)]
async fn all_addresses_together_take_what_is_set() {
    let router = router(|app| app.max_body_memory(20 * MIB)).await;
    let mut bodies: Vec<_> = (0..30)
        .map(|n| slow(&router, &format!("192.0.2.{n}:1"), MIB))
        .collect();
    sleep(Duration::from_secs(1)).await;
    let answers = refused(&mut bodies);
    assert_eq!((bodies.len(), answers.len()), (21, 9));
    assert!(answers.iter().all(|answer| answer.status() == 503));
    assert_eq!(
        whole(&router, "192.0.2.99:1", 32 * 1024).await.status(),
        200
    );

    // One whose client has gone has its memory given back too.
    for body in bodies {
        body.abort();
        let _ = body.await;
    }
    // And one that has arrived: these are ten times what one address may take at once.
    for _ in 0..20 {
        let size = 2 * MIB - 100;
        assert_eq!(whole(&router, "192.0.2.99:1", size).await.status(), 200);
    }
}

#[cfg(feature = "remote")]
#[command]
pub struct Order {
    pub text: String,
}

#[cfg(feature = "remote")]
#[command_handler]
pub struct OrderHandler;

#[cfg(feature = "remote")]
impl CommandHandler for OrderHandler {
    type Command = Order;

    async fn handle(&self, _: Order) -> Result<()> {
        Ok(())
    }
}

#[cfg(feature = "remote")]
#[tokio::test(start_paused = true)]
async fn calls_of_other_applications_take_half_of_it() {
    const KEY: &str = "0123456789abcdef-0123456789abcdef";
    let router = router(|app| {
        app.max_body_memory(20 * MIB)
            .command_handler::<OrderHandler>()
            .remote_server(hworks::RemoteServer::new(KEY).command::<Order>())
    })
    .await;
    let call = |body: Body| {
        let mut call = request(
            "/_hworks/remote/commands/Order",
            "192.0.2.1:1",
            "application/json",
            body,
        );
        let key = format!("Bearer {KEY}").parse().unwrap();
        call.headers_mut().insert("authorization", key);
        let answer = router.clone().oneshot(call);
        tokio::spawn(async move { answer.await.unwrap() })
    };
    let mut calls: Vec<_> = (0..15)
        .map(|_| {
            let sent = stream::iter([Ok::<_, std::io::Error>(note(MIB).slice(..MIB))]);
            call(Body::from_stream(sent.chain(stream::pending())))
        })
        .collect();
    sleep(Duration::from_secs(1)).await;
    let answers = refused(&mut calls);
    assert_eq!((calls.len(), answers.len()), (10, 5));
    assert!(answers.iter().all(|answer| answer.status() == 503));
    // The clients have the other half.
    let size = 2 * MIB - 100;
    assert_eq!(whole(&router, "192.0.2.1:1", size).await.status(), 200);

    // One that is too slow is given up, as any body is, and gives back what it took.
    let ended = join_all(calls).await;
    assert!(ended.iter().all(|r| r.as_ref().unwrap().status() == 408));
    let answer = call(Body::from(note(size))).await.unwrap();
    assert_eq!(answer.status(), 200);
}

// However many of them there are, and although nothing else has room.
#[tokio::test(start_paused = true)]
async fn uploads_that_are_streamed_are_not_counted() {
    let router = router(|app| app.max_body_memory(0)).await;
    let _full = [slow(&router, "192.0.2.1:1", 2 * MIB)];
    sleep(Duration::from_secs(1)).await;
    assert_eq!(whole(&router, "192.0.2.1:1", MIB).await.status(), 503);

    let head = "--B\r\nContent-Disposition: form-data; name=\"upload\"; filename=\"a\"\r\n\r\n";
    let mut pieces = vec![Bytes::from(head)];
    pieces.extend(std::iter::repeat_n(vec![b'a'; 64 * 1024].into(), 80));
    pieces.push("\r\n--B--\r\n".into());
    let pieces = stream::iter(pieces.into_iter().map(Ok::<_, std::io::Error>));
    let form = "multipart/form-data; boundary=B";
    let request = request("/streamed", "192.0.2.1:1", form, Body::from_stream(pieces));
    assert_eq!(router.clone().oneshot(request).await.unwrap().status(), 200);
}
