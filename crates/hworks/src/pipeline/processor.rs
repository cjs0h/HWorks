use std::any::{Any, type_name};
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{HeaderMap, Method, StatusCode, Uri};
use futures_util::future::BoxFuture;

use crate::auth::{Principal, RequestHead};
use crate::endpoint::{Endpoint, EndpointMeta};
use crate::errors::ApiError;
use crate::services::inject::{Dependency, Inject, Scope};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    Before,
    After,
}

#[derive(Clone, Copy)]
pub struct RequestFacts<'a> {
    pub(crate) head: &'a RequestHead,
    pub(crate) endpoint: &'a EndpointMeta,
    pub(crate) principal: Option<&'a Principal>,
    // Set once the caller is asked for. `None` where asking changes nothing.
    pub(crate) asked: Option<&'a AtomicBool>,
}

impl<'a> RequestFacts<'a> {
    // `None` also when the value is not visible ASCII.
    pub fn header(&self, name: &str) -> Option<&'a str> {
        self.head.headers.get(name)?.to_str().ok()
    }

    pub fn headers(&self) -> &'a HeaderMap {
        &self.head.headers
    }

    pub fn method(&self) -> &'a Method {
        &self.head.method
    }

    pub fn uri(&self) -> &'a Uri {
        &self.head.uri
    }

    // The served path, with prefix and version, not the route as written.
    #[allow(clippy::misnamed_getters)]
    pub fn route(&self) -> &'a str {
        &self.endpoint.path
    }

    pub fn endpoint(&self) -> &'a EndpointMeta {
        self.endpoint
    }

    pub fn principal(&self) -> Option<&'a Principal> {
        if let Some(asked) = self.asked {
            asked.store(true, Ordering::SeqCst);
        }
        self.principal
    }
}

pub struct PreContext<'a, E: Endpoint> {
    pub request: &'a mut E::Request,
    pub(crate) facts: RequestFacts<'a>,
}

impl<'a, E: Endpoint> Deref for PreContext<'a, E> {
    type Target = RequestFacts<'a>;

    fn deref(&self) -> &Self::Target {
        &self.facts
    }
}

pub struct PostContext<'a, E: Endpoint> {
    pub result: Result<E::Response, ApiError>,
    pub(crate) facts: RequestFacts<'a>,
}

impl<'a, E: Endpoint> Deref for PostContext<'a, E> {
    type Target = RequestFacts<'a>;

    fn deref(&self) -> &Self::Target {
        &self.facts
    }
}

pub struct GlobalPreContext<'a> {
    pub(crate) request: &'a mut (dyn Any + Send + Sync),
    pub(crate) facts: RequestFacts<'a>,
}

impl GlobalPreContext<'_> {
    pub fn request_as<T: 'static>(&self) -> Option<&T> {
        self.request.downcast_ref()
    }

    pub fn request_as_mut<T: 'static>(&mut self) -> Option<&mut T> {
        self.request.downcast_mut()
    }
}

impl<'a> Deref for GlobalPreContext<'a> {
    type Target = RequestFacts<'a>;

    fn deref(&self) -> &Self::Target {
        &self.facts
    }
}

pub struct GlobalPostContext<'a> {
    pub(crate) status: StatusCode,
    pub(crate) error: Option<&'a ApiError>,
    pub(crate) replacement: Option<ApiError>,
    pub(crate) facts: RequestFacts<'a>,
}

impl GlobalPostContext<'_> {
    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn error(&self) -> Option<&ApiError> {
        self.error
    }

    pub fn fail(&mut self, error: ApiError) {
        self.replacement = Some(error);
    }
}

impl<'a> Deref for GlobalPostContext<'a> {
    type Target = RequestFacts<'a>;

    fn deref(&self) -> &Self::Target {
        &self.facts
    }
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a pre-processor for `{E}`",
    label = "not a pre-processor for this endpoint",
    note = "implement `PreProcessor<{E}>` for it"
)]
pub trait PreProcessor<E: Endpoint>: Inject + Send + Sync {
    fn run(&self, ctx: &mut PreContext<'_, E>)
    -> impl Future<Output = Result<(), ApiError>> + Send;
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a post-processor for `{E}`",
    label = "not a post-processor for this endpoint",
    note = "implement `PostProcessor<{E}>` for it"
)]
pub trait PostProcessor<E: Endpoint>: Inject + Send + Sync {
    fn run(
        &self,
        ctx: &mut PostContext<'_, E>,
    ) -> impl Future<Output = Result<(), ApiError>> + Send;
}

pub trait GlobalPreProcessor: Inject + Send + Sync {
    fn run(
        &self,
        ctx: &mut GlobalPreContext<'_>,
    ) -> impl Future<Output = Result<(), ApiError>> + Send;
}

pub trait GlobalPostProcessor: Inject + Send + Sync {
    fn run(
        &self,
        ctx: &mut GlobalPostContext<'_>,
    ) -> impl Future<Output = Result<(), ApiError>> + Send;
}

