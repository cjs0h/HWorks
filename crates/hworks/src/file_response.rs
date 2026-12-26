use std::borrow::Cow;
use std::fmt::Write as _;
use std::fs::{File, Metadata};
use std::io::{self, Read, Seek, SeekFrom};
use std::mem;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::http::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    IF_MATCH, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE, IF_UNMODIFIED_SINCE, LAST_MODIFIED,
    RANGE, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use futures_util::{StreamExt, TryStream, stream};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use tokio::task::spawn_blocking;

use crate::auth::RequestHead;
use crate::endpoint::EndpointMeta;
use crate::errors::{ApiError, BoxError};
use crate::log;
use crate::response::{Reply, Respond, ResponseDoc};

const CHUNK: u64 = 64 * 1024;
// The longest file name most file systems take.
const NAME_LIMIT: usize = 255;
// The first second `Last-Modified` cannot express.
const YEAR_10000: u64 = 253_402_300_800;
// How old a change must be before its date, which counts whole seconds, can resume a download.
const SETTLED: Duration = Duration::from_secs(2);

// The characters RFC 8187 lets `filename*` carry unencoded.
const ENCODED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'!')
    .remove(b'#')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b'-')
    .remove(b'.')
    .remove(b'^')
    .remove(b'_')
    .remove(b'`')
    .remove(b'|')
    .remove(b'~');

pub struct FileResponse {
    source: Source,
    disposition: Option<HeaderValue>,
}

enum Source {
    Path(PathBuf),
    // A folder of the application's, and a name that came from a client.
    InDir(PathBuf, PathBuf),
    Bytes(Bytes, String),
    Stream(Body, String),
    // Everything that decides the status has been settled.
    Ready(Reply),
}

impl FileResponse {
    // For a path the application chose itself.
    pub fn path(path: impl Into<PathBuf>) -> Self {
        Self::from(Source::Path(path.into()))
    }

    // For a name that came from a client: it cannot lead out of `dir`, not even by a link.
    // A link inside `dir` is followed only if its target is written relative to it.
    pub fn in_dir(dir: impl Into<PathBuf>, name: impl Into<PathBuf>) -> Self {
        Self::from(Source::InDir(dir.into(), name.into()))
    }

    pub fn bytes(bytes: impl Into<Bytes>, content_type: impl Into<String>) -> Self {
        Self::from(Source::Bytes(bytes.into(), content_type.into()))
    }

    pub fn stream<S>(stream: S, content_type: impl Into<String>) -> Self
    where
        S: TryStream + Send + 'static,
        S::Ok: Into<Bytes>,
        S::Error: Into<BoxError>,
    {
        Self::from(Source::Stream(
            Body::from_stream(stream),
            content_type.into(),
        ))
    }

    pub fn download_as(mut self, name: impl Into<String>) -> Self {
        self.disposition = Some(attachment(&name.into()));
        self
    }

    fn from(source: Source) -> Self {
        Self {
            source,
            disposition: None,
        }
    }
}

impl Respond for FileResponse {
    type Body = ();

    fn doc() -> ResponseDoc {
        ResponseDoc {
            status: StatusCode::OK,
            content_type: Some("application/octet-stream"),
            schema: Some(|_| schemars::json_schema!({ "type": "string", "format": "binary" })),
            headers: Vec::new(),
            storable: false,
        }
    }

    fn status(&self) -> StatusCode {
        match &self.source {
            Source::Ready(reply) => reply.status(),
            _ => StatusCode::OK,
        }
    }

    async fn prepare(&mut self, head: &RequestHead) -> Result<(), ApiError> {
        let source = mem::replace(
            &mut self.source,
            Source::Ready(Reply::empty(StatusCode::OK)),
        );
        self.source = Source::Ready(settle(source, head).await?);
        Ok(())
    }

