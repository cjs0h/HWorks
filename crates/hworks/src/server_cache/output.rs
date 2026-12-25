// Whole responses kept on the server, for the endpoints that ask with `c.output_cache`.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::http::header::{AGE, CACHE_CONTROL, SET_COOKIE, VARY};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::future::BoxFuture;

use super::flight::{Lead, Seat, Turn, received};
use super::{Cache, LONGEST, RESPONSE};
use crate::app::Model;
use crate::auth::{Principal, RequestHead};
use crate::binding::{FieldInfo, FieldSource};
use crate::cache::varies_by;
use crate::digest::{Digest, digest, header_digest, uris};
use crate::endpoint::{Config, Endpoint, EndpointMeta};
use crate::errors::{ApiError, Result};
use crate::idempotency::idempotent;
use crate::log;
use crate::pipeline::{Around, Call, Next, Progress, Runtime};
use crate::response::{
    Reply, Unread, error_reply, kept_headers, read_headers, read_whole, write_headers,
};
use crate::services::walk::{
    EarlierPostTakesCaller, GlobalTakesCaller, OwnPostProcessors, TakesCaller, short_name,
};

const SHORTEST: Duration = Duration::from_secs(1);
// Claims that change with each token and say nothing about the caller.
const PER_TOKEN: [&str; 4] = ["exp", "iat", "nbf", "jti"];

#[derive(Clone, Debug)]
pub struct OutputCache {
    ttl: Duration,
    tags: Vec<String>,
    vary: Vec<String>,
    shared: bool,
}

impl OutputCache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            tags: Vec::new(),
            vary: Vec::new(),
            shared: false,
        }
    }

    /// `Cache::evict_tag` with it drops what is kept for the endpoint.
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    /// Keeps an answer for each value of this header. Name every header, `cookie` included, that
    /// changes the answer and is not a field of the request, such as one that a processor reads:
    /// otherwise callers who differ in it get one answer.
    pub fn vary_by_header(mut self, header: impl Into<String>) -> Self {
        self.vary.push(header.into());
        self
    }

    /// One answer for every caller who passes the access check.
    pub fn shared(mut self) -> Self {
        self.shared = true;
        self
    }
}

impl<E: Endpoint> Config<E> {
    /// Keeps the answer on the server for `ttl`, for each caller and each request. While it is
    /// kept, neither `handle` nor the endpoint's own post-processors run. Requests are told apart
    /// by their fields alone: see [`OutputCache::vary_by_header`] for what else is read.
    pub fn output_cache(&mut self, ttl: Duration) -> &mut Self {
        self.output_cache_with(OutputCache::new(ttl))
    }

    pub fn output_cache_with(&mut self, settings: OutputCache) -> &mut Self {
        self.extensions_mut().insert(settings);
        self
    }
}

// Whether the endpoint's answers are kept on the server.
pub(crate) fn stores(endpoint: &EndpointMeta) -> bool {
    endpoint.extensions.get::<OutputCache>().is_some()
}

// The headers `vary_by_header` names, which other caches have to be told of too.
pub(crate) fn vary_by_headers(endpoint: &EndpointMeta) -> &[String] {
    let settings = endpoint.extensions.get::<OutputCache>();
    settings.map_or(&[], |settings| &settings.vary)
}

pub(super) struct StoredResponses;

impl Around for StoredResponses {
    fn applies(&self, endpoint: &EndpointMeta) -> bool {
        endpoint.extensions.get::<OutputCache>().is_some()
    }

    async fn around(&self, call: Call, next: Next) -> Reply {
        if let Some(cache) = call.services.get::<Cache>()
            && let Some(settings) = call.endpoint.extensions.get::<OutputCache>()
            // Read before anything of the request runs: an answer made from data older than an
            // eviction is then not found after it. Without the versions nothing is cached.
            && let Some(stamp) = cache.stamp(&settings.tags, settings.ttl).await
        {
            let principal = call.principal.as_deref();
            let stored = Stored {
                key: key(
                    &call.endpoint,
                    &call.head,
                    principal,
                    settings.shared,
                    &stamp,
                ),
                ttl: settings.ttl,
                shared: settings.shared,
                endpoint: call.endpoint.clone(),
                runtime: call.runtime.clone(),
                cache,
            };
            call.innermost(move |progress, pipeline| Box::pin(stored.answer(progress, pipeline)));
        }
        next.run().await
    }
}