/// Completes the caller of a request with what no account or token says, such as the
/// organisation they are working in and their role there.
///
/// It runs for every request that is signed in, whichever way, after `App::users` has read the
/// account and before the access rules are looked at: the roles, permissions and claims it adds
/// count like any others. A stored answer of `output_cache` or `idempotent` goes only to callers
/// who have the same ones, so what tells the answers apart belongs in a claim.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a caller processor",
    label = "not a caller processor",
    note = "implement `CallerProcessor` for it"
)]
pub trait CallerProcessor: Inject + Send + Sync {
    /// The header it reads, for the OpenAPI document, for CORS and for the `Vary` of cached
    /// responses. Left empty, a response that is not public says `Vary: *`.
    const HEADER: &'static str = "";

    /// Returns the caller, who has to keep the id of `who`. An error is the answer to the
    /// request, on an endpoint that allows anonymous callers too.
    fn run(
        &self,
        who: Principal,
        ctx: CallerContext<'_>,
    ) -> impl Future<Output = Result<Principal, ApiError>> + Send;
}

#[derive(Clone, Copy)]
pub struct CallerContext<'a> {
    pub(crate) head: &'a RequestHead,
    pub(crate) endpoint: &'a EndpointMeta,
    pub(crate) credential: &'a Principal,
}

impl<'a> CallerContext<'a> {
    // `None` also when the value is not visible ASCII.
    pub fn header(&self, name: &str) -> Option<&'a str> {
        self.head.headers.get(name)?.to_str().ok()
    }

    pub fn head(&self) -> &'a RequestHead {
        self.head
    }

    pub fn endpoint(&self) -> &'a EndpointMeta {
        self.endpoint
    }

    /// The caller as the token, cookie or key says. With `App::users`, the roles and claims in it
    /// are as old as the credential, and are not on the caller unless put there anew.
    pub fn credential(&self) -> &'a Principal {
        self.credential
    }
}

pub(crate) trait ErasedCaller: Send + Sync {
    fn name(&self) -> &'static str;

    fn dependencies(&self) -> Vec<Dependency>;

    fn run<'a>(
        &'a self,
        scope: &'a Scope,
        who: Principal,
        ctx: CallerContext<'a>,
    ) -> BoxFuture<'a, Result<Principal, ApiError>>;
}

impl<P: CallerProcessor> ErasedCaller for Step<P> {
    fn name(&self) -> &'static str {
        type_name::<P>()
    }

    fn dependencies(&self) -> Vec<Dependency> {
        P::dependencies()
    }

    fn run<'a>(
        &'a self,
        scope: &'a Scope,
        who: Principal,
        ctx: CallerContext<'a>,
    ) -> BoxFuture<'a, Result<Principal, ApiError>> {
        Box::pin(async move { scope.build::<P>()?.run(who, ctx).await })
    }
}

pub(crate) struct Step<P>(PhantomData<fn() -> P>);

impl<P> Step<P> {
    pub(crate) fn new() -> Self {
        Self(PhantomData)
    }
}

macro_rules! erased {
    ($erased:ident, $public:ident, $context:ident) => {
        pub(crate) trait $erased<E: Endpoint>: Send + Sync {
            fn name(&self) -> &'static str;

            fn dependencies(&self) -> Vec<Dependency>;

            fn run<'a, 'c: 'a>(
                &'a self,
                scope: &'a Scope,
                ctx: &'a mut $context<'c, E>,
            ) -> BoxFuture<'a, Result<(), ApiError>>;
        }

        impl<E: Endpoint, P: $public<E>> $erased<E> for Step<P> {
            fn name(&self) -> &'static str {
                type_name::<P>()
            }

            fn dependencies(&self) -> Vec<Dependency> {
                P::dependencies()
            }

            fn run<'a, 'c: 'a>(
                &'a self,
                scope: &'a Scope,
                ctx: &'a mut $context<'c, E>,
            ) -> BoxFuture<'a, Result<(), ApiError>> {
                Box::pin(async move { scope.build::<P>()?.run(ctx).await })
            }
        }
    };
}

erased!(ErasedPre, PreProcessor, PreContext);
erased!(ErasedPost, PostProcessor, PostContext);

macro_rules! erased_global {
    ($erased:ident, $public:ident, $context:ident) => {
        pub(crate) trait $erased: Send + Sync {
            fn name(&self) -> &'static str;

            fn dependencies(&self) -> Vec<Dependency>;

            fn run<'a, 'c: 'a>(
                &'a self,
                scope: &'a Scope,
                ctx: &'a mut $context<'c>,
            ) -> BoxFuture<'a, Result<(), ApiError>>;
        }

        impl<P: $public> $erased for Step<P> {
            fn name(&self) -> &'static str {
                type_name::<P>()
            }

            fn dependencies(&self) -> Vec<Dependency> {
                P::dependencies()
            }

            fn run<'a, 'c: 'a>(
                &'a self,
                scope: &'a Scope,
                ctx: &'a mut $context<'c>,
            ) -> BoxFuture<'a, Result<(), ApiError>> {
                Box::pin(async move { scope.build::<P>()?.run(ctx).await })
            }
        }
    };
}

erased_global!(ErasedGlobalPre, GlobalPreProcessor, GlobalPreContext);
erased_global!(ErasedGlobalPost, GlobalPostProcessor, GlobalPostContext);
