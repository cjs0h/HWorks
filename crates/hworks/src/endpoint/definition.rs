use std::any::{TypeId, type_name};
use std::sync::Arc;

use axum::http::{Method, StatusCode};

use super::{Config, Endpoint, ResponseInfo, VersionChoice};
use crate::auth::Access;
use crate::binding::{RequestInfo, Target, resolve};
use crate::extensions::Extensions;
use crate::pipeline::{Run, Typed};
use crate::response::Respond;
use crate::services::inject::Dependency;
use crate::services::walk::{OwnPostProcessors, short_name};

pub(crate) struct EndpointDef {
    pub(crate) type_name: &'static str,
    pub(crate) type_id: TypeId,
    pub(crate) routes: Vec<(Method, String)>,
    pub(crate) access: Access,
    pub(crate) summary: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) tags: Vec<String>,
    pub(crate) responds: Vec<(StatusCode, String)>,
    pub(crate) version: VersionChoice,
    pub(crate) deprecate_at: Option<u32>,
    pub(crate) extensions: Extensions,
    pub(crate) problems: Vec<String>,
    pub(crate) dependencies: fn() -> Vec<Dependency>,
    pub(crate) processors: Vec<(String, Vec<Dependency>)>,
    pub(crate) resolve: fn(&Target<'_>, &mut Vec<String>) -> RequestInfo,
    pub(crate) response: ResponseInfo,
    pub(crate) handler: Arc<dyn Run>,
}

pub(crate) fn define<E: Endpoint>() -> EndpointDef {
    let mut config = Config::<E>::new();
    E::configure(&mut config);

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
        access: config.access,
        summary: config.summary,
        description: config.description,
        tags: config.tags,
        responds: config.responds,
        version: config.version,
        deprecate_at: config.deprecate_at,
        extensions,
        problems: config.problems,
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
