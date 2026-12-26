use std::error::Error;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, BodyDataStream, Bytes, HttpBody};
use axum::extract::Request;
use axum::http::header::{CONNECTION, CONTENT_LENGTH};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::routing::Route;
use futures_util::StreamExt;
use futures_util::future::{Either, poll_fn};
use futures_util::stream;
use http_body_util::LengthLimitError;
use tokio::time::{Instant, Sleep, sleep_until};
use tower::{Service, layer::layer_fn};

use super::arriving::Part;
#[cfg(feature = "remote")]
use super::arriving::{Arriving, Holder};
use crate::endpoint::{Config, Endpoint};
use crate::errors::{ApiError, ErrorFormat};
use crate::response::Reply;

#[derive(Clone, Copy, Debug)]
pub struct BodyLimit(pub usize);

pub(crate) const DEFAULT_BODY_LIMIT: usize = 2 * 1024 * 1024;

impl<E: Endpoint> Config<E> {
    pub fn max_body(&mut self, bytes: usize) -> &mut Self {
        self.extensions_mut().insert(BodyLimit(bytes));
        self
    }
}

pub(crate) enum Payload {
    // Held for fields that stream their body.
    Unread(Body),
    Read(Bytes),
}

// The rest of the body is not read, so the connection ends with this answer. A client that is not
// told sends its next request over it, which is then lost.
pub(crate) fn too_large(limit: usize) -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        format!("the request body is larger than {limit} bytes"),
    )
    .with_header(CONNECTION, HeaderValue::from_static("close"))
}

// How long a client may send nothing while its body is being waited for.
const IDLE: Duration = Duration::from_secs(30);
// Over a whole body, it may be waited for this long and a second more for every so many bytes,
// but never longer than a minute beyond what it has used: what is sent early buys no more.
const GRACE: Duration = Duration::from_secs(30);
const BYTES_PER_SECOND: u64 = 500;
const MOST_IN_HAND: Duration = Duration::from_secs(60);

pub(crate) fn stalled() -> ApiError {
    ApiError::new(
        StatusCode::REQUEST_TIMEOUT,
        "the request body took too long to arrive",
    )
    .with_header(CONNECTION, HeaderValue::from_static("close"))
}

// The client sent nothing for too long, or too little over all.
pub(crate) struct TooSlow;

// A request body with the clocks of how long it has been waited for. They are its own, so they
// go on from one read to the next, and they run only while it is being waited for.
pub(crate) struct Timed {
    body: BodyDataStream,
    // Made when the client is first waited for.
    timer: Option<Pin<Box<Sleep>>>,
    since: Option<Instant>,
    // Waited since the client last sent something.
    silent: Duration,
    // How much longer it may be waited for in all, unless it sends more.
    in_hand: Duration,
}

impl Timed {
    pub(crate) fn new(body: Body) -> Self {
        Self {
            body: body.into_data_stream(),
            timer: None,
            since: None,
            silent: Duration::ZERO,
            in_hand: GRACE,
        }
    }

    // Stops the clocks. Whoever gives up a read before the body answers calls this.
    pub(crate) fn pause(&mut self) {
        if let Some(since) = self.since.take() {
            let spent = since.elapsed();
            self.silent += spent;
            self.in_hand = self.in_hand.saturating_sub(spent);
        }
    }

    pub(crate) fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Result<Bytes, axum::Error>>, TooSlow>> {
        self.pause();
        if let Poll::Ready(frame) = self.body.poll_next_unpin(cx) {
            // An empty frame is nothing that the client sent.
            if let Some(Ok(data)) = &frame
                && !data.is_empty()
            {
                self.silent = Duration::ZERO;
                let micros = (data.len() as u64).saturating_mul(1_000_000 / BYTES_PER_SECOND);
                let earned = Duration::from_micros(micros);
                self.in_hand = self.in_hand.saturating_add(earned).min(MOST_IN_HAND);
            }
            return Poll::Ready(Ok(frame));
        }
        let left = IDLE.saturating_sub(self.silent).min(self.in_hand);
        if left.is_zero() {
            return Poll::Ready(Err(TooSlow));
        }
        let now = Instant::now();
        let timer = self
            .timer
            .get_or_insert_with(|| Box::pin(sleep_until(now + left)));
        timer.as_mut().reset(now + left);
        if timer.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(TooSlow));
        }
        self.since = Some(now);
        Poll::Pending
    }
}

// What the watch on a request's body and the endpoint that takes the request tell each other.
#[derive(Clone, Default)]
pub(crate) struct Watch(Arc<Flags>);

#[derive(Default)]
struct Flags {
    released: AtomicBool,
    late: AtomicBool,
}

