use crate::endpoint::{Endpoint, EndpointDef, define};

pub(crate) trait Discovered {
    fn module(&self) -> &'static str;
}

pub struct EndpointEntry {
    module: &'static str,
    define: fn() -> EndpointDef,
}

impl EndpointEntry {
    pub const fn new<E: Endpoint>(module: &'static str) -> Self {
        Self {
            module,
            define: define::<E>,
        }
    }

    pub(crate) fn define(&self) -> EndpointDef {
        (self.define)()
    }
}

impl Discovered for EndpointEntry {
    fn module(&self) -> &'static str {
        self.module
    }
}

inventory::collect!(EndpointEntry);

pub(crate) fn crate_of(path: &str) -> &str {
    path.split("::").next().unwrap_or(path)
}

pub(crate) fn linked<T>(only: Option<&[String]>) -> Vec<&'static T>
where
    T: Discovered + inventory::Collect,
{
    inventory::iter::<T>
        .into_iter()
        .filter(|entry| {
            only.is_none_or(|names| names.iter().any(|n| n == crate_of(entry.module())))
        })
        .collect()
}
