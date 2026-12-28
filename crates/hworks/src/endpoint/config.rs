use axum::http::{Method, StatusCode};

use super::group::Joined;
use super::{Endpoint, VersionChoice};
use crate::auth::{Access, Authenticator, Principal};
use crate::extensions::Extensions;
use crate::pipeline::{ErasedPost, ErasedPre, PostProcessor, PreProcessor, Step};

pub struct Config<E: Endpoint> {
    pub(super) routes: Vec<(Method, String)>,
    pub(super) prefix: String,
    pub(super) groups: Vec<Joined<E>>,
    pub(super) access: Access,
    pub(super) summary: Option<String>,
    pub(super) description: Option<String>,
    pub(super) tags: Vec<String>,
    pub(super) responds: Vec<(StatusCode, String)>,
    pub(super) version: VersionChoice,
    pub(super) deprecate_at: Option<u32>,
    pub(super) pre: Vec<Box<dyn ErasedPre<E>>>,
    pub(super) post: Vec<Box<dyn ErasedPost<E>>>,
    pub(super) extensions: Extensions,
    pub(super) problems: Vec<String>,
}

impl<E: Endpoint> Config<E> {
    pub(super) fn new() -> Self {
        Self {
            routes: Vec::new(),
            prefix: String::new(),
            groups: Vec::new(),
            access: Access::default(),
            summary: None,
            description: None,
            tags: Vec::new(),
            responds: Vec::new(),
            version: VersionChoice::Default,
            deprecate_at: None,
            pre: Vec::new(),
            post: Vec::new(),
            extensions: Extensions::default(),
            problems: Vec::new(),
        }
    }

    fn route(&mut self, method: Method, path: impl Into<String>) -> &mut Self {
        self.routes.push((method, path.into()));
        self
    }

    pub fn get(&mut self, path: impl Into<String>) -> &mut Self {
        self.route(Method::GET, path)
    }

    pub fn post(&mut self, path: impl Into<String>) -> &mut Self {
        self.route(Method::POST, path)
    }

    pub fn put(&mut self, path: impl Into<String>) -> &mut Self {
        self.route(Method::PUT, path)
    }

    pub fn patch(&mut self, path: impl Into<String>) -> &mut Self {
        self.route(Method::PATCH, path)
    }

    pub fn delete(&mut self, path: impl Into<String>) -> &mut Self {
        self.route(Method::DELETE, path)
    }

    pub fn allow_anonymous(&mut self) -> &mut Self {
        self.access.anonymous = true;
        self
    }

    /// Asks for a signed-in caller, whatever their roles. Every endpoint does so by default: this
    /// is for one inside a group with `allow_anonymous()`, and for a group that no member may open.
    pub fn require_sign_in(&mut self) -> &mut Self {
        self.access.sign_in = true;
        self
    }

    /// Takes callers who sign in this way, and no others: a credential of another kind counts for
    /// nothing here. Call it again for each further way that will do. `A` is what
    /// `App::authenticator` was given, [`Jwt`](crate::Jwt) or [`CookieAuth`](crate::CookieAuth).
    ///
    /// Inside a group that names some too, only those that both name are left. The OpenAPI document
    /// lists what is left, and a generated client sends nothing else.
    pub fn sign_in_by<A: Authenticator>(&mut self) -> &mut Self {
        self.access.sign_in_by::<A>();
        self
    }

    // Any one of the roles passes. A second call is a second rule, and both must pass.
    pub fn roles<S: Into<String>>(&mut self, roles: impl IntoIterator<Item = S>) -> &mut Self {
        self.access
            .require_roles(roles.into_iter().map(Into::into).collect());
        self
    }

    // As `roles`, for permissions.
    pub fn permissions<S: Into<String>>(
        &mut self,
        permissions: impl IntoIterator<Item = S>,
    ) -> &mut Self {
        self.access
            .require_permissions(permissions.into_iter().map(Into::into).collect());
        self
    }

    pub fn policy(
        &mut self,
        policy: impl Fn(&Principal) -> bool + Send + Sync + 'static,
    ) -> &mut Self {
        self.access.policies.push(std::sync::Arc::new(policy));
        self
    }

    pub fn summary(&mut self, text: impl Into<String>) -> &mut Self {
        self.summary = Some(text.into());
        self
    }

    pub fn description(&mut self, text: impl Into<String>) -> &mut Self {
        self.description = Some(text.into());
        self
    }

    pub fn tag(&mut self, name: impl Into<String>) -> &mut Self {
        self.tags.push(name.into());
        self
    }

    pub fn responds(&mut self, status: u16, text: impl Into<String>) -> &mut Self {
        match StatusCode::from_u16(status) {
            Ok(status) => self.responds.push((status, text.into())),
            Err(_) => self
                .problems
                .push(format!("responds({status}, ..): not a status code")),
        }
        self
    }

    pub fn version(&mut self, version: u32) -> &mut Self {
        self.version = VersionChoice::Version(version);
        self
    }

    pub fn deprecate_at(&mut self, version: u32) -> &mut Self {
        self.deprecate_at = Some(version);
        self
    }

    pub fn unversioned(&mut self) -> &mut Self {
        self.version = VersionChoice::Unversioned;
        self
    }

    pub fn pre_processor<P: PreProcessor<E>>(&mut self) -> &mut Self {
        self.pre.push(Box::new(Step::<P>::new()));
        self
    }

    pub fn post_processor<P: PostProcessor<E>>(&mut self) -> &mut Self {
        self.post.push(Box::new(Step::<P>::new()));
        self
    }

    pub fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    pub fn extensions_mut(&mut self) -> &mut Extensions {
        &mut self.extensions
    }
}
