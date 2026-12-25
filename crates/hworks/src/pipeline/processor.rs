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
