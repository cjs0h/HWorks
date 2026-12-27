use std::borrow::Cow;
use std::collections::BTreeMap;

use axum::body::{Body, Bytes};
use axum::http::{StatusCode, header::CONTENT_TYPE};
use percent_encoding::percent_decode;

use super::bind::essence;
use super::de::Node;
use super::{FieldKind, FieldSource, RequestInfo};
use crate::auth::RequestHead;
use crate::errors::{ApiError, cut_key};
use crate::pipeline::{Payload, check_length};
use crate::upload::{Reader, UploadStream, UploadedFile, check_field};

const MULTIPART: &str = "multipart/form-data";
const URLENCODED: &str = "application/x-www-form-urlencoded";
const MAX_BOUNDARY: usize = 70;

type Fields = BTreeMap<String, Node>;

pub(super) async fn read(
    info: &RequestInfo,
    head: &RequestHead,
    body: Payload,
    limit: usize,
) -> Result<Fields, ApiError> {
    let bytes = match body {
        // Only a request with an upload stream arrives unread.
        Payload::Unread(body) => return stream(info, head, body, limit),
        Payload::Read(bytes) => bytes,
    };
    if bytes.is_empty() {
        return Ok(Fields::new());
    }
    let files = info.fields.iter().any(|f| f.kind == FieldKind::File);
    match essence(&head.headers).as_str() {
        MULTIPART => multipart(info, boundary(head)?, bytes).await,
        URLENCODED if !files => urlencoded(&bytes),
        _ if files => Err(unsupported(MULTIPART)),
        _ => Err(unsupported(&format!("{URLENCODED} or {MULTIPART}"))),
    }
}

fn unsupported(expected: &str) -> ApiError {
    ApiError::new(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        format!("send the body as {expected}"),
    )
}

fn boundary(head: &RequestHead) -> Result<String, ApiError> {
    if essence(&head.headers) != MULTIPART {
        return Err(unsupported(MULTIPART));
    }
    head.headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| multer::parse_boundary(v).ok())
        .filter(|boundary| (1..=MAX_BOUNDARY).contains(&boundary.len()))
        .ok_or_else(|| ApiError::bad_request("the content type has no valid multipart boundary"))
}

fn stream(
    info: &RequestInfo,
    head: &RequestHead,
    body: Body,
    limit: usize,
) -> Result<Fields, ApiError> {
    let boundary = boundary(head)?;
    check_length(&head.headers, limit)?;
    let Some(field) = info.fields.iter().find(|f| f.kind == FieldKind::Upload) else {
        return Ok(Fields::new());
    };
    let stream = UploadStream::received(Reader::new(body, boundary, limit));
    Ok(Fields::from([(
        field.serde_name.clone(),
        Node::Stream(stream),
    )]))
}

// `None` when what was encoded is not text.
fn decode(encoded: &[u8]) -> Option<String> {
    let mut spaced = Cow::Borrowed(encoded);
    if encoded.contains(&b'+') {
        let plain = encoded.iter().map(|b| if *b == b'+' { b' ' } else { *b });
        spaced = Cow::Owned(plain.collect());
    }
    let decoded = match Cow::from(percent_decode(&spaced)) {
        Cow::Owned(decoded) => Some(decoded),
        Cow::Borrowed(_) => None,
    };
    String::from_utf8(decoded.unwrap_or_else(|| spaced.into_owned())).ok()
}

fn urlencoded(bytes: &Bytes) -> Result<Fields, ApiError> {
    let mut texts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let pairs = bytes.split(|b| *b == b'&').filter(|pair| !pair.is_empty());
    for (index, pair) in pairs.enumerate() {
        let mut halves = pair.splitn(2, |b| *b == b'=');
        let name = decode(halves.next().unwrap_or_default())
            .ok_or_else(|| ApiError::bad_request("a field name of the form is not text"))?;
        check_field(index + 1, &name)?;
        let value = decode(halves.next().unwrap_or_default())
            .ok_or_else(|| ApiError::invalid(cut_key(&name), "must be text"))?;
        texts.entry(name).or_default().push(value);
    }
    Ok(texts.into_iter().map(|(k, v)| (k, Node::Text(v))).collect())
}

