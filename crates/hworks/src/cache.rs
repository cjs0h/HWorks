use std::any::TypeId;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, header};

use crate::app::{App, Model, Phase};
use crate::auth::SignInScheme;
use crate::binding::FieldSource;
use crate::cookie_auth::CookieAuth;
use crate::endpoint::{Config, Endpoint, EndpointMeta};
use crate::log;
use crate::openapi::{CallerHeaders, SignInHeaders};
use crate::pipeline::{Around, Call, Next};
use crate::response::Reply;
use crate::server_cache::vary_by_headers;
use crate::services::Services;

// The `Cache-Control` and `Vary` headers of an endpoint. Nothing is stored on the server.
#[derive(Clone, Debug)]
pub struct CacheSettings {
    // `None` is `no-store`.
    max_age: Option<Duration>,
    // `None` follows the endpoint's access setting.
    public: Option<bool>,
    vary: Vec<String>,
}

impl CacheSettings {
    pub fn new(max_age: Duration) -> Self {
        Self {
            max_age: Some(max_age),
            public: None,
            vary: Vec::new(),
        }
    }

    pub fn no_store() -> Self {
        Self {
            max_age: None,
            public: None,
            vary: Vec::new(),
        }
    }

    // Lets shared caches keep the response and give it to any caller.
    pub fn public(mut self) -> Self {
        self.public = Some(true);
        self
    }

    pub fn private(mut self) -> Self {
        self.public = Some(false);
        self
    }

    pub fn vary_by<S: Into<String>>(mut self, headers: impl IntoIterator<Item = S>) -> Self {
        self.vary.extend(headers.into_iter().map(Into::into));
        self
    }

    // `guest` is set when the response was not made for a caller. `credentials` are the request
    // headers that can carry one, `None` when not all of them are known.
    fn write(&self, guest: bool, credentials: Option<&[HeaderName]>, headers: &mut HeaderMap) {
        let value = match self.max_age {
            None => HeaderValue::from_static("no-store"),
            Some(max_age) => {
                let open = guest && credentials.is_some();
                let scope = if self.public.unwrap_or(open) {
                    "public"
                } else {
                    "private"
                };
                let value = format!("{scope}, max-age={}", max_age.as_secs());
                HeaderValue::try_from(value).expect("letters and digits make a header value")
            }
        };
        // A header the handler chose for this response stays.
        headers.entry(header::CACHE_CONTROL).or_insert(value);
        if !self.vary.is_empty()
            && let Ok(vary) = HeaderValue::try_from(self.vary.join(", "))
        {
            headers.append(header::VARY, vary);
        }
        // Without it, a cache gives what one caller got to the next one, in a browser too, and
        // a guest's copy to a caller. `*` keeps the answer from being used again at all.
        if self.max_age.is_some() && self.public != Some(true) {
            let any = [HeaderName::from_static("*")];
            for name in credentials.unwrap_or(&any) {
                vary_on(headers, name);
            }
        }
    }
}

pub(crate) fn vary_on(headers: &mut HeaderMap, name: &HeaderName) {
    let listed = headers
        .get_all(header::VARY)
        .iter()
        .flat_map(directives)
        .any(|found| found.eq_ignore_ascii_case(name.as_str()));
    if !listed {
        headers.append(header::VARY, HeaderValue::from(name.clone()));
    }
}

// What sign-in reads from a request.
#[derive(Clone)]
struct Credentials {
    // `None` when something does not name the header it reads, or reads none.
    headers: Option<Vec<HeaderName>>,
    // `App::cookie_auth` is on.
    cookie_sign_in: bool,
}

impl Credentials {
    fn of(model: &Model) -> Self {
        let built_in = model.sign_in().iter().filter_map(|scheme| match scheme {
            SignInScheme::Bearer => Some(Some(header::AUTHORIZATION)),
            SignInScheme::Cookie(_) => Some(Some(header::COOKIE)),
            // No header tells one certificate from another.
            SignInScheme::ClientCertificate => Some(None),
            SignInScheme::Custom(_) => None,
        });
        // One entry for each custom scheme, empty when its authenticator does not say.
        let custom = model.extensions().get::<SignInHeaders>();
        let custom = custom.into_iter().flat_map(|all| &all.0);
        let custom = custom.map(|(_, header)| HeaderName::try_from(*header).ok());
        let of_callers = model.extensions().get::<CallerHeaders>();
        let of_callers = of_callers.into_iter().flat_map(|all| &all.0);
        let of_callers = of_callers.map(|header| HeaderName::try_from(*header).ok());
        Self {
            headers: built_in.chain(custom).chain(of_callers).collect(),
            cookie_sign_in: model.extensions().get::<CookieAuth>().is_some(),
        }
    }
}

impl<E: Endpoint> Config<E> {
    pub fn cache(&mut self, max_age: Duration) -> &mut Self {
        self.cache_with(CacheSettings::new(max_age))
    }

    pub fn cache_with(&mut self, settings: CacheSettings) -> &mut Self {
        self.extensions_mut().insert(settings);
        self
    }
}

// What `c.cache_with` says the response varies by.
pub(crate) fn varies_by(endpoint: &EndpointMeta) -> &[String] {
    let settings = endpoint.extensions.get::<CacheSettings>();
    settings.map_or(&[], |settings| &settings.vary)
}

