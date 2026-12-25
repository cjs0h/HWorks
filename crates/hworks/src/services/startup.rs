use std::sync::{Arc, PoisonError, RwLock, Weak};

use super::{Registry, Services, Tasks};
use crate::app::Model;
use crate::errors::StartupError;
use crate::setting::Setting;

#[derive(Clone)]
pub struct Startup(Arc<Shared>);

// For what a service holds and still needs the handle: the handle holds the services.
pub(crate) struct WeakStartup(Weak<Shared>);

impl WeakStartup {
    pub(crate) fn upgrade(&self) -> Option<Startup> {
        self.0.upgrade().map(Startup)
    }
}

struct Shared {
    registry: RwLock<Registry>,
    tasks: Tasks,
    model: Arc<Model>,
    testing: bool,
}

impl Startup {
    pub(crate) fn new(registry: Registry, tasks: Tasks, model: Arc<Model>, testing: bool) -> Self {
        Self(Arc::new(Shared {
            registry: RwLock::new(registry),
            tasks,
            model,
            testing,
        }))
    }

    pub(crate) fn downgrade(&self) -> WeakStartup {
        WeakStartup(Arc::downgrade(&self.0))
    }

    // A registered service, or else a `#[service]` or `#[mapper]` type built now.
    pub fn get<T: 'static>(&self) -> Result<T, StartupError> {
        // Built from a snapshot, so that building does not hold the registry.
        match self.services().resolve() {
            Some(found) => found.map_err(StartupError::all),
            None => Err(StartupError::new(format!(
                "no service of type `{}` is registered yet",
                crate::services::walk::short_name(std::any::type_name::<T>())
            ))),
        }
    }

    // Requests only see what was registered before the application finished starting.
    pub fn insert<T: Clone + Send + Sync + 'static>(&self, value: T) {
        self.0
            .registry
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(value);
    }

    pub(crate) fn contains(&self, id: std::any::TypeId) -> bool {
        self.read(|registry| registry.contains(id))
    }

    pub fn env(&self, name: &str) -> Result<String, StartupError> {
        std::env::var(name)
            .map_err(|_| StartupError::new(format!("the environment variable `{name}` is not set")))
    }

    pub fn resolve(&self, setting: &Setting) -> Result<String, StartupError> {
        setting.resolve().map_err(StartupError::new)
    }

    pub fn services(&self) -> Services {
        Services::new(self.read(Registry::clone))
    }

    pub fn tasks(&self) -> &Tasks {
        &self.0.tasks
    }

    pub fn model(&self) -> &Model {
        &self.0.model
    }

    pub fn is_testing(&self) -> bool {
        self.0.testing
    }

    fn read<T>(&self, read: impl FnOnce(&Registry) -> T) -> T {
        read(
            &self
                .0
                .registry
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }
}
