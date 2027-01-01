// The calling side: one `Target` for each `Remote`. What comes back is read as input from the
// network, with a bound on its size and never taken on trust.

use std::any::TypeId;
use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, BodyDataStream, Bytes};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderValue, Request, StatusCode};
use futures_util::future::BoxFuture;
use futures_util::{Stream, StreamExt, stream};
use rustls::ClientConfig;
use rustls_platform_verifier::BuilderVerifierExt;
use serde::Serialize;
use subtle::ConstantTimeEq;
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tower::ServiceExt;

use super::wire::{
    CLAIM, COMMANDS, Claim, DEPTH, Delivery, Done, ENVELOPE, Frame, KEEP_ALIVE, MARK, QUEUED,
    REFUSED, STREAMS, Ticket, base_url, bounded, bounded_problem, unreadable, wrong,
};
use super::{
    CONNECT_TIMEOUT, DEFAULT_BODY_LIMIT, Remote, RemoteFailure, TIMEOUT, Throttles, shared_key,
    step, subscriber, unusable,
};
use crate::app::{App, Phase};
use crate::bus::seams::{CommandSender, depth, refused_elsewhere};
use crate::bus::{AnyCommand, Bus, CommandStream, JsonText};
use crate::errors::{ApiError, BoxError, Problem, Result, StartupError};
use crate::log;
use crate::post_quantum::{self, KEY_EXCHANGES, VERSIONS};
use crate::services::Startup;
use crate::services::walk::short_name;

// How often a call whose connection was never made is tried again, and the first pause, which
// doubles each time.
const RETRIES: u32 = 3;
const FIRST_RETRY: Duration = Duration::from_millis(100);
// An idle connection is given up before the other side gives it up, which a server of HWorks
// does after 30 seconds: a call sent into a closing connection could not be sent again.
const IDLE_CONNECTION: Duration = Duration::from_secs(15);

#[derive(Clone)]
enum Transport {
    Network(reqwest::Client),
    // Another `TestApp`, in the same process.
    Linked(Router),
}

pub(super) struct Target {
    // Shown in logs and errors: it holds no user name or password.
    pub(super) base: String,
    key: HeaderValue,
    transport: RwLock<Transport>,
    timeout: Duration,
    max_answer: usize,
    said: Throttles,
}

struct Answer {
    status: StatusCode,
    // Whether a remote route of HWorks gave it.
    marked: bool,
    // Whether the bus on that side refused the call.
    refused: bool,
    body: Incoming,
}

enum Incoming {
    Network(reqwest::Response),
    Linked(BodyDataStream),
}

impl Incoming {
    async fn chunk(&mut self) -> Result<Option<Bytes>, BoxError> {
        match self {
            Self::Network(response) => response
                .chunk()
                .await
                .map_err(|error| error.without_url().into()),
            Self::Linked(body) => body.next().await.transpose().map_err(Into::into),
        }
    }
}

// The cause of the error of a call that got no answer, which `remote_failure` looks for.
#[derive(Debug)]
pub(super) struct Unanswered {
    pub(super) failure: RemoteFailure,
    why: String,
}

impl fmt::Display for Unanswered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.why)
    }
}

impl std::error::Error for Unanswered {}

impl From<Unanswered> for String {
    fn from(unanswered: Unanswered) -> Self {
        unanswered.why
    }
}

// The call may have reached the other application.
fn lost(why: String) -> Unanswered {
    Unanswered {
        failure: RemoteFailure::NoAnswer,
        why,
    }
}

// It did not.
fn unsent(why: String) -> Unanswered {
    Unanswered {
        failure: RemoteFailure::NotSent,
        why,
    }
}

struct TooLong;

// Cuts what arrives into lines of a bounded length, in time linear in what arrived.
struct Lines {
    buffer: Vec<u8>,
    // Where the next line starts, and up to where a line end was looked for.
    start: usize,
    searched: usize,
    max: usize,
    // Inside a line that was too long.
    dropping: bool,
}

