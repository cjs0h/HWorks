mod reply;
mod status;
mod stored;

use axum::http::StatusCode;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::Serialize;

use crate::auth::RequestHead;
use crate::errors::ApiError;

pub use reply::Reply;
pub(crate) use reply::{Shaped, error_reply};
pub use status::{Accepted, Created, NoContent, Raw};
pub(crate) use stored::{REPLAYED, Unread, kept_headers, read_headers, read_whole, write_headers};

#[derive(Clone, Debug)]
pub struct ResponseDoc {
    pub status: StatusCode,
    pub content_type: Option<&'static str>,
    pub schema: Option<fn(&mut SchemaGenerator) -> Schema>,
    pub headers: Vec<(&'static str, &'static str)>,
    pub storable: bool,
}

impl ResponseDoc {
    pub fn json<T: JsonSchema>(status: StatusCode) -> Self {
        Self {
            status,
            content_type: Some("application/json"),
            schema: Some(|generator| generator.subschema_for::<T>()),
            headers: Vec::new(),
            storable: true,
        }
    }

    pub fn empty(status: StatusCode) -> Self {
        Self {
            status,
            content_type: None,
            schema: None,
            headers: Vec::new(),
            storable: true,
        }
    }
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be the response of an endpoint",
    note = "add #[response] to it, or use Created<T>, Accepted<T>, NoContent or Raw"
)]
pub trait Respond: Send + 'static {
    // The body as a client deserializes it.
    type Body;

    fn doc() -> ResponseDoc;

    fn status(&self) -> StatusCode;

    // Runs before the post-processors, so that they see a failure found here.
    fn prepare(
        &mut self,
        _head: &RequestHead,
    ) -> impl Future<Output = Result<(), ApiError>> + Send {
        async { Ok(()) }
    }

    fn respond(self, head: &RequestHead) -> impl Future<Output = Result<Reply, ApiError>> + Send;
}

impl<T: Serialize + JsonSchema + Send + 'static> Respond for T {
    type Body = T;

    fn doc() -> ResponseDoc {
        ResponseDoc::json::<T>(StatusCode::OK)
    }

    fn status(&self) -> StatusCode {
        StatusCode::OK
    }

    async fn respond(self, _: &RequestHead) -> Result<Reply, ApiError> {
        Reply::json(StatusCode::OK, &self)
    }
}
