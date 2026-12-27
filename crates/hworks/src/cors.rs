use std::any::TypeId;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::header::{
    ACCEPT_RANGES, ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS,
    ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS,
    ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_METHOD, AUTHORIZATION, CONTENT_DISPOSITION,
    CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_MATCH, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE,
    IF_UNMODIFIED_SINCE, LOCATION, ORIGIN, RANGE, RETRY_AFTER, SET_COOKIE,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use url::Url;

use crate::app::{App, Model, Phase};
use crate::auth::SignInScheme;
use crate::binding::FieldSource;
use crate::cache::{directives, vary_on};
use crate::errors::StartupError;
use crate::file_response::FileResponse;
use crate::openapi::{CallerHeaders, RequiredHeaders, SignInHeaders};
use crate::rate_limit::throttle_header;
use crate::response::REPLAYED;
use crate::services::Services;
use crate::setting::Setting;

// The methods an endpoint can have.
const METHODS: HeaderValue = HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE");
const DEFAULT_MAX_AGE: Duration = Duration::from_secs(600);

#[derive(Clone, Debug)]
pub struct Cors {
    origins: Vec<Setting>,
    any_origin: bool,
    credentials: bool,
    allowed: Vec<String>,
    exposed: Vec<String>,
    max_age: Duration,
}

impl Cors {
    pub fn new() -> Self {
        Self {
            origins: Vec::new(),
            any_origin: false,
            credentials: false,
            allowed: Vec::new(),
            exposed: Vec::new(),
            max_age: DEFAULT_MAX_AGE,
        }
    }

    // `scheme://host[:port]`, as a browser sends it. Commas separate several.
    pub fn allow_origin(mut self, origin: impl Into<Setting>) -> Self {
        self.origins.push(origin.into());
        self
    }

    pub fn allow_any_origin(mut self) -> Self {
        self.any_origin = true;
        self
    }

    // Lets the named origins send cookies and read what comes back.
    pub fn allow_credentials(mut self) -> Self {
        self.credentials = true;
        self
    }

    pub fn allow_headers<S: Into<String>>(mut self, headers: impl IntoIterator<Item = S>) -> Self {
        self.allowed.extend(headers.into_iter().map(Into::into));
        self
    }

    pub fn expose_headers<S: Into<String>>(mut self, headers: impl IntoIterator<Item = S>) -> Self {
        self.exposed.extend(headers.into_iter().map(Into::into));
        self
    }

    // How long a browser may remember the answer to a preflight.
    pub fn max_age(mut self, max_age: Duration) -> Self {
        self.max_age = max_age;
        self
    }

    // What is wrong with it, as far as that shows before the environment is read.
    fn check(&self, problems: &mut Vec<String>) {
        if self.any_origin && self.credentials {
            problems.push(
                "App::cors: credentials cannot be allowed for any origin: name the origins with \
                 .allow_origin(..) instead of .allow_any_origin(), or remove \
                 .allow_credentials()"
                    .to_owned(),
            );
        }
        if self.any_origin && !self.origins.is_empty() {
            problems.push(
                "App::cors: `Cors` calls both .allow_any_origin() and .allow_origin(..): keep \
                 one of them"
                    .to_owned(),
            );
        }
        if !self.any_origin && self.origins.is_empty() {
            problems.push(
                "App::cors: `Cors` allows no origin: add \
                 .allow_origin(\"https://app.example.com\") or .allow_any_origin()"
                    .to_owned(),
            );
        }
        let literal = self.origins.iter().filter(|s| s.literal().is_some());
        problems.extend(read(literal).1);
        for (call, names) in [
            ("allow_headers", &self.allowed),
            ("expose_headers", &self.exposed),
        ] {
            for name in names {
                if name == "*" || HeaderName::try_from(name.as_str()).is_err() {
                    problems.push(format!(
                        "App::cors: .{call} names {name:?}, which is not a header name: list \
                         each one, such as \"x-tenant\""
                    ));
                }
            }
        }
    }

    // What is wrong with the origins from the environment. `check` has seen the literal ones.
    pub(crate) fn unreadable(&self) -> Vec<String> {
        let settings = self.origins.iter().filter(|s| s.literal().is_none());
        read(settings).1
    }

    fn rules(&self, model: &Model) -> Result<Rules, StartupError> {
        let (origins, problems) = read(&self.origins);
        if !problems.is_empty() {
            return Err(StartupError::all(problems));
        }
        let sent = [
            LOCATION,
            RETRY_AFTER,
            HeaderName::from_static(REPLAYED),
            CONTENT_DISPOSITION,
            ETAG,
            ACCEPT_RANGES,
            CONTENT_RANGE,
        ];
        // Browsers keep `Set-Cookie` from scripts whatever is listed.
        let documented = model.endpoints().iter();
        let documented = documented
            .flat_map(|endpoint| &endpoint.response.doc.headers)
            .filter_map(|(name, _)| HeaderName::try_from(*name).ok())
            .filter(|name| name != SET_COOKIE);
        let exposed = sent
            .into_iter()
            .chain(documented)
            .chain(names(&self.exposed));
        Ok(Rules {
            origins,
            any_origin: self.any_origin,
            credentials: self.credentials,
            allowed: list(read_by(model).chain(names(&self.allowed)))?,
            exposed: list(exposed)?,
            max_age: HeaderValue::from(self.max_age.as_secs()),
        })
    }
}

impl Default for Cors {
    fn default() -> Self {
        Self::new()
    }
}

// The origins to compare with, and what keeps the others from being read.
fn read<'a>(settings: impl IntoIterator<Item = &'a Setting>) -> (Vec<HeaderValue>, Vec<String>) {
    let mut origins = Vec::new();
    let mut problems = Vec::new();
    for setting in settings {
        match setting.resolve() {
            Ok(value) => read_origins(setting, &value, &mut origins, &mut problems),
            Err(why) => problems.push(format!("App::cors: {why}")),
        }
    }
    (origins, problems)
}

