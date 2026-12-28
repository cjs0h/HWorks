#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod database;
pub(crate) mod store;
#[cfg(test)]
mod tests;

use std::any::TypeId;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use aws_lc_rs::{digest, rand};
use axum::http::{HeaderValue, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::{App, Model, Phase};
use crate::auth::{Jwt, Principal, RequestHead, SignInScheme};
use crate::database::has_database;
use crate::errors::{ApiError, StartupError};
use crate::log;
use crate::response::{Reply, Respond, ResponseDoc};
use crate::services::Startup;
use crate::services::inject::{Dependency, Provide, Scope};
use hworks_macros::request;
use store::{Hashes, Lifetime, MemoryStore, TokenHash, TokenStore};

#[derive(Clone, Copy, Debug, Default)]
pub struct RefreshTokens {
    access: Option<Duration>,
    refresh: Option<Duration>,
    sign_in: Option<Duration>,
    at_once: bool,
}

impl RefreshTokens {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn access_valid_for(mut self, lifetime: Duration) -> Self {
        self.access = Some(lifetime);
        self
    }

    pub fn refresh_valid_for(mut self, lifetime: Duration) -> Self {
        self.refresh = Some(lifetime);
        self
    }

    /// Ends a sign-in this long after it was made, however often its tokens are renewed. Without
    /// it a client that goes on renewing them stays signed in for good.
    pub fn sign_in_valid_for(mut self, lifetime: Duration) -> Self {
        self.sign_in = Some(lifetime);
        self
    }

    /// Ends the access tokens of a sign-in together with it, so that signing out, a new password
    /// and `Tokens::revoke` count from the next request. Without it an access token that is out
    /// goes on working until it expires.
    ///
    /// Each request with a token then looks its sign-in up, which is one read by an index. Without
    /// a database the sign-ins are in the memory of one instance: after a restart, or at another
    /// instance, the tokens are refused. Tokens issued before this was set pass until they expire,
    /// and so do those that [`Jwt::issue`] makes. An event stream that is open stays open, and
    /// another application that takes the same tokens does not know which sign-ins have ended.
    pub fn sign_out_at_once(mut self) -> Self {
        self.at_once = true;
        self
    }
}

impl App {
    pub fn refresh_tokens(mut self, settings: RefreshTokens) -> Self {
        self.extensions_mut().insert(settings);
        self
    }
}

// Registered before anything is built, for what must not run without the `Tokens` to come.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
#[derive(Clone)]
pub(crate) struct Enabled;

// Expired records are swept this often, or each refresh lifetime when that is shorter.
const SWEEP_EVERY: Duration = Duration::from_secs(60);

pub(crate) fn install(app: App) -> App {
    if app.extensions().get::<RefreshTokens>().is_none() {
        return app;
    }
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    let app = app
        .own_table::<database::entity::Entity>(|_| true)
        .service(Enabled);
    app.provide(Phase::BeforeServices, |startup| async move {
        let (access, refresh, at_once) = startup
            .model()
            .extensions()
            .get::<RefreshTokens>()
            .and_then(|settings| {
                let token = settings.refresh?;
                let sign_in = settings.sign_in;
                let refresh = Lifetime { token, sign_in };
                Some((settings.access?, refresh, settings.at_once))
            })
            .ok_or("App::refresh_tokens needs both lifetimes")?;
        Ok(Tokens {
            jwt: startup.get::<Jwt>()?,
            store: store(&startup)?,
            access,
            refresh,
            at_once,
        })
    })
    .background(|startup| async move {
        let Ok(tokens) = startup.get::<Tokens>() else {
            return;
        };
        let every = tokens.refresh.token.min(SWEEP_EVERY);
        while tokio::time::timeout(every, startup.tasks().stopping())
            .await
            .is_err()
        {
            if let Err(error) = tokens.store.sweep().await
                && let Some(cause) = error.cause()
            {
                let why = crate::bus::json_fault(&error)
                    .map_or_else(|| cause.to_string(), |fault| format!("JSON {fault}"));
                log::error(&format!("expired refresh tokens were not removed: {why}"));
            }
        }
    })
    .check(check)
}

// In the database when there is one.
fn store(startup: &Startup) -> Result<Arc<dyn TokenStore>, StartupError> {
    let in_database = has_database(startup, "refresh tokens");
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    if in_database {
        return Ok(Arc::new(database::DatabaseStore(startup.get()?)));
    }
    let _ = in_database;
    let memory = Arc::new(MemoryStore::default());
    #[cfg(test)]
    startup.insert(memory.clone());
    Ok(memory)
}

fn check(model: &Model, problems: &mut Vec<String>) {
    let Some(settings) = model.extensions().get::<RefreshTokens>() else {
        return;
    };
    // A `Jwt` service alone signs nobody in, and another bearer sign-in gives no `Jwt`.
    if !model.sign_in().contains(&SignInScheme::Bearer) || !model.provides(TypeId::of::<Jwt>()) {
        problems.push(
            "App::refresh_tokens needs token sign-in: call App::jwt(Jwt::hs256(..))".to_owned(),
        );
    }
    for (lifetime, name) in [
        (settings.access, "access_valid_for"),
        (settings.refresh, "refresh_valid_for"),
    ] {
        if lifetime.is_none_or(|lifetime| lifetime < Duration::from_secs(1)) {
            problems.push(format!(
                "App::refresh_tokens: a lifetime is missing or under one second: call \
                 RefreshTokens::{name}(..) with at least one second"
            ));
        }
    }
    if settings
        .sign_in
        .is_some_and(|sign_in| Some(sign_in) < settings.refresh)
    {
        problems.push(
            "App::refresh_tokens: a sign-in would end before its first refresh token does: call \
             RefreshTokens::sign_in_valid_for(..) with no less than refresh_valid_for(..)"
                .to_owned(),
        );
    }
}

#[derive(Clone)]
pub struct Tokens {
    jwt: Jwt,
    store: Arc<dyn TokenStore>,
    access: Duration,
    refresh: Lifetime,
    at_once: bool,
}

// Which sign-in an access token is of: the hash of its family, as the store has it. The pipeline
// takes it off the caller, so that nothing else sees it.
pub(crate) const SIGN_IN_CLAIM: &str = "hworks_sign_in";

// What the database's column holds. MySQL outside strict mode would cut a longer id to this,
// making two users one, so every store refuses it alike.
const MAX_USER_ID: usize = 255;

fn check_id(user_id: &str) -> Result<(), ApiError> {
    if user_id.len() > MAX_USER_ID {
        return Err(ApiError::internal(
            "refresh tokens take a user id of at most 255 bytes",
        ));
    }
    Ok(())
}

impl Tokens {
    pub async fn issue(&self, principal: &Principal) -> Result<TokenPair, ApiError> {
        check_id(principal.id())?;
        let lifetime = self.refresh.token;
        let (pair, new) = self.pair(principal, "", lifetime)?;
        self.store.save(new, principal.id(), lifetime).await?;
        Ok(pair)
    }

    // Spends the token. The new pair comes from the `Renewal`, so that `revoke` also ends a
    // refresh that is under way. A token that was used before is refused and, ten seconds on,
    // ends the sign-in it is of: two hold its tokens, and nothing tells which is the user.
    pub async fn redeem(&self, request: &TokenRequest) -> Result<Renewal, ApiError> {
        if request.user_id.len() > MAX_USER_ID {
            return Err(refused());
        }
        let old = hash(&request.refresh_token);
        let Some(begun) = self.store.begin(old, &request.user_id).await? else {
            self.end_if_used(request).await?;
            return Err(refused());
        };
        let left = match self.refresh.sign_in {
            None => self.refresh.token,
            Some(sign_in) => {
                let left = sign_in.saturating_sub(begun.age.unwrap_or_default());
                left.min(self.refresh.token)
            }
        };
        // The setting may be newer than the sign-in, or shorter than it was.
        if left.is_zero() {
            return Err(refused());
        }
        Ok(Renewal {
            tokens: self.clone(),
            old,
            family: family(&request.refresh_token).to_owned(),
            user_id: begun.user_id,
            left,
        })
    }

    // Revokes the user's tokens if the request holds one of them that has not expired, being
    // redeemed or not. False for any other token, which changes nothing, except that a used one
    // ends its sign-in as in `redeem`.
    pub async fn sign_out(&self, request: &TokenRequest) -> Result<bool, ApiError> {
        if request.user_id.len() > MAX_USER_ID {
            return Ok(false);
        }
        let token = hash(&request.refresh_token);
        let Some(user_id) = self.store.find(token, &request.user_id).await? else {
            self.end_if_used(request).await?;
            return Ok(false);
        };
        // No transaction: a refresh or sign-in in between adds only this user's records, gone too.
        self.store.revoke(&user_id).await?;
        Ok(true)
    }

    /// Ends the one sign-in that the request holds a refresh token of, and leaves the user's
    /// others: signing out on this device. Any token of the sign-in will do, also one that has
    /// been renewed since. False if there is no such sign-in, or it is over.
    ///
    /// Its access tokens end with it under [`RefreshTokens::sign_out_at_once`], and otherwise when
    /// they expire.
    pub async fn end_sign_in(&self, request: &TokenRequest) -> Result<bool, ApiError> {
        if request.user_id.len() > MAX_USER_ID {
            return Ok(false);
        }
        let of = hashes(&request.refresh_token);
        self.store.end(of, &request.user_id).await
    }

    pub(crate) fn at_once(&self) -> bool {
        self.at_once
    }

    // Whether the sign-in that an access token of this user names in `SIGN_IN_CLAIM` goes on.
    pub(crate) async fn goes_on(&self, claim: &Value, user_id: &str) -> Result<bool, ApiError> {
        let family = claim
            .as_str()
            .and_then(|claim| URL_SAFE_NO_PAD.decode(claim).ok())
            .and_then(|family| TokenHash::try_from(family).ok());
        match family {
            Some(family) if user_id.len() <= MAX_USER_ID => self.store.lives(family, user_id).await,
            _ => Ok(false),
        }
    }

    pub async fn revoke(&self, user_id: &str) -> Result<(), ApiError> {
        check_id(user_id)?;
        self.store.revoke(user_id).await
    }

    async fn end_if_used(&self, request: &TokenRequest) -> Result<(), ApiError> {
        let used = hashes(&request.refresh_token);
        if self.store.end_if_used(used, &request.user_id).await? {
            log::warn("a refresh token was used again, so the sign-in it is of was ended");
        }
        Ok(())
    }

    // `family` is that of the token this one replaces, and empty at a sign-in.
    fn pair(
        &self,
        principal: &Principal,
        family: &str,
        lifetime: Duration,
    ) -> Result<(TokenPair, Hashes), ApiError> {
        let mut random = [0u8; 32];
        rand::fill(&mut random).map_err(ApiError::internal)?;
        let mut refresh_token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        refresh_token.replace_range(..family.len(), family);
        let hashes = hashes(&refresh_token);
        // A principal read from another token may still have the claim.
        let mut principal = principal.clone();
        principal.claims.remove(SIGN_IN_CLAIM);
        let mut access = self.access;
        if self.at_once {
            principal = principal.claim(SIGN_IN_CLAIM, URL_SAFE_NO_PAD.encode(hashes.family));
            // It would be refused from then on, whatever it says of itself.
            access = access.min(lifetime);
        }
        let access_token = self.jwt.issue(&principal, access)?;
        let pair = TokenPair {
            user_id: principal.id,
            access_token,
            refresh_token,
            access_expires_in: access.as_secs(),
            refresh_expires_in: lifetime.as_secs(),
        };
        Ok((pair, hashes))
    }
}

// A redeemed refresh token that has not been replaced yet. Dropped, it stays spent.
#[must_use = "call `issue` on this `Renewal` for the new pair: after `Tokens::issue` instead, \
              `revoke` cannot stop the refresh"]
pub struct Renewal {
    tokens: Tokens,
    old: TokenHash,
    family: String,
    user_id: String,
    // How long the next token will be valid.
    left: Duration,
}

impl Renewal {
    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    pub async fn issue(self, principal: &Principal) -> Result<TokenPair, ApiError> {
        if principal.id() != self.user_id {
            return Err(ApiError::internal(
                "Renewal::issue was given a principal whose id is not renewal.user_id()",
            ));
        }
        let (pair, new) = self.tokens.pair(principal, &self.family, self.left)?;
        let lifetime = self.tokens.refresh;
        if self.tokens.store.replace(self.old, new, lifetime).await? {
            Ok(pair)
        } else {
            Err(refused())
        }
    }
}

impl fmt::Debug for Renewal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Renewal")
            .field("user_id", &self.user_id)
            .finish_non_exhaustive()
    }
}