// Whether the endpoint lets a cache keep its response, which `no_store` does not.
pub(crate) fn stores(endpoint: &EndpointMeta) -> bool {
    let settings = endpoint.extensions.get::<CacheSettings>();
    settings.is_some_and(|settings| settings.max_age.is_some())
}

// An `Around` hook, not a `Finisher`, because only it knows whether the caller is signed in.
struct CacheHeaders;

impl Around for CacheHeaders {
    fn applies(&self, endpoint: &EndpointMeta) -> bool {
        endpoint.extensions.get::<CacheSettings>().is_some()
            || !vary_by_headers(endpoint).is_empty()
    }

    async fn around(&self, call: Call, next: Next) -> Reply {
        let mut reply = next.run().await;
        if reply.status().is_success() {
            if let Some(settings) = call.endpoint.extensions.get::<CacheSettings>() {
                // What is made for a caller may be theirs alone, even on an anonymous endpoint.
                let guest = call.endpoint.access.is_anonymous()
                    && call.principal.is_none()
                    && !call.head.headers.contains_key(header::AUTHORIZATION);
                let credentials = call.services.get::<Credentials>().and_then(|c| c.headers);
                settings.write(guest, credentials.as_deref(), reply.headers_mut());
            }
            // What a stored answer differs by, every other cache must tell apart too.
            for name in vary_by_headers(&call.endpoint) {
                if let Ok(name) = HeaderName::try_from(name.as_str()) {
                    vary_on(reply.headers_mut(), &name);
                }
            }
        }
        reply
    }
}

// The endpoints already warned about, so that requests cannot fill the log.
#[derive(Clone, Default)]
struct CookieWarnings(Arc<Mutex<HashSet<TypeId>>>);

impl CookieWarnings {
    fn first(&self, endpoint: TypeId) -> bool {
        let mut warned = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        warned.insert(endpoint)
    }
}

// The last word on a response. It runs after the finishers, which may still add a cookie.
pub(crate) fn seal(endpoint: &EndpointMeta, services: &Services, headers: &mut HeaderMap) {
    let settings = endpoint.extensions.get::<CacheSettings>();
    let public = headers.get_all(header::CACHE_CONTROL).iter().any(is_public);
    // A cache that keeps a cookie hands it to the next client, whatever the endpoint asked for.
    if headers.contains_key(header::SET_COOKIE) && (settings.is_some() || public) {
        let no_store = HeaderValue::from_static("no-store");
        headers.insert(header::CACHE_CONTROL, no_store);
        let warnings = services.get::<CookieWarnings>();
        if warnings.is_some_and(|warnings| warnings.first(endpoint.type_id)) {
            log::warn(&format!(
                "`{}` sends a cookie, which no cache may keep: the response goes out with \
                 Cache-Control: no-store",
                endpoint.name
            ));
        }
        return;
    }
    if settings.is_none() || !public {
        return;
    }
    // With cookie sign-in, what is kept for one caller's cookie is not given to another's.
    let cookies = services
        .get::<Credentials>()
        .is_some_and(|c| c.cookie_sign_in);
    if cookies {
        vary_on(headers, &header::COOKIE);
    }
    // What the endpoint reads from a header may differ from one caller to another.
    let bound = endpoint.request.fields.iter();
    for field in bound.filter(|field| field.source == FieldSource::Header) {
        if let Ok(name) = HeaderName::try_from(field.wire_name.as_str()) {
            headers.append(header::VARY, HeaderValue::from(name));
        }
    }
}

pub(crate) fn directives(value: &HeaderValue) -> impl Iterator<Item = &str> {
    value.to_str().unwrap_or_default().split(',').map(str::trim)
}

fn is_public(value: &HeaderValue) -> bool {
    directives(value).any(|d| d.eq_ignore_ascii_case("public"))
}

fn check(model: &Model, problems: &mut Vec<String>) {
    for endpoint in model.endpoints() {
        let Some(settings) = endpoint.extensions.get::<CacheSettings>() else {
            continue;
        };
        if endpoint.method != Method::GET {
            problems.push(format!(
                "`{}` is cached, but it is a {} endpoint: only GET endpoints can be cached, so \
                 remove c.cache or c.cache_with",
                endpoint.name, endpoint.method
            ));
        }
        if let Some(max_age) = settings.max_age
            && max_age.as_secs() == 0
        {
            problems.push(format!(
                "`{}` is cached for {max_age:?}, which is sent as max-age=0: give at least one \
                 second, or use c.cache_with(CacheSettings::no_store())",
                endpoint.name
            ));
        }
        for name in &settings.vary {
            if HeaderName::try_from(name.as_str()).is_err() {
                problems.push(format!(
                    "`{}` varies by {name:?}, which is not a header name: give vary_by names \
                     such as \"accept-language\"",
                    endpoint.name
                ));
            }
        }
    }
}

pub(crate) fn install(app: App) -> App {
    app.around(CacheHeaders)
        .check(check)
        .on_start(Phase::BeforeServices, |startup| async move {
            startup.insert(Credentials::of(startup.model()));
            startup.insert(CookieWarnings::default());
            Ok(())
        })
}
