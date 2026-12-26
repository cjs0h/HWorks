// What is kept of a response, by idempotency or the output cache.

use std::panic::AssertUnwindSafe;
use std::time::Duration;

use axum::http::header::{CONNECTION, CONTENT_LENGTH};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum::response::Response;
use futures_util::FutureExt;
use http_body_util::BodyExt;
use tokio::time::{Instant, timeout_at};

use super::{Reply, Shaped};

// The longest a response body may give nothing while it is read to be stored, and the longest
// reading all of it may take.
const IDLE: Duration = Duration::from_secs(30);
const READ: Duration = Duration::from_secs(5 * 60);

// Marks a response that idempotency sent again.
pub(crate) const REPLAYED: &str = "idempotent-replayed";

// Not stored: headers about one message, cookies, which are credentials, and the replay mark.
const NOT_STORED: [&str; 13] = [
    "connection",
    "content-length",
    "date",
    REPLAYED,
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "set-cookie",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

pub(crate) fn kept_headers(headers: &HeaderMap) -> HeaderMap {
    let mut kept = headers.clone();
    let named: Vec<String> = kept
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|name| name.trim().to_owned())
        .collect();
    for name in named.iter().map(String::as_str).chain(NOT_STORED) {
        kept.remove(name);
    }
    kept
}

// Header names hold no `:` and values no line break.
pub(crate) fn write_headers(headers: &HeaderMap) -> Vec<u8> {
    let lines = headers
        .iter()
        .map(|(name, value)| [name.as_str().as_bytes(), b":", value.as_bytes(), b"\n"].concat());
    lines.collect::<Vec<_>>().concat()
}

pub(crate) fn read_headers(lines: &[u8]) -> Option<HeaderMap> {
    let mut headers = HeaderMap::new();
    for line in lines.split_inclusive(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\n")?;
        let colon = line.iter().position(|&byte| byte == b':')?;
        let (name, value) = line.split_at(colon);
        headers.append(
            HeaderName::from_bytes(name).ok()?,
            HeaderValue::from_bytes(&value[1..]).ok()?,
        );
    }
    Some(headers)
}

pub(crate) enum Unread {
    // More than is kept, or not read in time.
    NotKept(String),
    Broken(String),
}

// Reads the whole body: no more of it than `limit`, never long without getting more, and not
// for ever.
pub(crate) async fn read_whole(response: Response, limit: usize) -> Result<Reply, Unread> {
    let read = AssertUnwindSafe(read(response, limit)).catch_unwind().await;
    read.unwrap_or_else(|_| Err(Unread::Broken("reading it panicked".into())))
}

async fn read(response: Response, limit: usize) -> Result<Reply, Unread> {
    let (mut head, mut body) = response.into_parts();
    let end = Instant::now() + READ;
    let mut bytes = Vec::new();
    let mut idle = Instant::now() + IDLE;
    let too_slow = |idle: Instant| {
        Unread::NotKept(match idle < end {
            true => format!("it made no progress for {} seconds", IDLE.as_secs()),
            false => format!("it was not read in {} seconds", READ.as_secs()),
        })
    };
    loop {
        let deadline = idle.min(end);
        // Looked at here too, for a body that always has something, or nothing, to give.
        if Instant::now() >= deadline {
            return Err(too_slow(idle));
        }
        let frame = timeout_at(deadline, body.frame()).await;
        let Some(frame) = frame.map_err(|_| too_slow(idle))? else {
            break;
        };
        let frame = frame.map_err(|error| Unread::Broken(error.to_string()))?;
        let data = frame.into_data().unwrap_or_default();
        if data.is_empty() {
            // A body that always has nothing to give must not keep the thread.
            tokio::task::yield_now().await;
            continue;
        }
        if bytes.len() + data.len() > limit {
            return Err(Unread::NotKept(format!("it is longer than {limit} bytes")));
        }
        bytes.extend_from_slice(&data);
        idle = Instant::now() + IDLE;
    }
    let mut headers = head.headers;
    // The one sent is made from the bytes.
    headers.remove(CONTENT_LENGTH);
    let mut reply = Reply::new(head.status, headers, bytes);
    reply.problem = head.extensions.remove().map(|Shaped(problem)| problem);
    Ok(reply)
}