impl Lines {
    fn new(max: usize) -> Self {
        Self {
            buffer: Vec::new(),
            start: 0,
            searched: 0,
            max,
            dropping: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.buffer.drain(..self.start);
        self.searched -= self.start;
        self.start = 0;
        self.buffer.extend_from_slice(chunk);
    }

    // `None` until more has been pushed.
    fn next(&mut self) -> Option<Result<&[u8], TooLong>> {
        loop {
            let found = self.buffer[self.searched..]
                .iter()
                .position(|&b| b == b'\n');
            let Some(at) = found else {
                self.searched = self.buffer.len();
                let too_long = !self.dropping && self.buffer.len() - self.start > self.max;
                if too_long || self.dropping {
                    self.dropping = true;
                    self.buffer.clear();
                    (self.start, self.searched) = (0, 0);
                }
                return too_long.then_some(Err(TooLong));
            };
            let line = self.start..self.searched + at;
            self.start = line.end + 1;
            self.searched = self.start;
            if std::mem::take(&mut self.dropping) {
                continue;
            }
            if line.len() > self.max {
                return Some(Err(TooLong));
            }
            return Some(Ok(&self.buffer[line]));
        }
    }
}

// `Instant::now() + duration`, without the panic when that is too far to say.
fn after(duration: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(duration)
        .unwrap_or_else(|| now + Duration::from_secs(30 * 365 * 24 * 60 * 60))
}

// An error of the connection, which may tell of what the other side sent, such as the names in
// its certificate.
fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text = format!("{text}: {cause}");
        source = cause.source();
    }
    bounded(text)
}

fn json(value: &impl Serialize) -> Bytes {
    // Only JSON values, numbers and text are sent.
    serde_json::to_vec(value).unwrap_or_default().into()
}

