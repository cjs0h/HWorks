use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use aws_lc_rs::error::Unspecified;
use aws_lc_rs::hkdf;
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, COOKIE, SET_COOKIE};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::app::{App, Phase};
use crate::auth::{Authenticator, Principal, RequestHead, SignInScheme};
use crate::errors::ApiError;
use crate::response::{Reply, Respond, ResponseDoc};
use crate::services::inject::{Dependency, Provide, Scope};
use crate::setting::Setting;

const MIN_KEY: usize = 32;
// What browsers accept for one cookie.
const MAX_COOKIE: usize = 4096;

#[derive(Clone)]
pub struct CookieAuth {
    key: Setting,
    lifetime: Option<Duration>,
    secure: bool,
    // Both are filled in when the application starts.
    sealer: Option<Arc<RandomizedNonceKey>>,
    tokens: bool,
}

// What the cookie holds, encrypted.
#[derive(Serialize, Deserialize)]
struct Session {
    sub: String,
    roles: Vec<String>,
    permissions: Vec<String>,
    claims: Map<String, Value>,
}

impl CookieAuth {
    pub fn new(key: impl Into<Setting>) -> Self {
        let key: Setting = key.into();
        Self {
            key: key.secret(MIN_KEY),
            lifetime: None,
            secure: true,
            sealer: None,
            tokens: false,
        }
    }

    pub fn valid_for(mut self, lifetime: Duration) -> Self {
        self.lifetime = Some(lifetime);
        self
    }

    // Drops `Secure`, for local development over plain HTTP.
    pub fn insecure(mut self) -> Self {
        self.secure = false;
        self
    }

    pub fn sign_in<T>(&self, principal: &Principal, body: T) -> SignedIn<T> {
        SignedIn {
            body,
            cookie: self.seal(principal),
        }
    }

    pub fn sign_out(&self) -> SignedOut {
        SignedOut {
            cookie: self.set_cookie("", 0),
        }
    }

    // A `__Host-` cookie cannot be planted by another host of the same domain, but browsers
    // only take one that is `Secure`.
    fn name(&self) -> &'static str {
        if self.secure {
            "__Host-hworks-auth"
        } else {
            "hworks-auth"
        }
    }

    fn sealer(&self) -> Result<&RandomizedNonceKey, ApiError> {
        self.sealer
            .as_deref()
            .ok_or_else(|| ApiError::internal("the cookie key is read when the application starts"))
    }

    fn seal(&self, principal: &Principal) -> Result<HeaderValue, ApiError> {
        let lifetime = self
            .lifetime
            .ok_or_else(|| ApiError::internal("the sign-in cookie has no lifetime"))?
            .as_secs();
        let now = now().ok_or_else(|| ApiError::internal("the clock is before 1970"))?;
        // The same two claims a token carries.
        let mut claims = principal.claims.clone();
        claims.insert("iat".to_owned(), now.into());
        claims.insert("exp".to_owned(), now.saturating_add(lifetime).into());
        let mut data = serde_json::to_vec(&Session {
            sub: principal.id.clone(),
            roles: principal.roles.clone(),
            permissions: principal.permissions.clone(),
            claims,
        })?;
        let nonce = self
            .sealer()?
            .seal_in_place_append_tag(Aad::from(self.name()), &mut data)?;
        let mut sealed = nonce.as_ref().to_vec();
        sealed.append(&mut data);
        self.set_cookie(&URL_SAFE_NO_PAD.encode(sealed), lifetime)
    }

    fn set_cookie(&self, value: &str, max_age: u64) -> Result<HeaderValue, ApiError> {
        let secure = if self.secure { "; Secure" } else { "" };
        let cookie = format!(
            "{}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}",
            self.name()
        );
        if cookie.len() > MAX_COOKIE {
            return Err(ApiError::internal(format!(
                "the sign-in cookie would be {} bytes and browsers accept {MAX_COOKIE}: give \
                 the principal fewer roles, permissions or claims",
                cookie.len()
            )));
        }
        let mut cookie = HeaderValue::try_from(cookie).map_err(ApiError::internal)?;
        cookie.set_sensitive(true);
        Ok(cookie)
    }

    fn open(&self, value: &[u8]) -> Option<Principal> {
        if value.len() > MAX_COOKIE {
            return None;
        }
        let mut data = URL_SAFE_NO_PAD.decode(value).ok()?;
        let (nonce, sealed) = data.split_at_mut_checked(NONCE_LEN)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let plain = self
            .sealer
            .as_ref()?
            .open_in_place(nonce, Aad::from(self.name()), sealed)
            .ok()?;
        let session: Session = serde_json::from_slice(plain).ok()?;
        let expires = session.claims.get("exp")?.as_u64()?;
        (now()? < expires).then_some(Principal {
            id: session.sub,
            roles: session.roles,
            permissions: session.permissions,
            claims: session.claims,
        })
    }

    fn values<'a>(&self, head: &'a RequestHead) -> impl Iterator<Item = &'a [u8]> {
        let name = self.name().as_bytes();
        head.headers
            .get_all(COOKIE)
            .iter()
            .flat_map(|header| header.as_bytes().split(|byte| *byte == b';'))
            .filter_map(move |pair| pair.trim_ascii().strip_prefix(name)?.strip_prefix(b"="))
    }

    fn ready(mut self, key: &str, tokens: bool) -> Result<Self, String> {
        if let Some(problem) = too_short(key) {
            return Err(problem);
        }
        let sealer = derive(key).map_err(|_| "App::cookie_auth: the key could not be derived")?;
        self.sealer = Some(Arc::new(sealer));
        self.tokens = tokens;
        Ok(self)
    }
}

