mod passwords;
#[cfg(all(test, feature = "sqlite"))]
mod tests;

use std::any::TypeId;
use std::fmt;
use std::marker::PhantomData;
use std::panic::resume_unwind;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use sea_orm::sea_query::{Expr, FromValueTuple};
use sea_orm::{
    ActiveModelBehavior, ActiveModelTrait, ActiveValue, ColumnTrait, DbErr, EntityTrait,
    IdenStatic, IntoActiveModel, Iterable, ModelTrait, PrimaryKeyToColumn, PrimaryKeyTrait,
    QueryFilter, SqlErr, Value,
};
use serde::{Deserialize, Deserializer};
use tracing::Instrument;

use crate::app::{App, Model, Phase};
use crate::auth::{Accounts, DynAuthenticator, Principal};
use crate::bus::seams;
use crate::database::{Db, without_values};
use crate::errors::{ApiError, FieldErrors, Result, StartupError};
use crate::log;
use crate::refresh_tokens::{self, TokenPair, TokenRequest, Tokens};
use crate::services::inject::{Dependency, Inject, Kind, Provide, Scope};
use crate::services::{Services, Startup, Tasks};

pub use keys::UserKey;
pub use passwords::{PasswordHash, Passwords};

const MAX_EMAIL: usize = 254;
// What a token says of itself, not of its user.
const OF_THE_TOKEN: [&str; 6] = ["aud", "exp", "iat", "iss", "jti", "nbf"];

#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a user table",
    note = "implement `hworks::UserEntity` for the `Entity` of the table"
)]
pub trait UserEntity: EntityTrait<PrimaryKey: PrimaryKeyTrait<ValueType: UserKey>> {
    const EMAIL: Self::Column;
    const PASSWORD_HASH: Self::Column;
    const ROLE: Self::Column;
    const DISABLED: Self::Column;

    /// What the user may do. `who` has the user's id, which has to stay. Unless written anew, the
    /// text of `ROLE` is the one role: write it anew for more roles, permissions or claims.
    fn principal(user: &Self::Model, who: Principal) -> Principal {
        match user.get(Self::ROLE) {
            Value::String(Some(role)) => who.role(role),
            _ => who,
        }
    }
}

mod keys {
    use std::fmt;
    use std::str::FromStr;

    #[diagnostic::on_unimplemented(
        message = "`{Self}` cannot be the key of a user table",
        label = "a user table needs an id of one column",
        note = "the id is written and read as text (`Display` and `FromStr`), as `i32`, `Uuid` \
                and `String` are"
    )]
    pub trait UserKey: Clone + PartialEq + Send + Sync + 'static {
        fn to_text(&self) -> String;

        fn from_text(text: &str) -> Option<Self>;
    }

    // So that rustc speaks of the key, not of what a composite one lacks.
    #[diagnostic::do_not_recommend]
    impl<T: Clone + fmt::Display + FromStr + PartialEq + Send + Sync + 'static> UserKey for T {
        fn to_text(&self) -> String {
            self.to_string()
        }

        fn from_text(text: &str) -> Option<Self> {
            text.parse().ok()
        }
    }
}

type Key<E> = <<E as EntityTrait>::PrimaryKey as PrimaryKeyTrait>::ValueType;

pub struct Users<E: UserEntity> {
    db: Db,
    passwords: Passwords,
    tokens: Option<Tokens>,
    tasks: Tasks,
    table: PhantomData<fn() -> E>,
}