// The origins one setting lists. A problem never shows a value from the environment.
fn read_origins(
    setting: &Setting,
    value: &str,
    origins: &mut Vec<HeaderValue>,
    problems: &mut Vec<String>,
) {
    for (index, item) in value.split(',').map(str::trim).enumerate() {
        match origin(item) {
            Some(origin) => origins.push(origin),
            None => {
                let what = match setting.env_origin() {
                    Some(from) => format!("item {} of {from}", index + 1),
                    None => format!("{item:?}"),
                };
                problems.push(format!(
                    "App::cors: {what} is not an origin as a browser sends it: give \
                     scheme://host[:port] with http or https, in lower case, without a path, a \
                     trailing slash or the default port, such as https://app.example.com"
                ));
            }
        }
    }
}

// A request's `Origin` is compared with this byte by byte, so only what a browser would write
// is taken: parsing and writing it again must change nothing.
fn origin(text: &str) -> Option<HeaderValue> {
    let url = Url::parse(text).ok()?;
    // One dot at the end makes a full name, which browsers send as it is.
    let host = url.host_str()?;
    let host = host.strip_suffix('.').unwrap_or(host);
    let exact = matches!(url.scheme(), "http" | "https")
        && !text.contains('*')
        && host.split('.').all(|label| !label.is_empty())
        && url.port() != Some(0)
        && url.origin().ascii_serialization() == text;
    exact.then(|| HeaderValue::from_str(text).ok()).flatten()
}

// Checked at start, so every one of them is a header name.
fn names(listed: &[String]) -> impl Iterator<Item = HeaderName> {
    listed
        .iter()
        .filter_map(|name| HeaderName::try_from(name.as_str()).ok())
}

// The request headers the application is known to read.
fn read_by(model: &Model) -> impl Iterator<Item = HeaderName> {
    let mut read = vec![CONTENT_TYPE];
    if model.sign_in().contains(&SignInScheme::Bearer) {
        read.push(AUTHORIZATION);
    }
    let custom = model.extensions().get::<SignInHeaders>();
    let custom = custom.into_iter().flat_map(|all| &all.0);
    // A scheme that names no header is documented as reading `authorization`.
    read.extend(custom.filter_map(|(_, name)| match *name {
        "" => Some(AUTHORIZATION),
        name => HeaderName::try_from(name).ok(),
    }));
    let of_callers = model.extensions().get::<CallerHeaders>();
    let of_callers = of_callers.into_iter().flat_map(|all| &all.0);
    read.extend(of_callers.filter_map(|name| HeaderName::try_from(*name).ok()));
    for endpoint in model.endpoints() {
        let fields = endpoint.request.fields.iter();
        let bound = fields.filter(|field| field.source == FieldSource::Header);
        let required = endpoint.extensions.get::<RequiredHeaders>();
        let bound = bound.filter_map(|field| HeaderName::try_from(&field.wire_name).ok());
        read.extend(bound);
        let required = required.into_iter().flat_map(RequiredHeaders::names);
        read.extend(required.filter_map(|name| HeaderName::try_from(name).ok()));
        read.extend(throttle_header(endpoint).cloned());
        // A client that reads events with `fetch` says where to go on from when it reconnects.
        if endpoint.response.doc.content_type == Some("text/event-stream") {
            read.push(HeaderName::from_static("last-event-id"));
        }
        // A file response answers conditional and range requests.
        if endpoint.response.type_id == TypeId::of::<FileResponse>() {
            read.extend([
                RANGE,
                IF_RANGE,
                IF_MATCH,
                IF_NONE_MATCH,
                IF_MODIFIED_SINCE,
                IF_UNMODIFIED_SINCE,
            ]);
        }
    }
    read.into_iter()
}

