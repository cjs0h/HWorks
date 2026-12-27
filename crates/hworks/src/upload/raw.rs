use std::fmt;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, StatusCode};

use super::reader::{Fault, Source};
use super::{Reading, Shared, next_piece};
use crate::app::{App, Model};
use crate::binding::{FieldKind, essence, essence_of};
use crate::endpoint::{Config, Endpoint, EndpointMeta};
use crate::errors::ApiError;
use crate::pipeline::{Arriving, Holder, check_length};

/// The body of a request as the client sent it, handed over as it arrives.
///
/// It is the only field of the request that is read from the body: the others come from the
/// route, the query string, headers and claims. [`Config::accepts`] names the content types that
/// the endpoint takes, and [`Config::max_body`] the size.
pub struct RawBody {
    // Without parameters, in lower case.
    content_type: String,
    data: Data,
}

enum Data {
    Received(Received),
    Held(Option<Bytes>),
}

struct Received {
    source: Shared,
    limit: usize,
    // A body that failed stays failed: it must not look like one that ended.
    failed: Option<Fault>,
    memory: Memory,
}

// Where the bytes of a body are counted while it is collected.
pub(crate) struct Memory {
    pub(crate) arriving: Arc<Arriving>,
    pub(crate) holder: Holder,
}

impl RawBody {
    /// A body that is already in memory, for tests.
    pub fn new(content_type: impl AsRef<str>, bytes: impl Into<Bytes>) -> Self {
        Self {
            content_type: essence_of(content_type.as_ref()),
            data: Data::Held(Some(bytes.into())),
        }
    }

    pub(crate) fn received(
        accepts: Option<&Accepts>,
        headers: &HeaderMap,
        body: Body,
        limit: usize,
        memory: Memory,
    ) -> Result<Self, ApiError> {
        let content_type = essence(headers);
        if let Some(accepts) = accepts.filter(|accepts| !accepts.take(&content_type)) {
            return Err(accepts.refusal());
        }
        check_length(headers, limit)?;
        Ok(Self {
            content_type,
            data: Data::Received(Received {
                source: Source::shared(body, limit),
                limit,
                failed: None,
                memory,
            }),
        })
    }

    /// The content type the client gave, without parameters and in lower case: one that the
    /// endpoint accepts. Nothing vouches that the bytes are of that type.
    pub fn content_type(&self) -> &str {
        &self.content_type
    }

    /// The next bytes, `None` at the end. An error means that the body is not whole: what came
    /// before it is not all that the client meant to send.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, ApiError> {
        match &mut self.data {
            Data::Received(received) => received.chunk().await,
            Data::Held(bytes) => Ok(bytes.take().filter(|b| !b.is_empty())),
        }
    }

    /// All that is left of the body, held in memory. While it arrives it counts against
    /// `App::max_body_memory`, so a large body is better read with [`RawBody::chunk`].
    pub async fn bytes(mut self) -> Result<Bytes, ApiError> {
        let received = match &mut self.data {
            Data::Received(received) => received,
            Data::Held(bytes) => return Ok(bytes.take().unwrap_or_default()),
        };
        let arriving = received.memory.arriving.clone();
        let mut memory = arriving.body(received.memory.holder);
        // A body in one piece is not copied.
        let Some(first) = received.chunk().await? else {
            return Ok(Bytes::new());
        };
        memory.grow_to(first.len())?;
        let Some(second) = received.chunk().await? else {
            return Ok(first);
        };
        let mut all = Vec::from(first);
        let mut next = Some(second);
        while let Some(chunk) = next {
            memory.grow_to(all.len() + chunk.len())?;
            all.extend_from_slice(&chunk);
            next = received.chunk().await?;
        }
        Ok(all.into())
    }

    // What the test helper sends.
    pub(super) fn held(&self) -> Option<Bytes> {
        match &self.data {
            Data::Held(bytes) => Some(bytes.clone().unwrap_or_default()),
            Data::Received(_) => None,
        }
    }
}

impl Received {
    async fn chunk(&mut self) -> Result<Option<Bytes>, ApiError> {
        if let Some(fault) = self.failed {
            return Err(fault.error(self.limit));
        }
        let _reading = Reading(self.source.clone());
        loop {
            match next_piece(&self.source).await {
                Ok(Some(data)) if data.is_empty() => {}
                Ok(data) => return Ok(data),
                Err(fault) => {
                    self.failed = Some(fault);
                    return Err(fault.error(self.limit));
                }
            }
        }
    }
}

impl fmt::Debug for RawBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawBody")
            .field("content_type", &self.content_type)
            .finish_non_exhaustive()
    }
}

// The content types of an endpoint with a raw body, as `c.accepts` was given them.
#[derive(Clone, Debug)]
pub(crate) struct Accepts(Vec<String>);

impl Accepts {
    pub(crate) fn types(&self) -> &[String] {
        &self.0
    }