impl<E> Users<E>
where
    E: UserEntity,
    E::Model: IntoActiveModel<E::ActiveModel> + Sync,
    E::ActiveModel: Send,
{
    // For code without a field for it, such as a test or a start step.
    pub fn from_services(services: &Services) -> Result<Self> {
        if let Some(why) = check::<E>() {
            return Err(ApiError::internal(why));
        }
        Self::inject(&Scope::detached(services.clone()))
    }

    // `user` holds the other columns of the new row.
    pub async fn create(&self, mut user: E::ActiveModel, password: String) -> Result<E::Model> {
        let email = match user.get(E::EMAIL) {
            ActiveValue::Set(Value::String(Some(email)))
            | ActiveValue::Unchanged(Value::String(Some(email))) => email,
            _ => String::new(),
        };
        let email = checked_email(&email)?;
        passwords::check_length("password", &password)?;
        if self.holds(&email, None).await? {
            return Err(taken());
        }
        let hash = self.passwords.hash(password).await?;
        set::<E>(&mut user, E::EMAIL, email.clone())?;
        set::<E>(&mut user, E::PASSWORD_HASH, hash)?;
        if user.is_not_set(E::DISABLED) {
            set::<E>(&mut user, E::DISABLED, false)?;
        }
        match user.insert(&self.db).await {
            Ok(user) => Ok(user),
            // Two registrations of one address can both pass the look above: the unique key
            // decides. Another column of the project's own may be the one that is taken.
            Err(error) if unique(&error) => Err(if self.holds(&email, None).await? {
                taken()
            } else {
                ApiError::conflict("the account conflicts with one that is there")
            }),
            Err(error) => Err(without_values(error)),
        }
    }

    pub async fn find(&self, id: impl ToString) -> Result<Option<E::Model>> {
        match Key::<E>::from_text(&id.to_string()) {
            Some(id) => self.read(id).await,
            None => Ok(None),
        }
    }

    pub async fn find_by_email(&self, email: &str) -> Result<Option<E::Model>> {
        let email = normalized(email);
        // No account has such an address, and PostgreSQL takes no NUL in a query.
        if email.chars().any(char::is_control) {
            return Ok(None);
        }
        let rows = self.rows(&email).await?;
        // MySQL and MariaDB take "ann" and "änn" for one address: only the very one counts.
        Ok(rows
            .into_iter()
            .find(|user| text::<E>(user, E::EMAIL).as_deref() == Some(email.as_str())))
    }

    // `None` does not tell whether the address is unknown, the account disabled or the password
    // wrong. None of them is answered sooner than one check of a new hash takes; a hash made
    // elsewhere at another cost can make a wrong password take longer.
    pub async fn verify(&self, email: &str, password: String) -> Result<Option<E::Model>> {
        passwords::check_max_length("password", &password)?;
        // A disabled account is checked like an unknown address.
        let user = self.find_by_email(email).await?.filter(enabled::<E>);
        let hash = user.as_ref().and_then(hash_of::<E>);
        let again = hash
            .as_ref()
            .is_some_and(passwords::weak)
            .then(|| password.clone());
        let matches = self.passwords.verify(password, hash.as_ref()).await?;
        let Some(user) = user.filter(|_| matches) else {
            return Ok(None);
        };
        match (again, hash) {
            (Some(password), Some(old)) => self.renew_hash(user, password, &old).await,
            _ => Ok(Some(user)),
        }
    }

    // Ends every session of the user: the caller signs in again.
    pub async fn change_password(
        &self,
        user: &E::Model,
        current: String,
        new: String,
    ) -> Result<E::Model> {
        passwords::check_max_length("current_password", &current)?;
        passwords::check_length("new_password", &new)?;
        // The row as it is now: `user` may have been read a while ago.
        let user = self.read(key::<E>(user)).await?;
        let user = user
            .filter(enabled::<E>)
            .ok_or_else(ApiError::unauthorized)?;
        let old = hash_of::<E>(&user);
        let matches = self.passwords.verify(current, old.as_ref()).await?;
        let wrong = || ApiError::invalid("current_password", "is not correct");
        let Some(old) = old.filter(|_| matches) else {
            return Err(wrong());
        };
        let hash = self.passwords.hash(new).await?;
        let changes = with::<E>(&user, E::PASSWORD_HASH, hash.clone())?;
        // Not when someone else has changed it between the check and here.
        let still = E::PASSWORD_HASH.eq(old.as_str());
        let changed = self.change(&user, changes, Some(still)).await?;
        changed
            .filter(|row| as_written::<E>(row, &hash))
            .ok_or_else(wrong)
    }

    pub async fn set_password(&self, user: &E::Model, new: String) -> Result<E::Model> {
        let hash = self.passwords.hash(new).await?;
        let changes = with::<E>(user, E::PASSWORD_HASH, hash.clone())?;
        let changed = self.change(user, changes, None).await?;
        let mut changed = returned::<E>(changed, user, E::PASSWORD_HASH)?;
        // The hash as written, also where another wrote the row before it was read back:
        // `issue` then refuses it.
        changed
            .try_set(E::PASSWORD_HASH, hash.into())
            .map_err(without_values)?;
        Ok(changed)
    }

    pub async fn set_role(&self, user: &E::Model, role: impl Into<Value>) -> Result<E::Model> {
        let changes = with::<E>(user, E::ROLE, role)
            .map_err(|_| ApiError::invalid("role", "is not a role"))?;
        let changed = self.change(user, changes, None).await?;
        returned::<E>(changed, user, E::ROLE)
    }

    pub async fn set_email(&self, user: &E::Model, email: &str) -> Result<E::Model> {
        let email = checked_email(email)?;
        if self.holds(&email, Some(&key::<E>(user))).await? {
            return Err(taken());
        }
        let changes = with::<E>(user, E::EMAIL, email)?;
        let changed = self.change(user, changes, None).await?;
        returned::<E>(changed, user, E::EMAIL)
    }

    // The row first: a disabled account signs in nowhere, also should ending its sessions fail.
    pub async fn disable(&self, user: &E::Model) -> Result<E::Model> {
        let changes = with::<E>(user, E::DISABLED, true)?;
        let changed = self.update(changes, None).await?;
        let changed = returned::<E>(changed, user, E::DISABLED)?;
        self.end_sessions(&changed).await?;
        Ok(changed)
    }

    // Ends every session too: one that could not be ended at `disable` must not come back.
    pub async fn enable(&self, user: &E::Model) -> Result<E::Model> {
        let changes = with::<E>(user, E::DISABLED, false)?;
        let changed = self.change(user, changes, None).await?;
        returned::<E>(changed, user, E::DISABLED)
    }

    // The row first, as in `disable`.
    pub async fn delete(&self, user: &E::Model) -> Result<()> {
        let row = user.clone().into_active_model();
        row.delete(&self.db)
            .await
            .map_err(|error| match error.sql_err() {
                Some(SqlErr::ForeignKeyConstraintViolation(_)) => {
                    ApiError::conflict("other rows still point to the account")
                }
                _ => without_values(error),
            })?;
        self.end_sessions(user).await
    }

    // Who the user is to the application, as for `CookieAuth::sign_in`.
    pub fn principal(&self, user: &E::Model) -> Result<Principal> {
        principal_of::<E>(user)
    }

    // The tokens of a sign-in. `Tokens::issue` after `verify` would leave a session of the old
    // password or role when a change runs at the same moment.
    pub async fn issue(&self, tokens: &Tokens, user: &E::Model) -> Result<TokenPair> {
        let pair = tokens.issue(&principal_of::<E>(user)?).await?;
        // A change made since `user` was read may have ended the sessions before this one
        // began: its tokens are not handed out then.
        let now = self.read(key::<E>(user)).await?;
        let unchanged = now.is_some_and(|now| {
            enabled::<E>(&now)
                && compared::<E>()
                    .into_iter()
                    .all(|column| now.get(column) == user.get(column))
        });
        if unchanged {
            Ok(pair)
        } else {
            Err(ApiError::unauthorized())
        }
    }

    // As `Tokens::redeem` and `Renewal::issue`, for a user who may still sign in.
    pub async fn refresh(&self, tokens: &Tokens, request: &TokenRequest) -> Result<TokenPair> {
        // 400 when the token is unknown, used, expired or someone else's.
        let renewal = tokens.redeem(request).await?;
        let user = self.find(renewal.user_id()).await?;
        let user = user
            .filter(enabled::<E>)
            .ok_or_else(ApiError::unauthorized)?;
        renewal.issue(&principal_of::<E>(&user)?).await
    }

    // Every row the database takes for this address, which is what its unique key goes by.
    async fn rows(&self, email: &str) -> Result<Vec<E::Model>> {
        let rows = E::find().filter(E::EMAIL.eq(email)).all(&self.db).await;
        rows.map_err(without_values)
    }

    // Whether the address is taken, by a row other than that of `besides`.
    async fn holds(&self, email: &str, besides: Option<&Key<E>>) -> Result<bool> {
        let rows = self.rows(email).await?;
        Ok(rows.iter().any(|user| besides != Some(&key::<E>(user))))
    }

    async fn read(&self, id: Key<E>) -> Result<Option<E::Model>> {
        let found = E::find_by_id(id.clone()).one(&self.db).await;
        // A database may compare text more loosely than byte for byte.
        Ok(found
            .map_err(without_values)?
            .filter(|user| key::<E>(user) == id))
    }

    // Replaces a hash made with less than today's cost. A sign-in does not fail for it, and a
    // password changed meanwhile stays.
    async fn renew_hash(
        &self,
        user: E::Model,
        password: String,
        old: &PasswordHash,
    ) -> Result<Option<E::Model>> {
        let renewed = async {
            let hash = self.passwords.hash_any(password.clone()).await?;
            let changes = with::<E>(&user, E::PASSWORD_HASH, hash.clone())?;
            let still = E::PASSWORD_HASH.eq(old.as_str());
            let written = self.update(changes, Some(still)).await?;
            Ok::<_, ApiError>(written.filter(|row| as_written::<E>(row, &hash)))
        };
        match renewed.await {
            Ok(Some(renewed)) => Ok(Some(renewed)),
            // The row has changed since it was read: what it holds now counts.
            Ok(None) => {
                let now = self.read(key::<E>(&user)).await?;
                let hash = now.as_ref().and_then(hash_of::<E>);
                let matches = self.passwords.verify(password, hash.as_ref()).await?;
                Ok(now.filter(|now| matches && enabled::<E>(now)))
            }
            Err(error) => {
                let why = error
                    .cause()
                    .map_or_else(|| error.to_string(), ToString::to_string);
                log::warn(&format!("a password hash was not renewed: {why}"));
                Ok(Some(user))
            }
        }
    }

    // What is set in `changes`, written to its row if `still` holds. `None` when no row does.
    async fn update(
        &self,
        changes: E::ActiveModel,
        still: Option<Expr>,
    ) -> Result<Option<E::Model>> {
        let written = async {
            let changes = ActiveModelBehavior::before_save(changes, &self.db, false).await?;
            let mut update = E::update(changes).validate()?;
            if let Some(still) = still {
                update = update.filter(still);
            }
            let row = update.exec(&self.db).await?;
            <E::ActiveModel as ActiveModelBehavior>::after_save(row, &self.db, false).await
        };
        match written.await {
            Ok(row) => Ok(Some(row)),
            Err(DbErr::RecordNotUpdated) => Ok(None),
            Err(error) if unique(&error) => Err(taken()),
            Err(error) => Err(without_values(error)),
        }
    }

    // As `update`, for what ends the sessions: before the change, so that nothing changes when
    // they cannot be ended, and after it, for those that began in between. The second time
    // also when the change fails, which it can with the row written, and in a task of its own:
    // that goes on without a caller that gives up, and shutdown waits for it.
    async fn change(
        &self,
        user: &E::Model,
        changes: E::ActiveModel,
        still: Option<Expr>,
    ) -> Result<Option<E::Model>> {
        self.end_sessions(user).await?;
        let (users, user) = (self.clone(), user.clone());
        let work = async move {
            let changed = users.update(changes, still).await;
            users.end_sessions(&user).await?;
            changed
        };
        // The bus ends a chain of calls and events that is too long, and counts it by task.
        let work = seams::at_depth(seams::depth(), work);
        match self.tasks.spawn_to_end(work.in_current_span()).await {
            Ok(changed) => changed,
            Err(error) => resume_unwind(error.into_panic()),
        }
    }

    async fn end_sessions(&self, user: &E::Model) -> Result<()> {
        match &self.tokens {
            Some(tokens) => tokens.revoke(&key::<E>(user).to_text()).await,
            None => Ok(()),
        }
    }
}

