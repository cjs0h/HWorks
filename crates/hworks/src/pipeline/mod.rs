mod arriving;
mod body;
mod caller;
mod hooks;
mod processor;
mod state;

use std::any::Any;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, FromRequestParts, RawPathParams, Request};
use axum::http::{HeaderValue, StatusCode, header::WWW_AUTHENTICATE};
use axum::response::Response;
use futures_util::FutureExt;
use futures_util::future::BoxFuture;

use crate::auth::{Accounts, DynAuthenticator, Principal, RequestHead};
use crate::binding::{Incoming, RequestInfo, bind};
use crate::endpoint::{Endpoint, EndpointMeta};
use crate::errors::{ApiError, ErrorFormat, ErrorMaps, panic_text};
use crate::rate_limit::Limits;
use crate::response::{Reply, Respond, error_reply};
use crate::services::Services;
use crate::services::inject::Scope;
use crate::testing::TakenAsGiven;
use crate::validation::Validate;

pub(crate) use arriving::Arriving;
use arriving::Holder;
pub use body::BodyLimit;
#[cfg(feature = "remote")]
pub(crate) use body::read_remote;
pub(crate) use body::watch_bodies;
pub(crate) use body::{DEFAULT_BODY_LIMIT, Payload, check_length, exceeds_limit, too_large};
pub(crate) use body::{Timed, TooSlow, stalled};
pub(crate) use caller::{Caller, passed_on};
pub(crate) use hooks::Progress;
pub use hooks::{Around, BeforeAuth, BeforeRequest, Call, Finisher, Next};
pub(crate) use hooks::{DynAround, DynBeforeAuth};
pub(crate) use processor::{ErasedGlobalPost, ErasedGlobalPre, ErasedPost, ErasedPre, Step};
pub use processor::{
    GlobalPostContext, GlobalPostProcessor, GlobalPreContext, GlobalPreProcessor, Order,
    PostContext, PostProcessor, PreContext, PreProcessor, RequestFacts,
};
pub use state::RequestState;

pub(crate) struct Runtime {
    pub(crate) services: Services,
    pub(crate) authenticators: Vec<Arc<dyn DynAuthenticator>>,
    // What a 401 says in `WWW-Authenticate`.
    pub(crate) challenges: Vec<HeaderValue>,
    pub(crate) accounts: Option<Arc<dyn Accounts>>,
    pub(crate) error_maps: ErrorMaps,
    pub(crate) error_format: ErrorFormat,
    pub(crate) limits: Limits,
    pub(crate) arriving: Arc<Arriving>,
    pub(crate) pre_before: Vec<Arc<dyn ErasedGlobalPre>>,
    pub(crate) pre_after: Vec<Arc<dyn ErasedGlobalPre>>,
    pub(crate) post_before: Vec<Arc<dyn ErasedGlobalPost>>,
    pub(crate) post_after: Vec<Arc<dyn ErasedGlobalPost>>,
}

impl Runtime {
    pub(crate) fn error(&self, error: ApiError) -> Reply {
        error_reply(&self.error_maps, &self.error_format, error)
    }
}

pub(crate) struct EndpointState {
    pub(crate) meta: Arc<EndpointMeta>,
    pub(crate) runtime: Arc<Runtime>,
    pub(crate) handler: Arc<dyn Run>,
    pub(crate) before: Vec<Arc<dyn DynBeforeAuth>>,
    pub(crate) around: Vec<Arc<dyn DynAround>>,
    pub(crate) finishers: Vec<Arc<dyn Finisher>>,
    pub(crate) body_limit: usize,
    pub(crate) read_body: bool,
}

impl EndpointState {
    fn error(&self, error: ApiError) -> Reply {
        self.runtime.error(error)
    }
}

type Params = Result<Vec<(String, String)>, ()>;

pub(crate) struct Invocation {
    state: Arc<EndpointState>,
    head: Arc<RequestHead>,
    principal: Option<Arc<Principal>>,
    params: Params,
    body: body::Payload,
    progress: Arc<Progress>,
}

pub(crate) async fn serve(state: Arc<EndpointState>, request: Request) -> Response {
    let (mut parts, body) = request.into_parts();
    let params = RawPathParams::from_request_parts(&mut parts, &())
        .await
        .map(|params| {
            params
                .iter()
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect()
        })
        .map_err(|_| ());
    // For responses that have to end when the application stops.
    if let Some(tasks) = state.runtime.services.get::<crate::services::Tasks>() {
        parts.extensions.insert(tasks);
    }
    // For responses that log about their endpoint while they are being written.
    parts.extensions.insert(state.meta.clone());
    if let Some(watch) = parts.extensions.get::<body::Watch>() {
        watch.release();
    }
    let head = Arc::new(parts);

    let mut reply = AssertUnwindSafe(admit(&state, &head, body, params))
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| Err(panicked(panic)))
        .unwrap_or_else(|error| state.error(error));

    if reply.status() == StatusCode::UNAUTHORIZED && !reply.headers().contains_key(WWW_AUTHENTICATE)
    {
        for challenge in &state.runtime.challenges {
            reply
                .headers_mut()
                .append(WWW_AUTHENTICATE, challenge.clone());
        }
    }
    reply.into_response()
}