impl Watch {
    // An endpoint has clocks of its own, which stop while it is not reading.
    pub(crate) fn release(&self) {
        self.0.released.store(true, Ordering::Relaxed);
    }
}

// Puts the clocks above on the body of every request of `router`, for the routes that are not
// endpoints. Applying it twice changes nothing.
pub(crate) fn watch_bodies(router: Router, format: &ErrorFormat) -> Router {
    let format = format.clone();
    router.layer(layer_fn(move |mut route: Route| {
        let format = format.clone();
        tower::service_fn(move |mut request: Request| {
            // Most requests have no body to wait for.
            if request.body().is_end_stream() || request.extensions().get::<Watch>().is_some() {
                return Either::Left(route.call(request));
            }
            let watch = Watch::default();
            request.extensions_mut().insert(watch.clone());
            let flags = watch.0.clone();
            let format = format.clone();
            let response = route.call(request.map(|body| watched(body, flags)));
            Either::Right(async move {
                let response = response.await?;
                let status = response.status();
                let failed = status.is_client_error() || status.is_server_error();
                // What the route made of a read that failed says less than this does.
                if failed && watch.0.late.load(Ordering::Relaxed) {
                    return Ok(Reply::error(&format, &stalled()).into_response());
                }
                Ok(response)
            })
        })
    }))
}

fn watched(body: Body, flags: Arc<Flags>) -> Body {
    let mut timed = Timed::new(body);
    Body::from_stream(stream::poll_fn(move |cx| {
        if flags.released.load(Ordering::Relaxed) {
            return timed.body.poll_next_unpin(cx);
        }
        timed.poll(cx).map(|read| {
            read.unwrap_or_else(|TooSlow| {
                flags.late.store(true, Ordering::Relaxed);
                let error = "the request body took too long to arrive";
                Some(Err(axum::Error::new(error)))
            })
        })
    }))
}

fn declared_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
}

// Refuses a body that says it is too large before any of it is read.
pub(crate) fn check_length(headers: &HeaderMap, limit: usize) -> Result<(), ApiError> {
    if declared_length(headers).is_some_and(|length| length > limit as u64) {
        return Err(too_large(limit));
    }
    Ok(())
}

// The body of a call from another application, whose key has been seen.
#[cfg(feature = "remote")]
pub(crate) async fn read_remote(
    request: Request,
    limit: usize,
    arriving: &Arriving,
) -> Result<Bytes, ApiError> {
    let (parts, body) = request.into_parts();
    if let Some(watch) = parts.extensions.get::<Watch>() {
        watch.release();
    }
    read(body, &parts.headers, limit, arriving.body(Holder::Remote)).await
}

// The body as one buffer, however many pieces it arrives in.
pub(crate) async fn read(
    body: Body,
    headers: &HeaderMap,
    limit: usize,
    mut memory: Part<'_>,
) -> Result<Bytes, ApiError> {
    check_length(headers, limit)?;
    let announced = declared_length(headers).or_else(|| body.size_hint().upper());
    let announced = announced.and_then(|length| usize::try_from(length).ok());
    let announced = announced.map(|length| length.min(limit));
    let mut frames = Timed::new(body);
    // A body in one piece is not copied.
    let mut first = Bytes::new();
    let mut all = Vec::new();
    loop {
        let frame = match poll_fn(|cx| frames.poll(cx)).await {
            Ok(Some(Ok(frame))) => frame,
            Ok(Some(Err(error))) if exceeds_limit(&error) => return Err(too_large(limit)),
            Ok(Some(Err(_))) => {
                return Err(ApiError::bad_request("the request body could not be read"));
            }
            Ok(None) => break,
            Err(TooSlow) => return Err(stalled()),
        };
        if frame.is_empty() {
            continue;
        }
        let length = first.len() + all.len() + frame.len();
        if length > limit {
            return Err(too_large(limit));
        }
        memory.grow_to(length)?;
        if first.is_empty() && all.is_empty() {
            first = frame;
            continue;
        }
        reserve(&mut all, length, announced, limit);
        all.extend_from_slice(&std::mem::take(&mut first));
        all.extend_from_slice(&frame);
    }
    Ok(if all.is_empty() { first } else { all.into() })
}

// Room for `needed` bytes. What a client only announces is not taken until a quarter of it has
// arrived, and until then no more than that is, so that little is held twice when it moves.
fn reserve(all: &mut Vec<u8>, needed: usize, announced: Option<usize>, limit: usize) {
    if needed <= all.capacity() {
        return;
    }
    let doubled = needed.max(all.capacity().saturating_mul(2)).min(limit);
    let target = match announced {
        Some(announced) if needed <= announced && needed < announced / 4 => {
            doubled.min(announced / 4)
        }
        Some(announced) if needed <= announced => announced,
        _ => doubled,
    };
    all.reserve_exact(target - all.len());
}