    async fn respond(self, head: &RequestHead) -> Result<Reply, ApiError> {
        // A post-processor may have put a response here that was never prepared.
        let mut reply = settle(self.source, head).await?;
        if let Some(disposition) = self.disposition
            && reply.status() != StatusCode::NOT_MODIFIED
        {
            reply.headers_mut().insert(CONTENT_DISPOSITION, disposition);
        }
        Ok(reply)
    }
}

async fn settle(source: Source, head: &RequestHead) -> Result<Reply, ApiError> {
    match source {
        Source::Path(path) => {
            if path.components().any(|part| part == Component::ParentDir) {
                log::warn(
                    "not serving a file: the path of a file response may not contain `..`. For a \
                     name out of a request use FileResponse::in_dir",
                );
                return Err(ApiError::not_found());
            }
            let content_type = content_type_of(&path);
            let (file, metadata) = blocking(move || open(&path)).await?;
            send(file, &metadata, content_type, head)
        }
        Source::InDir(dir, name) => {
            let content_type = content_type_of(&name);
            // Without the name, which may be of any length and out of the body of a request.
            let refused = format!(
                "not serving a file from `{}`: the name asked for leads to none that can be read",
                dir.display()
            );
            let (file, metadata) = blocking(move || open_in(&dir, &name))
                .await
                .inspect_err(|_| log::warn(&refused))?;
            send(file, &metadata, content_type, head)
        }
        Source::Bytes(bytes, content_type) => {
            let headers = typed(value(content_type)?);
            Ok(Reply::new(StatusCode::OK, headers, bytes))
        }
        Source::Stream(body, content_type) => {
            let headers = typed(value(content_type)?);
            Ok(Reply::stream(StatusCode::OK, headers, watched(body, head)))
        }
        Source::Ready(reply) => Ok(reply),
    }
}

fn typed(content_type: HeaderValue) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(CONTENT_TYPE, content_type);
    headers
}

fn content_type_of(path: &Path) -> HeaderValue {
    let guess = mime_guess::from_path(path).first_raw();
    HeaderValue::from_static(guess.unwrap_or("application/octet-stream"))
}

fn value(text: String) -> Result<HeaderValue, ApiError> {
    HeaderValue::try_from(text).map_err(ApiError::internal)
}

fn attachment(name: &str) -> HeaderValue {
    let name = capped(name);
    let plain: String = name
        .chars()
        .map(|c| match c {
            '"' | '\\' => '_',
            ' '..='~' => c,
            _ => '_',
        })
        .collect();
    let mut text = format!("attachment; filename=\"{plain}\"");
    if plain != name {
        let encoded = utf8_percent_encode(&name, ENCODED);
        // Writing to a `String` cannot fail.
        let _ = write!(text, "; filename*=UTF-8''{encoded}");
    }
    // Only printable ASCII is left, which a header always takes.
    HeaderValue::try_from(text).unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

// Shortens a name before its extension.
fn capped(name: &str) -> Cow<'_, str> {
    if name.len() <= NAME_LIMIT {
        return Cow::Borrowed(name);
    }
    let extension = name
        .rfind('.')
        .map(|at| &name[at..])
        .filter(|extension| extension.len() < NAME_LIMIT)
        .unwrap_or_default();
    let stem = name.floor_char_boundary(NAME_LIMIT - extension.len());
    Cow::Owned(format!("{}{extension}", &name[..stem]))
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    spawn_blocking(work)
        .await
        .map_err(ApiError::internal)?
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound
            | io::ErrorKind::NotADirectory
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::InvalidFilename => ApiError::not_found(),
            // How `cap-std` refuses a way out of its folder: an error that is not the system's.
            io::ErrorKind::PermissionDenied if error.raw_os_error().is_none() => {
                ApiError::not_found()
            }
            // Links that go round in a circle lead nowhere either.
            _ if is_link_loop(&error) => ApiError::not_found(),
            _ => ApiError::internal(error),
        })
}