// For an https:// address. Whose certificates are trusted, the system says.
fn tls(cnsa_only: bool) -> Result<ClientConfig, rustls::Error> {
    let all = post_quantum::aws_lc_rs();
    let (provider, lacking) = match cnsa_only {
        true => (
            post_quantum::cnsa_only(&all),
            "TLS13_AES_256_GCM_SHA384 or no ML-DSA-87, which cnsa_only() needs",
        ),
        false => (
            post_quantum::only(&all, &KEY_EXCHANGES),
            "TLS13_AES_256_GCM_SHA384",
        ),
    };
    let provider = provider.ok_or_else(|| {
        let why = format!("the `CryptoProvider` that was installed has no {lacking}");
        rustls::Error::General(why)
    })?;
    let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(VERSIONS)?
        .with_platform_verifier()?
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

impl Target {
    fn new(url: &reqwest::Url, key: &str, remote: &Remote) -> Result<Self, BoxError> {
        let mut key = HeaderValue::from_str(&format!("Bearer {key}"))?;
        key.set_sensitive(true);
        let timeout = remote.timeout.unwrap_or(TIMEOUT);
        let connect_timeout = remote.connect_timeout.unwrap_or(CONNECT_TIMEOUT);
        let tls = tls(remote.cnsa_only).map_err(|error| format!("Remote::new: {error}"))?;
        // No proxy and no redirect: the key goes to the address that was set, and nowhere else.
        let client = reqwest::Client::builder()
            // Given up as a connection that was never made, before the whole call is.
            .connect_timeout(connect_timeout.min(timeout / 10 * 9))
            .pool_idle_timeout(IDLE_CONNECTION)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .tls_backend_preconfigured(tls)
            .no_proxy()
            .build()
            .map_err(|error| format!("Remote::new: {}", chain(&error)))?;
        Ok(Self {
            base: base(url).to_owned(),
            key,
            transport: RwLock::new(Transport::Network(client)),
            timeout,
            max_answer: remote.max_answer.unwrap_or(DEFAULT_BODY_LIMIT),
            said: Throttles::default(),
        })
    }

    // Logged at most once a second for each kind, as the other application can cause it without
    // end.
    pub(super) fn say(&self, kind: &'static str, log: fn(&str), message: impl FnOnce() -> String) {
        if let Some(count) = self.said.due(kind) {
            log(&format!("{} ({count} since the last such line)", message()));
        }
    }

    pub(super) fn is_linked(&self) -> bool {
        let transport = self.transport.read();
        matches!(
            *transport.unwrap_or_else(PoisonError::into_inner),
            Transport::Linked(_)
        )
    }

    pub(super) fn use_router(&self, router: Router) {
        *self
            .transport
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Transport::Linked(router);
    }

    fn too_late(&self) -> String {
        format!("{} did not answer within {:?}", self.base, self.timeout)
    }

    async fn post(&self, path: &str, body: Bytes, deadline: Instant) -> Result<Answer, Unanswered> {
        // The bus runs a sender one call deeper than where the command was sent.
        let depth = HeaderValue::from(depth().saturating_sub(1));
        let transport = self
            .transport
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match transport {
            Transport::Network(client) => {
                self.send_over(&client, path, body, depth, deadline).await
            }
            Transport::Linked(router) => {
                let request = Request::post(path)
                    .header(AUTHORIZATION, self.key.clone())
                    .header(CONTENT_TYPE, "application/json")
                    .header(DEPTH, depth)
                    .body(Body::from(body))
                    .map_err(|error| unsent(error.to_string()))?;
                let response = timeout_at(deadline, router.oneshot(request))
                    .await
                    .map_err(|_| lost(self.too_late()))?
                    .unwrap_or_else(|never| match never {});
                Ok(Answer {
                    status: response.status(),
                    marked: response.headers().contains_key(MARK),
                    refused: response.headers().contains_key(REFUSED),
                    body: Incoming::Linked(response.into_body().into_data_stream()),
                })
            }
        }
    }

    async fn send_over(
        &self,
        client: &reqwest::Client,
        path: &str,
        body: Bytes,
        depth: HeaderValue,
        deadline: Instant,
    ) -> Result<Answer, Unanswered> {
        let url = format!("{}{path}", self.base);
        let mut delay = FIRST_RETRY;
        let mut retries = RETRIES;
        loop {
            let started = Instant::now();
            let request = client
                .post(&url)
                .header(AUTHORIZATION, self.key.clone())
                .header(CONTENT_TYPE, "application/json")
                .header(DEPTH, depth.clone())
                .body(body.clone());
            let error = match timeout_at(deadline, request.send()).await {
                Err(_) => return Err(lost(self.too_late())),
                Ok(Ok(response)) => {
                    return Ok(Answer {
                        status: response.status(),
                        marked: response.headers().contains_key(MARK),
                        refused: response.headers().contains_key(REFUSED),
                        body: Incoming::Network(response),
                    });
                }
                Ok(Err(error)) => error,
            };
            // Only a call whose connection was never made is tried again: one that went out
            // may have run. And only if another attempt like this one still fits: one that the
            // time limit cuts short would not say whether the call went out.
            let refused = error.is_connect();
            if refused && retries > 0 && Instant::now() + delay + started.elapsed() < deadline {
                let again = || format!("cannot connect to {}, trying again", self.base);
                self.say("retry", log::info, again);
                sleep(delay).await;
                delay *= 2;
                retries -= 1;
                continue;
            }
            let why = chain(&error.without_url());
            return Err(if refused {
                unsent(format!("cannot connect to {}: {why}", self.base))
            } else {
                lost(format!("no answer from {}: {why}", self.base))
            });
        }
    }

    // A whole answer, up to `max_answer`.
    async fn read(&self, mut body: Incoming, deadline: Instant) -> Result<Vec<u8>, String> {
        let mut all = Vec::new();
        loop {
            let chunk = timeout_at(deadline, body.chunk())
                .await
                .map_err(|_| self.too_late())?
                .map_err(|error| {
                    format!("the answer of {} broke off: {}", self.base, chain(&*error))
                })?;
            let Some(chunk) = chunk else {
                return Ok(all);
            };
            if chunk.len() > self.max_answer - all.len() {
                return Err(format!(
                    "the answer of {} is larger than {} bytes: raise Remote::max_answer",
                    self.base, self.max_answer
                ));
            }
            all.extend_from_slice(&chunk);
        }
    }

    // Why a call got no result.
    async fn refusal(&self, name: &str, answer: Answer, deadline: Instant) -> ApiError {
        if answer.marked && answer.refused {
            return self.refused(name);
        }
        let status = answer.status;
        let failed = status.is_client_error() || status.is_server_error();
        if answer.marked && failed && status != StatusCode::INTERNAL_SERVER_ERROR {
            let unread = format!(
                "{} answered `{name}` with {status} and a body that cannot be read",
                self.base
            );
            let body = match self.read(answer.body, deadline).await {
                Ok(body) => body,
                Err(why) => return ApiError::internal(lost(format!("{unread}: {why}"))),
            };
            return match serde_json::from_slice::<Problem>(&body) {
                Ok(problem) => ApiError::from(bounded_problem(Problem {
                    status: status.as_u16(),
                    ..problem
                })),
                Err(error) => {
                    let why = wrong(&error);
                    ApiError::internal(format!("{unread} as a `Problem`: {why}"))
                }
            };
        }
        let why = match status {
            StatusCode::INTERNAL_SERVER_ERROR if answer.marked => {
                "failed while running it: its log says why".to_owned()
            }
            StatusCode::UNAUTHORIZED => {
                "rejected the key: give Remote::new and RemoteServer::new the same one".to_owned()
            }
            StatusCode::NOT_FOUND => "does not serve it: list it on its RemoteServer".to_owned(),
            StatusCode::BAD_REQUEST => {
                "cannot read it as its command: do both use the same type?".to_owned()
            }
            StatusCode::PAYLOAD_TOO_LARGE => {
                "takes no command that large: raise its RemoteServer::max_body".to_owned()
            }
            _ => format!("answered {status}"),
        };
        let why = format!("`{name}`: the application at {} {why}", self.base);
        // It ran the call or turned it away. Anything else, such as a proxy's 502, is not its
        // answer.
        if answer.marked || status.is_client_error() {
            return ApiError::internal(why);
        }
        ApiError::internal(lost(why))
    }

    // The bus of the other application refused the call, and logged why.
    fn refused(&self, name: &str) -> ApiError {
        refused_elsewhere(format!(
            "`{name}`: the application at {} refused it: the calls nest too deep, or it has no \
             room",
            self.base
        ))
    }

    async fn call(&self, name: &str, payload: JsonText) -> Result<JsonText> {
        let deadline = after(self.timeout);
        let answer = self
            .post(&format!("{COMMANDS}{name}"), json(&payload), deadline)
            .await
            .map_err(ApiError::internal)?;
        if answer.status != StatusCode::OK || !answer.marked {
            return Err(self.refusal(name, answer, deadline).await);
        }
        let body = self
            .read(answer.body, deadline)
            .await
            .map_err(|why| ApiError::internal(lost(why)))?;
        serde_json::from_slice(&body).map_err(|error| {
            ApiError::internal(lost(format!(
                "the answer to `{name}` from {} is not JSON: {}",
                self.base,
                wrong(&error)
            )))
        })
    }

    // A command from a job queue. Nothing bounds how long its handler may take but the job's
    // own time limit, which drops this call: the other application says that it is still at
    // work, and its silence ends the call.
    async fn call_queued(&self, name: &str, payload: JsonText) -> Result<JsonText> {
        let deadline = after(self.timeout);
        let answer = self
            .post(&format!("{QUEUED}{name}"), json(&payload), deadline)
            .await
            .map_err(ApiError::internal)?;
        if answer.status != StatusCode::OK || !answer.marked {
            return Err(self.refusal(name, answer, deadline).await);
        }
        let failed = |why: String| {
            let error = format!("`{name}` from {}: {why}", self.base);
            ApiError::internal(lost(error))
        };
        let (mut body, mut lines) = (answer.body, self.lines());
        // 30 seconds of silence unless the time of a call is shorter, and never less than
        // several of the other side's signs of life.
        let silence = self.timeout.clamp(KEEP_ALIVE * 3, TIMEOUT);
        let frame = self.frame(&mut body, &mut lines, silence).await;
        match frame.map_err(failed)? {
            Frame::Item(result) => Ok(result),
            Frame::Refused => Err(self.refused(name)),
            Frame::Error(problem) => Err(self.failure(name, problem)),
            Frame::End => Err(failed("the answer holds no result".to_owned())),
        }
    }

    fn lines(&self) -> Lines {
        Lines::new(self.max_answer.saturating_add(ENVELOPE))
    }

    // The next line of an answer that comes in parts, past the empty ones that only say that
    // the other side is there. `Err` says why there is none.
    async fn frame(
        &self,
        body: &mut Incoming,
        lines: &mut Lines,
        silence: Duration,
    ) -> Result<Frame, String> {
        loop {
            match lines.next() {
                Some(Ok([])) => {}
                Some(Ok(line)) => {
                    return serde_json::from_slice(line).map_err(|error| {
                        let why = wrong(&error);
                        format!("a line of the answer cannot be read as a `Frame`: {why}")
                    });
                }
                Some(Err(TooLong)) => {
                    return Err("an item is larger than Remote::max_answer".to_owned());
                }
                None => match timeout(silence, body.chunk()).await {
                    Ok(Ok(Some(chunk))) => lines.push(&chunk),
                    Ok(Ok(None)) => return Err("the stream was cut off".to_owned()),
                    Ok(Err(error)) => {
                        return Err(format!("the stream broke off: {}", chain(&*error)));
                    }
                    Err(_) => return Err("the stream went silent".to_owned()),
                },
            }
        }
    }

    async fn open(
        self: Arc<Self>,
        name: &'static str,
        payload: JsonText,
    ) -> Result<CommandStream<JsonText>> {
        let deadline = after(self.timeout);
        let answer = self
            .post(&format!("{STREAMS}{name}"), json(&payload), deadline)
            .await
            .map_err(ApiError::internal)?;
        if answer.status != StatusCode::OK || !answer.marked {
            return Err(self.refusal(name, answer, deadline).await);
        }
        Ok(CommandStream::new(self.items(name, answer.body)))
    }

    // The stream reads the answer itself, so dropping it closes the connection, which stops
    // the handler on the other side.
    fn items(
        self: Arc<Self>,
        name: &'static str,
        body: Incoming,
    ) -> impl Stream<Item = Result<JsonText>> + Send + 'static {
        let lines = self.lines();
        stream::unfold(Some((body, lines)), move |state| {
            let target = self.clone();
            async move {
                let (mut body, mut lines) = state?;
                match target.frame(&mut body, &mut lines, target.timeout).await {
                    Ok(Frame::Item(item)) => Some((Ok(item), Some((body, lines)))),
                    Ok(Frame::End) => None,
                    Ok(Frame::Refused) => Some((Err(target.refused(name)), None)),
                    Ok(Frame::Error(problem)) => Some((Err(target.failure(name, problem)), None)),
                    Err(why) => {
                        let error = format!("`{name}` from {}: {why}", target.base);
                        Some((Err(ApiError::internal(lost(error))), None))
                    }
                }
            }
        })
    }

    // The error a stream ended with.
    fn failure(&self, name: &str, problem: Problem) -> ApiError {
        let error = ApiError::from(bounded_problem(problem));
        let status = error.status();
        let failed = status.is_client_error() || status.is_server_error();
        if failed && status != StatusCode::INTERNAL_SERVER_ERROR {
            return error;
        }
        ApiError::internal(format!(
            "`{name}` failed in the application at {}: its log says why",
            self.base
        ))
    }

    fn accepted(&self, answer: &Answer) -> Result<(), String> {
        let why = match answer.status {
            StatusCode::OK if answer.marked => return Ok(()),
            StatusCode::UNAUTHORIZED => "rejected the key",
            StatusCode::FORBIDDEN => {
                "has no room for another subscriber: add this one to its \
                 RemoteServer::known_subscribers"
            }
            StatusCode::NOT_FOUND => {
                "does not publish one of the events: list it with RemoteServer::event"
            }
            status => return Err(format!("{} answered {status}", self.base)),
        };
        Err(format!("{} {why}", self.base))
    }

    // Takes up to `claim.max` events, waiting up to `claim.wait_ms` for the first.
    pub(super) async fn claim(&self, claim: &Claim) -> Result<Vec<Delivery>, String> {
        let wait = Duration::from_millis(claim.wait_ms);
        let deadline = after(self.timeout.saturating_add(wait));
        let mut answer = self.post(CLAIM, json(claim), deadline).await?;
        self.accepted(&answer)?;
        let mut lines = self.lines();
        let mut events = Vec::new();
        // Every line counts, so that an answer of nonsense ends.
        let mut read = 0;
        while read < claim.max {
            let line = match lines.next() {
                Some(line) => line,
                None => {
                    let chunk = timeout_at(deadline, answer.body.chunk())
                        .await
                        .map_err(|_| self.too_late())?
                        .map_err(|error| chain(&*error))?;
                    let Some(chunk) = chunk else {
                        break;
                    };
                    lines.push(&chunk);
                    continue;
                }
            };
            read += 1;
            match line.map(serde_json::from_slice) {
                Ok(Ok(event)) => events.push(event),
                Ok(Err(error)) => self.say("unreadable", log::error, || {
                    unreadable(&format!("a `Delivery` of {}", self.base), &error)
                }),
                Err(TooLong) => self.say("too large", log::error, || {
                    let base = &self.base;
                    format!("an event of {base} is larger than Remote::max_answer allows")
                }),
            }
        }
        Ok(events)
    }

    // Renews or confirms an event, and says whether that changed anything.
    pub(super) async fn tell(&self, path: &str, ticket: &Ticket) -> Result<bool, String> {
        let deadline = after(self.timeout);
        let answer = self.post(path, json(ticket), deadline).await?;
        self.accepted(&answer)?;
        let body = self.read(answer.body, deadline).await?;
        serde_json::from_slice::<Done>(&body)
            .map(|done| done.done)
            .map_err(|error| unreadable(&format!("the `Done` of {}", self.base), &error))
    }
}