impl<E: UserEntity> Clone for Users<E> {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            passwords: self.passwords,
            tokens: self.tokens.clone(),
            tasks: self.tasks.clone(),
            table: PhantomData,
        }
    }
}

impl<E: UserEntity> fmt::Debug for Users<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Users(..)")
    }
}

// Kept out of what rustc suggests for a type that lacks an attribute of HWorks.
#[diagnostic::do_not_recommend]
impl<E: UserEntity> Inject for Users<E> {
    const KIND: Kind = Kind::Service;

    fn dependencies() -> Vec<Dependency> {
        vec![
            <Db as Provide>::dependency("db"),
            Dependency::registered::<Passwords>("passwords"),
            <Tasks as Provide>::dependency("tasks"),
            Dependency::check("email", check::<E>),
        ]
    }

    fn inject(scope: &Scope) -> Result<Self> {
        let tokens = scope.services().registered::<Tokens>();
        let expected = scope.services().registered::<refresh_tokens::Enabled>();
        // Without them a change would leave the sessions of the user alive.
        if tokens.is_none() && expected.is_some() {
            return Err(ApiError::internal(
                "`Users` was built before the refresh tokens were",
            ));
        }
        Ok(Self {
            db: scope.required()?,
            passwords: scope.required()?,
            tokens,
            tasks: scope.required()?,
            table: PhantomData,
        })
    }
}

