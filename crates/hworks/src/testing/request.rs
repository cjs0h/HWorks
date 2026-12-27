use std::net::{Ipv4Addr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, header::CONTENT_TYPE};
use axum::response::Response;
use serde::Serialize;
use serde_json::Value;
use tower::ServiceExt;

use super::{TakenAsGiven, TestApp, TestResponse};

#[must_use = "a request does nothing until it is sent"]
pub struct TestRequest {
    app: TestApp,
    method: Method,
    path: String,
    headers: HeaderMap,
    body: Vec<u8>,
    client: SocketAddr,
}

impl TestRequest {
    pub(super) fn new(app: TestApp, method: Method, path: String) -> Self {
        let address = app.client.unwrap_or(Ipv4Addr::LOCALHOST.into());
        Self {
            app,
            method,
            path,
            headers: HeaderMap::new(),
            body: Vec::new(),
            client: SocketAddr::new(address, 50000),
        }
    }

    pub fn header(mut self, name: impl AsRef<str>, value: impl AsRef<str>) -> Self {
        let name = HeaderName::try_from(name.as_ref()).expect("not a header name");
        let value = HeaderValue::from_bytes(value.as_ref().as_bytes()).expect("not a header value");
        self.headers.append(name, value);
        self
    }

    pub fn json(mut self, value: &impl Serialize) -> Self {
        self.body = serde_json::to_vec(value).expect("the body cannot be written as JSON");
        self.headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        self
    }

    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    pub fn client_address(mut self, client: SocketAddr) -> Self {
        self.client = client;
        self
    }

    pub async fn send(self) -> TestResponse<Value> {
        let (parts, body) = self.open().await.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX)
            .await
            .expect("the response body could not be read");
        TestResponse::new(parts, body)
    }

    // Sends the request and leaves the response body unread.
    pub(super) async fn open(self) -> Response {
        let mut request = Request::new(Body::from(self.body));
        *request.method_mut() = self.method;
        *request.uri_mut() = self.path.parse().expect("not a request path");
        *request.headers_mut() = self.headers;
        request.extensions_mut().insert(ConnectInfo(self.client));
        #[cfg(feature = "tls")]
        if let Some(certificate) = &self.app.certificate {
            certificate.show(request.extensions_mut());
        }
        crate::rate_limit::report_address(&self.app, self.client, request.headers_mut());
        if let Some(signed_in) = &self.app.signed_in {
            let (name, value) = signed_in
                .clone()
                .expect("as_user needs a sign-in method that can make credentials");
            let headers = request.headers_mut();
            let taken = match headers.get_mut(&name) {
                None => {
                    headers.insert(name, value);
                    true
                }
                // The sign-in cookie joins the cookies the test set itself.
                Some(cookies) if name == axum::http::header::COOKIE => {
                    let joined = [cookies.as_bytes(), value.as_bytes()].join(&b"; "[..]);
                    *cookies = HeaderValue::from_bytes(&joined).expect("two header values");
                    true
                }
                // The test sent a credential of its own.
                Some(_) => false,
            };
            if taken {
                request.extensions_mut().insert(TakenAsGiven);
            }
        }

        match self.app.router.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        }
    }
}
