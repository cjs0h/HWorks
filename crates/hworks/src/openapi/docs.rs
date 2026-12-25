use axum::http::{HeaderName, HeaderValue, header};
use axum::routing::{MethodRouter, get};

// Swagger UI, pinned. To move to another release, change both addresses, take each
// `integrity` from the file the address serves, and keep the policy below in step.
const PAGE: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>API documentation</title>
<link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/swagger-ui-dist@5.36.0/swagger-ui.css" integrity="sha384-z/AtSaOHGn5MJ5auAHXUypohywlIWLBZo1jeGmhdpVIbCnFhxAH92cwdV41oyINc" crossorigin="anonymous">
</head>
<body>
<div id="swagger-ui"></div>
<script src="https://cdn.jsdelivr.net/npm/swagger-ui-dist@5.36.0/swagger-ui-bundle.js" integrity="sha384-fUpRgC19yPykTqzdrUbdAg8NTiu16NEKf9U12J+IJWCg8/1mEI8f2+PEIz60Wyd+" crossorigin="anonymous"></script>
<script>SwaggerUIBundle({ url: "openapi.json", dom_id: "#swagger-ui", validatorUrl: null });</script>
</body>
</html>
"##;

// The last source of `script-src` is the hash of the inline script above.
const POLICY: &str = "default-src 'none'; \
    script-src https://cdn.jsdelivr.net/npm/swagger-ui-dist@5.36.0/swagger-ui-bundle.js \
    'sha256-yZ1sZNm6oJoXx7HtT03u3Szno1GX6LzDKq8DezDSFSo='; \
    style-src https://cdn.jsdelivr.net/npm/swagger-ui-dist@5.36.0/swagger-ui.css; \
    style-src-attr 'unsafe-inline'; img-src data:; connect-src 'self'; \
    base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub(super) fn page() -> MethodRouter {
    let headers: [(HeaderName, HeaderValue); 4] = [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        ),
        (
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(POLICY),
        ),
        (
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ),
        (
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ),
    ];
    get(move || async move { (headers, PAGE) })
}
