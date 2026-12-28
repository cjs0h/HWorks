use std::any::TypeId;
use std::error::Error;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::HeaderValue;
use axum::routing::{MethodFilter, on};

use super::listen::Limits;
use super::{Assembled, Model, Queued, StartStep, Wrapper, command, with_method_fallback};
use crate::auth::{DynAuthenticator, Jwt, SignInScheme};
use crate::cookie_auth::CookieAuth;
use crate::cors::Cors;
use crate::endpoint::EndpointMeta;
use crate::errors::{ErrorFormat, StartupError};
use crate::log;
use crate::pipeline::{
    self, Arriving, BodyLimit, DEFAULT_BODY_LIMIT, EndpointState, Order, Runtime, SignIn,
};
use crate::refresh_tokens::Tokens;
use crate::services::walk::short_name;
use crate::services::{Registry, Services, Startup, Tasks};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    BeforeServices,
    AfterServices,
}

#[derive(Clone, Copy, Debug)]
pub struct StartOptions {
    pub background: bool,
    pub testing: bool,
}

impl Default for StartOptions {
    fn default() -> Self {
        Self {
            background: true,
            testing: false,
        }
    }
}

// Dropping this leaves background work running.
pub struct Running {
    pub(crate) router: Router,
    pub(crate) runtime: Arc<Runtime>,
    pub(crate) model: Arc<Model>,
    pub(crate) tasks: Tasks,
    pub(crate) grace: Duration,
    pub(super) limits: Limits,
    pub(super) addresses: Vec<SocketAddr>,
    pub(crate) max_connections: Option<usize>,
    pub(crate) max_connections_per_address: Option<usize>,
    #[cfg(feature = "tls")]
    pub(super) tls: Option<crate::tls::Acceptor>,
    pub(crate) layers: Vec<Wrapper>,
    pub(super) startup: Startup,
    pub(super) stops: Mutex<Vec<(&'static str, StartStep)>>,
}

impl Running {
    pub fn router(&self) -> Router {
        self.wrap(with_method_fallback(
            self.router.clone(),
            &self.runtime.error_format,
        ))
    }

    pub fn into_router(self) -> Router {
        self.router()
    }

    pub(crate) fn wrap(&self, router: Router) -> Router {
        self.cross_origin(self.layered(router))
    }

    pub(super) fn cross_origin(&self, router: Router) -> Router {
        crate::cors::wrap(router, &self.runtime.services)
    }

    pub(super) fn layered(&self, router: Router) -> Router {
        self.layers
            .iter()
            .fold(router, |router, layer| layer(router))
    }

    pub fn services(&self) -> &Services {
        &self.runtime.services
    }

    pub fn model(&self) -> &Model {
        &self.model
    }

    pub fn tasks(&self) -> &Tasks {
        &self.tasks
    }

