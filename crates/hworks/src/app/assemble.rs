use std::any::TypeId;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use axum::http::Method;

use super::model::Way;
use super::{App, Model, builtin};
use crate::auth::{Access, Jwt, SignInScheme};
use crate::binding::{Target, route_params};
use crate::cookie_auth::CookieAuth;
use crate::discovery::{self, Discovered, EndpointEntry};
use crate::endpoint::{EndpointDef, EndpointMeta};
use crate::pipeline::{Order, Run};
use crate::services::Tasks;
use crate::services::inject::{Dependency, Kind, Source};
use crate::services::walk::{
    EarlierPostTakesCaller, GlobalTakesCaller, Walk, short_name, takes_caller,
};

pub(super) type Handler = (Arc<EndpointMeta>, Arc<dyn Run>);

pub struct Assembled {
    pub(super) app: App,
    pub(super) model: Arc<Model>,
    pub(super) handlers: Vec<Handler>,
    pub(super) problems: Vec<String>,
    pub(super) warnings: Vec<String>,
}

impl Assembled {
    pub fn model(&self) -> &Model {
        &self.model
    }

    // Settings are only read at start, so their problems are not listed here.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }
}

struct Context<'a> {
    provided: HashSet<TypeId>,
    ways: &'a [Way],
    route_prefix: &'a str,
}

fn ready_before_caller(dependency: &Dependency) -> bool {
    !matches!(
        dependency.source,
        Source::Principal { .. } | Source::RequestState
    )
}

impl App {
    pub fn assemble(mut self) -> Assembled {
        self = self.with_built_ins();
        let mut problems = Vec::new();
        let mut warnings = Vec::new();
        let route_prefix = prefix(&self.route_prefix, &mut problems);
        self.versioning.check(&mut problems);
        if self.max_connections == Some(0) {
            problems.push("App::max_connections: `serve` needs at least 1".to_owned());
        }
        if self.max_connections_per_address == Some(0) {
            problems.push("App::max_connections_per_address: `serve` needs at least 1".to_owned());
        }

        let definitions = self.definitions(&mut warnings);
        let mut shared_names: HashMap<String, usize> = HashMap::new();
        for (_, definition) in &definitions {
            *shared_names
                .entry(short_name(definition.type_name))
                .or_default() += 1;
        }

        let tokens = self
            .jwt
            .iter()
            .map(|_| (SignInScheme::Bearer, Way::of::<Jwt>()));
        let others = self.authenticators.iter();
        let others = others.map(|(scheme, way, _)| (scheme.clone(), *way));
        let (sign_in, ways): (Vec<_>, Vec<_>) = tokens.chain(others).unzip();
        let context = Context {
            provided: self.provided(),
            ways: &ways,
            route_prefix: &route_prefix,
        };

        let mut handlers = Vec::new();
        let mut any_anonymous = false;
        for (crate_name, definition) in definitions {
            let short = short_name(definition.type_name);
            let name = if shared_names.get(&short).is_some_and(|n| *n > 1) {
                definition.type_name.to_owned()
            } else {
                short
            };
            any_anonymous |= definition.access.is_anonymous();
            handlers.extend(self.settle(definition, &context, (crate_name, name), &mut problems));
        }
        handlers.sort_by(|(a, _), (b, _)| {
            (&a.path, a.method.as_str()).cmp(&(&b.path, b.method.as_str()))
        });

        let routes: Vec<(Method, String)> = self
            .routes
            .iter()
            .map(|(method, path, _)| (method.clone(), path.clone()))
            .collect();
        check_routes(&handlers, &routes, &mut problems);

        let provided = |id| context.provided.contains(&id);
        let mut walk = Walk {
            provided: &provided,
            anonymous: any_anonymous.then_some("some endpoints allow"),
            problems: &mut problems,
        };
        for step in &self.callers {
            let name = short_name(step.name());
            if context.ways.is_empty() {
                walk.problems.push(format!(
                    "`{name}` is a caller processor, but nobody can sign in: add App::jwt, \
                     App::cookie_auth or App::authenticator"
                ));
            }
            let (known, early): (Vec<_>, Vec<_>) = step
                .dependencies()
                .into_iter()
                .partition(ready_before_caller);
            for dependency in early {
                walk.problems.push(format!(
                    "`{name}` says who the caller is, so there is nothing yet for its field \
                     `{}`, a `{}`: `run` is given the caller so far, and a claim takes to the \
                     endpoint what it learns",
                    dependency.field,
                    short_name(dependency.type_name)
                ));
            }
            walk.check(&name, Kind::Processor, known);
        }
        let mut caller = None;
        for (_, step) in &self.global_pre {
            let (name, dependencies) = (short_name(step.name()), step.dependencies());
            caller = caller
                .or_else(|| takes_caller(&name, &dependencies, &provided, &mut HashSet::new()));
            walk.check(&name, Kind::Processor, dependencies);
        }
        let mut earlier_post = None;
        for (order, step) in &self.global_post {
            let (name, dependencies) = (short_name(step.name()), step.dependencies());
            if *order == Order::Before {
                earlier_post = earlier_post
                    .or_else(|| takes_caller(&name, &dependencies, &provided, &mut HashSet::new()));
            }
            walk.check(&name, Kind::Processor, dependencies);
        }

        if let Some(caller) = caller {
            self.extensions.insert(GlobalTakesCaller(caller));
        }
        if let Some(caller) = earlier_post {
            self.extensions.insert(EarlierPostTakesCaller(caller));
        }
        let Context { provided, .. } = context;
        let model = Arc::new(Model {
            endpoints: handlers.iter().map(|(meta, _)| meta.clone()).collect(),
            sign_in,
            ways,
            route_prefix,
            versioning: self.versioning.clone(),
            routes,
            extensions: std::mem::take(&mut self.extensions),
            provided,
            discovery: self.discovery,
            discover_in: self.discover_in.clone(),
        });
        for check in &self.checks {
            check(&model, &mut problems);
        }
        let mut seen = HashSet::new();
        problems.retain(|problem| seen.insert(problem.clone()));

        Assembled {
            app: self,
            model,
            handlers,
            problems,
            warnings,
        }
    }