fn list(names: impl Iterator<Item = HeaderName>) -> Result<HeaderValue, StartupError> {
    let mut listed: Vec<HeaderName> = Vec::new();
    for name in names {
        if !listed.contains(&name) {
            listed.push(name);
        }
    }
    let text: Vec<&str> = listed.iter().map(HeaderName::as_str).collect();
    HeaderValue::try_from(text.join(", "))
        .map_err(|_| StartupError::new("App::cors: the header names could not be listed"))
}

struct Rules {
    // Empty with `any_origin`.
    origins: Vec<HeaderValue>,
    any_origin: bool,
    credentials: bool,
    allowed: HeaderValue,
    exposed: HeaderValue,
    max_age: HeaderValue,
}

#[derive(Clone)]
struct CorsRules(Arc<Rules>);

impl Rules {
    // What a handler or an inner layer exposed itself is kept. `*` is not a name.
    fn exposed_with(&self, headers: &HeaderMap) -> HeaderValue {
        let own = headers.get_all(ACCESS_CONTROL_EXPOSE_HEADERS);
        if own.iter().next().is_none() {
            return self.exposed.clone();
        }
        let all = std::iter::once(&self.exposed).chain(own);
        let names = all
            .flat_map(directives)
            .filter(|name| *name != "*")
            .filter_map(|name| HeaderName::try_from(name).ok());
        list(names).unwrap_or_else(|_| self.exposed.clone())
    }

    async fn answer(&self, request: Request, next: Next) -> Response {
        let mut sent = request.headers().get_all(ORIGIN).iter();
        let (origin, another) = (sent.next(), sent.next());
        let preflight = request.method() == Method::OPTIONS
            && origin.is_some()
            && request
                .headers()
                .contains_key(ACCESS_CONTROL_REQUEST_METHOD);
        // `*` goes out with or without an `Origin`, as a cache may hand the answer to either.
        let allowed = if self.any_origin {
            Some(HeaderValue::from_static("*"))
        } else {
            // A browser sends one `Origin`, so two are nobody's.
            origin
                .filter(|origin| another.is_none() && self.origins.contains(origin))
                .cloned()
        };
        // A preflight goes no further: no sign-in, limit or endpoint sees it.
        let mut response = if preflight {
            StatusCode::NO_CONTENT.into_response()
        } else {
            next.run(request).await
        };
        let headers = response.headers_mut();
        let exposed = self.exposed_with(headers);
        // Nothing set further in may let through what is refused here.
        headers.remove(ACCESS_CONTROL_ALLOW_ORIGIN);
        headers.remove(ACCESS_CONTROL_ALLOW_CREDENTIALS);
        headers.remove(ACCESS_CONTROL_EXPOSE_HEADERS);
        if !self.any_origin {
            vary_on(headers, &ORIGIN);
        }
        let Some(allowed) = allowed else {
            return response;
        };
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, allowed);
        if self.credentials {
            let yes = HeaderValue::from_static("true");
            headers.insert(ACCESS_CONTROL_ALLOW_CREDENTIALS, yes);
        }
        if preflight {
            headers.insert(ACCESS_CONTROL_ALLOW_METHODS, METHODS);
            headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, self.allowed.clone());
            headers.insert(ACCESS_CONTROL_MAX_AGE, self.max_age.clone());
        } else {
            headers.insert(ACCESS_CONTROL_EXPOSE_HEADERS, exposed);
        }
        response
    }
}

// Goes around everything else, so that no answer is without its headers.
pub(crate) fn wrap(router: Router, services: &Services) -> Router {
    let Some(CorsRules(rules)) = services.registered::<CorsRules>() else {
        return router;
    };
    router.layer(from_fn(move |request: Request, next: Next| {
        let rules = rules.clone();
        async move { rules.answer(request, next).await }
    }))
}

impl App {
    pub fn cors(mut self, cors: Cors) -> Self {
        // Called again, only the settings change.
        if self.extensions_mut().insert(cors).is_some() {
            return self;
        }
        self.provide(Phase::BeforeServices, |startup| async move {
            let cors: &Cors = startup
                .model()
                .extensions()
                .get()
                .ok_or("CORS has no settings")?;
            Ok(CorsRules(Arc::new(cors.rules(startup.model())?)))
        })
        .check(|model, problems| {
            if let Some(cors) = model.extensions().get::<Cors>() {
                cors.check(problems);
            }
        })
    }
}