// One request to an endpoint that caches its output.
struct Stored {
    cache: Cache,
    endpoint: Arc<EndpointMeta>,
    runtime: Arc<Runtime>,
    key: String,
    ttl: Duration,
    shared: bool,
}

// What a request that found nothing holds until it has its own answer. Dropped without one
// published, those who wait run `handle` at once.
struct Miss {
    // `None` after waiting for an answer that did not come.
    lead: Option<Lead>,
    // Unset when the store did not answer: it is not asked again for this request.
    store: bool,
    _seat: Seat,
}

impl Stored {
    // Around the pipeline, inside every hook.
    async fn answer(self, progress: Arc<Progress>, pipeline: BoxFuture<'static, Reply>) -> Reply {
        let missed = Arc::new(Mutex::new(None));
        let (cache, key, left) = (self.cache.clone(), self.key.clone(), missed.clone());
        let shared = self.shared;
        progress.answer_with(move |asked| {
            Box::pin(async move {
                // What is made after asking who calls may be for this caller alone.
                if shared && asked {
                    return None;
                }
                match look_up(&cache, &key).await {
                    Ok(reply) => Some(reply),
                    Err(miss) => {
                        *left.lock().unwrap_or_else(PoisonError::into_inner) = Some(miss);
                        None
                    }
                }
            })
        });
        let reply = pipeline.await;
        let miss = missed.lock().unwrap_or_else(PoisonError::into_inner).take();
        match miss {
            // Neither stored nor handed to those who wait, who go on once `miss` is dropped.
            _ if self.shared && progress.asked() => {
                self.report_asked();
                reply
            }
            Some(miss) => self.keep(miss, reply).await,
            None => reply,
        }
    }

    // Once for each endpoint, not for every request.
    fn report_asked(&self) {
        let reported = &self.cache.core.reported;
        let mut reported = reported.lock().unwrap_or_else(PoisonError::into_inner);
        if reported.insert(self.endpoint.type_id) {
            log::warn(&format!(
                "`{}` shares its cached output between callers, but a processor asked who calls \
                 with principal(), so nothing is kept: remove shared() to keep an answer for each \
                 caller",
                self.endpoint.name
            ));
        }
    }

    // `miss` lives until the store has the answer, so that no one runs `handle` in between.
    async fn keep(&self, miss: Miss, mut reply: Reply) -> Reply {
        if !self.may_keep(&reply) {
            return reply;
        }
        let limit = self.cache.core.entry_limit.saturating_sub(self.key.len());
        // A stream whose end is not known is never read.
        let Some(length) = reply.length() else {
            return reply;
        };
        if length > limit as u64 {
            self.say_too_large();
            return reply;
        }
        if reply.body().is_none() {
            reply = match read_whole(reply.into_response(), limit).await {
                Ok(reply) => reply,
                // Part of it is gone, so there is nothing left to send.
                Err(Unread::NotKept(why) | Unread::Broken(why)) => {
                    let name = &self.endpoint.name;
                    let why =
                        format!("an answer of `{name}` could not be read to be cached: {why}");
                    return error_reply(&self.runtime.error_maps, ApiError::internal(why));
                }
            };
        }
        let Some(body) = reply.body() else {
            return reply;
        };
        let record = record(reply.headers(), body);
        if record.len() > limit {
            self.say_too_large();
            return reply;
        }
        if let Some(lead) = &miss.lead {
            lead.publish(record.clone());
        }
        if miss.store {
            let ttl = self.ttl.min(LONGEST);
            let _ = self.cache.core.store.set(&self.key, record, ttl).await;
        }
        reply
    }

    // Whether this answer may be given to another request with the same key.
    fn may_keep(&self, reply: &Reply) -> bool {
        let headers = reply.headers();
        reply.status() == StatusCode::OK
            && !headers.contains_key(SET_COOKIE)
            && every_directive(headers, CACHE_CONTROL, |directive| {
                let name = directive.split('=').next().unwrap_or_default().trim();
                !name.eq_ignore_ascii_case("no-store") && !name.eq_ignore_ascii_case("private")
            })
            // One that varies by a header the key lacks would be given whatever its value.
            && every_directive(headers, VARY, |name| {
                name.is_empty()
                    || keyed_headers(&self.endpoint).any(|keyed| keyed.eq_ignore_ascii_case(name))
            })
    }

