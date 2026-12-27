use std::fmt;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, ready};

use axum::body::{Body, Bytes};
use axum::http::{StatusCode, header::CONTENT_DISPOSITION, header::CONTENT_TYPE};
use futures_util::future::poll_fn;
use futures_util::{Stream, StreamExt};
use multer::{Field, Multipart};
use percent_encoding::percent_decode;

use crate::errors::ApiError;
use crate::pipeline::{Timed, TooSlow, exceeds_limit, stalled, too_large};

const MAX_PARTS: usize = 1000;
const MAX_NAME: usize = 256;
const MAX_PART_HEADERS: usize = 8 * 1024;
// The most handed to the parser at once, and so the most it holds beyond what it asked for.
const PIECE: usize = 8 * 1024;

// The limits on the fields of a form, in either encoding. `count` includes this field.
pub(crate) fn check_field(count: usize, name: &str) -> Result<(), ApiError> {
    if count > MAX_PARTS {
        return Err(ApiError::bad_request(format!(
            "the form has more than {MAX_PARTS} fields"
        )));
    }
    if name.len() > MAX_NAME {
        return Err(ApiError::bad_request(format!(
            "a field name of the form is longer than {MAX_NAME} bytes"
        )));
    }
    Ok(())
}

#[derive(Default)]
struct Flow {
    need: AtomicBool,
    waiting: AtomicBool,
    fed: AtomicUsize,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Fault {
    TooLarge,
    TooSlow,
    Broken,
}

impl Fault {
    pub(super) fn error(self, limit: usize) -> ApiError {
        match self {
            Self::TooLarge => too_large(limit),
            Self::TooSlow => stalled(),
            Self::Broken => ApiError::bad_request("the request body could not be read"),
        }
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the request body could not be read")
    }
}

impl std::error::Error for Fault {}

// The body as it arrives, counted against the limit. It never gives a byte past the limit, so
// that nothing depends on how the client splits what it sends.
pub(super) struct Source {
    body: Timed,
    ended: bool,
    received: usize,
    limit: usize,
    over: bool,
}

// Shared with the guard that stops its clocks.
pub(super) type Shared = Arc<Mutex<Source>>;

impl Source {
    pub(super) fn shared(body: Body, limit: usize) -> Shared {
        Arc::new(Mutex::new(Self {
            body: Timed::new(body),
            ended: false,
            received: 0,
            limit,
            over: false,
        }))
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Bytes>, Fault>> {
        if self.over {
            return Poll::Ready(Err(Fault::TooLarge));
        }
        if self.ended {
            return Poll::Ready(Ok(None));
        }
        Poll::Ready(match ready!(self.body.poll(cx)) {
            Ok(Some(Ok(mut data))) => {
                let room = self.limit - self.received;
                if data.len() > room {
                    data.truncate(room);
                    self.over = true;
                }
                self.received += data.len();
                Ok(Some(data))
            }
            Ok(Some(Err(error))) if exceeds_limit(&error) => Err(Fault::TooLarge),
            Ok(Some(Err(_))) => Err(Fault::Broken),
            Ok(None) => {
                self.ended = true;
                Ok(None)
            }
            Err(TooSlow) => Err(Fault::TooSlow),
        })
    }
}

fn lock(source: &Mutex<Source>) -> MutexGuard<'_, Source> {
    source.lock().unwrap_or_else(PoisonError::into_inner)
}

// `None` at the end of the body. Whoever calls this holds a `Reading`.
pub(super) async fn next_piece(source: &Mutex<Source>) -> Result<Option<Bytes>, Fault> {
    poll_fn(|cx| lock(source).poll(cx)).await
}

// Left to itself the parser takes everything that is ready into memory, so it is given one
// piece at a time, and only when it cannot go on without one. That also keeps the end of the
// body out of a poll that brought data, which the parser can report as an incomplete body.
struct Feed {
    source: Shared,
    rest: Bytes,
    flow: Arc<Flow>,
}

impl Feed {
    // Takes what the client has ready, up to a piece. Small frames are joined, so that the
    // parser does not search the same bytes once for each of them.
    fn refill(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Fault>> {
        let mut source = lock(&self.source);
        let mut joined = Vec::new();
        while joined.len() < PIECE {
            let data = match source.poll(cx) {
                Poll::Ready(Ok(Some(data))) => data,
                Poll::Ready(Ok(None)) => break,
                // What came within the limit is read first.
                Poll::Ready(Err(Fault::TooLarge)) if !joined.is_empty() && source.over => break,
                Poll::Ready(Err(fault)) => return Poll::Ready(Err(fault)),
                Poll::Pending if joined.is_empty() => return Poll::Pending,
                Poll::Pending => break,
            };
            if joined.is_empty() && data.len() >= PIECE {
                self.rest = data;
                return Poll::Ready(Ok(()));
            }
            joined.extend_from_slice(&data);
        }
        if joined.is_empty() && source.over {
            return Poll::Ready(Err(Fault::TooLarge));
        }
        self.rest = joined.into();
        Poll::Ready(Ok(()))
    }
}

impl Stream for Feed {
    type Item = Result<Bytes, Fault>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if !self.flow.need.load(Relaxed) {
            return Poll::Pending;
        }
        if self.rest.is_empty() {
            match self.refill(cx) {
                Poll::Pending => {
                    self.flow.waiting.store(true, Relaxed);
                    return Poll::Pending;
                }
                Poll::Ready(Err(fault)) => return Poll::Ready(Some(Err(fault))),
                Poll::Ready(Ok(())) if self.rest.is_empty() => return Poll::Ready(None),
                Poll::Ready(Ok(())) => {}
            }
        }
        self.flow.need.store(false, Relaxed);
        let length = self.rest.len().min(PIECE);
        let piece = self.rest.split_to(length);
        self.flow.fed.fetch_add(piece.len(), Relaxed);
        Poll::Ready(Some(Ok(piece)))
    }
}

// Held for as long as a read lasts: however it ends, the clocks of the body stop with it.
pub(super) struct Reading(pub(super) Shared);

impl Drop for Reading {
    fn drop(&mut self) {
        lock(&self.0).body.pause();
    }
}

// Polls the parser, feeding it when it needs more. `None` when the parser took too much without
// getting anywhere.
async fn drive<T>(
    source: &Shared,
    flow: &Flow,
    most: usize,
    mut poll: impl FnMut(&mut Context<'_>) -> Poll<T>,
) -> Option<T> {
    let _reading = Reading(source.clone());
    flow.need.store(false, Relaxed);
    poll_fn(|cx| {
        loop {
            flow.waiting.store(false, Relaxed);
            if let Poll::Ready(value) = poll(cx) {
                return Poll::Ready(Some(value));
            }
            if flow.fed.load(Relaxed) > most {
                return Poll::Ready(None);
            }
            if flow.waiting.load(Relaxed) {
                return Poll::Pending;
            }
            flow.need.store(true, Relaxed);
        }
    })
    .await
}

pub(crate) struct Head {
    pub(crate) name: String,
    pub(crate) file_name: Option<String>,
    pub(crate) content_type: Option<String>,
}

// The parts of a multipart body, one at a time.
pub(crate) struct Reader {
    multipart: Multipart<'static>,
    field: Option<Field<'static>>,
    source: Shared,
    flow: Arc<Flow>,
    limit: usize,
    parts: usize,
    // A body that failed stays failed: it must not look like one that ended.
    failed: Option<(StatusCode, String)>,
}

impl Reader {
    pub(crate) fn new(body: Body, boundary: String, limit: usize) -> Self {
        let flow = Arc::new(Flow::default());
        let source = Source::shared(body, limit);
        let feed = Feed {
            source: source.clone(),
            rest: Bytes::new(),
            flow: flow.clone(),
        };
        Self {
            multipart: Multipart::new(feed, boundary),
            field: None,
            source,
            flow,
            limit,
            parts: 0,
            failed: None,
        }
    }

    // Skips whatever is left of the part before.
    pub(crate) async fn next(&mut self) -> Result<Option<Head>, ApiError> {
        while self.chunk().await?.is_some() {}
        let multipart = &mut self.multipart;
        let most = MAX_PART_HEADERS + PIECE;
        let found = drive(&self.source, &self.flow, most, |cx| {
            multipart.poll_next_field(cx)
        })
        .await;
        let field = match found {
            Some(Ok(Some(field))) => field,
            Some(Ok(None)) => {
                self.drain().await?;
                return Ok(None);
            }
            Some(Err(error)) => {
                let error = self.refusal(&error);
                return Err(self.fail(error));
            }
            None => return Err(self.fail(headers_too_large())),
        };
        self.flow.fed.store(0, Relaxed);
        self.parts += 1;
        let head = self.head(&field).map_err(|error| self.fail(error))?;
        self.field = Some(field);
        Ok(Some(head))
    }

    pub(crate) async fn chunk(&mut self) -> Result<Option<Bytes>, ApiError> {
        if let Some((status, detail)) = &self.failed {
            return Err(match *status {
                // With the header that closes the connection.
                StatusCode::REQUEST_TIMEOUT => stalled(),
                StatusCode::PAYLOAD_TOO_LARGE => too_large(self.limit),
                status => ApiError::new(status, detail.clone()),
            });
        }
        while let Some(field) = &mut self.field {
            // No chunk is too much for the parser.
            let chunk = drive(&self.source, &self.flow, usize::MAX, |cx| {
                field.poll_next_unpin(cx)
            })
            .await
            .flatten();
            self.flow.fed.store(0, Relaxed);
            match chunk {
                Some(Ok(chunk)) if chunk.is_empty() => {}
                Some(Ok(chunk)) => return Ok(Some(chunk)),
                Some(Err(error)) => {
                    let error = self.refusal(&error);
                    return Err(self.fail(error));
                }
                None => self.field = None,
            }
        }
        Ok(None)
    }

    // Reads what follows the last part, so that it counts against the limit however it was sent.
    async fn drain(&mut self) -> Result<(), ApiError> {
        let _reading = Reading(self.source.clone());
        loop {
            match next_piece(&self.source).await {
                Ok(Some(_)) => {}
                Ok(None) => return Ok(()),
                Err(fault) => return Err(self.fail(fault.error(self.limit))),
            }
        }
    }

    fn head(&self, field: &Field<'static>) -> Result<Head, ApiError> {
        let size: usize = field
            .headers()
            .iter()
            .map(|(name, value)| name.as_str().len() + value.len() + 4)
            .sum();
        if size > MAX_PART_HEADERS {
            return Err(headers_too_large());
        }
        // The parser's own reading of this header finds names inside quoted strings. Of two such
        // headers it keeps the last and shows no other.
        let disposition = field.headers().get(CONTENT_DISPOSITION);
        let Some(parameters) = parameters(disposition.map_or(b"", |v| v.as_bytes())) else {
            return Err(ApiError::bad_request(
                "a part of the form has an invalid Content-Disposition",
            ));
        };
        let Some(name) = parameters.name else {
            return Err(ApiError::bad_request("a part of the form has no name"));
        };
        let name = String::from_utf8(name)
            .map_err(|_| ApiError::bad_request("a field name of the form is not text"))?;
        check_field(self.parts, &name)?;
        // Either parameter makes the part a file, whatever can be made of its name.
        let file_name = parameters
            .file_name
            .map(|sent| String::from_utf8_lossy(&sent).into_owned())
            .or_else(|| parameters.extended.map(|sent| extended_value(&sent)));
        Ok(Head {
            name,
            file_name,
            content_type: field
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| std::str::from_utf8(value.as_bytes()).ok())
                .map(str::to_owned),
        })
    }

    fn refusal(&self, error: &multer::Error) -> ApiError {
        let multer::Error::StreamReadFailed(cause) = error else {
            return ApiError::bad_request("the multipart body is not valid");
        };
        let fault = cause.downcast_ref::<Fault>().copied();
        fault.unwrap_or(Fault::Broken).error(self.limit)
    }

    fn fail(&mut self, error: ApiError) -> ApiError {
        let detail = error.detail().unwrap_or_default().to_owned();
        self.failed = Some((error.status(), detail));
        error
    }
}

// The parameters of a Content-Disposition that matter here.
#[derive(Default)]
struct Parameters {
    name: Option<Vec<u8>>,
    file_name: Option<Vec<u8>>,
    // `filename*`.
    extended: Option<Vec<u8>>,
}

// `form-data; key=token; key="a \"quoted\" string"`. `None` for what can be read in two ways.
fn parameters(header: &[u8]) -> Option<Parameters> {
    let start = header.iter().position(|b| *b == b';');
    let mut rest = &header[start.unwrap_or(header.len())..];
    let mut found = Parameters::default();
    while let [b';', after @ ..] = rest {
        let after = after.trim_ascii_start();
        let end = after.iter().position(|b| matches!(b, b'=' | b';'));
        let (key, after) = after.split_at(end.unwrap_or(after.len()));
        rest = after;
        let mut value = Vec::new();
        if let [b'=', after @ ..] = rest {
            let after = after.trim_ascii_start();
            if let [b'"', quoted @ ..] = after {
                let mut at = 0;
                loop {
                    match (quoted.get(at)?, quoted.get(at + 1)) {
                        (b'"', _) => break,
                        // Browsers send other backslashes as they are.
                        (b'\\', Some(&next @ (b'"' | b'\\'))) => {
                            value.push(next);
                            at += 2;
                        }
                        (&byte, _) => {
                            value.push(byte);
                            at += 1;
                        }
                    }
                }
                rest = quoted[at + 1..].trim_ascii_start();
            } else {
                let end = after.iter().position(|b| *b == b';');
                let (token, after) = after.split_at(end.unwrap_or(after.len()));
                value = token.trim_ascii_end().to_vec();
                rest = after;
            }
        }
        let slot = match key.trim_ascii().to_ascii_lowercase().as_slice() {
            b"name" => &mut found.name,
            b"filename" => &mut found.file_name,
            b"filename*" => &mut found.extended,
            _ => continue,
        };
        if slot.replace(value).is_some() {
            return None;
        }
    }
    rest.is_empty().then_some(found)
}

// `charset'language'percent-encoded`.
fn extended_value(sent: &[u8]) -> String {
    let encoded = sent.splitn(3, |b| *b == b'\'').last().unwrap_or_default();
    percent_decode(encoded).decode_utf8_lossy().into_owned()
}

fn headers_too_large() -> ApiError {
    ApiError::bad_request(format!(
        "the headers of a part of the form are larger than {MAX_PART_HEADERS} bytes"
    ))
}

#[cfg(test)]
mod tests {
    use axum::http::header::CONNECTION;

    use super::*;
    use crate::errors::ErrorFormat;
    use crate::response::Reply;

    // Whichever of the errors a handler passes on.
    #[tokio::test]
    async fn every_read_past_the_limit_says_that_the_connection_ends() {
        let form = "--x\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n1\r\n--x--\r\n";
        let mut reader = Reader::new(Body::from(form), "x".to_owned(), 10);
        assert!(reader.next().await.is_err());
        for _ in 0..2 {
            let error = reader.chunk().await.unwrap_err();
            assert_eq!(error.status(), StatusCode::PAYLOAD_TOO_LARGE);
            assert_eq!(
                Reply::error(&ErrorFormat::default(), &error).headers()[CONNECTION],
                "close"
            );
        }
    }
}