impl<E: UserEntity> Provide for Users<E> {
    fn dependency(field: &'static str) -> Dependency {
        Dependency::built::<Self>(field)
    }

    fn provide(scope: &Scope) -> Result<Self> {
        scope.build()
    }
}

impl<E> Accounts for Users<E>
where
    E: UserEntity,
    E::Model: IntoActiveModel<E::ActiveModel> + Sync,
    E::ActiveModel: Send,
{
    fn current(&self, mut who: Principal) -> BoxFuture<'_, Result<Option<Principal>>> {
        Box::pin(async move {
            let user = self.find(who.id()).await?.filter(enabled::<E>);
            let Some(user) = user else {
                return Ok(None);
            };
            // Nothing else of the token is kept: a claim that came with a role goes with it.
            let mut now = principal_of::<E>(&user)?;
            for name in OF_THE_TOKEN {
                match who.claims.remove(name) {
                    Some(value) => now.claims.insert(name.to_owned(), value),
                    None => now.claims.remove(name),
                };
            }
            Ok(Some(now))
        })
    }
}

// What `App::users` sets, for the type it was called with last.
struct Lookup {
    open: fn(&Services) -> Result<Arc<dyn Accounts>>,
    problem: fn() -> Option<String>,
}

impl App {
    /// Reads the account of whoever sends a token or a sign-in cookie, by its id in this table,
    /// for every request. Disabling or deleting an account, or changing its role, then counts
    /// from the next request on. Without this a token or cookie allows what it did when it was
    /// made, until it expires.
    ///
    /// The caller is what [`UserEntity::principal`] says at that moment: roles, permissions and
    /// claims that only the token has are dropped. A caller whose account is gone or disabled is
    /// not signed in, and one that is not in the table, such as another service, needs an
    /// [`Authenticator`](crate::Authenticator) of its own.
    ///
    /// It costs one read by primary key for each request that carries a valid token or cookie.
    /// A request or an event stream that has begun goes on. A new password and a sign-out do not
    /// end the sign-in cookies that are out, and the access tokens only under
    /// [`RefreshTokens::sign_out_at_once`](crate::RefreshTokens::sign_out_at_once): keep the
    /// lifetimes of the others short.
    pub fn users<E>(mut self) -> Self
    where
        E: UserEntity,
        E::Model: IntoActiveModel<E::ActiveModel> + Sync,
        E::ActiveModel: Send,
    {
        self.extensions_mut().insert(Lookup {
            open: |services| Ok(Arc::new(Users::<E>::from_services(services)?)),
            problem: check::<E>,
        });
        self
    }
}

