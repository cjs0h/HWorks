mod assemble;
mod builtin;
mod command;
mod launch;
mod listen;
mod model;
mod open;
mod routes;
mod serve;
mod start;
mod stop;

use std::any::{TypeId, type_name};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::Method;
use axum::response::IntoResponse;
use axum::routing::{MethodRouter, Route as Routed};
use futures_util::future::BoxFuture;
use tower::{Layer, Service};

use crate::auth::{Authenticator, DynAuthenticator, Jwt, SignInScheme};
use crate::endpoint::{Endpoint, EndpointDef, Versioning, define};
use crate::errors::{ApiError, BoxError, ErrorMaps, StartupError};
use crate::extensions::Extensions;
use crate::pipeline::{
    Around, BeforeAuth, CallerProcessor, DynAround, DynBeforeAuth, ErasedCaller, ErasedGlobalPost,
    ErasedGlobalPre, Finisher, GlobalPostProcessor, GlobalPreProcessor, Order, Step,
};
use crate::services::{Registry, Startup};
use crate::setting::Setting;

pub use assemble::Assembled;
pub use model::Model;
use model::Way;
pub(crate) use serve::{with_fallbacks, with_method_fallback};
pub use start::{Phase, Running, StartOptions};

type Register = Box<dyn FnOnce(&mut Registry) + Send>;
type StartStep = Box<dyn FnOnce(Startup) -> BoxFuture<'static, Result<(), BoxError>> + Send>;
type Check = Box<dyn Fn(&Model, &mut Vec<String>) + Send>;
type Background = Box<dyn FnOnce(Startup) -> BoxFuture<'static, ()> + Send>;
type Route = Box<dyn FnOnce(&Startup) -> MethodRouter + Send>;
type SignIn = Box<dyn FnOnce(&Startup) -> Result<Arc<dyn DynAuthenticator>, StartupError> + Send>;
// Applied again for each router that is handed out.
type Wrapper = Arc<dyn Fn(Router) -> Router + Send + Sync>;

struct Queued {
    phase: Phase,
    // The type a `provide` step has a default for.
    provides: Option<TypeId>,
    // Names the step if it fails.
    origin: &'static str,
    run: StartStep,
}

pub struct App {
    values: Vec<(TypeId, Register)>,
    factories: Vec<(TypeId, &'static str, StartStep)>,
    declared: Vec<TypeId>,
    steps: Vec<Queued>,
    stops: Vec<(&'static str, StartStep)>,
    backgrounds: Vec<Background>,
    routes: Vec<(Method, String, Route)>,
    checks: Vec<Check>,
    settings: Vec<(String, Setting)>,
    extensions: Extensions,
    before: Vec<Arc<dyn DynBeforeAuth>>,
    around: Vec<Arc<dyn DynAround>>,
    finishers: Vec<Arc<dyn Finisher>>,
    authenticators: Vec<(SignInScheme, Way, SignIn)>,
    jwt: Option<Jwt>,
    callers: Vec<Arc<dyn ErasedCaller>>,
    global_pre: Vec<(Order, Arc<dyn ErasedGlobalPre>)>,
    global_post: Vec<(Order, Arc<dyn ErasedGlobalPost>)>,
    pub(crate) error_maps: ErrorMaps,
    route_prefix: String,
    versioning: Versioning,
    discover_in: Option<Vec<String>>,
    discovery: bool,
    endpoints: Vec<fn() -> EndpointDef>,
    grace: Duration,
    limits: listen::Limits,
    address: Option<Setting>,
    max_connections: Option<usize>,
    max_connections_per_address: Option<usize>,
    max_body_memory: Option<usize>,
    #[cfg(feature = "tls")]
    tls: Option<crate::tls::Wanted>,
    layers: Vec<Wrapper>,
}

impl Default for App {
    fn default() -> Self {
        Self {
            values: Vec::new(),
            factories: Vec::new(),
            declared: Vec::new(),
            steps: Vec::new(),
            stops: Vec::new(),
            backgrounds: Vec::new(),
            routes: Vec::new(),
            checks: Vec::new(),
            settings: Vec::new(),
            extensions: Extensions::default(),
            before: Vec::new(),
            around: Vec::new(),
            finishers: Vec::new(),
            authenticators: Vec::new(),
            jwt: None,
            callers: Vec::new(),
            global_pre: Vec::new(),
            global_post: Vec::new(),
            error_maps: ErrorMaps::default(),
            route_prefix: String::new(),
            versioning: Versioning::default(),
            discover_in: None,
            discovery: true,
            endpoints: Vec::new(),
            grace: Duration::from_secs(30),
            limits: listen::Limits::default(),
            address: None,
            max_connections: None,
            max_connections_per_address: None,
            max_body_memory: None,
            #[cfg(feature = "tls")]
            tls: None,
            layers: Vec::new(),
        }
    }
}

impl App {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn service<T: Clone + Send + Sync + 'static>(mut self, value: T) -> Self {
        self.forget(TypeId::of::<T>());
        self.values.push((
            TypeId::of::<T>(),
            Box::new(move |registry| registry.insert(value)),
        ));
        self
    }

    pub fn service_with<T, F, Fut>(mut self, factory: F) -> Self
    where
        T: Clone + Send + Sync + 'static,
        F: FnOnce(Startup) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, BoxError>> + Send + 'static,
    {
        self.forget(TypeId::of::<T>());
        let step: StartStep = Box::new(move |startup| {
            Box::pin(async move {
                let value = factory(startup.clone()).await?;
                startup.insert(value);
                Ok(())
            })
        });
        self.factories
            .push((TypeId::of::<T>(), type_name::<T>(), step));
        self
    }

    fn forget(&mut self, id: TypeId) {
        self.values.retain(|(other, _)| *other != id);
        self.factories.retain(|(other, ..)| *other != id);
    }

    // Inserts only if no service of the type was registered. A `service_with` factory for the
    // type runs in this step's place.
    pub fn provide<T, F, Fut>(mut self, phase: Phase, factory: F) -> Self
    where
        T: Clone + Send + Sync + 'static,
        F: FnOnce(Startup) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, BoxError>> + Send + 'static,
    {
        let id = TypeId::of::<T>();
        self.declared.push(id);
        self.queue(
            phase,
            Some(id),
            type_name::<T>(),
            move |startup| async move {
                if !startup.contains(id) {
                    let value = factory(startup.clone()).await?;
                    startup.insert(value);
                }
                Ok(())
            },
        )
    }

    pub fn on_start<F, Fut>(self, phase: Phase, step: F) -> Self
    where
        F: FnOnce(Startup) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), BoxError>> + Send + 'static,
    {
        self.queue(phase, None, type_name::<F>(), step)
    }