struct Calls(Arc<Target>);

// `Bus::send` and `Bus::stream` of `C` go to `target` from now on.
pub(super) fn send_to<C: AnyCommand>(bus: &Bus, target: Arc<Target>) -> Result<(), StartupError> {
    bus.set_sender::<C>(Calls(target))
}

impl CommandSender for Calls {
    fn send(&self, name: &'static str, payload: JsonText) -> BoxFuture<'static, Result<JsonText>> {
        let target = self.0.clone();
        Box::pin(async move { target.call(name, payload).await })
    }

    fn send_queued(
        &self,
        name: &'static str,
        payload: JsonText,
    ) -> BoxFuture<'static, Result<JsonText>> {
        let target = self.0.clone();
        Box::pin(async move { target.call_queued(name, payload).await })
    }

    fn stream(
        &self,
        name: &'static str,
        payload: JsonText,
    ) -> BoxFuture<'static, Result<CommandStream<JsonText>>> {
        Box::pin(self.0.clone().open(name, payload))
    }
}

// Every `Remote` of a started application, for the receive loops and for `TestApp`.
pub(super) struct Links(pub(super) Vec<Link>);

pub(super) struct Link {
    pub(super) remote: Arc<Remote>,
    pub(super) target: Arc<Target>,
}

pub(super) fn install(mut app: App, remotes: &[Arc<Remote>]) -> App {
    for (number, remote) in (1..).zip(remotes) {
        app = app
            .require_setting(
                format!("Remote::new (the URL of remote {number})"),
                remote.url.clone(),
            )
            .require_setting(
                format!("Remote::new (the key of remote {number})"),
                remote.key.clone(),
            );
    }
    let remotes = remotes.to_vec();
    app.provide(Phase::BeforeServices, |startup| async move {
        connect(&startup, remotes).map(|()| step::Remote)
    })
    .background(subscriber::run)
}