    // What built-in features register goes ahead of what the application registered itself.
    fn with_built_ins(mut self) -> Self {
        let before = std::mem::take(&mut self.before);
        let around = std::mem::take(&mut self.around);
        let finishers = std::mem::take(&mut self.finishers);
        let steps = std::mem::take(&mut self.steps);
        let stops = std::mem::take(&mut self.stops);
        let mut app = builtin::install(self);
        app.before.extend(before);
        app.around.extend(around);
        app.finishers.extend(finishers);
        app.steps.extend(steps);
        // Stopping goes the other way: the application first, then the feature installed last,
        // so that what the others stand on is closed last.
        app.stops.reverse();
        app.stops.splice(0..0, stops);
        app
    }

    fn definitions(&self, warnings: &mut Vec<String>) -> Vec<(String, EndpointDef)> {
        let mut seen = HashSet::new();
        let mut all = Vec::new();
        if self.discovery {
            let entries = discovery::linked::<EndpointEntry>(self.discover_in.as_deref());
            for name in self.discover_in.iter().flatten() {
                if !entries
                    .iter()
                    .any(|e| discovery::crate_of(e.module()) == name)
                    && !crate::bus::handles_in(name)
                {
                    warnings.push(format!(
                        "discover_in names `{name}`, but no endpoint or handler of that crate is \
                         linked into this program: a binary must use the crate, as in `use {name} as _;`"
                    ));
                }
            }
            for entry in entries {
                let definition = entry.define();
                if seen.insert(definition.type_id) {
                    let crate_name = discovery::crate_of(entry.module()).to_owned();
                    all.push((crate_name, definition));
                }
            }
        }
        for define in &self.endpoints {
            let definition = define();
            if seen.insert(definition.type_id) {
                let crate_name = discovery::crate_of(definition.type_name).to_owned();
                all.push((crate_name, definition));
            }
        }
        if all.is_empty() {
            warnings.push("the application has no endpoints".to_owned());
        }
        all.sort_by_key(|(_, definition)| definition.type_name);
        all
    }

