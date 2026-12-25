pub(crate) mod inject;
mod startup;
mod tasks;
pub(crate) mod walk;

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

pub use startup::Startup;
pub(crate) use startup::WeakStartup;
pub use tasks::Tasks;

type Cloner = Arc<dyn Fn() -> Box<dyn Any + Send> + Send + Sync>;

#[derive(Clone, Default)]
pub(crate) struct Registry(HashMap<TypeId, Cloner>);

impl Registry {
    pub(crate) fn insert<T: Clone + Send + Sync + 'static>(&mut self, value: T) {
        self.0
            .insert(TypeId::of::<T>(), Arc::new(move || Box::new(value.clone())));
    }

    pub(crate) fn contains(&self, id: TypeId) -> bool {
        self.0.contains_key(&id)
    }

    fn get<T: 'static>(&self) -> Option<T> {
        let value = (self.0.get(&TypeId::of::<T>())?)();
        value.downcast().ok().map(|boxed| *boxed)
    }
}

#[derive(Clone, Default)]
pub struct Services(Arc<Registry>);

impl Services {
    pub(crate) fn new(registry: Registry) -> Self {
        Self(Arc::new(registry))
    }

    // A registered service, or else a `#[service]` or `#[mapper]` type built now.
    pub fn get<T: 'static>(&self) -> Option<T> {
        self.resolve()?.ok()
    }

    // `Err` says, in the words of the startup checks, why `T` cannot be built.
    pub(crate) fn resolve<T: 'static>(&self) -> Option<Result<T, Vec<String>>> {
        match self.registered() {
            Some(value) => Some(Ok(value)),
            None => inject::by_type(self),
        }
    }

    pub(crate) fn registered<T: 'static>(&self) -> Option<T> {
        self.0.get()
    }

    pub(crate) fn contains(&self, id: TypeId) -> bool {
        self.0.contains(id)
    }
}

impl fmt::Debug for Services {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Services({} registered)", self.0.0.len())
    }
}