fn too_short(key: &str) -> Option<String> {
    (key.len() < MIN_KEY).then(|| {
        format!(
            "App::cookie_auth: the key is shorter than {MIN_KEY} bytes: give CookieAuth::new a \
             long random one"
        )
    })
}

// HKDF, so the same text used for another purpose gives another key.
fn derive(text: &str) -> Result<RandomizedNonceKey, Unspecified> {
    let mut key = [0; 32];
    hkdf::Salt::new(hkdf::HKDF_SHA256, b"hworks")
        .extract(text.as_bytes())
        .expand(&[b"cookie sign-in"], &AES_256_GCM)?
        .fill(&mut key)?;
    RandomizedNonceKey::new(&AES_256_GCM, &key)
}

fn now() -> Option<u64> {
    Some(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs())
}

impl Authenticator for CookieAuth {
    fn scheme(&self) -> SignInScheme {
        SignInScheme::Cookie(self.name().to_owned())
    }

    // With tokens on, an `Authorization` header leaves the request to its token.
    fn applies(&self, head: &RequestHead) -> bool {
        !(self.tokens && head.headers.contains_key(AUTHORIZATION))
            && self.values(head).next().is_some()
    }

    async fn authenticate(&self, head: &RequestHead) -> Result<Option<Principal>, ApiError> {
        self.sealer()?;
        Ok(self.values(head).find_map(|value| self.open(value)))
    }

    fn signs_in_users(&self) -> bool {
        true
    }

    fn test_header(&self, principal: &Principal) -> Option<(HeaderName, HeaderValue)> {
        let set_cookie = self.seal(principal).ok()?;
        let pair = set_cookie.to_str().ok()?.split(';').next()?;
        let mut value = HeaderValue::try_from(pair).ok()?;
        value.set_sensitive(true);
        Some((COOKIE, value))
    }
}

impl fmt::Debug for CookieAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CookieAuth(..)")
    }
}

impl Provide for CookieAuth {
    fn dependency(field: &'static str) -> Dependency {
        Dependency::hinted::<Self>(
            field,
            "turn cookie sign-in on with App::cookie_auth(CookieAuth::new(..).valid_for(..))",
        )
    }

    fn provide(scope: &Scope) -> Result<Self, ApiError> {
        scope.required()
    }
}