pub(crate) fn exceeds_limit(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if error.is::<LengthLimitError>() {
            return true;
        }
        current = error.source();
    }
    false
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use axum::response::Response;
    use axum::routing::post;
    use tokio::time::{sleep, timeout};
    use tower::ServiceExt;

    use super::*;
    use hworks::prelude::*;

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
            c.post("/watched-upload").allow_anonymous();
        }

        async fn handle(&self, r: Files) -> Result<String> {
            let mut upload = r.upload;
            let mut all = Vec::new();
            if let Some(mut part) = upload.next_part().await? {
                // Gives up one read, and does something else for a long time.
                let asked = timeout(Duration::from_secs(10), part.chunk()).await;
                assert!(asked.is_err());
                sleep(Duration::from_secs(100)).await;
                while let Some(chunk) = part.chunk().await? {
                    all.extend_from_slice(&chunk);
                }
            }
            Ok(String::from_utf8_lossy(&all).into_owned())
        }
    }

    // An application's router with a route of its own, given the clocks twice.
    async fn router() -> Router {
        let app = App::new().without_discovery().endpoint::<Distracted>();
        let router = app.into_router().await.unwrap();
        let plain = Router::new().route("/plain", post(|body: String| async move { body }));
        let format = ErrorFormat::default();
        watch_bodies(watch_bodies(router.merge(plain), &format), &format)
    }

    // Sends each piece after its wait, and ends the body only if `end` says so.
    async fn send(path: &str, pieces: Vec<(u64, &'static str)>, end: bool) -> (Response, u64) {
        let router = router().await;
        let pieces = stream::iter(pieces).then(|(wait, piece)| async move {
            sleep(Duration::from_secs(wait)).await;
            Ok::<_, Infallible>(Bytes::from(piece))
        });
        let body = match end {
            true => Body::from_stream(pieces),
            false => Body::from_stream(pieces.chain(stream::pending())),
        };
        let request = Request::post(path)
            .header("content-type", "multipart/form-data; boundary=B")
            .body(body)
            .unwrap();
        let started = Instant::now();
        let response = timeout(Duration::from_secs(1000), router.oneshot(request));
        let response = response.await.expect("still waited for").unwrap();
        (response, started.elapsed().as_secs())
    }

    async fn text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), 4096).await;
        String::from_utf8(bytes.unwrap().to_vec()).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_client_of_any_route_is_let_go() {
        let (response, waited) = send("/plain", vec![(5, "a")], false).await;
        assert_eq!(response.status(), 408);
        assert_eq!(response.headers()["connection"], "close");
        // The 30 seconds it has in hand, five of them spent before it sent anything.
        assert_eq!(waited, 30);
        let (response, waited) = send("/plain", vec![(5, "a"), (20, "b")], true).await;
        assert_eq!((response.status().as_u16(), waited), (200, 25));
        assert_eq!(text(response).await, "ab");
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_client_is_answered_in_the_shape_of_the_application() {
        let app = App::new().error_body(|problem: Problem| problem.code);
        let format = ErrorFormat::of(app.assemble().model());
        let plain = Router::new().route("/plain", post(|body: String| async move { body }));
        let body = Body::from_stream(stream::pending::<Result<Bytes, Infallible>>());
        let request = Request::post("/plain").body(body).unwrap();

        let response = watch_bodies(plain, &format).oneshot(request).await.unwrap();

        assert_eq!(response.status(), 408);
        assert_eq!(response.headers()["connection"], "close");
        assert_eq!(text(response).await, r#""request_timeout""#);
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_frame_does_not_end_a_silence() {
        // Enough to be waited for 50 seconds in all, were it not silent for 30.
        let sent: &str = "a".repeat(10_000).leak();
        let pieces = vec![(0, sent), (10, ""), (10, "")];
        let (response, waited) = send("/plain", pieces, false).await;
        assert_eq!((response.status().as_u16(), waited), (408, 30));
    }

    #[tokio::test(start_paused = true)]
    async fn an_endpoint_keeps_the_only_clocks_on_its_body() {
        let part = "--B\r\nContent-Disposition: form-data; name=\"upload\"; filename=\"a\"\r\n\r\n";
        let pieces = vec![(0, part), (20, "abc"), (15, "\r\n--B--\r\n")];
        let (response, _) = send("/watched-upload", pieces, true).await;
        assert_eq!(response.status(), 200);
        assert_eq!(text(response).await, r#""abc""#);
        let (response, waited) = send("/watched-upload", vec![], false).await;
        assert_eq!((response.status().as_u16(), waited), (408, 30));
    }
}
