use std::any::{Any, TypeId, type_name};
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, PoisonError};

use super::walk::{Walk, short_name};
use super::{Services, Tasks};
use crate::auth::{Jwt, Principal};
use crate::errors::ApiError;
use crate::pipeline::RequestState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    Endpoint,
    Processor,
    Service,
    Mapper,
    CommandHandler,
    EventHandler,
    CommandMiddleware,
}

impl Kind {
    pub(crate) fn takes_request_data(self) -> bool {
        matches!(self, Kind::Endpoint | Kind::Processor)
    }

    pub(crate) fn noun(self) -> &'static str {
        match self {
            Kind::Endpoint => "endpoint",
            Kind::Processor => "processor",
            Kind::Service => "service",
            Kind::Mapper => "mapper",
            Kind::CommandHandler => "command handler",
            Kind::EventHandler => "event handler",
            Kind::CommandMiddleware => "command middleware",
        }
    }
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` is not set up for HWorks",
    label = "add an HWorks attribute to this type",
    note = "put #[endpoint] on an endpoint, #[processor] on a processor, #[mapper] on a mapper, #[service] on a service, #[command_handler] or #[event_handler] on a handler, or #[command_middleware] on a middleware"
)]
pub trait Inject: Sized + Send + 'static {
    const KIND: Kind;

    fn dependencies() -> Vec<Dependency>;

    fn inject(scope: &Scope) -> Result<Self, ApiError>;
}

pub struct Dependency {
    pub(crate) field: &'static str,
    pub(crate) type_name: &'static str,
    pub(crate) keys: Vec<TypeId>,
    pub(crate) source: Source,
}

pub(crate) enum Source {
    Registry {
        hint: Option<&'static str>,
    },
    Built {
        id: TypeId,
        kind: Kind,
        dependencies: fn() -> Vec<Dependency>,
    },
    Principal {
        optional: bool,
    },
    RequestState,
    // Nothing to provide: what startup has to see, told of the type that has the field.
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    Check(fn() -> Option<String>),
}

impl Dependency {
    fn new<T: 'static>(field: &'static str, keys: Vec<TypeId>, source: Source) -> Self {
        Self {
            field,
            type_name: type_name::<T>(),
            keys,
            source,
        }
    }

    pub fn registered<T: 'static>(field: &'static str) -> Self {
        Self::new::<T>(
            field,
            vec![TypeId::of::<T>()],
            Source::Registry { hint: None },
        )
    }

    pub(crate) fn hinted<T: 'static>(field: &'static str, hint: &'static str) -> Self {
        Self::new::<T>(
            field,
            vec![TypeId::of::<T>()],
            Source::Registry { hint: Some(hint) },
        )
    }

    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    pub(crate) fn check(field: &'static str, check: fn() -> Option<String>) -> Self {
        Self::new::<()>(field, Vec::new(), Source::Check(check))
    }

    pub fn built<T: Inject>(field: &'static str) -> Self {
        Self::wrapped::<T, T>(field)
    }

    fn wrapped<W: 'static, T: Inject>(field: &'static str) -> Self {
        let mut keys = vec![TypeId::of::<W>()];
        if TypeId::of::<W>() != TypeId::of::<T>() {
            keys.push(TypeId::of::<T>());
        }
        let source = Source::Built {
            id: TypeId::of::<T>(),
            kind: T::KIND,
            dependencies: T::dependencies,
        };
        Self::new::<W>(field, keys, source)
    }
}

pub trait Provide: Sized + 'static {
    fn dependency(field: &'static str) -> Dependency;

    fn provide(scope: &Scope) -> Result<Self, ApiError>;
}

impl<T: Inject> Provide for Box<T> {
    fn dependency(field: &'static str) -> Dependency {
        Dependency::wrapped::<Box<T>, T>(field)
    }

    fn provide(scope: &Scope) -> Result<Self, ApiError> {
        match scope.services.registered::<Box<T>>() {
            Some(registered) => Ok(registered),
            None => scope.build::<T>().map(Box::new),
        }
    }
}

impl<T: Inject> Provide for Arc<T> {
    fn dependency(field: &'static str) -> Dependency {
        Dependency::wrapped::<Arc<T>, T>(field)
    }

    fn provide(scope: &Scope) -> Result<Self, ApiError> {
        match scope.services.registered::<Arc<T>>() {
            Some(registered) => Ok(registered),
            None => scope.build::<T>().map(Arc::new),
        }
    }
}

impl Provide for Principal {
    fn dependency(field: &'static str) -> Dependency {
        Dependency::new::<Self>(field, Vec::new(), Source::Principal { optional: false })
    }

    fn provide(scope: &Scope) -> Result<Self, ApiError> {
        scope
            .principal()
            .cloned()
            .ok_or_else(ApiError::unauthorized)
    }
}

impl Provide for Option<Principal> {
    fn dependency(field: &'static str) -> Dependency {
        Dependency::new::<Self>(field, Vec::new(), Source::Principal { optional: true })
    }

    fn provide(scope: &Scope) -> Result<Self, ApiError> {
        Ok(scope.principal().cloned())
    }
}

impl<T: Default + Send + 'static> Provide for RequestState<T> {
    fn dependency(field: &'static str) -> Dependency {
        Dependency::new::<Self>(field, Vec::new(), Source::RequestState)
    }

    fn provide(scope: &Scope) -> Result<Self, ApiError> {
        Ok(scope.state())
    }
}

impl Provide for Jwt {
    fn dependency(field: &'static str) -> Dependency {
        Dependency::hinted::<Self>(field, "turn tokens on with App::jwt")
    }

    fn provide(scope: &Scope) -> Result<Self, ApiError> {
        scope.required()
    }
}

impl Provide for Tasks {
    fn dependency(field: &'static str) -> Dependency {
        Dependency::registered::<Self>(field)
    }

    fn provide(scope: &Scope) -> Result<Self, ApiError> {
        scope.required()
    }
}

type States = Arc<Mutex<HashMap<TypeId, Box<dyn Any + Send>>>>;

#[derive(Clone)]
pub struct Scope {
    services: Services,
    principal: Option<Arc<Principal>>,
    states: States,
}

impl Scope {
    pub(crate) fn new(services: Services, principal: Option<Arc<Principal>>) -> Self {
        Self {
            services,
            principal,
            states: States::default(),
        }
    }

    pub fn detached(services: Services) -> Self {
        Self::new(services, None)
    }

    pub fn services(&self) -> &Services {
        &self.services
    }

    pub fn principal(&self) -> Option<&Principal> {
        self.principal.as_deref()
    }

    pub fn build<T: Inject>(&self) -> Result<T, ApiError> {
        match self.services.registered::<T>() {
            Some(registered) => Ok(registered),
            None => T::inject(self),
        }
    }

    pub(crate) fn required<T: 'static>(&self) -> Result<T, ApiError> {
        self.services.registered::<T>().ok_or_else(|| {
            ApiError::internal(format!(
                "no service of type {} is registered",
                type_name::<T>()
            ))
        })
    }

    pub(crate) fn state<T: Default + Send + 'static>(&self) -> RequestState<T> {
        let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        states
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Box::new(RequestState::<T>::default()))
            .downcast_ref::<RequestState<T>>()
            .expect("the entry under T's id holds a RequestState<T>")
            .clone()
    }
}

// Every `#[service]` and `#[mapper]` type, so that one can be had by its type alone.
pub struct ByType {
    id: fn() -> TypeId,
    kind: Kind,
    dependencies: fn() -> Vec<Dependency>,
    build: fn(&Scope) -> Result<Box<dyn Any>, ApiError>,
}