pub(crate) fn install(app: App) -> App {
    let app = match app.extensions().get::<Lookup>() {
        Some(_) => app.check(check_lookup),
        None => app,
    };
    app.provide(Phase::BeforeServices, |startup| async move {
        Ok(Passwords::new(startup.is_testing()))
    })
}

fn check_lookup(model: &Model, problems: &mut Vec<String>) {
    let Some(lookup) = model.extensions().get::<Lookup>() else {
        return;
    };
    if !model.provides(TypeId::of::<Db>()) {
        problems.push("App::users reads a table: add App::database(..)".to_owned());
    }
    problems.extend((lookup.problem)().map(|why| format!("App::users: {why}")));
}

pub(crate) fn accounts(
    startup: &Startup,
    authenticators: &[Arc<dyn DynAuthenticator>],
) -> Result<Option<Arc<dyn Accounts>>, StartupError> {
    let Some(lookup) = startup.model().extensions().get::<Lookup>() else {
        return Ok(None);
    };
    if !authenticators.iter().any(|a| a.signs_in_users()) {
        return Err(StartupError::new(
            "App::users has nobody to look up: add App::jwt(..) or App::cookie_auth(..), or \
             return true from signs_in_users() of your own Authenticator",
        ));
    }
    let accounts = (lookup.open)(&startup.services()).map_err(|error| {
        let why = error
            .cause()
            .map_or_else(|| error.to_string(), ToString::to_string);
        StartupError::new(format!("App::users: {why}"))
    })?;
    Ok(Some(accounts))
}

