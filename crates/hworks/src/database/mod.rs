use std::sync::{Arc, Mutex, PoisonError};

use crate::log;
use crate::services::Startup;

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod address;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) mod clock;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) mod connect;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod failure;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod lock;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod migrations;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod setup;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod sync;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) mod tables;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod test_database;
#[cfg(all(test, feature = "sqlite"))]
pub(crate) mod tests;

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub use connect::DatabaseSource;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) use failure::{no_connection, out_of_transaction, without_values};
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) use setup::install;

/// hworks' name for SeaORM's connection handle, registered as a service by `App::database`.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub type Db = sea_orm::DatabaseConnection;

#[derive(Clone, Default)]
struct InMemory(Arc<Mutex<Vec<&'static str>>>);

// Whether `App::database` is set, for `store` to ask when it starts. Without it, `store` is
// listed as kept in memory in the line logged once the application has started.
#[allow(dead_code)] // for the stores
pub(crate) fn has_database(startup: &Startup, store: &'static str) -> bool {
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    if setup::has_database(startup.model()) {
        return true;
    }
    let list = startup.get::<InMemory>().unwrap_or_else(|_| {
        let list = InMemory::default();
        startup.insert(list.clone());
        list
    });
    let mut stores = list.0.lock().unwrap_or_else(PoisonError::into_inner);
    if !stores.contains(&store) {
        stores.push(store);
    }
    false
}

// `has_database` without listing anything, for a store that does not know yet whether it will
// ever hold anything.
pub(crate) fn database_is_set(startup: &Startup) -> bool {
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    if setup::has_database(startup.model()) {
        return true;
    }
    let _ = startup;
    false
}

pub(crate) fn report_memory_stores(startup: &Startup) {
    let Ok(list) = startup.get::<InMemory>() else {
        return;
    };
    let stores = list.0.lock().unwrap_or_else(PoisonError::into_inner);
    log::warn(&format!(
        "kept in memory, and will not survive a restart: {}; set App::database(..) to keep them",
        stores.join(", ")
    ));
}
