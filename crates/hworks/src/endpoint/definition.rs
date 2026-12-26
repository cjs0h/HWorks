use std::any::{TypeId, type_name};
use std::sync::Arc;

use axum::http::{Method, StatusCode};

use super::{Config, Endpoint, GroupInfo, ResponseInfo, VersionChoice};
use crate::auth::Access;
use crate::binding::{RequestInfo, Target, resolve, route_params};
use crate::extensions::Extensions;
use crate::pipeline::{Run, Typed};
use crate::response::Respond;
use crate::services::inject::Dependency;
use crate::services::walk::{OwnPostProcessors, short_name};

pub(crate) struct EndpointDef {
    pub(crate) type_name: &'static str,
    pub(crate) type_id: TypeId,
    pub(crate) routes: Vec<(Method, String)>,
    // Outermost first.
    pub(crate) groups: Vec<GroupInfo>,
    pub(crate) access: Access,
    pub(crate) summary: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) tags: Vec<String>,
    pub(crate) responds: Vec<(StatusCode, String)>,
    pub(crate) version: VersionChoice,
    pub(crate) deprecate_at: Option<u32>,
    pub(crate) extensions: Extensions,
    pub(crate) problems: Vec<String>,
    // Of its groups, which other endpoints may report too.
    pub(crate) group_problems: Vec<String>,
    pub(crate) dependencies: fn() -> Vec<Dependency>,
    pub(crate) processors: Vec<(String, Vec<Dependency>)>,
    pub(crate) resolve: fn(&Target<'_>, &mut Vec<String>) -> RequestInfo,
    pub(crate) response: ResponseInfo,
    pub(crate) handler: Arc<dyn Run>,
}

pub(crate) fn define<E: Endpoint>() -> EndpointDef {
    let mut config = Config::<E>::new();
    E::configure(&mut config);
    let (mut config, groups, group_problems) = config.with_groups();
    for (_, route) in &mut config.routes {
        if !config.prefix.is_empty() {
            *route = prefixed(&config.prefix, route);
            config.problems.extend(repeated_param(route));
        }
    }

    let processors = config
        .pre
        .iter()
        .map(|p| (short_name(p.name()), p.dependencies()))
        .chain(
            config
                .post
                .iter()
                .map(|p| (short_name(p.name()), p.dependencies())),
        )
        .collect();

    let mut extensions = config.extensions;
    if !config.post.is_empty() {
        extensions.insert(OwnPostProcessors);
    }

    EndpointDef {
        type_name: type_name::<E>(),
        type_id: TypeId::of::<E>(),
        routes: config.routes,
        groups,
        access: config.access,
        summary: config.summary,
        description: config.description,
        tags: config.tags,
        responds: config.responds,
        version: config.version,
        deprecate_at: config.deprecate_at,
        extensions,
        problems: config.problems,
        group_problems,
        dependencies: E::dependencies,
        processors,
        resolve: resolve::<E::Request>,
        response: ResponseInfo {
            type_id: TypeId::of::<E::Response>(),
            type_name: type_name::<E::Response>(),
            doc: <E::Response as Respond>::doc(),
        },
        handler: Arc::new(Typed::<E>::new(config.pre, config.post)),
    }
}

fn prefixed(prefix: &str, route: &str) -> String {
    match route {
        "/" => prefix.to_owned(),
        // One that does not start with `/` is refused later, as it was written.
        _ if !route.starts_with('/') => route.to_owned(),
        _ => format!("{prefix}{route}"),
    }
}

// The router takes such a route, and one of the two values would be lost.
fn repeated_param(route: &str) -> Option<String> {
    let mut params = route_params(route);
    params.sort_unstable();
    let twice = params.windows(2).find(|pair| pair[0] == pair[1])?[0];
    Some(format!(
        "the route `{route}`, with its prefix, has the parameter `{{{twice}}}` twice: rename one"
    ))
}
