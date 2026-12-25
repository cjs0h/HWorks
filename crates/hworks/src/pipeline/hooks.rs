use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Bytes;
use axum::http::HeaderMap;
use futures_util::future::BoxFuture;
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};

use super::Runtime;
use crate::auth::{Principal, RequestHead};
use crate::endpoint::EndpointMeta;
use crate::errors::ApiError;
use crate::response::{Reply, error_reply};
use crate::services::Services;

pub struct BeforeRequest<'a> {
    pub endpoint: &'a Arc<EndpointMeta>,
    pub head: &'a RequestHead,
    // `None` unless served with connection information.
    pub client: Option<SocketAddr>,
    pub services: &'a Services,
}

pub trait BeforeAuth: Send + Sync + 'static {
    fn applies(&self, _endpoint: &EndpointMeta) -> bool {
        true
    }

    fn check(
        &self,
        request: BeforeRequest<'_>,
    ) -> impl Future<Output = Result<(), ApiError>> + Send;
}

pub struct Call {
    pub endpoint: Arc<EndpointMeta>,
    pub head: Arc<RequestHead>,
    pub principal: Option<Arc<Principal>>,
    // `None` only for requests that stream their body.
    pub body: Option<Bytes>,
    pub services: Services,
    pub(crate) runtime: Arc<Runtime>,
    pub(crate) progress: Arc<Progress>,
}

impl Call {
    // The reply for an error raised in a hook, mapped and logged like one raised in `handle`.
    pub fn error(&self, error: ApiError) -> Reply {
        error_reply(&self.runtime.error_maps, error)
    }

    // Puts `around` next to the pipeline, inside every hook.
    pub(crate) fn innermost(
        &self,
        around: impl FnOnce(Arc<Progress>, BoxFuture<'static, Reply>) -> BoxFuture<'static, Reply>
        + Send
        + 'static,
    ) {
        *self.progress.innermost() = Some(Box::new(around));
    }
}

type Innermost =
    Box<dyn FnOnce(Arc<Progress>, BoxFuture<'static, Reply>) -> BoxFuture<'static, Reply> + Send>;

type Permit = Box<dyn Fn() -> Result<(), ApiError> + Send>;

// Told whether application code has asked who calls.
type Answer = Box<dyn FnOnce(bool) -> BoxFuture<'static, Option<Reply>> + Send>;

const PENDING: u8 = 0;
const STARTED: u8 = 1;
const GIVEN_UP: u8 = 2;

// Shared by the hooks of one request and the step that starts `handle`. A request is given up
// or its `handle` starts, never both.
#[derive(Default)]
pub(crate) struct Progress {
    state: AtomicU8,
    given_up: CancellationToken,
    innermost: Mutex<Option<Innermost>>,
    permit: Mutex<Option<Permit>>,
    answer: Mutex<Option<Answer>>,
    // Set by `RequestFacts::principal`, outside of what global post-processors ask.
    pub(super) asked: AtomicBool,
}

impl Progress {
    // `false` once the request was given up: `handle` must not start.
    pub(crate) fn start(&self) -> bool {
        self.leave_pending(STARTED)
    }

    // `permit` is asked immediately before `handle` starts, for a hook whose leave to run it can
    // end while the request is prepared.
    pub(crate) fn require(&self, permit: impl Fn() -> Result<(), ApiError> + Send + 'static) {
        *self.required() = Some(Box::new(permit));
    }

    // An error: `handle` must not start.
    pub(super) fn permit(&self) -> Result<(), ApiError> {
        self.required().as_ref().map_or(Ok(()), |permit| permit())
    }

    fn required(&self) -> std::sync::MutexGuard<'_, Option<Permit>> {
        self.permit.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // `answer` is asked when `handle` is about to start: a reply it gives is sent instead.
    pub(crate) fn answer_with(
        &self,
        answer: impl FnOnce(bool) -> BoxFuture<'static, Option<Reply>> + Send + 'static,
    ) {
        *self.answering() = Some(Box::new(answer));
    }

    pub(super) fn answer(&self) -> Option<BoxFuture<'static, Option<Reply>>> {
        let answer = self.answering().take();
        answer.map(|answer| answer(self.asked()))
    }

    pub(crate) fn asked(&self) -> bool {
        self.asked.load(Ordering::SeqCst)
    }

    fn answering(&self) -> std::sync::MutexGuard<'_, Option<Answer>> {
        self.answer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // `false` when `handle` has started, or the request was given up before.
    pub(crate) fn give_up(&self) -> bool {
        let given = self.leave_pending(GIVEN_UP);
        if given {
            self.given_up.cancel();
        }
        given
    }

    // Ends when the request is given up, which it never is once `handle` has started.
    pub(crate) fn given_up(&self) -> WaitForCancellationFuture<'_> {
        self.given_up.cancelled()
    }

    pub(crate) fn started(&self) -> bool {
        self.state.load(Ordering::SeqCst) == STARTED
    }

    fn leave_pending(&self, to: u8) -> bool {
        let order = Ordering::SeqCst;
        self.state
            .compare_exchange(PENDING, to, order, order)
            .is_ok()
    }

    pub(super) fn innermost(&self) -> std::sync::MutexGuard<'_, Option<Innermost>> {
        self.innermost
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct Next(Box<dyn FnOnce() -> BoxFuture<'static, Reply> + Send>);

impl Next {
    pub(crate) fn new(run: impl FnOnce() -> BoxFuture<'static, Reply> + Send + 'static) -> Self {
        Self(Box::new(run))
    }

    pub fn run(self) -> BoxFuture<'static, Reply> {
        (self.0)()
    }
}

// Runs after the access check, around everything that follows it.
pub trait Around: Send + Sync + 'static {
    fn applies(&self, _endpoint: &EndpointMeta) -> bool {
        true
    }

    fn around(&self, call: Call, next: Next) -> impl Future<Output = Reply> + Send;
}

// Sees successful responses only.
pub trait Finisher: Send + Sync + 'static {
    fn applies(&self, _endpoint: &EndpointMeta) -> bool {
        true
    }

    fn finish(&self, endpoint: &EndpointMeta, head: &RequestHead, headers: &mut HeaderMap);
}

pub(crate) trait DynBeforeAuth: Send + Sync {
    fn applies(&self, endpoint: &EndpointMeta) -> bool;

    fn check<'a>(&'a self, request: BeforeRequest<'a>) -> BoxFuture<'a, Result<(), ApiError>>;
}

impl<T: BeforeAuth> DynBeforeAuth for T {
    fn applies(&self, endpoint: &EndpointMeta) -> bool {
        BeforeAuth::applies(self, endpoint)
    }

    fn check<'a>(&'a self, request: BeforeRequest<'a>) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(BeforeAuth::check(self, request))
    }
}

pub(crate) trait DynAround: Send + Sync {
    fn applies(&self, endpoint: &EndpointMeta) -> bool;

    fn around(&self, call: Call, next: Next) -> BoxFuture<'_, Reply>;
}

impl<T: Around> DynAround for T {
    fn applies(&self, endpoint: &EndpointMeta) -> bool {
        Around::applies(self, endpoint)
    }

    fn around(&self, call: Call, next: Next) -> BoxFuture<'_, Reply> {
        Box::pin(Around::around(self, call, next))
    }
}