fn connect(startup: &Startup, remotes: Vec<Arc<Remote>>) -> Result<(), BoxError> {
    let bus: Bus = startup.get()?;
    let mut links = Vec::new();
    for (url, key, remote) in joined(startup, &remotes)? {
        let target = Arc::new(Target::new(&url, &key, &remote)?);
        if url.scheme() == "http" && !this_machine(&url) {
            if remote.cnsa_only {
                return Err(format!(
                    "Remote::cnsa_only: {} is plain http:// to another machine, which has no \
                     encryption at all: use https://",
                    target.base
                )
                .into());
            }
            log::warn(&format!(
                "Remote::new: {} is plain http:// to another machine, so its key travels \
                 unencrypted: use https://",
                target.base
            ));
        }
        for called in &remote.commands {
            (called.set_sender)(&bus, target.clone())?;
            log::info(&format!(
                "command {} -> {} (remote)",
                called.command.name, target.base
            ));
        }
        for subscription in &remote.subscriptions {
            log::info(&format!(
                "event {} <- {} as `{}`",
                subscription.event.name, target.base, subscription.subscriber
            ));
        }
        links.push(Link {
            remote: Arc::new(remote),
            target,
        });
    }
    startup.insert(Arc::new(Links(links)));
    Ok(())
}

// The address as paths are added to it.
fn base(url: &reqwest::Url) -> &str {
    url.as_str().trim_end_matches('/')
}