    pub async fn shutdown(&self) {
        self.tasks.shutdown(self.grace).await;
        self.run_stop_steps().await;
    }
}

// Ends what start steps spawned when the start does not finish.
struct Abandon(Option<Tasks>);

impl Drop for Abandon {
    fn drop(&mut self) {
        if let Some(tasks) = self.0.take() {
            tasks.stop();
            tasks.abort();
        }
    }
}

async fn run(step: StartStep, startup: &Startup, what: &str) -> Result<(), StartupError> {
    step(startup.clone()).await.map_err(|error| {
        let why = match error.downcast::<StartupError>() {
            Ok(error) => error.problems().join("; "),
            Err(error) => chain(&*error),
        };
        StartupError::new(format!("{what} failed: {why}"))
    })
}

// Many errors keep the actual reason in their source.
pub(super) fn chain(error: &(dyn Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let more = cause.to_string();
        if !text.contains(&more) {
            text = format!("{text}: {more}");
        }
        source = cause.source();
    }
    text
}

// A closure is best named by the function it is written in.
pub(super) fn written_in(origin: &str) -> &str {
    origin.split("::{{closure}}").next().unwrap_or_default()
}

async fn run_step(step: Queued, startup: &Startup) -> Result<(), StartupError> {
    let what = match step.provides {
        Some(_) => format!("the start step that provides `{}`", short_name(step.origin)),
        None => format!("the start step from `{}`", written_in(step.origin)),
    };
    run(step.run, startup, &what).await
}

fn challenge(
    scheme: &SignInScheme,
    authenticator: &dyn DynAuthenticator,
) -> Result<Option<HeaderValue>, StartupError> {
    let Some(text) = authenticator.challenge() else {
        return Ok(None);
    };
    HeaderValue::from_str(text).map(Some).map_err(|_| {
        StartupError::new(format!(
            "App::authenticator: the challenge {text:?} of `{scheme:?}` cannot be sent in a \
             header: use printable ASCII characters only"
        ))
    })
}

// The ways to sign in numbered `these`, in the order they are tried.
fn sign_in(
    model: &Model,
    authenticators: &[Arc<dyn DynAuthenticator>],
    these: impl Iterator<Item = usize> + Clone,
) -> Vec<SignIn> {
    let tokens = these
        .clone()
        .any(|at| model.sign_in()[at] == SignInScheme::Bearer);
    these
        .map(|at| SignIn {
            authenticator: authenticators[at].clone(),
            yields_to_tokens: tokens && model.ways[at].id == TypeId::of::<CookieAuth>(),
        })
        .collect()
}

async fn build(
    (_, name, factory): (TypeId, &'static str, StartStep),
    startup: &Startup,
) -> Result<(), StartupError> {
    let what = format!("the factory for `{}`", short_name(name));
    run(factory, startup, &what).await
}

impl Assembled {
    pub async fn start(self, options: StartOptions) -> Result<Running, StartupError> {
        command::refuse()?;
        self.app.refuse_tls("Assembled::start")?;
        self.begin(options).await
    }

    // `App::launch` comes here, past the refusal above.
    pub(super) async fn begin(self, options: StartOptions) -> Result<Running, StartupError> {
        let Assembled {
            app,
            model,
            handlers,
            mut problems,
            warnings,
        } = self;

        for (name, setting) in &app.settings {
            if let Err(why) = setting.resolve() {
                problems.push(format!("{name}: {why}"));
            }
        }
        let jwt = match app.jwt.as_ref().map(Jwt::resolve) {
            Some(Ok(jwt)) => Some(jwt),
            Some(Err(why)) => {
                problems.push(format!("App::jwt: {why}"));
                None
            }
            None => None,
        };
        if let Some(cors) = model.extensions().get::<Cors>() {
            problems.extend(cors.unreadable());
        }
        let addresses = match &app.address {
            Some(setting) => setting.addresses().await.unwrap_or_else(|why| {
                problems.push(format!("App::serve: {why}"));
                Vec::new()
            }),
            None => Vec::new(),
        };
        #[cfg(feature = "tls")]
        let tls = match app.tls.as_ref().filter(|_| !options.testing) {
            Some(wanted) => wanted
                .acceptor()
                .map_err(|why| problems.extend(why.iter().map(|why| format!("App::tls: {why}"))))
                .ok(),
            None => None,
        };
        if !problems.is_empty() {
            return Err(StartupError::all(problems));
        }
        for warning in &warnings {
            log::warn(warning);
        }

        let tasks = Tasks::default();
        let mut abandon = Abandon(Some(tasks.clone()));
        let mut registry = Registry::default();
        for (_, register) in app.values {
            register(&mut registry);
        }
        registry.insert(tasks.clone());
        if let Some(jwt) = &jwt
            && !registry.contains(TypeId::of::<Jwt>())
        {
            registry.insert(jwt.clone());
        }
        let startup = Startup::new(registry, tasks.clone(), model.clone(), options.testing);

        let (before, after): (Vec<_>, Vec<_>) = app
            .steps
            .into_iter()
            .partition(|step| step.phase == Phase::BeforeServices);
        let mut factories = app.factories;
        for step in before {
            // The application's factory takes a default's place, along with the factories
            // registered ahead of it, which it may use.
            let own = step
                .provides
                .and_then(|id| factories.iter().position(|(other, ..)| *other == id));
            if let Some(last) = own {
                for factory in factories.drain(..=last) {
                    build(factory, &startup).await?;
                }
            }
            run_step(step, &startup).await?;
        }
        for factory in factories {
            build(factory, &startup).await?;
        }
        for step in after {
            run_step(step, &startup).await?;
        }

        let mut authenticators: Vec<Arc<dyn DynAuthenticator>> = Vec::new();
        let mut challenges = Vec::new();
        if let Some(jwt) = jwt {
            challenges.push(challenge(&SignInScheme::Bearer, &jwt)?);
            authenticators.push(Arc::new(jwt));
        }
        for (scheme, _, make) in app.authenticators {
            let authenticator = make(&startup)?;
            challenges.push(challenge(&scheme, &*authenticator)?);
            authenticators.push(authenticator);
        }

        #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
        let accounts = crate::users::accounts(&startup, &authenticators)?;
        #[cfg(not(any(feature = "sqlite", feature = "postgres", feature = "mysql")))]
        let accounts = None;

        let ordered = |order: Order| {
            let pre = app.global_pre.iter().filter(move |(o, _)| *o == order);
            let post = app.global_post.iter().filter(move |(o, _)| *o == order);
            (
                pre.map(|(_, step)| step.clone()).collect(),
                post.map(|(_, step)| step.clone()).collect(),
            )
        };
        let (pre_before, post_before) = ordered(Order::Before);
        let (pre_after, post_after) = ordered(Order::After);
        // What streams its body holds little of it, however large that may be.
        let read_whole = |meta: &EndpointMeta| {
            let around = app.around.iter().any(|h| h.applies(meta));
            let mut fields = meta.request.fields.iter();
            !fields.any(|f| f.kind.streams()) && (meta.request.reads_body() || around)
        };
        let largest = handlers
            .iter()
            .filter(|(meta, _)| read_whole(meta))
            .map(|(meta, _)| body_limit(meta))
            .chain(remote_body_limit(&model))
            .max();
        let arriving = Arc::new(Arriving::new(
            app.max_body_memory,
            largest.unwrap_or_default(),
        ));
        startup.insert(arriving.clone());
        let runtime = Arc::new(Runtime {
            limits: model.extensions().get().cloned().unwrap_or_default(),
            arriving,
            services: startup.services(),
            sign_in: sign_in(&model, &authenticators, 0..authenticators.len()),
            sign_ins: startup.get::<Tokens>().ok().filter(Tokens::at_once),
            accounts,
            callers: app.callers,
            error_maps: app.error_maps,
            error_format: ErrorFormat::of(&model),
            pre_before,
            pre_after,
            post_before,
            post_after,
        });
        crate::bus::started(&startup);

        let mut router = Router::new();
        for (meta, handler) in handlers {
            let before = app.before.iter().filter(|h| h.applies(&meta));
            let around: Vec<_> = app
                .around
                .iter()
                .filter(|h| h.applies(&meta))
                .cloned()
                .collect();
            let finishers = app.finishers.iter().filter(|h| h.applies(&meta));
            let filter = MethodFilter::try_from(meta.method.clone())
                .map_err(|e| StartupError::new(e.to_string()))?;
            let path = meta.path.clone();
            let taken: Vec<usize> = model.sign_in_at(&meta.access).collect();
            let state = Arc::new(EndpointState {
                sign_in: sign_in(&model, &authenticators, taken.iter().copied()),
                challenges: taken
                    .iter()
                    .filter_map(|at| challenges[*at].clone())
                    .collect(),
                before: before.cloned().collect(),
                finishers: finishers.cloned().collect(),
                body_limit: body_limit(&meta),
                read_body: read_whole(&meta),
                around,
                handler,
                runtime: runtime.clone(),
                meta,
            });
            router = router.route(
                &path,
                on(filter, move |request: Request| {
                    pipeline::serve(state.clone(), request)
                }),
            );
        }
        for (_, path, route) in app.routes {
            router = router.route(&path, route(&startup));
        }

        if options.background {
            for work in app.backgrounds {
                tasks.spawn(work(startup.clone()));
            }
        }
        for meta in model.endpoints() {
            log::info(&format!(
                "{} {} -> {} ({})",
                meta.method,
                meta.path,
                meta.name,
                meta.access.describe()
            ));
        }
        for (method, path) in model.routes() {
            log::info(&format!("{method} {path} (built in)"));
        }

        crate::database::report_memory_stores(&startup);

        abandon.0 = None;
        Ok(Running {
            router,
            runtime,
            model,
            tasks,
            grace: app.grace,
            limits: app.limits,
            addresses,
            max_connections: app.max_connections,
            max_connections_per_address: app.max_connections_per_address,
            #[cfg(feature = "tls")]
            tls,
            layers: app.layers,
            startup,
            stops: Mutex::new(app.stops),
        })
    }
}

// The largest call that a `RemoteServer` takes.
fn remote_body_limit(_model: &Model) -> Option<usize> {
    #[cfg(feature = "remote")]
    return crate::remote::max_body(_model);
    #[cfg(not(feature = "remote"))]
    None
}

fn body_limit(meta: &EndpointMeta) -> usize {
    let limit = meta.extensions.get::<BodyLimit>();
    limit.map_or(DEFAULT_BODY_LIMIT, |limit| limit.0)
}