// By code, as the standard library's kind for this is not stable.
fn is_link_loop(error: &io::Error) -> bool {
    #[cfg(unix)]
    let codes = [libc::ELOOP];
    // `ERROR_TOO_MANY_LINKS`, which `cap-std` gives, and `ERROR_CANT_RESOLVE_FILENAME`.
    #[cfg(not(unix))]
    let codes = [1142, 1921];
    error
        .raw_os_error()
        .is_some_and(|code| codes.contains(&code))
}

// Only a regular file: a directory is not a file, and a device may act on being opened.
fn open(path: &Path) -> io::Result<(File, Metadata)> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(io::ErrorKind::NotFound.into());
    }
    open_file(path)
}

// The same for a name from a client. Each step, links included, is resolved beneath `dir` by the
// call that takes it, so nothing that changes meanwhile leads out.
fn open_in(dir: &Path, name: &Path) -> io::Result<(File, Metadata)> {
    let plain = !name.as_os_str().is_empty()
        && !name.as_os_str().as_encoded_bytes().contains(&0)
        && name
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
    if !plain {
        return Err(io::ErrorKind::NotFound.into());
    }
    let dir = Dir::open_ambient_dir(dir, ambient_authority())?;
    if !dir.metadata(name)?.is_file() {
        return Err(io::ErrorKind::NotFound.into());
    }
    open_beneath(&dir, name)
}

// A pipe put in a file's place would make either open wait for a writer, hence `O_NONBLOCK`.
fn open_file(path: &Path) -> io::Result<(File, Metadata)> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    regular(options.open(path)?)
}

fn open_beneath(dir: &Dir, name: &Path) -> io::Result<(File, Metadata)> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    regular(dir.open_with(name, &options)?.into_std())
}

// Checks what was opened, which need not be what was looked at before.
fn regular(file: File) -> io::Result<(File, Metadata)> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::NotFound.into());
    }
    Ok((file, metadata))
}

// What a file system's time for a file says about which version it is.
struct Validators {
    tag: String,
    date: String,
    modified: SystemTime,
    // `modified` to the whole second, which is all that `date` and the request headers say.
    second: SystemTime,
}

// None when the file system gives no time that `Last-Modified` can express.
fn validators(metadata: &Metadata) -> Option<Validators> {
    let modified = metadata.modified().ok()?;
    let since = modified.duration_since(UNIX_EPOCH).ok()?;
    if since.as_secs() >= YEAR_10000 {
        return None;
    }
    let tag = format!(
        "\"{:x}-{:x}.{:x}\"",
        metadata.len(),
        since.as_secs(),
        since.subsec_nanos()
    );
    Some(Validators {
        tag,
        date: httpdate::fmt_http_date(modified),
        modified,
        second: UNIX_EPOCH + Duration::from_secs(since.as_secs()),
    })
}

// The preconditions of RFC 9110, section 13.2.2, in its order, up to `If-Range`, which
// `requested` answers. For `GET` and `HEAD` only: any other method has already done its work.
fn unmet(head: &RequestHead, validators: Option<&Validators>) -> Option<StatusCode> {
    if head.method != Method::GET && head.method != Method::HEAD {
        return None;
    }
    let tag = validators.map(|found| found.tag.as_bytes());
    let second = validators.map(|found| found.second);
    let date = |name: HeaderName| {
        let mut values = head.headers.get_all(name).iter();
        let (Some(value), None) = (values.next(), values.next()) else {
            return None;
        };
        httpdate::parse_http_date(value.to_str().ok()?).ok()
    };
    if head.headers.contains_key(IF_MATCH) {
        // Only a strong tag matches.
        if !listed(&head.headers, IF_MATCH, |other| Some(other) == tag) {
            return Some(StatusCode::PRECONDITION_FAILED);
        }
    } else if let (Some(second), Some(limit)) = (second, date(IF_UNMODIFIED_SINCE))
        && second > limit
    {
        return Some(StatusCode::PRECONDITION_FAILED);
    }
    if head.headers.contains_key(IF_NONE_MATCH) {
        let same = |other: &[u8]| Some(other.strip_prefix(b"W/").unwrap_or(other)) == tag;
        if listed(&head.headers, IF_NONE_MATCH, same) {
            return Some(StatusCode::NOT_MODIFIED);
        }
    } else if let (Some(second), Some(since)) = (second, date(IF_MODIFIED_SINCE))
        && second <= since
    {
        return Some(StatusCode::NOT_MODIFIED);
    }
    None
}