    fn queue<F, Fut>(
        mut self,
        phase: Phase,
        provides: Option<TypeId>,
        origin: &'static str,
        step: F,
    ) -> Self
    where
        F: FnOnce(Startup) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), BoxError>> + Send + 'static,
    {
        self.steps.push(Queued {
            phase,
            provides,
            origin,
            run: Box::new(move |startup| Box::pin(step(startup))),
        });
        self
    }

    pub fn background<F, Fut>(mut self, work: F) -> Self
    where
        F: FnOnce(Startup) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.backgrounds
            .push(Box::new(move |startup| Box::pin(work(startup))));
        self
    }

    // Not an endpoint: no sign-in or access check guards this route. `route` must answer
    // only `method`.
    pub fn route(
        mut self,
        method: Method,
        path: impl Into<String>,
        route: impl FnOnce(&Startup) -> MethodRouter + Send + 'static,
    ) -> Self {
        self.routes.push((method, path.into(), Box::new(route)));
        self
    }

    pub fn check(mut self, check: impl Fn(&Model, &mut Vec<String>) + Send + 'static) -> Self {
        self.checks.push(Box::new(check));
        self
    }

    pub fn require_setting(mut self, name: impl Into<String>, setting: impl Into<Setting>) -> Self {
        let name = name.into();
        self.settings.retain(|(other, _)| *other != name);
        self.settings.push((name, setting.into()));
        self
    }

    pub fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    pub fn extensions_mut(&mut self) -> &mut Extensions {
        &mut self.extensions
    }

    pub fn before_auth(mut self, hook: impl BeforeAuth) -> Self {
        self.before.push(Arc::new(hook));
        self
    }

    pub fn around(mut self, hook: impl Around) -> Self {
        self.around.push(Arc::new(hook));
        self
    }

    pub fn on_finish(mut self, hook: impl Finisher) -> Self {
        self.finishers.push(Arc::new(hook));
        self
    }

    // Tokens are tried first, then these in the order added.
    pub fn authenticator(self, authenticator: impl Authenticator) -> Self {
        let scheme = authenticator.scheme();
        self.authenticator_with(scheme, move |_| Ok(authenticator))
    }

    pub fn authenticator_with<A: Authenticator>(
        mut self,
        scheme: SignInScheme,
        make: impl FnOnce(&Startup) -> Result<A, StartupError> + Send + 'static,
    ) -> Self {
        if let SignInScheme::Custom(name) = &scheme {
            let headers: &mut crate::openapi::SignInHeaders =
                self.extensions_mut().get_or_default();
            headers.0.push((name.clone(), A::HEADER));
        }
        let make: SignIn = Box::new(move |startup| {
            make(startup).map(|a| Arc::new(a) as Arc<dyn DynAuthenticator>)
        });
        self.authenticators.push((scheme, Way::of::<A>(), make));
        self
    }

    pub fn jwt(mut self, jwt: Jwt) -> Self {
        self.jwt = Some(jwt);
        self
    }

    /// These run in the order added.
    pub fn caller_processor<P: CallerProcessor>(mut self) -> Self {
        let headers: &mut crate::openapi::CallerHeaders = self.extensions_mut().get_or_default();
        headers.0.push(P::HEADER);
        self.callers.push(Arc::new(Step::<P>::new()));
        self
    }

    pub fn global_pre_processor<P: GlobalPreProcessor>(mut self, order: Order) -> Self {
        self.global_pre.push((order, Arc::new(Step::<P>::new())));
        self
    }

    pub fn global_post_processor<P: GlobalPostProcessor>(mut self, order: Order) -> Self {
        self.global_post.push((order, Arc::new(Step::<P>::new())));
        self
    }

    pub fn map_error<E: std::error::Error + Send + Sync + 'static>(
        mut self,
        map: impl Fn(E) -> ApiError + Send + Sync + 'static,
    ) -> Self {
        self.error_maps.add(map);
        self
    }

    pub fn route_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.route_prefix = prefix.into();
        self
    }

    pub fn versioning(mut self, versioning: Versioning) -> Self {
        self.versioning = versioning;
        self
    }

    pub fn discover_in<S: Into<String>>(mut self, crates: impl IntoIterator<Item = S>) -> Self {
        self.discover_in = Some(
            crates
                .into_iter()
                .map(|name| name.into().replace('-', "_"))
                .collect(),
        );
        self
    }

    pub fn without_discovery(mut self) -> Self {
        self.discovery = false;
        self
    }

    pub fn endpoint<E: Endpoint>(mut self) -> Self {
        self.endpoints.push(define::<E>);
        self
    }

    pub fn shutdown_grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    // How long `serve` waits for the head of a request to arrive.
    pub fn header_read_timeout(mut self, timeout: Duration) -> Self {
        self.limits.head = timeout;
        self
    }

    // How long a kept-alive connection may sit idle between requests. It should be longer
    // than what a proxy in front of the application keeps its connections for.
    pub fn keep_alive_timeout(mut self, timeout: Duration) -> Self {
        self.limits.keep_alive = timeout;
        self
    }

    pub fn max_connections(mut self, max: usize) -> Self {
        self.max_connections = Some(max);
        self
    }

    // How many of them one client address may hold, by default a tenth, with IPv6 counted by
    // its /64. It has no effect with `trust_forwarded_for`, where every peer is a proxy.
    pub fn max_connections_per_address(mut self, max: usize) -> Self {
        self.max_connections_per_address = Some(max);
        self
    }

    // How much memory request bodies may take while they are still arriving, by default 640 MiB or
    // 80 times the largest `max_body`, whichever is more. One client address may take a tenth of
    // it. Neither is ever less than the largest `max_body`. Uploads that are streamed do not count,
    // unless `RawBody::bytes` gathers them.
    pub fn max_body_memory(mut self, bytes: usize) -> Self {
        self.max_body_memory = Some(bytes);
        self
    }

    /// `serve` speaks HTTPS, and no plain HTTP, with this certificate. The time to shake hands
    /// counts toward `header_read_timeout`. A client needs TLS 1.3 and a post-quantum key exchange,
    /// as `Tls` says. `TestApp` calls in process, without TLS, and reads none of the settings.
    #[cfg(feature = "tls")]
    pub fn tls(mut self, tls: crate::Tls) -> Self {
        self.tls = Some(crate::tls::Wanted::Settings(tls));
        self
    }

    /// As `tls`, for what `Tls` has no setting for, such as revoked client certificates or a
    /// certificate that is renewed while the application runs, or for clients that `Tls` refuses.
    /// Its key exchanges and versions are taken as they are. `serve` speaks HTTP/1.1 only, so
    /// HTTP/2 is taken off the protocols it offers, and so is early data.
    #[cfg(feature = "tls")]
    pub fn tls_config(mut self, config: impl Into<Arc<crate::rustls::ServerConfig>>) -> Self {
        self.tls = Some(crate::tls::Wanted::Ready(config.into()));
        self
    }

    // Whoever is handed the routes would serve them without the TLS that was asked for.
    fn refuse_tls(&self, given_by: &str) -> Result<(), StartupError> {
        #[cfg(feature = "tls")]
        if self.tls.is_some() {
            return Err(StartupError::new(format!(
                "App::tls: `{given_by}` hands the routes to a server of your own, so TLS is for \
                 that server to do: remove App::tls, or start with App::serve"
            )));
        }
        let _ = given_by;
        Ok(())
    }

    // As `axum::Router::layer`, around every route and, where `serve` or `TestApp` answer for
    // unknown ones, around those answers too.
    pub fn layer<L>(mut self, layer: L) -> Self
    where
        L: Layer<Routed> + Clone + Send + Sync + 'static,
        L::Service: Service<Request> + Clone + Send + Sync + 'static,
        <L::Service as Service<Request>>::Response: IntoResponse + 'static,
        <L::Service as Service<Request>>::Error: Into<Infallible> + 'static,
        <L::Service as Service<Request>>::Future: Send + 'static,
    {
        self.layers
            .push(Arc::new(move |router: Router| router.layer(layer.clone())));
        self
    }
}
