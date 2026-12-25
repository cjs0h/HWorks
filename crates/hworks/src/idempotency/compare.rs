use std::convert::Infallible;

use aws_lc_rs::constant_time::verify_slices_are_equal;
use axum::body::Bytes;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use futures_util::stream;

use crate::auth::RequestHead;
use crate::binding::{FieldInfo, FieldSource};
pub(crate) use crate::digest::{Digest, digest};
use crate::digest::{header_digest, uris};

pub(crate) fn same(a: &Digest, b: &Digest) -> bool {
    verify_slices_are_equal(a, b).is_ok()
}

// Two requests are the same when this is equal for them. `fields` are those of the request
// type.
pub(super) async fn request(head: &RequestHead, fields: &[FieldInfo], body: &Bytes) -> Digest {
    let [asked, bound] = uris(head);
    // What `handle` is given from headers is part of what is asked for. Claims are not: the
    // caller is part of the key already, and a token changes between attempts.
    let headers = fields.iter().filter(|f| f.source == FieldSource::Header);
    let headers = header_digest(head, headers.map(|field| field.wire_name.as_str()));
    let mut start = vec![
        head.method.as_str().as_bytes(),
        asked.path().as_bytes(),
        asked.query().unwrap_or_default().as_bytes(),
        &headers,
    ];
    // Binding reads `bound`, which a layer in front may have rewritten. It is left out where it is
    // the same, so that the hash a database store holds stays the same.
    if (bound.path(), bound.query()) != (asked.path(), asked.query()) {
        let query = bound.query().unwrap_or_default();
        start.extend([&b"rewritten"[..], bound.path().as_bytes(), query.as_bytes()]);
    }
    match form(head, body).await {
        Some(fields) => {
            let fields = fields
                .iter()
                .flat_map(|(names, content)| [names.as_slice(), content.as_ref()]);
            digest(start.into_iter().chain([&b"form"[..]]).chain(fields))
        }
        None => digest(start.into_iter().chain([&b"bytes"[..], body])),
    }
}

// The names and content of each part of a multipart body, whose boundary changes between
// attempts. `None` for any other body, and for one that cannot be read.
async fn form(head: &RequestHead, body: &Bytes) -> Option<Vec<(Vec<u8>, Bytes)>> {
    let content_type = head.headers.get(CONTENT_TYPE)?.to_str().ok()?;
    let boundary = multer::parse_boundary(content_type).ok()?;
    // In one ready piece: multer 3.1.0 can call a complete body incomplete when its first
    // delimiter reaches it split in two.
    let body = stream::iter([Ok::<_, Infallible>(body.clone())]);
    let mut form = multer::Multipart::new(body, boundary);
    let mut fields = Vec::new();
    while let Some(field) = form.next_field().await.ok()? {
        // The whole header: it holds the name and the file name exactly as they were sent.
        let names = field.headers().get(CONTENT_DISPOSITION);
        let names = names.map_or_else(Vec::new, |value| value.as_bytes().to_vec());
        fields.push((names, field.bytes().await.ok()?));
    }
    Some(fields)
}