// Whether a list of entity tags holds `*` or one that `matches`.
fn listed(headers: &HeaderMap, name: HeaderName, matches: impl Fn(&[u8]) -> bool) -> bool {
    headers
        .get_all(name)
        .iter()
        .flat_map(|value| {
            // A comma inside the quotes of a tag does not end it.
            let mut quoted = false;
            value.as_bytes().split(move |&byte| {
                quoted ^= byte == b'"';
                byte == b',' && !quoted
            })
        })
        .map(<[u8]>::trim_ascii)
        .any(|other| other == b"*" || matches(other))
}

fn send(
    mut file: File,
    metadata: &Metadata,
    content_type: HeaderValue,
    head: &RequestHead,
) -> Result<Reply, ApiError> {
    let length = metadata.len();
    let validators = validators(metadata);
    let unmet = unmet(head, validators.as_ref());
    if unmet == Some(StatusCode::PRECONDITION_FAILED) {
        return Err(ApiError::new(
            StatusCode::PRECONDITION_FAILED,
            "the file does not meet the request's precondition",
        ));
    }
    let mut headers = typed(content_type);
    if let Some(found) = &validators {
        headers.insert(ETAG, value(found.tag.clone())?);
        headers.insert(LAST_MODIFIED, value(found.date.clone())?);
    }
    if unmet == Some(StatusCode::NOT_MODIFIED) {
        headers.remove(CONTENT_TYPE);
        // To `HEAD` the server would otherwise claim a length of zero. To `GET` it sends none.
        headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
        return Ok(Reply::new(StatusCode::NOT_MODIFIED, headers, Bytes::new()));
    }
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    let (status, start, count) = match requested(head, length, validators.as_ref()) {
        Span::Whole => (StatusCode::OK, 0, length),
        Span::Part(first, last) => {
            let range = value(format!("bytes {first}-{last}/{length}"))?;
            headers.insert(CONTENT_RANGE, range);
            (StatusCode::PARTIAL_CONTENT, first, last - first + 1)
        }
        Span::Outside => {
            let error = ApiError::new(
                StatusCode::RANGE_NOT_SATISFIABLE,
                "the requested range is outside the file",
            );
            return Err(error.with_header(CONTENT_RANGE, value(format!("bytes */{length}"))?));
        }
    };
    if start > 0 {
        file.seek(SeekFrom::Start(start))?;
    }
    headers.insert(CONTENT_LENGTH, HeaderValue::from(count));
    let body = watched(read(file, count), head);
    Ok(Reply::stream(status, headers, body))
}