fn find(bytes: &[u8], what: &[u8], from: usize) -> Option<usize> {
    let found = bytes
        .get(from..)?
        .windows(what.len())
        .position(|w| w == what);
    found.map(|at| from + at)
}

// Where `chunk` ends, if it is what the body has at `at`. No input is known on which the parser and
// the body differ; should they, no other part of the body is handed out for the file.
fn follows(bytes: &[u8], at: usize, chunk: &[u8]) -> Option<usize> {
    let end = at.checked_add(chunk.len())?;
    (bytes.get(at..end) == Some(chunk)).then_some(end)
}

async fn multipart(info: &RequestInfo, boundary: String, bytes: Bytes) -> Result<Fields, ApiError> {
    let invalid = || ApiError::bad_request("the multipart body is not valid");
    // Where the next part is looked for. What the parser reads is checked against the body.
    let delimiter = format!("--{boundary}");
    let mut at = find(&bytes, delimiter.as_bytes(), 0).unwrap_or_default();
    // The size was checked when the body was read.
    let mut reader = Reader::new(Body::from(bytes.clone()), boundary, usize::MAX);
    let mut texts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut files: BTreeMap<String, Vec<UploadedFile>> = BTreeMap::new();
    while let Some(part) = reader.next().await? {
        // The data follows the part's headers, and is kept as a slice of the body, not a copy.
        let start = find(&bytes, b"\r\n\r\n", at).ok_or_else(invalid)? + 4;
        at = start;
        while let Some(chunk) = reader.chunk().await? {
            at = follows(&bytes, at, &chunk).ok_or_else(invalid)?;
        }
        let data = bytes.slice(start..at);
        match part.file_name {
            // What a browser sends for a file input that was left empty.
            Some(name) if name.is_empty() && data.is_empty() => {}
            Some(name) => {
                let file = UploadedFile::received(&name, part.content_type, data);
                files.entry(part.name).or_default().push(file);
            }
            None => {
                let text = String::from_utf8(data.to_vec())
                    .map_err(|_| ApiError::invalid(cut_key(&part.name), "must be text"))?;
                texts.entry(part.name).or_default().push(text);
            }
        }
    }

    let mut fields: Fields = texts.into_iter().map(|(k, v)| (k, Node::Text(v))).collect();
    for (name, files) in files {
        let field = info
            .fields
            .iter()
            .find(|f| f.serde_name == name || f.aliases.contains(&name.as_str()));
        // A file under any other name is ignored or refused, as an unknown key is.
        let Some(field) = field else {
            if info.deny_unknown_fields && info.open_fields.is_empty() {
                return Err(ApiError::invalid(cut_key(&name), "is not expected"));
            }
            continue;
        };
        if field.source != FieldSource::Body {
            continue;
        }
        if field.kind != FieldKind::File {
            return Err(ApiError::invalid(&field.wire_name, "must not be a file"));
        }
        if fields.insert(name, Node::Files(files)).is_some() {
            return Err(ApiError::invalid(&field.wire_name, "mixes text and files"));
        }
    }
    Ok(fields)
}

#[cfg(test)]
mod tests {
    use super::follows;

    #[test]
    fn a_chunk_is_taken_only_from_where_the_body_has_it() {
        assert_eq!(follows(b"abcd", 1, b"bc"), Some(3));
        assert_eq!(follows(b"abcd", 4, b""), Some(4));
        assert_eq!(follows(b"abcd", 2, b"bc"), None);
        assert_eq!(follows(b"abcd", 3, b"de"), None);
        assert_eq!(follows(b"abcd", usize::MAX, b"a"), None);
    }
}