// Every `Remote` with its address and key, those with the same address made one. A command is
// listed at one address.
fn joined(
    startup: &Startup,
    remotes: &[Arc<Remote>],
) -> Result<Vec<(reqwest::Url, String, Remote)>, BoxError> {
    let mut joined: Vec<(reqwest::Url, String, Remote)> = Vec::new();
    for remote in remotes {
        let url = base_url(&startup.resolve(&remote.url)?)
            .map_err(|why| unusable("Remote::new", "URL", &remote.url, why))?;
        let key = shared_key(startup, &remote.key, "Remote::new")?;
        match joined
            .iter_mut()
            .find(|(other, ..)| base(other) == base(&url))
        {
            Some((_, other, one)) => {
                if !bool::from(other.as_bytes().ct_eq(key.as_bytes())) {
                    return Err(format!(
                        "two Remotes at {} have different keys: give them the same one",
                        base(&url)
                    )
                    .into());
                }
                one.join(remote);
            }
            None => joined.push((url, key, Remote::clone(remote))),
        }
    }
    let mut sent: HashMap<TypeId, &reqwest::Url> = HashMap::new();
    let mut twice = Vec::new();
    for (url, _, remote) in &joined {
        for called in &remote.commands {
            if let Some(other) = sent.insert(called.command.id, url) {
                twice.push(format!(
                    "`{}` is listed on a Remote at {} and on one at {}: list it at one address",
                    short_name(called.command.type_name),
                    base(other),
                    base(url)
                ));
            }
        }
    }
    match twice.is_empty() {
        true => Ok(joined),
        false => Err(twice.join("; ").into()),
    }
}

// Whether the address is of this machine, where nothing travels that another could read.
fn this_machine(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let address = host.trim_start_matches('[').trim_end_matches(']');
    match address.parse::<IpAddr>() {
        Ok(address) => address.to_canonical().is_loopback(),
        Err(_) => host == "localhost" || host.ends_with(".localhost"),
    }
}
