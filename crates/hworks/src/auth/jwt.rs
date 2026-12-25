use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderName, HeaderValue, header::AUTHORIZATION};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde_json::{Map, Value};

use super::{Authenticator, Principal, RequestHead, SignInScheme};
use crate::errors::ApiError;
use crate::setting::Setting;

#[derive(Clone)]
pub struct Jwt {
    secret: Setting,
    audience: Option<Setting>,
    issuer: Option<Setting>,
    prepared: Option<Arc<Prepared>>,
}

// Every setting read, and the keys made from the secret.
struct Prepared {
    encoding: EncodingKey,
    decoding: DecodingKey,
    audience: Option<String>,
    issuer: Option<String>,
}

const SHORTEST_SECRET: usize = 32;

impl Jwt {
    pub fn hs256(secret: impl Into<Setting>) -> Self {
        let secret: Setting = secret.into();
        let jwt = Self {
            secret: secret.secret(SHORTEST_SECRET),
            audience: None,
            issuer: None,
            prepared: None,
        };
        jwt.prepare_early()
    }

    // Tokens are issued for this audience, and only tokens for it are accepted.
    pub fn audience(mut self, audience: impl Into<Setting>) -> Self {
        self.audience = Some(audience.into());
        self.prepare_early()
    }

    // Tokens are issued in this name, and only tokens in it are accepted.
    pub fn issuer(mut self, issuer: impl Into<Setting>) -> Self {
        self.issuer = Some(issuer.into());
        self.prepare_early()
    }

    // With plain text settings the value works before the application starts.
    fn prepare_early(mut self) -> Self {
        self.prepared = self
            .prepare(|setting| setting.literal().map(str::to_owned).ok_or_else(String::new))
            .ok();
        self
    }

    pub(crate) fn resolve(&self) -> Result<Self, String> {
        let prepared = self.prepare(Setting::resolve)?;
        Ok(Self {
            prepared: Some(prepared),
            ..self.clone()
        })
    }

    fn prepare(
        &self,
        read: impl Fn(&Setting) -> Result<String, String>,
    ) -> Result<Arc<Prepared>, String> {
        let secret = read(&self.secret)?;
        if secret.len() < SHORTEST_SECRET {
            return Err(format!(
                "the token secret is shorter than {SHORTEST_SECRET} bytes, the least HS256 allows: \
                 use a long random one"
            ));
        }
        Ok(Arc::new(Prepared {
            encoding: EncodingKey::from_secret(secret.as_bytes()).map_err(|e| e.to_string())?,
            decoding: DecodingKey::from_secret(secret.as_bytes()).map_err(|e| e.to_string())?,
            audience: self.audience.as_ref().map(&read).transpose()?,
            issuer: self.issuer.as_ref().map(&read).transpose()?,
        }))
    }

    fn prepared(&self) -> Result<&Prepared, ApiError> {
        self.prepared.as_deref().ok_or_else(|| {
            ApiError::internal(
                "the token secret is too short, or a setting is read only when the application \
                 starts",
            )
        })
    }

    pub fn issue(&self, principal: &Principal, lifetime: Duration) -> Result<String, ApiError> {
        let prepared = self.prepared()?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(ApiError::internal)?
            .as_secs();
        let mut claims = principal.claims.clone();
        // These are never taken from the principal's claims.
        for name in ["roles", "permissions", "aud", "iss"] {
            claims.remove(name);
        }
        claims.insert("sub".to_owned(), principal.id.clone().into());
        if !principal.roles.is_empty() {
            claims.insert("roles".to_owned(), principal.roles.clone().into());
        }
        if !principal.permissions.is_empty() {
            claims.insert(
                "permissions".to_owned(),
                principal.permissions.clone().into(),
            );
        }
        claims.insert("iat".to_owned(), now.into());
        claims.insert(
            "exp".to_owned(),
            now.saturating_add(lifetime.as_secs()).into(),
        );
        if let Some(audience) = &prepared.audience {
            claims.insert("aud".to_owned(), audience.clone().into());
        }
        if let Some(issuer) = &prepared.issuer {
            claims.insert("iss".to_owned(), issuer.clone().into());
        }
        encode(&Header::new(Algorithm::HS256), &claims, &prepared.encoding)
            .map_err(ApiError::internal)
    }

    pub fn verify(&self, token: &str) -> Option<Principal> {
        let prepared = self.prepared.as_deref()?;
        let mut validation = Validation::new(Algorithm::HS256);
        validation.validate_nbf = true;
        validation.leeway = 0;
        // The library only compares a claim that is there, so each is also required.
        if let Some(audience) = &prepared.audience {
            validation.set_audience(&[audience]);
            validation.required_spec_claims.insert("aud".to_owned());
        }
        if let Some(issuer) = &prepared.issuer {
            validation.set_issuer(&[issuer]);
            validation.required_spec_claims.insert("iss".to_owned());
        }
        let mut claims = decode::<Map<String, Value>>(token, &prepared.decoding, &validation)
            .ok()?
            .claims;
        let Some(Value::String(id)) = claims.remove("sub") else {
            return None;
        };
        let roles = strings(claims.remove("roles"))?;
        let permissions = strings(claims.remove("permissions"))?;
        Some(Principal {
            id,
            roles,
            permissions,
            claims,
        })
    }
}

fn strings(claim: Option<Value>) -> Option<Vec<String>> {
    match claim {
        None => Some(Vec::new()),
        Some(Value::String(one)) => Some(vec![one]),
        Some(Value::Array(all)) => all
            .into_iter()
            .map(|v| match v {
                Value::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        Some(_) => None,
    }
}

fn bearer(value: &HeaderValue) -> Option<&str> {
    let (scheme, token) = value.to_str().ok()?.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim_start())
}

impl Authenticator for Jwt {
    fn scheme(&self) -> SignInScheme {
        SignInScheme::Bearer
    }

    // Whatever it holds: a request that carries one is not signed in any other way.
    fn applies(&self, head: &RequestHead) -> bool {
        head.headers.contains_key(AUTHORIZATION)
    }

    async fn authenticate(&self, head: &RequestHead) -> Result<Option<Principal>, ApiError> {
        let mut values = head.headers.get_all(AUTHORIZATION).iter();
        let (Some(value), None) = (values.next(), values.next()) else {
            return Ok(None);
        };
        Ok(bearer(value).and_then(|token| self.verify(token)))
    }

    fn signs_in_users(&self) -> bool {
        true
    }

    fn challenge(&self) -> Option<&'static str> {
        Some("Bearer")
    }

    fn test_header(&self, principal: &Principal) -> Option<(HeaderName, HeaderValue)> {
        let token = self.issue(principal, Duration::from_secs(3600)).ok()?;
        let mut value = HeaderValue::try_from(format!("Bearer {token}")).ok()?;
        value.set_sensitive(true);
        Some((AUTHORIZATION, value))
    }
}

impl fmt::Debug for Jwt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Jwt(..)")
    }
}