    fn provided(&self) -> HashSet<TypeId> {
        let mut provided: HashSet<TypeId> = self
            .values
            .iter()
            .map(|(id, _)| *id)
            .chain(self.factories.iter().map(|(id, ..)| *id))
            .chain(self.declared.iter().copied())
            .collect();
        provided.insert(TypeId::of::<Tasks>());
        if self.jwt.is_some() {
            provided.insert(TypeId::of::<Jwt>());
        }
        provided
    }

    fn settle(
        &self,
        mut definition: EndpointDef,
        context: &Context<'_>,
        (crate_name, name): (String, String),
        problems: &mut Vec<String>,
    ) -> Option<Handler> {
        let anonymous = definition.access.is_anonymous();
        for problem in &definition.problems {
            problems.push(format!("`{name}`: {problem}"));
        }
        problems.append(&mut definition.group_problems);
        if anonymous && definition.access.has_rules() {
            let rule = if definition.access.names_callers() {
                "roles, permissions or a policy"
            } else if definition.access.sign_in_by.is_some() {
                "sign_in_by"
            } else {
                "require_sign_in()"
            };
            let groups: Vec<String> = definition
                .groups
                .iter()
                .map(|group| format!("`{}`", group.name()))
                .collect();
            problems.push(if groups.is_empty() {
                format!(
                    "`{name}` calls allow_anonymous() together with {rule}: remove \
                     allow_anonymous() or the access rule"
                )
            } else {
                format!(
                    "`{name}` has allow_anonymous() together with {rule}, counting what it takes from {}: remove allow_anonymous() or the access rule, \
                     or leave the group",
                    groups.join(" and ")
                )
            });
        }
        if !anonymous {
            sign_in_problems(&name, &definition.access, context.ways, problems);
        }

        let provided = |id| context.provided.contains(&id);
        let mut walk = Walk {
            provided: &provided,
            anonymous: anonymous.then_some("the endpoint allows"),
            problems,
        };
        let dependencies = (definition.dependencies)();
        let mut caller = takes_caller(&name, &dependencies, &provided, &mut HashSet::new());
        walk.check(&name, Kind::Endpoint, dependencies);
        let attached = format!("`{name}` allows");
        walk.anonymous = anonymous.then_some(attached.as_str());
        for (processor, dependencies) in definition.processors {
            caller = caller.or_else(|| {
                takes_caller(&processor, &dependencies, &provided, &mut HashSet::new())
            });
            walk.check(&processor, Kind::Processor, dependencies);
        }
        if let Some(caller) = caller {
            definition.extensions.insert(caller);
        }

        let mut routes = definition.routes.into_iter();
        let Some((method, route)) = routes.next() else {
            problems.push(format!(
                "`{name}` has no route: call c.get, c.post, c.put, c.patch or c.delete in \
                 configure"
            ));
            return None;
        };
        let extra: Vec<String> = routes.map(|(m, r)| format!("{m} {r}")).collect();
        if !extra.is_empty() {
            problems.push(format!(
                "`{name}` has more than one route ({method} {route}, {}): keep exactly one and \
                 give the others their own endpoint",
                extra.join(", ")
            ));
        }
        if let Some(why) = route_problem(&route) {
            problems.push(format!("`{name}`: the route `{route}` {why}"));
            return None;
        }

        let version = self.versioning.version_of(definition.version);
        let path = self.versioning.path(context.route_prefix, &route, version);
        let params = route_params(&path);
        let target = Target {
            endpoint: &name,
            method: &method,
            params: &params,
            anonymous,
        };
        let found = problems.len();
        let request = (definition.resolve)(&target, problems);
        // `()` has no field to add, so its route parameters are worded differently.
        if request.type_id == TypeId::of::<()>() && !params.is_empty() {
            problems.truncate(found);
            problems.extend(params.iter().map(|param| {
                format!(
                    "`{name}`: the route has the parameter `{{{param}}}`: give the endpoint a \
                     request type with a field named `{param}` instead of `()`, or remove it \
                     from the route"
                )
            }));
        }
        drop(params);

        let meta = EndpointMeta {
            name,
            type_name: definition.type_name,
            type_id: definition.type_id,
            crate_name,
            method,
            route,
            path,
            version,
            deprecate_at: definition.deprecate_at,
            groups: definition.groups,
            access: definition.access,
            summary: definition.summary,
            description: definition.description,
            tags: definition.tags,
            responds: definition.responds,
            request,
            response: definition.response,
            extensions: definition.extensions,
        };
        Some((Arc::new(meta), definition.handler))
    }
}