// One answer for a token that is unknown, used, expired, revoked or someone else's.
fn refused() -> ApiError {
    ApiError::invalid("refresh_token", "is not valid")
}

impl Provide for Tokens {
    fn dependency(field: &'static str) -> Dependency {
        Dependency::hinted::<Self>(field, "turn refresh tokens on with App::refresh_tokens")
    }

    fn provide(scope: &Scope) -> Result<Self, ApiError> {
        scope.required()
    }
}

impl fmt::Debug for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Tokens(..)")
    }
}

// The first half of a token, which it hands on to the one that replaces it. Only who holds a
// token of the sign-in knows it. The other half is random each time.
fn family(token: &str) -> &str {
    token.get(..32).unwrap_or_default()
}

fn hashes(token: &str) -> Hashes {
    Hashes {
        token: hash(token),
        family: hash(family(token)),
    }
}

fn hash(token: &str) -> TokenHash {
    let mut hash = TokenHash::default();
    hash.copy_from_slice(digest::digest(&digest::SHA256, token.as_bytes()).as_ref());
    hash
}

#[request]
pub struct TokenRequest {
    pub user_id: String,
    pub refresh_token: String,
}

impl fmt::Debug for TokenRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenRequest")
            .field("user_id", &self.user_id)
            .finish_non_exhaustive()
    }
}

// Not `Serialize`: that would make it an ordinary JSON response, which may be stored.
#[derive(Deserialize, JsonSchema)]
pub struct TokenPair {
    pub user_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub access_expires_in: u64,
    pub refresh_expires_in: u64,
}

impl Respond for TokenPair {
    type Body = Self;

    fn doc() -> ResponseDoc {
        ResponseDoc {
            storable: false,
            ..ResponseDoc::json::<Self>(StatusCode::OK)
        }
    }

    fn status(&self) -> StatusCode {
        StatusCode::OK
    }

    async fn respond(self, _: &RequestHead) -> Result<Reply, ApiError> {
        let body = json!({
            "user_id": self.user_id,
            "access_token": self.access_token,
            "refresh_token": self.refresh_token,
            "access_expires_in": self.access_expires_in,
            "refresh_expires_in": self.refresh_expires_in,
        });
        let mut reply = Reply::json(StatusCode::OK, &body)?;
        reply
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        Ok(reply)
    }
}

impl fmt::Debug for TokenPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenPair")
            .field("user_id", &self.user_id)
            .field("access_expires_in", &self.access_expires_in)
            .field("refresh_expires_in", &self.refresh_expires_in)
            .finish_non_exhaustive()
    }
}