async fn admit(
    state: &Arc<EndpointState>,
    head: &Arc<RequestHead>,
    body: Body,
    params: Params,
) -> Result<Reply, ApiError> {
    let client = head
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    for hook in &state.before {
        let request = BeforeRequest {
            endpoint: &state.meta,
            head,
            client,
            services: &state.runtime.services,
        };
        hook.check(request).await?;
    }

    let principal = sign_in(state, head).await?;
    let body = if state.read_body {
        let runtime = &state.runtime;
        let from = runtime.limits.client_address(&head.headers, client);
        let memory = runtime.arriving.body(Holder::Client(from));
        body::Payload::Read(body::read(body, &head.headers, state.body_limit, memory).await?)
    } else {
        body::Payload::Unread(body)
    };

    let invocation = Invocation {
        state: state.clone(),
        head: head.clone(),
        principal,
        params,
        body,
        progress: Arc::default(),
    };
    let mut reply = surround(invocation).run().await;
    if reply.status().is_success() {
        for finisher in &state.finishers {
            finisher.finish(&state.meta, head, reply.headers_mut());
        }
    }
    crate::cache::seal(&state.meta, &state.runtime.services, reply.headers_mut());
    Ok(reply)
}

async fn sign_in(
    state: &EndpointState,
    head: &RequestHead,
) -> Result<Option<Arc<Principal>>, ApiError> {
    let authenticator = state
        .runtime
        .authenticators
        .iter()
        .find(|a| a.applies(head));
    let mut principal = match authenticator {
        Some(authenticator) => authenticator.authenticate(head).await?,
        None => None,
    };
    // A token or cookie says what its account was allowed when it was made.
    if let Some(accounts) = &state.runtime.accounts
        && authenticator.is_some_and(|a| a.signs_in_users())
        && head.extensions.get::<TakenAsGiven>().is_none()
        && let Some(who) = principal.take()
    {
        principal = accounts.current(who).await?;
    }
    let access = &state.meta.access;
    if !access.is_anonymous() {
        let Some(principal) = &principal else {
            return Err(ApiError::unauthorized());
        };
        if !access.allows(principal) {
            return Err(ApiError::forbidden());
        }
    }
    Ok(principal.map(Arc::new))
}

fn surround(invocation: Invocation) -> Next {
    let state = invocation.state.clone();
    let head = invocation.head.clone();
    let principal = invocation.principal.clone();
    let bytes = match &invocation.body {
        body::Payload::Read(bytes) => Some(bytes.clone()),
        body::Payload::Unread(_) => None,
    };
    let handler = state.handler.clone();
    let progress = invocation.progress.clone();
    let inner = progress.clone();
    let mut next = Next::new(move || {
        let pipeline = handler.run(invocation);
        let around = inner.innermost().take();
        match around {
            Some(around) => around(inner, pipeline),
            None => pipeline,
        }
    });
    for hook in state.around.iter().rev() {
        let call = Call {
            endpoint: state.meta.clone(),
            head: head.clone(),
            principal: principal.clone(),
            body: bytes.clone(),
            services: state.runtime.services.clone(),
            runtime: state.runtime.clone(),
            progress: progress.clone(),
        };
        let hook = hook.clone();
        let inner = next;
        let progress = progress.clone();
        next = Next::new(move || {
            Box::pin(async move {
                let mut reply = hook.around(call, inner).await;
                // The hook may have built a reply of its own.
                reply.handled = progress.started();
                reply
            })
        });
    }
    next
}

fn panicked(panic: Box<dyn Any + Send>) -> ApiError {
    ApiError::internal(format!("panic: {}", panic_text(&*panic)))
}

pub(crate) trait Run: Send + Sync {
    fn run(self: Arc<Self>, invocation: Invocation) -> BoxFuture<'static, Reply>;
}

pub(crate) struct Typed<E: Endpoint> {
    pre: Vec<Box<dyn ErasedPre<E>>>,
    post: Vec<Box<dyn ErasedPost<E>>>,
}

impl<E: Endpoint> Typed<E> {
    pub(crate) fn new(pre: Vec<Box<dyn ErasedPre<E>>>, post: Vec<Box<dyn ErasedPost<E>>>) -> Self {
        Self { pre, post }
    }

