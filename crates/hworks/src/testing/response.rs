use std::marker::PhantomData;

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::errors::Problem;

pub struct TestResponse<T> {
    status: StatusCode,
    headers: HeaderMap,
    bytes: Bytes,
    body: PhantomData<fn() -> T>,
}

impl<T> TestResponse<T> {
    pub(super) fn new(status: StatusCode, headers: HeaderMap, bytes: Bytes) -> Self {
        Self {
            status,
            headers,
            bytes,
            body: PhantomData,
        }
    }

    pub(super) fn typed<U>(self) -> TestResponse<U> {
        TestResponse::new(self.status, self.headers, self.bytes)
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)?.to_str().ok()
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    pub fn json(&self) -> Value {
        self.parse()
    }

    pub fn problem(&self) -> Problem {
        self.parse()
    }

    fn parse<U: DeserializeOwned>(&self) -> U {
        let bytes: &[u8] = if self.bytes.is_empty() {
            b"null"
        } else {
            &self.bytes
        };
        serde_json::from_slice(bytes).unwrap_or_else(|error| {
            panic!(
                "the {} response is not what was expected ({error}): {}",
                self.status,
                self.text()
            )
        })
    }
}

impl<T: DeserializeOwned> TestResponse<T> {
    pub fn body(&self) -> T {
        assert!(
            self.status.is_success(),
            "the response is {}: {}",
            self.status,
            self.text()
        );
        self.parse()
    }
}
