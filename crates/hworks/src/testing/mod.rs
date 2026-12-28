mod call;
mod request;
mod response;
mod stream;

use std::any::{TypeId, type_name};
use std::net::IpAddr;
use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderName, HeaderValue, Method};
use serde::Serialize;
use tracing_subscriber::fmt::TestWriter;

pub use request::TestRequest;
pub use response::TestResponse;
pub use stream::TestEvents;

use crate::app::{App, Model, Running, StartOptions, with_fallbacks};
use crate::auth::Principal;
use crate::endpoint::Endpoint;
use crate::log;
use crate::response::Respond;
use crate::services::Services;
use crate::services::walk::short_name;

/// The application, called in process.
///
/// There is no test clock. `run_jobs` runs a failed job again at once, but the lifetimes of
/// tokens and sign-in cookies, a job's `run_after` and `expire_after`, and idempotency records in
/// a database pass in real time: give them short values in a test that waits for them.
#[derive(Clone)]
pub struct TestApp {
    pub(crate) running: Arc<Running>,
    pub(crate) router: Router,
    // Set by `as_user`, and empty when no sign-in method can make a credential.
    pub(crate) signed_in: Option<Option<(HeaderName, HeaderValue)>>,
    pub(crate) client: Option<IpAddr>,
    #[cfg(feature = "tls")]
    certificate: Option<crate::ClientCertificate>,
}

// On a request with the credential of `as_user`: `App::users` does not look its caller up. No
// client can send it.
#[derive(Clone)]
pub(crate) struct TakenAsGiven;

impl TestApp {
    pub async fn new(app: App) -> Self {
        let options = StartOptions {
            background: false,
            testing: true,
        };
        #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
        let app = match app.on_test_database().await {
            Ok(app) => app,
            Err(error) => panic!("{error}"),
        };
        let running = match app.launch(options).await {
            Ok(running) => running,
            Err(error) => panic!("{error}"),
        };
        Self {
            router: running.wrap(with_fallbacks(
                running.router.clone(),
                &running.runtime.error_format,
            )),
            running: Arc::new(running),
            signed_in: None,
            client: None,
            #[cfg(feature = "tls")]
            certificate: None,
        }
    }

    // As `new`, which shows nothing of what the application logs: this puts it in the output of
    // the test, at the level `RUST_LOG` says.
    pub async fn with_logs(app: App) -> Self {
        log::set_up(TestWriter::new());
        Self::new(app).await
    }

    /// Calls as this principal, taken as given: with `App::users` too it needs no account, and
    /// has the roles it is given here. To test what a disabled or demoted user may do, send a
    /// token of theirs with `request(..).header(..)`. The same goes for `Config::sign_in_by`: this
    /// caller gets in whatever way to sign in the endpoint names.
    // The credential is signed here, once, and every call through the handle carries it, as
    // the calls of a client do.
    pub fn as_user(&self, principal: Principal) -> Self {
        let mut ways = self.running.runtime.sign_in.iter();
        Self {
            signed_in: Some(ways.find_map(|way| way.authenticator.test_header(&principal))),
            ..self.clone()
        }
    }

    // The calls made through the result come from `address`.
    pub fn from_address(&self, address: IpAddr) -> Self {
        Self {
            client: Some(address),
            ..self.clone()
        }
    }

    /// The calls made through the result come over a TLS connection on which the client showed
    /// this certificate, taken as one that `Tls::client_ca` let in.
    #[cfg(feature = "tls")]
    pub fn client_certificate(&self, certificate: crate::ClientCertificate) -> Self {
        Self {
            certificate: Some(certificate),
            ..self.clone()
        }
    }

    pub fn services(&self) -> &Services {
        self.running.services()
    }

    // A registered or built-in service, or a `#[service]` or `#[mapper]` type built now.
    pub fn service<T: 'static>(&self) -> T {
        match self.services().resolve() {
            Some(Ok(service)) => service,
            Some(Err(problems)) => panic!("{}", problems.join("; ")),
            None => panic!(
                "no service of type `{}` is registered",
                short_name(type_name::<T>())
            ),
        }
    }

    pub fn model(&self) -> &Model {
        self.running.model()
    }

    pub fn router(&self) -> Router {
        self.router.clone()
    }

    pub fn request(&self, method: Method, path: impl Into<String>) -> TestRequest {
        TestRequest::new(self.clone(), method, path.into())
    }

    pub async fn call<E: Endpoint>(
        &self,
        request: E::Request,
    ) -> TestResponse<<E::Response as Respond>::Body>
    where
        E::Request: Serialize,
    {
        let id = TypeId::of::<E>();
        let Some(meta) = self.model().endpoints().iter().find(|m| m.type_id == id) else {
            panic!(
                "`{}` is not an endpoint of this application",
                type_name::<E>()
            );
        };
        call::request(self, meta, &request).send().await.typed()
    }
}
