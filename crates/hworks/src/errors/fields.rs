use std::borrow::Cow;
use std::collections::BTreeMap;

use super::ApiError;
use axum::http::StatusCode;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FieldErrors(BTreeMap<String, Vec<String>>);

impl FieldErrors {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, field: impl Into<String>, message: impl Into<String>) {
        self.0.entry(field.into()).or_default().push(message.into());
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, field: &str) -> Option<&[String]> {
        self.0.get(field).map(Vec::as_slice)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &[String])> {
        self.0
            .iter()
            .map(|(field, messages)| (field.as_str(), messages.as_slice()))
    }

    pub fn into_result(self) -> Result<(), ApiError> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(ApiError::build(StatusCode::BAD_REQUEST, None).with_errors(self))
        }
    }

    pub(crate) fn to_map(&self) -> BTreeMap<String, Vec<String>> {
        self.0.clone()
    }

    pub(crate) fn from_map(map: BTreeMap<String, Vec<String>>) -> Self {
        Self(map)
    }
}

// A client decides how long its keys and values are, so what an answer repeats of them is cut,
// and holds no control character, which JSON would write six bytes long.
const MAX_KEY_BYTES: usize = 64;
const MAX_TEXT_BYTES: usize = 256;

fn printable(text: Cow<'_, str>) -> Cow<'_, str> {
    if text.chars().any(char::is_control) {
        Cow::Owned(text.replace(char::is_control, "?"))
    } else {
        text
    }
}

fn cut(text: &str, max: usize) -> Cow<'_, str> {
    printable(if text.len() > max {
        Cow::Owned(format!("{}...", &text[..text.floor_char_boundary(max)]))
    } else {
        Cow::Borrowed(text)
    })
}

// One key of a map, inside a path.
pub(crate) fn cut_key(key: &str) -> Cow<'_, str> {
    cut(key, MAX_KEY_BYTES)
}

pub(crate) fn cut_message(message: &str) -> Cow<'_, str> {
    cut(message, MAX_TEXT_BYTES)
}

// A path keeps its start and its end, where the field that failed is named.
pub(crate) fn cut_path(path: &str) -> Cow<'_, str> {
    printable(if path.len() > MAX_TEXT_BYTES {
        let head = path.floor_char_boundary(MAX_TEXT_BYTES / 2);
        let tail = path.ceil_char_boundary(path.len() - MAX_TEXT_BYTES / 2);
        Cow::Owned(format!("{}...{}", &path[..head], &path[tail..]))
    } else {
        Cow::Borrowed(path)
    })
}
