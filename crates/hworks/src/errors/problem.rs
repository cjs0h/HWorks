use std::collections::BTreeMap;

use axum::http::StatusCode;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ApiError, FieldErrors};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Problem {
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub errors: BTreeMap<String, Vec<String>>,
}

impl Problem {
    pub(crate) fn from_parts(
        status: StatusCode,
        detail: Option<String>,
        errors: &FieldErrors,
    ) -> Self {
        let title = if errors.is_empty() {
            status.canonical_reason().unwrap_or("Error").to_owned()
        } else {
            "One or more fields are invalid".to_owned()
        };
        Self {
            kind: "about:blank".to_owned(),
            title,
            status: status.as_u16(),
            detail: detail.filter(|_| status != StatusCode::INTERNAL_SERVER_ERROR),
            errors: errors.to_map(),
        }
    }
}

impl From<Problem> for ApiError {
    fn from(problem: Problem) -> Self {
        let status =
            StatusCode::from_u16(problem.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        ApiError::build(status, problem.detail).with_errors(FieldErrors::from_map(problem.errors))
    }
}
