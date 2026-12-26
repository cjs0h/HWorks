mod fields;
mod format;
mod map;
mod problem;
mod startup;

use std::fmt;

use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

pub use fields::FieldErrors;
pub(crate) use fields::{cut_key, cut_message, cut_path};
pub(crate) use format::{ErrorFormat, panic_text};
pub(crate) use map::ErrorMaps;
pub use problem::Problem;
pub use startup::StartupError;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

pub type Result<T, E = ApiError> = std::result::Result<T, E>;

pub struct ApiError(Box<Inner>);

struct Inner {
    status: StatusCode,
    code: Option<String>,
    detail: Option<String>,
    errors: FieldErrors,
    headers: HeaderMap,
    source: Option<BoxError>,
    mapped: bool,
    // Whether what refuses the request has seen to the log itself.
    logged: bool,
}

impl ApiError {
    fn build(status: StatusCode, detail: Option<String>) -> Self {
        Self(Box::new(Inner {
            status,
            code: None,
            detail,
            errors: FieldErrors::new(),
            headers: HeaderMap::new(),
            source: None,
            mapped: false,
            logged: false,
        }))
    }

    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self::build(status, Some(message.into()))
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn invalid(field: impl Into<String>, message: impl Into<String>) -> Self {
        let mut errors = FieldErrors::new();
        errors.add(field, message);
        Self::build(StatusCode::BAD_REQUEST, None).with_errors(errors)
    }

    pub fn unauthorized() -> Self {
        Self::build(StatusCode::UNAUTHORIZED, None)
    }

    pub fn forbidden() -> Self {
        Self::build(StatusCode::FORBIDDEN, None)
    }

    pub fn not_found() -> Self {
        Self::build(StatusCode::NOT_FOUND, None)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    pub fn internal(cause: impl Into<BoxError>) -> Self {
        let mut error = Self::build(StatusCode::INTERNAL_SERVER_ERROR, None);
        error.0.source = Some(cause.into());
        error
    }

    pub fn with_errors(mut self, errors: FieldErrors) -> Self {
        self.0.errors = errors;
        self
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.0.code = Some(code.into());
        self
    }

    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.0.headers.append(name, value);
        self
    }

    // Logged with the error and never told to the client. The error stays as it is: `map_error`
    // does not make another of its cause.
    pub fn with_cause(mut self, cause: impl Into<BoxError>) -> Self {
        self.0.source = Some(cause.into());
        self.0.mapped = true;
        self
    }

    // For a refusal that clients can cause as often as they like: whoever makes it logs it, and not
    // each time.
    pub(crate) fn already_logged(mut self) -> Self {
        self.0.logged = true;
        self
    }

    pub(crate) fn is_logged(&self) -> bool {
        self.0.logged
    }

    pub fn status(&self) -> StatusCode {
        self.0.status
    }

    pub fn code(&self) -> Option<&str> {
        self.0.code.as_deref()
    }

    pub fn detail(&self) -> Option<&str> {
        self.0.detail.as_deref()
    }

    pub fn errors(&self) -> &FieldErrors {
        &self.0.errors
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.0.headers
    }

    pub fn cause(&self) -> Option<&(dyn std::error::Error + Send + Sync + 'static)> {
        self.0.source.as_deref()
    }

    pub fn problem(&self) -> Problem {
        Problem::from_parts(
            self.0.status,
            self.0.code.clone(),
            self.0.detail.clone(),
            &self.0.errors,
        )
    }
}

impl<E: std::error::Error + Send + Sync + 'static> From<E> for ApiError {
    fn from(cause: E) -> Self {
        Self::internal(cause)
    }
}

// The status and what the client is told, never the cause.
impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.status())?;
        if let Some(detail) = self.detail() {
            write!(f, ": {detail}")?;
        }
        for (field, messages) in self.errors().iter() {
            write!(f, "; {field}: {}", messages.join(", "))?;
        }
        Ok(())
    }
}

// An `ApiError` where a boxed error is wanted, as in a start step. `ApiError` cannot be an
// `Error` itself: `?` could then not turn every other error into one.
struct Boxed(ApiError);

impl From<ApiError> for BoxError {
    fn from(error: ApiError) -> Self {
        Box::new(Boxed(error))
    }
}

impl From<ApiError> for Box<dyn std::error::Error> {
    fn from(error: ApiError) -> Self {
        Box::new(Boxed(error))
    }
}

impl fmt::Display for Boxed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl fmt::Debug for Boxed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl std::error::Error for Boxed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.cause().map(|cause| cause as _)
    }
}

impl fmt::Debug for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("ApiError");
        debug.field("status", &self.0.status);
        if let Some(code) = &self.0.code {
            debug.field("code", code);
        }
        if let Some(detail) = &self.0.detail {
            debug.field("detail", detail);
        }
        if !self.0.errors.is_empty() {
            debug.field("errors", &self.0.errors);
        }
        if let Some(source) = &self.0.source {
            debug.field("cause", &format_args!("{source}"));
        }
        debug.finish()
    }
}