    async fn process(
        &self,
        invocation: Invocation,
        progress: &Progress,
    ) -> Result<Reply, ApiError> {
        let Invocation {
            state,
            head,
            principal,
            params,
            body,
            ..
        } = invocation;
        let runtime = &*state.runtime;
        let meta = &*state.meta;
        let caller = Caller::of(principal.as_ref(), &head, &runtime.limits);
        let scope = Scope::new(runtime.services.clone(), principal);

        let incoming = Incoming {
            endpoint: &meta.name,
            head: &head,
            params: params.as_deref().map_err(|_| ()),
            principal: scope.principal(),
            body,
            body_limit: state.body_limit,
        };
        let mut request: E::Request = bind(&meta.request, incoming).await?;
        validate(&meta.request, &request)?;
        let endpoint = scope.build::<E>()?;

        let facts = RequestFacts {
            head: &head,
            endpoint: meta,
            principal: scope.principal(),
            asked: Some(&progress.asked),
        };
        // A global post-processor cannot change the answer itself, so what it asks for does not
        // count, except where the endpoint's own post-processors run after it: it can hand them
        // what it learnt of the caller.
        let after = RequestFacts {
            asked: None,
            ..facts
        };
        let before_own = if self.post.is_empty() { after } else { facts };
        for step in &runtime.pre_before {
            let request = &mut request;
            step.run(&scope, &mut GlobalPreContext { request, facts })
                .await?;
        }
        for step in &self.pre {
            let request = &mut request;
            step.run(&scope, &mut PreContext { request, facts }).await?;
        }
        for step in &runtime.pre_after {
            let request = &mut request;
            step.run(&scope, &mut GlobalPreContext { request, facts })
                .await?;
        }

        // A stored answer: neither `handle` nor the endpoint's post-processors run for it.
        if let Some(answer) = progress.answer()
            && let Some(stored) = answer.await
        {
            let mut result = Ok(stored);
            for step in runtime.post_before.iter().chain(&runtime.post_after) {
                let maps = &runtime.error_maps;
                result = global_post(&**step, &scope, after, result, Reply::status, maps).await;
            }
            return result;
        }
        progress.permit()?;
        if !progress.start() {
            let given_up = "the request was given up before it reached `handle`";
            return Err(ApiError::conflict(given_up));
        }
        let mut result = AssertUnwindSafe(caller.serve(async {
            let mut response = endpoint.handle(request).await?;
            response.prepare(&head).await?;
            Ok(response)
        }))
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| Err(panicked(panic)))
        .map_err(|e| runtime.error_maps.apply(e));

        for step in &runtime.post_before {
            let maps = &runtime.error_maps;
            result = global_post(&**step, &scope, before_own, result, Respond::status, maps).await;
        }
        for step in &self.post {
            let mut context = PostContext { result, facts };
            let outcome = step.run(&scope, &mut context).await;
            result = context.result;
            if let Err(error) = outcome {
                result = Err(error);
            }
            result = result.map_err(|e| runtime.error_maps.apply(e));
        }
        for step in &runtime.post_after {
            let maps = &runtime.error_maps;
            result = global_post(&**step, &scope, after, result, Respond::status, maps).await;
        }

        result?.respond(&head).await
    }
}

async fn global_post<R>(
    step: &dyn ErasedGlobalPost,
    scope: &Scope,
    facts: RequestFacts<'_>,
    result: Result<R, ApiError>,
    status_of: fn(&R) -> StatusCode,
    maps: &ErrorMaps,
) -> Result<R, ApiError> {
    let status = match &result {
        Ok(response) => status_of(response),
        Err(error) => error.status(),
    };
    let mut context = GlobalPostContext {
        status,
        error: result.as_ref().err(),
        replacement: None,
        facts,
    };
    let outcome = step.run(scope, &mut context).await;
    let replacement = context.replacement;
    match outcome.err().or(replacement) {
        Some(error) => Err(maps.apply(error)),
        None => result,
    }
}

fn validate(info: &RequestInfo, request: &impl Validate) -> Result<(), ApiError> {
    crate::validation::check(request, &|key| {
        info.fields
            .iter()
            .find(|f| f.serde_name == key)
            .map(|f| f.wire_name.as_str())
    })
}

impl<E: Endpoint> Run for Typed<E> {
    fn run(self: Arc<Self>, invocation: Invocation) -> BoxFuture<'static, Reply> {
        Box::pin(async move {
            let state = invocation.state.clone();
            let progress = invocation.progress.clone();
            let mut reply = AssertUnwindSafe(self.process(invocation, &progress))
                .catch_unwind()
                .await
                .unwrap_or_else(|panic| Err(panicked(panic)))
                .unwrap_or_else(|error| state.error(error));
            reply.handled = progress.started();
            reply
        })
    }
}