// A table that accounts cannot safely be kept in, told when the application starts.
fn check<E: UserEntity>() -> Option<String> {
    let entity = E::default();
    let table = entity.table_name();
    let columns = [E::EMAIL, E::PASSWORD_HASH, E::ROLE, E::DISABLED];
    let twice = columns.iter().enumerate().find(|(at, column)| {
        let mut before = columns[..*at].iter();
        before.any(|before| before.as_str() == column.as_str())
    });
    let column = E::EMAIL.as_str();
    if let Some((_, twice)) = twice {
        Some(format!(
            "`{}` of the table `{table}` is named for two of EMAIL, PASSWORD_HASH, ROLE and \
             DISABLED: give each a column of its own",
            twice.as_str()
        ))
    } else if E::PrimaryKey::iter().any(|key| key.into_column().as_str() == column) {
        Some(format!(
            "`{column}` is the key of the table `{table}`: give the table an id of its own, so \
             that an address can change"
        ))
    } else if !E::EMAIL.def().is_unique() {
        Some(format!(
            "`{column}` of the table `{table}` is not unique: put #[sea_orm(unique)] on the \
             field, so that no two accounts have one address"
        ))
    } else if <E::ActiveModel as ActiveModelTrait>::default()
        .try_set(E::DISABLED, false.into())
        .is_err()
    {
        Some(format!(
            "`{}` of the table `{table}` is not a `bool`: no account could sign in",
            E::DISABLED.as_str()
        ))
    } else {
        None
    }
}

// The one way an address is kept and looked up.
fn normalized(email: &str) -> String {
    email.trim().to_lowercase()
}

