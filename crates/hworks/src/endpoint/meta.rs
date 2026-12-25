use std::any::TypeId;

use axum::http::{Method, StatusCode};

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
    pub route: String,
    pub path: String,
    pub version: Option<u32>,
    pub deprecate_at: Option<u32>,
    pub access: Access,
    pub summary: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub responds: Vec<(StatusCode, String)>,
    pub request: RequestInfo,
    pub response: ResponseInfo,
    pub extensions: Extensions,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ResponseInfo {
    pub type_id: TypeId,
    pub type_name: &'static str,
    pub doc: ResponseDoc,
}
