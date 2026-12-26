use std::any::TypeId;

use axum::http::{Method, StatusCode};

use super::{EndpointGroup, GroupInfo};
use crate::auth::Access;
use crate::binding::RequestInfo;
use crate::extensions::Extensions;
use crate::response::ResponseDoc;

#[derive(Debug)]
#[non_exhaustive]
pub struct EndpointMeta {
    pub name: String,
    pub type_name: &'static str,
    pub type_id: TypeId,
    pub crate_name: String,
    pub method: Method,
    // With the prefixes of its groups, and without the version and `App::route_prefix`.
    pub route: String,
    pub path: String,
    pub version: Option<u32>,
    pub deprecate_at: Option<u32>,
    // Outermost first.
    pub groups: Vec<GroupInfo>,
    pub access: Access,
    pub summary: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub responds: Vec<(StatusCode, String)>,
    pub request: RequestInfo,
    pub response: ResponseInfo,
    pub extensions: Extensions,
}

impl EndpointMeta {
    /// Whether the endpoint is in `G`, directly or through another group.
    pub fn in_group<G: EndpointGroup>(&self) -> bool {
        let id = TypeId::of::<G>();
        self.groups.iter().any(|group| group.type_id == id)
    }
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ResponseInfo {
    pub type_id: TypeId,
    pub type_name: &'static str,
    pub doc: ResponseDoc,
}
