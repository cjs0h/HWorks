use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::Serialize;

use super::Problem;
use crate::app::{App, Model};

type Write = Arc<dyn Fn(Problem) -> serde_json::Result<Vec<u8>> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct ErrorFormat {
    pub(crate) content_type: &'static str,
    pub(crate) schema: fn(&mut SchemaGenerator) -> Schema,
    write: Option<Write>,
}

impl Default for ErrorFormat {
    fn default() -> Self {
        Self {
            content_type: "application/problem+json",
            schema: |generator| generator.subschema_for::<Problem>(),
            write: None,
        }
    }
}

impl ErrorFormat {
    pub(crate) fn of(model: &Model) -> Self {
        model.extensions().get().cloned().unwrap_or_default()
    }

    pub(crate) fn is_custom(&self) -> bool {
        self.write.is_some()
    }

    pub(crate) fn body(&self, problem: Problem) -> Result<Vec<u8>, String> {
        let Some(write) = &self.write else {
            return serde_json::to_vec(&problem).map_err(|error| error.to_string());
        };
        match catch_unwind(AssertUnwindSafe(|| write(problem))) {
            Ok(Ok(body)) => Ok(body),
            Ok(Err(error)) => Err(format!("App::error_body gave no JSON: {error}")),
            Err(panic) => Err(format!("panic in App::error_body: {}", panic_text(&*panic))),
        }
    }
}

pub(crate) fn panic_text(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown cause")
}

impl App {
    pub fn error_body<T: Serialize + JsonSchema + 'static>(
        mut self,
        make: impl Fn(Problem) -> T + Send + Sync + 'static,
    ) -> Self {
        self.extensions_mut().insert(ErrorFormat {
            content_type: "application/json",
            schema: |generator| generator.subschema_for::<T>(),
            write: Some(Arc::new(move |problem| serde_json::to_vec(&make(problem)))),
        });
        self
    }
}