fn read(file: File, count: u64) -> Body {
    Body::from_stream(stream::try_unfold(
        (file, count),
        |(mut file, left)| async move {
            if left == 0 {
                return Ok(None);
            }
            spawn_blocking(move || {
                let mut chunk = vec![0; left.min(CHUNK) as usize];
                let read = file.read(&mut chunk)?;
                if read == 0 {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                chunk.truncate(read);
                Ok(Some((Bytes::from(chunk), (file, left - read as u64))))
            })
            .await
            .map_err(io::Error::other)?
        },
    ))
}

// A body that breaks off is otherwise noticed by nobody but the client.
fn watched(body: Body, head: &RequestHead) -> Body {
    let endpoint = head.extensions.get::<Arc<EndpointMeta>>().map_or_else(
        || head.uri.path().to_owned(),
        |endpoint| endpoint.name.clone(),
    );
    let mut sent = 0;
    Body::from_stream(body.into_data_stream().inspect(move |chunk| match chunk {
        Ok(chunk) => sent += chunk.len() as u64,
        Err(error) => {
            let why = crate::bus::json_fault_in(error)
                .map_or_else(|| error.to_string(), |fault| format!("JSON {fault}"));
            log::warn(&format!(
                "the response of `{endpoint}` broke off after {sent} bytes: {why}"
            ));
        }
    }))
}

#[derive(Debug, PartialEq)]
enum Span {
    Whole,
    // First and last byte, both included.
    Part(u64, u64),
    Outside,
}

// At most one range is served. Anything else, a list included, gets the whole file.
fn requested(head: &RequestHead, length: u64, validators: Option<&Validators>) -> Span {
    if head.method != Method::GET {
        return Span::Whole;
    }
    // `If-Range` asks for a part only of a file that is unchanged.
    if let Some(condition) = head.headers.get(IF_RANGE)
        && !validators.is_some_and(|found| {
            let settled = || found.modified.elapsed().is_ok_and(|age| age >= SETTLED);
            *condition == found.tag || (*condition == found.date && settled())
        })
    {
        return Span::Whole;
    }
    let mut values = head.headers.get_all(RANGE).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return Span::Whole;
    };
    let Some((unit, range)) = value.to_str().ok().and_then(|v| v.split_once('=')) else {
        return Span::Whole;
    };
    if !unit.eq_ignore_ascii_case("bytes") || range.contains(',') {
        return Span::Whole;
    }
    let Some((first, last)) = range.trim().split_once('-') else {
        return Span::Whole;
    };
    let number = |text: &str| {
        let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| text.parse::<u64>().unwrap_or(u64::MAX))
    };
    match (number(first), number(last)) {
        (None, Some(suffix)) if first.is_empty() => {
            if suffix == 0 || length == 0 {
                Span::Outside
            } else {
                Span::Part(length.saturating_sub(suffix), length - 1)
            }
        }
        (Some(start), end) if last.is_empty() || end.is_some_and(|end| end >= start) => {
            if start >= length {
                Span::Outside
            } else {
                Span::Part(start, end.unwrap_or(u64::MAX).min(length - 1))
            }
        }
        _ => Span::Whole,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::mpsc;

    use super::*;

    // The check before the open can be overtaken by a swap, so the open checks for itself.
    #[test]
    fn what_was_opened_is_checked_again() {
        for path in ["/dev/null", "/"] {
            let error = open_file(Path::new(path)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound, "{path}");
        }
    }

    #[test]
    fn opening_a_pipe_put_in_a_files_place_does_not_wait() {
        let folder = std::env::temp_dir();
        let name = format!("hworks-pipe-{}", std::process::id());
        let path = folder.join(&name);
        let _ = std::fs::remove_file(&path);
        let mode = rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR;
        rustix::fs::mkfifoat(rustix::fs::CWD, &path, mode).unwrap();
        let (done, results) = mpsc::channel();
        let pipe = path.clone();
        std::thread::spawn(move || {
            let dir = Dir::open_ambient_dir(folder, ambient_authority()).unwrap();
            done.send(open_file(&pipe).map(|_| ())).unwrap();
            done.send(open_beneath(&dir, Path::new(&name)).map(|_| ()))
                .unwrap();
        });
        let outcomes = [(); 2].map(|()| results.recv_timeout(Duration::from_secs(5)));
        std::fs::remove_file(&path).unwrap();
        for outcome in outcomes {
            let outcome = outcome.expect("the open waited for a writer");
            assert_eq!(outcome.unwrap_err().kind(), io::ErrorKind::NotFound);
        }
    }
}