// What would leave an endpoint that asks for a caller without a way to sign in.
fn sign_in_problems(name: &str, access: &Access, ways: &[Way], problems: &mut Vec<String>) {
    let Some(named) = &access.sign_in_by else {
        if ways.is_empty() {
            problems.push(format!(
                "`{name}` requires a signed-in user, but no sign-in method is configured: call \
                 App::jwt(Jwt::hs256(..)) or App::cookie_auth(..), or add c.allow_anonymous()"
            ));
        } else if !ways.iter().any(|way| way.opens(access)) {
            problems.push(format!(
                "`{name}` requires a signed-in user, but every sign-in method of the application \
                 is ONLY_WHERE_NAMED: name one with c.sign_in_by, or add c.allow_anonymous()"
            ));
        }
        return;
    };
    if named.is_empty() {
        problems.push(format!(
            "`{name}` has no way left to sign in: what it and its groups name in sign_in_by has \
             nothing in common"
        ));
    }
    // Told once for each type, not for each endpoint that names it.
    for named in named {
        if ways.iter().any(|way| way.id == named.id) {
            continue;
        }
        let call = if named.id == TypeId::of::<Jwt>() {
            "App::jwt(Jwt::hs256(..))"
        } else if named.id == TypeId::of::<CookieAuth>() {
            "App::cookie_auth(..)"
        } else {
            "App::authenticator(..)"
        };
        problems.push(format!(
            "sign_in_by::<{}>() names a sign-in method that the application does not have: add \
             {call}",
            named.name()
        ));
    }
}

fn prefix(prefix: &str, problems: &mut Vec<String>) -> String {
    let trimmed = prefix.trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if !trimmed.starts_with('/') || trimmed.contains(['{', '}', '*', ':', '?', '#']) {
        problems.push(format!(
            "App::route_prefix(\"{prefix}\"): use a plain path that starts with `/`, such as \
             \"/api\""
        ));
        return String::new();
    }
    trimmed.to_owned()
}

fn route_problem(route: &str) -> Option<&'static str> {
    if !route.starts_with('/') {
        return Some("must start with `/`");
    }
    if route
        .split('/')
        .any(|segment| segment.starts_with(':') || segment.starts_with('*'))
    {
        return Some("is not valid: write a parameter as {name} and the rest of a path as {*name}");
    }
    matchit::Router::new()
        .insert(route, ())
        .is_err()
        .then_some("is not a valid route pattern")
}

// axum panics on these, so they are found first.
fn check_routes(handlers: &[Handler], routes: &[(Method, String)], problems: &mut Vec<String>) {
    let mut owners: BTreeMap<(&str, &str), Vec<String>> = BTreeMap::new();
    for (meta, _) in handlers {
        owners
            .entry((&meta.path, meta.method.as_str()))
            .or_default()
            .push(format!("`{}`", meta.name));
    }
    for (method, path) in routes {
        if let Some(why) = route_problem(path) {
            problems.push(format!("App::route: `{path}` {why}"));
            continue;
        }
        owners
            .entry((path, method.as_str()))
            .or_default()
            .push("a built-in route".to_owned());
    }

    let mut matcher = matchit::Router::new();
    let mut inserted = HashSet::new();
    for ((path, method), names) in &owners {
        if names.len() > 1 {
            problems.push(format!(
                "{} share the route {method} {path}: give each its own route or version",
                names.join(" and ")
            ));
        }
        if inserted.insert(*path)
            && let Err(error) = matcher.insert(*path, ())
        {
            let mut names = names.clone();
            let why = match &error {
                matchit::InsertError::Conflict { with } => {
                    for ((other, _), others) in &owners {
                        if *other == with.as_str() {
                            names.extend(others.iter().cloned());
                        }
                    }
                    format!("overlaps `{with}`: use the same parameter names, or another path")
                }
                other => format!("cannot be served: {other}"),
            };
            problems.push(format!("{}: the route `{path}` {why}", names.join(" and ")));
        }
    }
}