fn checked_email(email: &str) -> Result<String> {
    let email = normalized(email);
    if email.is_empty() {
        return Err(ApiError::invalid("email", "is required"));
    }
    if email.chars().count() > MAX_EMAIL {
        let why = format!("must be at most {MAX_EMAIL} characters");
        return Err(ApiError::invalid("email", why));
    }
    if email.chars().any(char::is_control) {
        let why = "must not hold control characters";
        return Err(ApiError::invalid("email", why));
    }
    Ok(email)
}

// For `#[serde(deserialize_with = "hworks::trimmed_lowercase")]`: a request is then checked
// as what the store keeps.
pub fn trimmed_lowercase<'de, D: Deserializer<'de>>(
    from: D,
) -> std::result::Result<String, D::Error> {
    Ok(normalized(&String::deserialize(from)?))
}

fn key<E: UserEntity>(user: &E::Model) -> Key<E> {
    FromValueTuple::from_value_tuple(user.get_primary_key_value())
}

// The text of a column, `None` when it is null.
fn text<E: UserEntity>(user: &E::Model, column: E::Column) -> Option<String> {
    match user.get(column) {
        Value::String(text) => text,
        _ => None,
    }
}

fn hash_of<E: UserEntity>(user: &E::Model) -> Option<PasswordHash> {
    text::<E>(user, E::PASSWORD_HASH).map(PasswordHash::from_existing)
}

// What `issue` compares with the row as it is now.
fn compared<E: UserEntity>() -> [E::Column; 3] {
    [E::PASSWORD_HASH, E::ROLE, E::EMAIL]
}

// The row a change returns. What `issue` compares stays as `user` had it, but for the column
// written: a row with what another has changed since would be compared with itself.
fn returned<E: UserEntity>(
    row: Option<E::Model>,
    user: &E::Model,
    written: E::Column,
) -> Result<E::Model> {
    let mut row = row.ok_or_else(ApiError::not_found)?;
    for column in compared::<E>() {
        if column.as_str() != written.as_str() {
            row.try_set(column, user.get(column))
                .map_err(without_values)?;
        }
    }
    Ok(row)
}

// Anything but `false` keeps the account out.
fn enabled<E: UserEntity>(user: &E::Model) -> bool {
    matches!(user.get(E::DISABLED), Value::Bool(Some(false)))
}

// Whether a row just written still holds that hash and may sign in: MySQL and MariaDB read it
// back in a statement of its own, before which another may have written it.
fn as_written<E: UserEntity>(row: &E::Model, hash: &PasswordHash) -> bool {
    enabled::<E>(row) && hash_of::<E>(row).as_ref() == Some(hash)
}

fn set<E: UserEntity>(
    row: &mut E::ActiveModel,
    column: E::Column,
    value: impl Into<Value>,
) -> Result<()> {
    row.try_set(column, value.into()).map_err(|_| {
        ApiError::internal(format!(
            "the column `{}` of the user table does not take that value",
            column.as_str()
        ))
    })
}

// The row of `user` with one column to write.
fn with<E>(user: &E::Model, column: E::Column, value: impl Into<Value>) -> Result<E::ActiveModel>
where
    E: UserEntity,
    E::Model: IntoActiveModel<E::ActiveModel>,
{
    let mut row = user.clone().into_active_model();
    set::<E>(&mut row, column, value)?;
    Ok(row)
}

fn principal_of<E: UserEntity>(user: &E::Model) -> Result<Principal> {
    let id = key::<E>(user).to_text();
    let principal = E::principal(user, Principal::new(&id));
    // Sessions are ended by this id.
    if principal.id() != id {
        return Err(ApiError::internal(
            "UserEntity::principal did not keep the id it was given",
        ));
    }
    Ok(principal)
}

// One answer at every place where an address can be taken.
fn taken() -> ApiError {
    let mut errors = FieldErrors::new();
    errors.add("email", "is already registered");
    ApiError::conflict("the address is already registered").with_errors(errors)
}

fn unique(error: &DbErr) -> bool {
    matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_)))
}