    fn take(&self, sent: &str) -> bool {
        let Some((kind, _)) = sent.split_once('/').filter(|_| is_type(sent)) else {
            return false;
        };
        self.0.iter().any(|accepted| {
            accepted == "*/*"
                || accepted == sent
                || accepted.strip_suffix("/*").is_some_and(|all| all == kind)
        })
    }

    fn refusal(&self) -> ApiError {
        let detail = match self.0.as_slice() {
            all if all.iter().any(|accepted| accepted == "*/*") => {
                "say what the body is in Content-Type, such as application/octet-stream".to_owned()
            }
            [first @ .., last] if !first.is_empty() => {
                format!("send the body as {} or {last}", first.join(", "))
            }
            all => format!("send the body as {}", all.concat()),
        };
        ApiError::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, detail)
    }
}

// `type/subtype` as RFC 9110 has them, without parameters.
fn is_type(text: &str) -> bool {
    let token = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'+-.^_`|~".contains(&b))
    };
    matches!(text.split_once('/'), Some((kind, sub)) if token(kind) && token(sub))
}

fn is_range(text: &str) -> bool {
    text == "*/*"
        || text
            .strip_suffix("/*")
            .is_some_and(|kind| is_type(&format!("{kind}/a")))
}

impl<E: Endpoint> Config<E> {
    /// The content types that the endpoint takes for its [`RawBody`], such as `"image/png"`. A
    /// range takes more: `"image/*"`, or `"*/*"` for every type. Any other body, and one without
    /// a content type, is answered with 415 before any of it is read.
    pub fn accepts<S: Into<String>>(
        &mut self,
        content_types: impl IntoIterator<Item = S>,
    ) -> &mut Self {
        let mut accepted: Vec<String> = Vec::new();
        for content_type in content_types {
            let content_type = content_type.into().to_ascii_lowercase();
            if !accepted.contains(&content_type) {
                accepted.push(content_type);
            }
        }
        self.extensions_mut().insert(Accepts(accepted));
        self
    }
}

pub(crate) fn accepted(endpoint: &EndpointMeta) -> Option<&Accepts> {
    endpoint.extensions.get()
}

pub(crate) fn is_raw(endpoint: &EndpointMeta) -> bool {
    let mut fields = endpoint.request.fields.iter();
    fields.any(|field| field.kind == FieldKind::Raw)
}

fn check(model: &Model, problems: &mut Vec<String>) {
    for endpoint in model.endpoints() {
        let name = &endpoint.name;
        let example = "c.accepts([\"image/png\", \"image/jpeg\"]), or c.accepts([\"*/*\"]) for any";
        match (is_raw(endpoint), accepted(endpoint)) {
            (true, None) => problems.push(format!(
                "`{name}` takes a `RawBody` and does not say of which content types: add {example}"
            )),
            (false, Some(_)) => problems.push(format!(
                "`{name}` calls accepts, which is for a `RawBody`, and its request has none: \
                 remove c.accepts, or take the body as a `RawBody`"
            )),
            (true, Some(Accepts(types))) if types.is_empty() => problems.push(format!(
                "`{name}` calls accepts with no content type, so it would refuse every body: use \
                 {example}"
            )),
            (true, Some(Accepts(types))) => {
                for text in types.iter().filter(|t| !is_type(t) && !is_range(t)) {
                    problems.push(format!(
                        "`{name}` accepts {text:?}, which is not a content type: write \
                         \"type/subtype\" without parameters, \"type/*\" or \"*/*\""
                    ));
                }
            }
            (false, None) => {}
        }
    }
}

pub(crate) fn install(app: App) -> App {
    app.check(check)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_content_type_is_taken_by_its_name_or_its_range() {
        let accepts = |types: &[&str]| Accepts(types.iter().map(|t| (*t).to_owned()).collect());
        for (types, sent, taken) in [
            (&["image/png"][..], "image/png", true),
            (&["image/png"], "image/pngx", false),
            (&["image/png"], "", false),
            (&["image/*"], "image/webp", true),
            (&["image/*"], "imagex/webp", false),
            (&["image/*"], "image/", false),
            (&["image/*"], "image", false),
            (&["*/*"], "a/b", true),
            (&["*/*"], "", false),
            (&["*/*"], "a/b/c", false),
            (&["text/csv", "audio/*"], "audio/mp4", true),
            (&[], "a/b", false),
        ] {
            assert_eq!(accepts(types).take(sent), taken, "{types:?} {sent:?}");
        }
    }

    #[test]
    fn only_types_and_ranges_can_be_accepted() {
        for text in ["image/png", "application/vnd.a+json", "image/*", "*/*"] {
            assert!(is_type(text) || is_range(text), "{text}");
        }
        for text in [
            "",
            "*",
            "image",
            "image/png; q=1",
            "*/png",
            "a/b/c",
            "/*",
            "image/p*",
        ] {
            assert!(!is_type(text) && !is_range(text), "{text}");
        }
    }
}