    fn say_too_large(&self) {
        if self.cache.core.too_large.may_say() {
            log::warn(&format!(
                "an answer of `{}` was not cached: it is over CacheStorage::max_entry_size",
                self.endpoint.name
            ));
        }
    }
}

// A value that is not text passes nothing.
fn every_directive(headers: &HeaderMap, name: HeaderName, passes: impl Fn(&str) -> bool) -> bool {
    headers.get_all(name).iter().all(|value| {
        let text = value.to_str();
        text.is_ok_and(|text| text.split(',').all(|directive| passes(directive.trim())))
    })
}

// The stored answer, or else what is needed to keep the one `handle` gives.
async fn look_up(cache: &Cache, key: &str) -> Result<Reply, Miss> {
    let first = kept(cache, key).await;
    if let Ok(Some((_, reply))) = first {
        return Ok(reply);
    }
    let answers = first.is_ok();
    let seat = cache.core.flights.sit(key);
    // The tag versions are part of the key, so all who meet here want the same answer.
    let lead = match seat.turn(&Bytes::new()) {
        Turn::Lead(lead) => {
            // Another may have stored it since it was looked for.
            if answers && let Ok(Some((record, reply))) = kept(cache, key).await {
                lead.publish(record);
                return Ok(reply);
            }
            Some(lead)
        }
        Turn::Wait(done) => {
            if let Some(reply) = received(done).await.and_then(|record| replay(&record)) {
                return Ok(reply);
            }
            None
        }
    };
    Err(Miss {
        lead,
        store: answers,
        _seat: seat,
    })
}

// The record under the key and the answer it holds. `Err` when the store did not answer.
async fn kept(cache: &Cache, key: &str) -> Result<Option<(Bytes, Reply)>> {
    let record = cache.core.store.get(key).await?;
    Ok(record.and_then(|record| {
        let reply = replay(&record)?;
        Some((record, reply))
    }))
}

// In milliseconds since 1970.
fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.unwrap_or_default().as_millis() as u64
}

// When it was stored, the length of the headers, the headers and the body.
fn record(headers: &HeaderMap, body: &[u8]) -> Bytes {
    let headers = write_headers(&kept_headers(headers));
    let length = (headers.len() as u32).to_be_bytes();
    Bytes::from([&now().to_be_bytes()[..], &length, &headers, body].concat())
}

fn replay(record: &Bytes) -> Option<Reply> {
    let (at, rest) = record.split_first_chunk()?;
    let (length, rest) = rest.split_first_chunk()?;
    let (headers, body) = rest.split_at_checked(u32::from_be_bytes(*length) as usize)?;
    let mut headers = read_headers(headers)?;
    // With `c.cache`, a client counts the lifetime from when the answer was made.
    let age = now().saturating_sub(u64::from_be_bytes(*at)) / 1000;
    // One the handler gave an age was that old already.
    let given = headers
        .get(AGE)
        .and_then(|given| given.to_str().ok()?.parse().ok());
    headers.insert(
        AGE,
        HeaderValue::from(age.saturating_add(given.unwrap_or(0))),
    );
    Some(Reply::new(StatusCode::OK, headers, record.slice_ref(body)))
}

// The request headers in the key: the host, those the request type binds, those of
// `vary_by_header` and those of `c.cache_with`.
fn keyed_headers(endpoint: &EndpointMeta) -> impl Iterator<Item = &str> {
    let fields = endpoint.request.fields.iter();
    let bound = fields
        .filter(|field| field.source == FieldSource::Header)
        .map(|field| field.wire_name.as_str());
    let own = vary_by_headers(endpoint).iter();
    let named = own.chain(varies_by(endpoint)).map(String::as_str);
    std::iter::once("host").chain(bound).chain(named)
}

// What an answer is kept under: what the request asks for, and who asks.
fn key(
    endpoint: &EndpointMeta,
    head: &RequestHead,
    principal: Option<&Principal>,
    shared: bool,
    stamp: &[u8],
) -> String {
    let [asked, bound] = uris(head).map(Uri::to_string);
    let version = format!("{:?}", endpoint.version);
    let headers = header_digest(head, keyed_headers(endpoint));
    let caller = match principal {
        _ if shared => digest([&b"shared"[..]]),
        // Credentials that signed no one in may still be read by a processor.
        None => digest([&b"guest"[..], &header_digest(head, ["authorization"])]),
        Some(principal) => caller(principal, &endpoint.request.fields),
    };
    let key = digest([
        endpoint.type_name.as_bytes(),
        endpoint.path.as_bytes(),
        version.as_bytes(),
        head.method.as_str().as_bytes(),
        asked.as_bytes(),
        bound.as_bytes(),
        &headers,
        &caller,
        stamp,
    ]);
    format!("{RESPONSE}{}", URL_SAFE_NO_PAD.encode(key))
}

