use axum::http::{HeaderValue, StatusCode, header::LOCATION};
use axum::response::{IntoResponse, Response};
use schemars::JsonSchema;
use serde::Serialize;

use super::{Reply, Respond, ResponseDoc};
use crate::auth::RequestHead;
use crate::errors::ApiError;

#[derive(Debug)]
pub struct Created<T> {
    pub body: T,
    pub location: Option<String>,
}

#[allow(non_snake_case)]
pub fn Created<T>(body: T) -> Created<T> {
    Created {
        body,
        location: None,
    }
}

impl<T> Created<T> {
    pub fn at(location: impl Into<String>, body: T) -> Self {
        Self {
            body,
            location: Some(location.into()),
        }
    }
}

impl<T: Serialize + JsonSchema + Send + 'static> Respond for Created<T> {
    type Body = T;

    fn doc() -> ResponseDoc {
        let mut doc = ResponseDoc::json::<T>(StatusCode::CREATED);
        doc.headers.push(("Location", "Where the new resource is"));
        doc
    }

    fn status(&self) -> StatusCode {
        StatusCode::CREATED
    }

    async fn respond(self, _: &RequestHead) -> Result<Reply, ApiError> {
        let mut reply = Reply::json(StatusCode::CREATED, &self.body)?;
        if let Some(location) = self.location {
            let location = HeaderValue::try_from(location).map_err(ApiError::internal)?;
            reply.headers_mut().insert(LOCATION, location);
        }
        Ok(reply)
    }
}

#[derive(Debug)]
pub struct Accepted<T>(pub T);

impl<T: Serialize + JsonSchema + Send + 'static> Respond for Accepted<T> {
    type Body = T;

    fn doc() -> ResponseDoc {
        ResponseDoc::json::<T>(StatusCode::ACCEPTED)
    }

    fn status(&self) -> StatusCode {
        StatusCode::ACCEPTED
    }

    async fn respond(self, _: &RequestHead) -> Result<Reply, ApiError> {
        Reply::json(StatusCode::ACCEPTED, &self.0)
    }
}

#[derive(Debug)]
pub struct NoContent;

impl Respond for NoContent {
    type Body = ();

    fn doc() -> ResponseDoc {
        ResponseDoc::empty(StatusCode::NO_CONTENT)
    }

    fn status(&self) -> StatusCode {
        StatusCode::NO_CONTENT
    }

    async fn respond(self, _: &RequestHead) -> Result<Reply, ApiError> {
        Ok(Reply::empty(StatusCode::NO_CONTENT))
    }
}

pub struct Raw(pub Response);

impl Raw {
    pub fn new(response: impl IntoResponse) -> Self {
        Self(response.into_response())
    }
}

impl Respond for Raw {
    type Body = serde_json::Value;

    fn doc() -> ResponseDoc {
        ResponseDoc::empty(StatusCode::OK)
    }

    fn status(&self) -> StatusCode {
        self.0.status()
    }

    async fn respond(self, _: &RequestHead) -> Result<Reply, ApiError> {
        Ok(Reply::from_response(self.0))
    }
}
