mod components;
mod docs;
mod document;

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::routing::{MethodRouter, get};
use serde_json::Value;

use crate::app::{App, Model};
use crate::services::Startup;
use crate::services::walk::short_name;

// A type declared with `#[dto]`, `#[request]` or `#[response]`.
pub struct TypeEntry {
    pub module: &'static str,
    pub name: &'static str,
    pub published: &'static str,
    pub request: bool,
}

inventory::collect!(TypeEntry);

impl TypeEntry {
    // Whether schemars knows this type by `identity`, with or without type arguments.
    fn stands_for(&self, identity: &str) -> bool {
        identity
            .strip_prefix(self.module)
            .and_then(|rest| rest.strip_prefix("::"))
            .and_then(|rest| rest.strip_prefix(self.published))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('<'))
    }
}

// Header parameters a feature requires on an operation, kept in the endpoint's `Extensions`.
#[derive(Debug, Default)]
pub struct RequiredHeaders(Vec<(&'static str, usize)>);

impl RequiredHeaders {
    pub fn add(&mut self, name: &'static str, max_length: usize) {
        self.0.push((name, max_length));
    }

    pub(crate) fn also(&mut self, other: &Self) {
        for (name, max_length) in &other.0 {
            if !self.names().any(|known| known.eq_ignore_ascii_case(name)) {
                self.add(name, *max_length);
            }
        }
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &'static str> {
        self.0.iter().map(|(name, _)| *name)
    }
}

// The header each custom sign-in scheme reads, as its authenticator declares it.
#[derive(Default)]
pub(crate) struct SignInHeaders(pub(crate) Vec<(String, &'static str)>);

// On the application: the header each caller processor reads, empty when it does not say.
#[derive(Default)]
pub(crate) struct CallerHeaders(pub(crate) Vec<&'static str>);

#[derive(Default)]
struct Settings {
    // Title and version.
    info: Option<(String, String)>,
    // Name and top version.
    releases: Vec<(String, u32)>,
}

impl App {
    /// Serves the OpenAPI document at `/openapi.json` and a viewer at `/docs`, both open to
    /// anyone. The viewer loads Swagger UI from the jsDelivr CDN, so it needs the network.
    pub fn openapi(mut self, title: impl Into<String>, version: impl Into<String>) -> Self {
        let info = (title.into(), version.into());
        if self.openapi_settings().info.replace(info).is_some() {
            return self;
        }
        self.route(Method::GET, "/openapi.json", |startup| {
            serve_document(startup, None)
        })
        .route(Method::GET, "/docs", |_| docs::page())
    }

    pub fn openapi_release(mut self, name: impl Into<String>, top_version: u32) -> Self {
        let name = name.into();
        let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        if name.is_empty() || !name.chars().all(plain) {
            return self.check(move |_, problems| {
                problems.push(format!(
                    "App::openapi_release(\"{name}\", ..): name the release with letters, \
                     digits, `.`, `_` or `-`"
                ));
            });
        }
        let releases = &mut self.openapi_settings().releases;
        if let Some(release) = releases.iter_mut().find(|release| release.0 == name) {
            release.1 = top_version;
            return self;
        }
        releases.push((name.clone(), top_version));
        let path = format!("/openapi/{name}.json");
        self.route(Method::GET, path, move |startup| {
            serve_document(startup, Some(&name))
        })
    }

    fn openapi_settings(&mut self) -> &mut Settings {
        if self.extensions().get::<Settings>().is_none() {
            *self = std::mem::take(self).check(check);
        }
        self.extensions_mut().get_or_default()
    }
}

impl Model {
    // What `/openapi.json` serves, or the document of a release. `None` without
    // `App::openapi`, and for a release that was not declared.
    pub fn openapi_document(&self, release: Option<&str>) -> Option<Value> {
        Some(self.build_openapi(release)?.0)
    }

    // The document, and what keeps it from describing every type under a name of its own.
    fn build_openapi(&self, release: Option<&str>) -> Option<(Value, Vec<String>)> {
        let settings = self.extensions().get::<Settings>()?;
        let (title, version) = settings.info.as_ref()?;
        let top = match release {
            Some(name) => settings.releases.iter().find(|r| r.0 == name)?.1,
            None => self
                .endpoints()
                .iter()
                .filter_map(|endpoint| endpoint.version)
                .max()
                .unwrap_or_default(),
        };
        Some(document::build(self, title, version, top))
    }
}

fn serve_document(startup: &Startup, release: Option<&str>) -> MethodRouter {
    let document = startup.model().openapi_document(release);
    // Built once: every answer shares these bytes.
    let body = Bytes::from(document.map(|d| d.to_string()).unwrap_or_default());
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    let tag = format!("\"{:016x}\"", hasher.finish());
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(value) = HeaderValue::from_str(&tag) {
        headers.insert(header::ETAG, value);
    }
    get(move |request: HeaderMap| async move {
        if has_already(&request, &tag) {
            (StatusCode::NOT_MODIFIED, headers, Bytes::new())
        } else {
            (StatusCode::OK, headers, body)
        }
    })
}

// Whether `If-None-Match` names the tag.
fn has_already(request: &HeaderMap, tag: &str) -> bool {
    request
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|sent| sent == "*" || sent.strip_prefix("W/").unwrap_or(sent) == tag)
}

fn check(model: &Model, problems: &mut Vec<String>) {
    let settings = model.extensions().get::<Settings>();
    let Some(settings) = settings.filter(|settings| settings.info.is_some()) else {
        problems.push(
            "App::openapi_release needs the main document: call App::openapi(title, version)"
                .to_owned(),
        );
        return;
    };
    if components::can_identify() {
        let releases = settings.releases.iter().map(|r| Some(r.0.as_str()));
        for release in std::iter::once(None).chain(releases) {
            for problem in model
                .build_openapi(release)
                .map(|b| b.1)
                .unwrap_or_default()
            {
                if !problems.contains(&problem) {
                    problems.push(problem);
                }
            }
        }
    } else {
        problems.push(
            "App::openapi cannot tell types apart with this version of schemars: use schemars 1.2"
                .to_owned(),
        );
    }
    let mut names: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for endpoint in model.endpoints() {
        let name = &endpoint.name;
        let path = &endpoint.path;
        if path.contains("{{") || path.contains("}}") {
            problems.push(format!(
                "`{name}`: the route `{}` has a literal brace, which OpenAPI reads as a parameter: \
                 choose a path without braces",
                endpoint.route
            ));
        }
        names
            .entry(short_name(endpoint.type_name))
            .or_default()
            .push(endpoint.type_name);
    }
    for (name, types) in names.iter().filter(|(_, types)| types.len() > 1) {
        problems.push(format!(
            "`{}` are both named `{name}`, which OpenAPI uses as the operation id: rename one \
             of them",
            types.join("` and `")
        ));
    }
}
