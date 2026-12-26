use std::convert::Infallible;

use aws_lc_rs::constant_time::verify_slices_are_equal;
use axum::body::Bytes;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use futures_util::stream;
use tokio::task::yield_now;

use crate::auth::RequestHead;
use crate::binding::{FieldInfo, FieldSource};
pub(super) use crate::digest::standing;
pub(crate) use crate::digest::{Digest, digest};
use crate::digest::{Parts, header_digest, uris};

const PARTS_AT_ONCE: usize = 1000;

pub(crate) fn same(a: &Digest, b: &Digest) -> bool {
    verify_slices_are_equal(a, b).is_ok()
}

// Two requests are the same when this is equal for them. `fields` are those of the request
// type.
pub(super) async fn request(head: &RequestHead, fields: &[FieldInfo], body: &Bytes) -> Digest {
    let [asked, bound] = uris(head);
    // What `handle` is given from headers is part of what is asked for. Claims are compared with
    // the rest of what is known of the caller.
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
    let mut parts = Parts::new(start);
    if let Some(form) = form(head, body, parts.clone()).await {
        return form;
    }
    parts.add(b"bytes");
    parts.add(body);
    parts.finish()
}

// With the headers that are read and the content of each part of a multipart body, whose boundary
// changes between attempts. `None` for any other body, and for one that cannot be read.
async fn form(head: &RequestHead, body: &Bytes, mut all: Parts) -> Option<Digest> {
    let content_type = head.headers.get(CONTENT_TYPE)?.to_str().ok()?;
    let boundary = multer::parse_boundary(content_type).ok()?;
    // In one ready piece: multer 3.1.0 can call a complete body incomplete when its first
    // delimiter reaches it split in two.
    let body = stream::iter([Ok::<_, Infallible>(body.clone())]);
    let mut form = multer::Multipart::new(body, boundary);
    all.add(b"form");
    let mut count = 0_usize;
    // Only one part is held at a time, as a short one takes many times its bytes.
    while let Some(field) = form.next_field().await.ok()? {
        // The whole header: it holds the name and the file name exactly as they were sent.
        let names = field.headers().get(CONTENT_DISPOSITION);
        let mut read = names.map_or_else(Vec::new, |value| value.as_bytes().to_vec());
        // On a line of its own, which no value of a header can hold. Without one nothing is
        // added, so that the hash a database store holds stays the same.
        if let Some(content_type) = field.headers().get(CONTENT_TYPE) {
            read.extend_from_slice(b"\r\n");
            read.extend_from_slice(content_type.as_bytes());
        }
        all.add(&read);
        all.add(&field.bytes().await.ok()?);
        count += 1;
        // The body is here already, so nothing else would let other requests run in between.
        if count.is_multiple_of(PARTS_AT_ONCE) {
            yield_now().await;
        }
    }
    Some(all.finish())
}
