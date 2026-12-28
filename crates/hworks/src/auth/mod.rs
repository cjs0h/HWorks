mod access;
mod jwt;
mod principal;

use axum::http::{HeaderName, HeaderValue, request::Parts};
use futures_util::future::BoxFuture;

use crate::errors::ApiError;

pub use access::Access;
pub use jwt::Jwt;
pub use principal::Principal;

pub type RequestHead = Parts;

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SignInScheme {
    Bearer,
    Cookie(String),
    /// The certificate a client shows on its TLS connection. One that a proxy passes on in a
    /// header is `Custom`.
    ClientCertificate,
    Custom(String),
}

// Of those that an endpoint takes, the first whose `applies` is true decides about a request.
pub trait Authenticator: Send + Sync + 'static {
    // The header a `Custom` scheme reads its credentials from, for the OpenAPI document and for
    // the `Vary` of cached responses. Left empty, the document says `authorization` and a
    // response that is not public says `Vary: *`.
    const HEADER: &'static str = "";

    /// Whether this signs a caller in only where `Config::sign_in_by` names it. Anywhere else the
    /// credential then counts for nothing, so an endpoint that forgets to say who it is for stays
    /// closed to it. Set it for callers that are to reach a part of the application, as with API
    /// keys.
    const ONLY_WHERE_NAMED: bool = false;

    fn scheme(&self) -> SignInScheme;

    fn applies(&self, head: &RequestHead) -> bool;

    // `Ok(None)` is bad or expired credentials. `Err` means the check could not be made, and
    // then the request fails even on an anonymous endpoint. Leave out claims that change with each
    // token, other than `exp`, `iat`, `nbf` and `jti`: with one of them, a retry of an idempotent
    // request that has a new token is refused.
    fn authenticate(
        &self,
        head: &RequestHead,
    ) -> impl Future<Output = Result<Option<Principal>, ApiError>> + Send;

    /// Whether the callers are accounts of the table given to `App::users`, which is then read for
    /// each of them. `true` for tokens and sign-in cookies. Leave it `false` for callers that are
    /// not in that table, such as other services.
    fn signs_in_users(&self) -> bool {
        false
    }

    fn challenge(&self) -> Option<&'static str> {
        None
    }

    fn test_header(&self, _principal: &Principal) -> Option<(HeaderName, HeaderValue)> {
        None
    }
}

// The user table of `App::users`, whatever its type.
pub(crate) trait Accounts: Send + Sync {
    // The caller as their account is now. `None` when it is gone or disabled.
    fn current(&self, who: Principal) -> BoxFuture<'_, Result<Option<Principal>, ApiError>>;
}

pub(crate) trait DynAuthenticator: Send + Sync {
    fn applies(&self, head: &RequestHead) -> bool;

    fn authenticate<'a>(
        &'a self,
        head: &'a RequestHead,
    ) -> BoxFuture<'a, Result<Option<Principal>, ApiError>>;

    fn signs_in_users(&self) -> bool;

    fn challenge(&self) -> Option<&'static str>;

    fn test_header(&self, principal: &Principal) -> Option<(HeaderName, HeaderValue)>;
}

impl<T: Authenticator> DynAuthenticator for T {
    fn applies(&self, head: &RequestHead) -> bool {
        Authenticator::applies(self, head)
    }

    fn authenticate<'a>(
        &'a self,
        head: &'a RequestHead,
    ) -> BoxFuture<'a, Result<Option<Principal>, ApiError>> {
        Box::pin(Authenticator::authenticate(self, head))
    }

    fn signs_in_users(&self) -> bool {
        Authenticator::signs_in_users(self)
    }

    fn challenge(&self) -> Option<&'static str> {
        Authenticator::challenge(self)
    }

    fn test_header(&self, principal: &Principal) -> Option<(HeaderName, HeaderValue)> {
        Authenticator::test_header(self, principal)
    }
}
