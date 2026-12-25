use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
use axum::http::StatusCode;

use super::{ApiError, BoxError};

type Mapping = Arc<dyn Fn(BoxError) -> Result<ApiError, BoxError> + Send + Sync>;

#[derive(Clone, Default)]
pub(crate) struct ErrorMaps(Vec<Mapping>);

impl ErrorMaps {
    pub(crate) fn add<E: std::error::Error + Send + Sync + 'static>(
        &mut self,
        map: impl Fn(E) -> ApiError + Send + Sync + 'static,
    ) {
        self.0.push(Arc::new(move |cause| {
            cause.downcast::<E>().map(|error| map(*error))
        }));
    }

    // Safe to call more than once on the same error.
    pub(crate) fn apply(&self, mut error: ApiError) -> ApiError {
        if error.0.mapped {
            return error;
        }
        let Some(mut cause) = error.0.source.take() else {
            return error;
        };
        #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
        {
            cause = match crate::database::out_of_transaction(cause) {
                Ok(cause) => cause,
                Err(inner) => return self.apply(inner),
            };
        }
        for map in self.0.iter().rev() {
            // Not every caller runs inside the pipeline's own guard against panics.
            match catch_unwind(AssertUnwindSafe(|| map(cause))) {
                // One that `with_cause` made is an answer, whatever its cause.
                Ok(Ok(mapped)) if mapped.0.mapped => return mapped,
                Ok(Ok(mapped)) => {
                    let mut mapped = or_unavailable(mapped);
                    mapped.0.mapped = true;
                    return mapped;
                }
                Ok(Err(unchanged)) => cause = unchanged,
                Err(panic) => {
                    let why = panic
                        .downcast_ref::<&str>()
                        .copied()
                        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                        .unwrap_or("unknown cause");
                    let mut failed = ApiError::internal(format!("panic in map_error: {why}"));
                    failed.0.mapped = true;
                    return failed;
                }
            }
        }
        error.0.source = Some(cause);
        or_unavailable(error)
    }
}

// Getting no database connection is a 503 where the application gave no other answer: it did not
// map the error, or its mapping handed it back as `ApiError::internal`.
#[cfg_attr(
    not(any(feature = "sqlite", feature = "postgres", feature = "mysql")),
    allow(unused_mut)
)]
fn or_unavailable(mut error: ApiError) -> ApiError {
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    if let Some(cause) = error.0.source.take() {
        error.0.source = Some(match crate::database::no_connection(cause) {
            Ok(cause) => {
                if error.0.status == StatusCode::INTERNAL_SERVER_ERROR {
                    error.0.status = StatusCode::SERVICE_UNAVAILABLE;
                }
                cause
            }
            Err(cause) => cause,
        });
    }
    error
}