impl App {
    pub fn cookie_auth(mut self, cookies: CookieAuth) -> Self {
        let scheme = cookies.scheme();
        self = self.require_setting("App::cookie_auth", cookies.key.clone());
        // Called again, only the settings change.
        if self.extensions_mut().insert(cookies).is_some() {
            return self;
        }
        self.provide(Phase::BeforeServices, |startup| async move {
            let cookies: &CookieAuth = startup
                .model()
                .extensions()
                .get()
                .ok_or("cookie sign-in has no settings")?;
            let key = startup.resolve(&cookies.key)?;
            let tokens = startup.model().sign_in().contains(&SignInScheme::Bearer);
            Ok(cookies.clone().ready(&key, tokens)?)
        })
        .authenticator_with(scheme, |startup| startup.get::<CookieAuth>())
        .check(|model, problems| {
            let Some(cookies) = model.extensions().get::<CookieAuth>() else {
                return;
            };
            if cookies
                .lifetime
                .is_none_or(|lifetime| lifetime.as_secs() == 0)
            {
                problems.push(
                    "App::cookie_auth: `CookieAuth` has no lifetime: add \
                     .valid_for(Duration::from_secs(..)) of at least one second"
                        .to_owned(),
                );
            }
            // A key from the environment is only read at start.
            problems.extend(cookies.key.literal().and_then(too_short));
            // The sign-in scheme holds the name from the first call.
            if !model.sign_in().contains(&cookies.scheme()) {
                problems.push(
                    "App::cookie_auth was called with and without CookieAuth::insecure(): call \
                     it once"
                        .to_owned(),
                );
            }
        })
    }
}

#[must_use = "return it from the endpoint, or the cookie is never set"]
pub struct SignedIn<T> {
    body: T,
    cookie: Result<HeaderValue, ApiError>,
}

#[must_use = "return it from the endpoint, or the cookie is never cleared"]
pub struct SignedOut {
    cookie: Result<HeaderValue, ApiError>,
}

// Reports a cookie that cannot be set before the post-processors run, so that they see the
// failure. The response stays one that cannot be sent.
fn refused(cookie: &mut Result<HeaderValue, ApiError>) -> Result<(), ApiError> {
    match cookie {
        Ok(_) => Ok(()),
        Err(error) => Err(std::mem::replace(
            error,
            ApiError::internal("the sign-in cookie could not be set"),
        )),
    }
}

fn with_cookie(mut reply: Reply, cookie: HeaderValue) -> Reply {
    let headers = reply.headers_mut();
    headers.append(SET_COOKIE, cookie);
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    reply
}

fn documented(mut doc: ResponseDoc) -> ResponseDoc {
    doc.headers.push(("Set-Cookie", "The sign-in cookie"));
    doc.storable = false;
    doc
}

impl<T: Serialize + JsonSchema + Send + 'static> Respond for SignedIn<T> {
    type Body = T;

    fn doc() -> ResponseDoc {
        documented(ResponseDoc::json::<T>(StatusCode::OK))
    }

    fn status(&self) -> StatusCode {
        StatusCode::OK
    }

    async fn prepare(&mut self, _: &RequestHead) -> Result<(), ApiError> {
        refused(&mut self.cookie)
    }

    async fn respond(self, _: &RequestHead) -> Result<Reply, ApiError> {
        let cookie = self.cookie?;
        Ok(with_cookie(
            Reply::json(StatusCode::OK, &self.body)?,
            cookie,
        ))
    }
}

impl Respond for SignedOut {
    type Body = ();

    fn doc() -> ResponseDoc {
        documented(ResponseDoc::empty(StatusCode::NO_CONTENT))
    }

    fn status(&self) -> StatusCode {
        StatusCode::NO_CONTENT
    }

    async fn prepare(&mut self, _: &RequestHead) -> Result<(), ApiError> {
        refused(&mut self.cookie)
    }

    async fn respond(self, _: &RequestHead) -> Result<Reply, ApiError> {
        Ok(with_cookie(
            Reply::empty(StatusCode::NO_CONTENT),
            self.cookie?,
        ))
    }
}
