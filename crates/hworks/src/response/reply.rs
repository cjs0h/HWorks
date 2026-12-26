use std::error::Error;

use axum::body::{Body, Bytes, HttpBody};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use serde::Serialize;

use crate::errors::{ApiError, ErrorFormat, ErrorMaps, Problem};
use crate::log;

pub struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: ReplyBody,
    pub(crate) problem: Option<Box<Problem>>,
    pub(crate) handled: bool,
}

#[derive(Clone)]
pub(crate) struct Shaped(pub(crate) Box<Problem>);

enum ReplyBody {
    Full(Bytes),
    Stream(Body),
}

impl Reply {
    pub fn new(status: StatusCode, headers: HeaderMap, body: impl Into<Bytes>) -> Self {
        Self {
            status,
            headers,
            body: ReplyBody::Full(body.into()),
            problem: None,
            handled: false,
        }
    }

    pub fn empty(status: StatusCode) -> Self {
        Self::new(status, HeaderMap::new(), Bytes::new())
    }

    pub fn stream(status: StatusCode, headers: HeaderMap, body: Body) -> Self {
        Self {
            status,
            headers,
            body: ReplyBody::Stream(body),
            problem: None,
            handled: false,
        }
    }

    pub fn json<T: Serialize>(status: StatusCode, value: &T) -> Result<Self, ApiError> {
        let body = serde_json::to_vec(value).map_err(ApiError::internal)?;
        Ok(Self::typed(status, "application/json", body))
    }

    fn typed(status: StatusCode, content_type: &'static str, body: Vec<u8>) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        Self::new(status, headers, body)
    }

    pub(crate) fn error(format: &ErrorFormat, error: &ApiError) -> Self {
        Self::problem(format, error, error.problem())
    }

    pub(crate) fn problem(format: &ErrorFormat, error: &ApiError, problem: Problem) -> Self {
        let shaped = format.is_custom().then(|| Box::new(problem.clone()));
        let mut reply = match format.body(problem) {
            Ok(body) => Self {
                problem: shaped,
                ..Self::typed(error.status(), format.content_type, body)
            },
            Err(why) => {
                log::error(&why);
                Self::empty(StatusCode::INTERNAL_SERVER_ERROR)
            }
        };
        for (name, value) in error.headers() {
            reply.headers.append(name, value.clone());
        }
        reply
    }

    pub fn from_response(response: Response) -> Self {
        let (parts, body) = response.into_parts();
        Self::stream(parts.status, parts.headers, body)
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.headers
    }

    pub fn body(&self) -> Option<&Bytes> {
        match &self.body {
            ReplyBody::Full(bytes) => Some(bytes),
            ReplyBody::Stream(_) => None,
        }
    }

    // `None` for a stream whose end is not known in advance.
    pub(crate) fn length(&self) -> Option<u64> {
        match &self.body {
            ReplyBody::Full(bytes) => Some(bytes.len() as u64),
            ReplyBody::Stream(body) => body.size_hint().exact(),
        }
    }

    // Whether `handle` was started, not whether it succeeded.
    pub fn handled(&self) -> bool {
        self.handled
    }

    pub async fn buffered(mut self, limit: usize) -> Result<Self, ApiError> {
        if let ReplyBody::Stream(body) = self.body {
            let bytes = axum::body::to_bytes(body, limit)
                .await
                .map_err(ApiError::internal)?;
            self.body = ReplyBody::Full(bytes);
        }
        Ok(self)
    }

    pub fn into_response(self) -> Response {
        let body = match self.body {
            ReplyBody::Full(bytes) => Body::from(bytes),
            ReplyBody::Stream(body) => body,
        };
        let mut response = Response::new(body);
        *response.status_mut() = self.status;
        *response.headers_mut() = self.headers;
        if let Some(problem) = self.problem {
            response.extensions_mut().insert(Shaped(problem));
        }
        response
    }
}

pub(crate) fn error_reply(maps: &ErrorMaps, format: &ErrorFormat, error: ApiError) -> Reply {
    let error = maps.apply(error);
    // The bus logs its refusals itself, and not each of them.
    let logged = error.status().is_server_error() || error.cause().is_some();
    if logged && !error.is_logged() && !crate::bus::refused(&error) {
        let mut message = format!("{}", error.status());
        // Not the detail either: the application may have made it of serde's text.
        if let Some(fault) = crate::bus::json_fault(&error) {
            log::error(&format!("{message}: JSON {fault}"));
            return Reply::error(format, &error);
        }
        // The application's own text, which a 500 does not send.
        if let Some(detail) = error.detail() {
            message.push_str(": ");
            message.push_str(detail);
        }
        let mut cause = error.cause().map(|c| c as &dyn Error);
        while let Some(current) = cause {
            message.push_str(": ");
            message.push_str(&current.to_string());
            cause = current.source();
        }
        log::error(&message);
    }
    Reply::error(format, &error)
}
