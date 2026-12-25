use std::any::TypeId;
use std::collections::HashSet;
use std::sync::Arc;

use axum::http::Method;

use crate::auth::SignInScheme;
use crate::discovery::{self, Discovered};
use crate::endpoint::{EndpointMeta, Versioning};
use crate::extensions::Extensions;

pub struct Model {
    pub(super) endpoints: Vec<Arc<EndpointMeta>>,
    pub(super) sign_in: Vec<SignInScheme>,
    pub(super) route_prefix: String,
    pub(super) versioning: Versioning,
    pub(super) routes: Vec<(Method, String)>,
    pub(super) extensions: Extensions,
    pub(super) provided: HashSet<TypeId>,
    pub(super) discovery: bool,
    pub(super) discover_in: Option<Vec<String>>,
}

impl Model {
    pub fn endpoints(&self) -> &[Arc<EndpointMeta>] {
        &self.endpoints
    }

    pub fn sign_in(&self) -> &[SignInScheme] {
        &self.sign_in
    }

    pub fn route_prefix(&self) -> &str {
        &self.route_prefix
    }

    pub fn versioning(&self) -> &Versioning {
        &self.versioning
    }

    pub fn routes(&self) -> &[(Method, String)] {
        &self.routes
    }

    pub fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    pub fn provides(&self, id: TypeId) -> bool {
        self.provided.contains(&id)
    }

    // Whether the handlers of every crate linked into the program are found.
    #[allow(dead_code)] // for remote calls
    pub(crate) fn discovers_every_crate(&self) -> bool {
        self.discovery && self.discover_in.is_none()
    }

    #[allow(dead_code)]
    pub(crate) fn linked<T: Discovered + inventory::Collect>(&self) -> Vec<&'static T> {
        if !self.discovery {
            return Vec::new();
        }
        discovery::linked(self.discover_in.as_deref())
    }
}
