// What travels between two applications: JSON over HTTP, and newline-delimited JSON for what
// comes in parts.

use std::time::Duration;

use axum::http::HeaderName;
use serde::{Deserialize, Serialize};
use serde_json::error::Category;

use crate::bus::JsonText;
use crate::errors::Problem;

pub(super) const PREFIX: &str = "/_hworks/remote";
pub(super) const COMMANDS: &str = "/_hworks/remote/commands/";
pub(super) const STREAMS: &str = "/_hworks/remote/streams/";
// A command that waited in a job queue, whose answer may take as long as its handler does.
pub(super) const QUEUED: &str = "/_hworks/remote/queued/";
pub(super) const CLAIM: &str = "/_hworks/remote/events/claim";
pub(super) const RENEW: &str = "/_hworks/remote/events/renew";
pub(super) const CONFIRM: &str = "/_hworks/remote/events/confirm";

// Marks an answer the remote routes themselves gave, so that nothing else is taken for one.
pub(super) const MARK: HeaderName = HeaderName::from_static("hworks-remote");
// How deep the call was nested where it was made, so that one bouncing between applications
// ends as it would inside one.
pub(super) const DEPTH: HeaderName = HeaderName::from_static("hworks-depth");
// Marks a failure that the bus refused and logged, so that the caller does not log each one.
pub(super) const REFUSED: HeaderName = HeaderName::from_static("hworks-refused");
pub(super) const NDJSON: &str = "application/x-ndjson";

// The most events one claim hands out.
pub(super) const BATCH: usize = 16;
// The longest a claim waits for an event.
pub(super) const MAX_WAIT: Duration = Duration::from_secs(20);
// An answer that comes in parts sends an empty line this often while it has nothing to send.
pub(super) const KEEP_ALIVE: Duration = Duration::from_secs(1);
// What a line of a stream or a claim holds besides the value in it.
pub(super) const ENVELOPE: usize = 1024;

// A line of a streaming or queued command's answer: `{"item":..}`, `"end"`, `"refused"` or
// `{"error":{..}}`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Frame {
    Item(JsonText),
    End,
    Refused,
    Error(Problem),
}

#[derive(Serialize, Deserialize)]
pub(super) struct Claim {
    pub(super) subscriber: String,
    pub(super) events: Vec<String>,
    pub(super) max: usize,
    pub(super) wait_ms: u64,
}

// A line of a claim's answer.
#[derive(Serialize, Deserialize)]
pub(super) struct Delivery {
    pub(super) id: i64,
    pub(super) claim: String,
    pub(super) event: String,
    pub(super) lease_ms: u64,
    // How deep the call that published it was nested. A server that says nothing means 0.
    #[serde(default)]
    pub(super) depth: u32,
    pub(super) payload: JsonText,
}

// Renews or confirms one claimed event.
#[derive(Serialize, Deserialize)]
pub(super) struct Ticket {
    pub(super) subscriber: String,
    pub(super) id: i64,
    pub(super) claim: String,
}

// Whether a renewal or a confirmation changed anything.
#[derive(Serialize, Deserialize)]
pub(super) struct Done {
    pub(super) done: bool,
}

pub(super) fn line(value: &impl Serialize) -> Vec<u8> {
    // Only values that are already JSON, numbers and text are written here.
    let mut line = serde_json::to_vec(value).unwrap_or_default();
    // JSON that another application wrote may have some, and only between values.
    for byte in line.iter_mut().filter(|byte| **byte == b'\n') {
        *byte = b' ';
    }
    line.push(b'\n');
    line
}

// What is wrong with JSON: of which kind the error is, and where. serde_json's own text is left
// out, since it quotes values, which may hold anything.
pub(super) fn wrong(error: &serde_json::Error) -> String {
    let kind = match error.classify() {
        Category::Syntax => "a syntax error",
        Category::Data => "a value that does not fit",
        Category::Eof => "an end too soon",
        Category::Io => "a failed read",
    };
    format!("{kind} at line {} column {}", error.line(), error.column())
}

pub(super) fn unreadable(what: &str, error: &serde_json::Error) -> String {
    format!("{what} cannot be read: {}", wrong(error))
}

// The most of a text from the other application, or about what it sent, that is passed on.
const LONGEST_TEXT: usize = 2048;
// The most that the field errors of a problem from there may take.
const LARGEST_ERRORS: usize = 64 * 1024;

// `text` at a length that a log takes.
pub(super) fn bounded(mut text: String) -> String {
    if text.len() > LONGEST_TEXT {
        text.truncate(text.floor_char_boundary(LONGEST_TEXT));
        text.push_str("...");
    }
    text
}

// A problem from the other application as it is passed on: it can end up in a log.
pub(super) fn bounded_problem(mut problem: Problem) -> Problem {
    problem.detail = problem.detail.map(bounded);
    problem.code = bounded(problem.code);
    let mut left = LARGEST_ERRORS;
    problem.errors.retain(|field, messages| {
        let size = field.len() + messages.iter().map(|one| one.len() + 1).sum::<usize>();
        let fits = size <= left;
        left -= if fits { size } else { 0 };
        fits
    });
    problem
}

// The longest command or event name.
pub(super) const NAME_LIMIT: usize = 200;

// A name as it goes into a log line: a caller may send any length of it.
pub(super) fn cut(name: &str) -> &str {
    name.char_indices()
        .nth(64)
        .map_or(name, |(end, _)| &name[..end])
}

// A command or event name that may go into a path, a log line and a stored list.
pub(super) fn name_ok(name: &str) -> bool {
    (1..=NAME_LIMIT).contains(&name.len())
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-:".contains(&b))
}

pub(super) fn subscriber_ok(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub(super) fn key_problem(key: &str) -> Option<&'static str> {
    if key.len() < 32 {
        Some(
            "is shorter than 32 bytes: use a random value, such as the output of `openssl rand \
             -hex 32`",
        )
    } else if !key.bytes().all(|b| b.is_ascii_graphic()) {
        Some("may only hold printable ASCII without spaces, as in the output of `openssl rand`")
    } else {
        None
    }
}

// The address as paths are added to it.
pub(super) fn base_url(url: &str) -> Result<reqwest::Url, &'static str> {
    const WHY: &str = "must be an http:// or https:// address without a user name, password, \
                       query or fragment, such as \"http://orders:3000\"";
    let url = reqwest::Url::parse(url).map_err(|_| WHY)?;
    let plain = matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    plain.then_some(url).ok_or(WHY)
}