impl ByType {
    pub const fn new<T: Inject>() -> Self {
        Self {
            id: TypeId::of::<T>,
            kind: T::KIND,
            dependencies: T::dependencies,
            build: |scope| Ok(Box::new(T::inject(scope)?)),
        }
    }
}

inventory::collect!(ByType);

// `None` when HWorks builds no `T`. The fields are checked first, as at startup: that names
// what is missing, and keeps a type that needs itself from being built for ever.
pub(crate) fn by_type<T: 'static>(services: &Services) -> Option<Result<T, Vec<String>>> {
    let id = TypeId::of::<T>();
    let entry = inventory::iter::<ByType>
        .into_iter()
        .find(|entry| (entry.id)() == id)?;
    let name = short_name(type_name::<T>());
    let mut problems = Vec::new();
    let mut walk = Walk {
        provided: &|id| services.contains(id),
        anonymous: None,
        problems: &mut problems,
    };
    walk.check(&name, entry.kind, (entry.dependencies)());
    if !problems.is_empty() {
        return Some(Err(problems));
    }
    Some(match (entry.build)(&Scope::detached(services.clone())) {
        Ok(built) => Ok(*built.downcast().expect("the entry under T's id builds a T")),
        Err(error) => Err(vec![format!("`{name}` cannot be built: {error:?}")]),
    })
}

// Autoref specialization: `Provide` wins over the registry because its impl needs one
// reference less.
pub struct Probe<T>(PhantomData<fn() -> T>);

impl<T> Probe<T> {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(PhantomData)
    }
}

pub trait ViaProvide<T> {
    fn dependency(&self, field: &'static str) -> Dependency;

    fn resolve(&self, scope: &Scope) -> Result<T, ApiError>;
}

impl<T: Provide> ViaProvide<T> for Probe<T> {
    fn dependency(&self, field: &'static str) -> Dependency {
        T::dependency(field)
    }

    fn resolve(&self, scope: &Scope) -> Result<T, ApiError> {
        T::provide(scope)
    }
}

pub trait ViaRegistry<T> {
    fn dependency(&self, field: &'static str) -> Dependency;

    fn resolve(&self, scope: &Scope) -> Result<T, ApiError>;
}

impl<T: 'static> ViaRegistry<T> for &Probe<T> {
    fn dependency(&self, field: &'static str) -> Dependency {
        Dependency::registered::<T>(field)
    }

    fn resolve(&self, scope: &Scope) -> Result<T, ApiError> {
        scope.required()
    }
}