// Everything that says who the caller is and what they may do.
fn caller(principal: &Principal, fields: &[FieldInfo]) -> Digest {
    let read = |name: &str| {
        let mut fields = fields.iter();
        fields.any(|field| field.source == FieldSource::Claim && field.wire_name == name)
    };
    let mut claims: Vec<_> = principal
        .claims
        .iter()
        .filter(|(name, _)| !PER_TOKEN.contains(&name.as_str()) || read(name))
        .map(|(name, value)| [name.clone(), value.to_string()])
        .collect();
    claims.sort_unstable();
    digest([
        &b"signed in"[..],
        principal.id.as_bytes(),
        &listed(&principal.roles),
        &listed(&principal.permissions),
        &digest(claims.iter().flatten().map(String::as_bytes)),
    ])
}

// The same whatever the order of the names.
fn listed(names: &[String]) -> Digest {
    let mut names: Vec<&[u8]> = names.iter().map(String::as_bytes).collect();
    names.sort_unstable();
    digest(names)
}

pub(super) fn check(model: &Model, problems: &mut Vec<String>) {
    let everywhere = model.extensions().get::<GlobalTakesCaller>();
    let earlier_post = model.extensions().get::<EarlierPostTakesCaller>();
    for endpoint in model.endpoints() {
        let Some(settings) = endpoint.extensions.get::<OutputCache>() else {
            continue;
        };
        let name = &endpoint.name;
        if endpoint.method != Method::GET {
            problems.push(format!(
                "`{name}` caches its output, but it is a {} endpoint: only GET endpoints can be \
                 cached, so remove c.output_cache or c.output_cache_with",
                endpoint.method
            ));
        }
        if !endpoint.response.doc.storable {
            let response = short_name(endpoint.response.type_name);
            problems.push(format!(
                "`{name}` caches its output, but its response `{response}` cannot be stored and \
                 sent again: remove c.output_cache or use another response type"
            ));
        }
        if idempotent(endpoint) {
            problems.push(format!(
                "`{name}` is idempotent and caches its output: remove idempotent() or \
                 c.output_cache"
            ));
        }
        if settings.ttl < SHORTEST {
            problems.push(format!(
                "`{name}` caches its output for less than a second: give c.output_cache one \
                 second or more"
            ));
        }
        for header in &settings.vary {
            if HeaderName::try_from(header.as_str()).is_err() {
                problems.push(format!(
                    "`{name}` varies its cached output by {header:?}, which is not a header \
                     name: give vary_by_header names such as \"accept-language\""
                ));
            }
        }
        if !settings.shared {
            continue;
        }
        let mut fields = endpoint.request.fields.iter();
        if let Some(field) = fields.find(|field| field.source == FieldSource::Claim) {
            let request = short_name(endpoint.request.type_name);
            problems.push(format!(
                "`{name}` shares its cached output between callers, but the field `{}` of \
                 `{request}` is a claim of the caller: remove shared()",
                field.name
            ));
        }
        if let Some(TakesCaller { owner, field }) = endpoint.extensions.get::<TakesCaller>() {
            problems.push(format!(
                "`{name}` shares its cached output between callers, but `{owner}` takes the \
                 signed-in caller into `{field}`: remove shared()"
            ));
        }
        if let Some(GlobalTakesCaller(TakesCaller { owner, field })) = everywhere {
            problems.push(format!(
                "`{name}` shares its cached output between callers, but every request runs \
                 `{owner}`, which takes the signed-in caller into `{field}`: remove shared()"
            ));
        }
        if let Some(EarlierPostTakesCaller(TakesCaller { owner, field })) = earlier_post
            && endpoint.extensions.get::<OwnPostProcessors>().is_some()
        {
            problems.push(format!(
                "`{name}` shares its cached output between callers, but `{owner}`, which every \
                 request runs before the endpoint's post-processors, takes the signed-in caller \
                 into `{field}`: remove shared()"
            ));
        }
    }
}
