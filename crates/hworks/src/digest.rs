// What tells two requests apart, for idempotency and the output cache.

use aws_lc_rs::digest::{Context, SHA256};
use axum::extract::OriginalUri;
use axum::http::Uri;

use crate::auth::RequestHead;

// A SHA-256.
pub(crate) type Digest = [u8; 32];

// Each part goes in behind its length, so that different lists cannot hash alike.
pub(crate) fn digest<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> Digest {
    let mut context = Context::new(&SHA256);
    for part in parts {
        context.update(&(part.len() as u64).to_be_bytes());
        context.update(part);
    }
    let mut digest = Digest::default();
    digest.copy_from_slice(context.finish().as_ref());
    digest
}

// The URI the client sent and the one the request is bound from. A nested router takes its
// prefix off the second, and a layer in front may rewrite it, so what tells requests apart
// looks at both.
pub(crate) fn uris(head: &RequestHead) -> [&Uri; 2] {
    let original = head.extensions.get::<OriginalUri>();
    [
        original.map_or(&head.uri, |original| &original.0),
        &head.uri,
    ]
}

// The named headers as they were sent.
pub(crate) fn header_digest<'a>(
    head: &RequestHead,
    names: impl IntoIterator<Item = &'a str>,
) -> Digest {
    digest(names.into_iter().flat_map(|name| {
        let values = head.headers.get_all(name).iter();
        values.flat_map(move |value| [name.as_bytes(), value.as_bytes()])
    }))
}
