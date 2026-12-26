mod config;
mod definition;
mod group;
mod meta;
mod versioning;

use crate::binding::Request;
use crate::errors::ApiError;
use crate::response::Respond;
use crate::services::inject::Inject;

pub use config::Config;
pub(crate) use definition::{EndpointDef, define};
pub use group::{EndpointGroup, GroupInfo};
pub use meta::{EndpointMeta, ResponseInfo};
pub(crate) use versioning::VersionChoice;
pub use versioning::Versioning;

#[diagnostic::on_unimplemented(
    message = "`{Self}` is not an HWorks endpoint",
    note = "implement `Endpoint` for it"
)]
pub trait Endpoint: Inject + Send + Sync + 'static {
    type Request: Request;
    type Response: Respond;

    fn configure(c: &mut Config<Self>);

    fn handle(
        &self,
        req: Self::Request,
    ) -> impl Future<Output = Result<Self::Response, ApiError>> + Send;
}
