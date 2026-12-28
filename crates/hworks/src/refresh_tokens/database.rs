use std::time::Duration;

use futures_util::future::BoxFuture;
use sea_orm::sea_query::{Expr, ExprTrait, Func, Query};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect, RuntimeErr, Select,
};

use super::store::{
    BATCH, Begun, GRACE, Hashes, IN_FLIGHT, Lifetime, PER_USER, TokenHash, TokenStore, duration,
    full, millis,
};
use crate::database::Db;
use crate::database::clock::now_millis;
use crate::errors::ApiError;

pub(super) mod entity {
    use sea_orm::entity::prelude::*;

    // The key is a number of its own: with the hash as the key, `replace` would move the row,
    // and a `revoke` running beside it can miss it on MySQL.
    //
    // The user id is kept as bytes, so that every server compares it exactly: MySQL's text
    // comparison takes "Ann", "ann" and "Änn" for one user.
    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "hworks_refresh_tokens")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        #[sea_orm(unique, column_type = "VarBinary(StringLen::N(32))")]
        pub hash: Vec<u8>,
        #[sea_orm(indexed, column_type = "VarBinary(StringLen::N(255))")]
        pub user_id: Vec<u8>,
        #[sea_orm(indexed)]
        pub expires_at: i64,
        pub redeeming_since: Option<i64>,
        // Empty in what 0.1.0 wrote, until the token is replaced.
        #[sea_orm(indexed, column_type = "VarBinary(StringLen::N(32))")]
        pub family: Option<Vec<u8>>,
        // The token this one replaced, and when.
        #[sea_orm(column_type = "VarBinary(StringLen::N(32))")]
        pub previous: Option<Vec<u8>>,
        pub replaced_at: Option<i64>,
        // Empty in what 0.1.1 wrote, until the token is replaced.
        pub signed_in_at: Option<i64>,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

use entity::{Column, Entity};

const ATTEMPTS: usize = 10;

// MySQL, MariaDB and PostgreSQL break a deadlock by undoing one of the statements, which then
// has to be run again. `replace` and `revoke` can deadlock: one locks the hash index first,
// the other the row.
async fn retried<T, F>(mut statement: impl FnMut() -> F) -> Result<T, DbErr>
where
    F: Future<Output = Result<T, DbErr>>,
{
    for _ in 1..ATTEMPTS {
        match statement().await {
            Err(error) if deadlocked(&error) => {}
            done => return done,
        }
    }
    statement().await
}

fn deadlocked(error: &DbErr) -> bool {
    let (DbErr::Exec(RuntimeErr::SqlxError(cause)) | DbErr::Query(RuntimeErr::SqlxError(cause))) =
        error
    else {
        return false;
    };
    cause
        .as_database_error()
        .and_then(|error| error.code())
        .is_some_and(|code| code == "40001" || code == "40P01")
}

pub(super) struct DatabaseStore(pub(super) Db);

// A record to drop: its hash, and whether it was redeeming when read.
pub(super) type Victim = (Vec<u8>, bool);

impl DatabaseStore {
    // The server's time as the statement runs.
    fn now(&self) -> Expr {
        now_millis(self.0.get_database_backend())
    }

    // How many of the user's records are refreshes in flight.
    async fn flying(&self, user_id: &str) -> Result<u64, ApiError> {
        Ok(Entity::find()
            .filter(Column::UserId.eq(user_id.as_bytes()))
            .filter(Expr::col(Column::RedeemingSince).gte(self.now().sub(IN_FLIGHT)))
            .count(&self.0)
            .await?)
    }

    // Whose the first record found is.
    async fn user_of(&self, records: Select<Entity>) -> Result<Option<Begun>, ApiError> {
        let stored: Option<(Vec<u8>, Option<i64>)> = records
            .select_only()
            .column(Column::UserId)
            .expr(self.now().sub(Expr::col(Column::SignedInAt)))
            .into_tuple()
            .one(&self.0)
            .await?;
        let Some((user_id, age)) = stored else {
            return Ok(None);
        };
        Ok(Some(Begun {
            user_id: String::from_utf8(user_id).map_err(ApiError::internal)?,
            age: age.map(duration),
        }))
    }

    // What the cap drops among the user's records other than `saved`, in the order
    // `TokenStore::save` gives.
    pub(super) async fn victims(
        &self,
        user_id: &str,
        saved: TokenHash,
    ) -> Result<Vec<Victim>, ApiError> {
        let not_in_flight = Column::RedeemingSince
            .is_null()
            .or(Expr::col(Column::RedeemingSince).lt(self.now().sub(IN_FLIGHT)));
        let rank = Expr::case(Expr::col(Column::ExpiresAt).lte(self.now()), 0)
            .case(Column::RedeemingSince.is_not_null(), 1)
            .finally(2);
        // How many go comes from the same read as which: logins at the same moment then choose
        // the same ones, not each the next ones along.
        let evictable: Vec<(Vec<u8>, Option<i64>)> = Entity::find()
            .select_only()
            .columns([Column::Hash, Column::RedeemingSince])
            .filter(Column::UserId.eq(user_id.as_bytes()))
            .filter(Column::Hash.ne(saved.as_slice()))
            .filter(not_in_flight)
            .order_by_asc(Expr::Case(Box::new(rank)))
            .order_by_asc(Column::ExpiresAt)
            .order_by_asc(Column::Id)
            .into_tuple()
            .all(&self.0)
            .await?;
        let flying = self.flying(user_id).await?;
        let over = (evictable.len() + 1).saturating_sub(PER_USER.saturating_sub(flying as usize));
        Ok(evictable
            .into_iter()
            .take(over)
            .map(|(hash, since)| (hash, since.is_some()))
            .collect())
    }

    // Leaves a record that has been renewed or begun since it was read: its hash or its state
    // is no longer what it was.
    pub(super) async fn evict(&self, victims: Vec<Victim>) -> Result<(), ApiError> {
        for (redeeming, state) in [
            (false, Column::RedeemingSince.is_null()),
            (true, Column::RedeemingSince.is_not_null()),
        ] {
            let hashes: Vec<&Vec<u8>> = victims
                .iter()
                .filter(|victim| victim.1 == redeeming)
                .map(|victim| &victim.0)
                .collect();
            // A statement takes only so many parameters.
            for batch in hashes.chunks(BATCH) {
                retried(|| {
                    Entity::delete_many()
                        .filter(Column::Hash.is_in(batch.iter().map(|hash| hash.to_vec())))
                        .filter(state.clone())
                        .exec(&self.0)
                })
                .await?;
            }
        }
        Ok(())
    }

    // By its key: one replaced since it was read is of the same sign-in still. False when there is
    // none.
    async fn remove_found(&self, record: Select<Entity>) -> Result<bool, ApiError> {
        let Some(id) = self.id_of(record).await? else {
            return Ok(false);
        };
        retried(|| Entity::delete_by_id(id).exec(&self.0)).await?;
        Ok(true)
    }

    async fn id_of(&self, record: Select<Entity>) -> Result<Option<i64>, ApiError> {
        let id = record.select_only().column(Column::Id).into_tuple();
        Ok(id.one(&self.0).await?)
    }

    // At most `BATCH` of them.
    pub(super) async fn expired(&self) -> Result<Vec<i64>, ApiError> {
        Ok(Entity::find()
            .select_only()
            .column(Column::Id)
            .filter(Expr::col(Column::ExpiresAt).lte(self.now()))
            .limit(BATCH as u64)
            .into_tuple()
            .all(&self.0)
            .await?)
    }

    pub(super) async fn remove_expired(&self, ids: &[i64]) -> Result<(), ApiError> {
        retried(|| {
            Entity::delete_many()
                .filter(Column::Id.is_in(ids.iter().copied()))
                // Not one renewed since it was read.
                .filter(Expr::col(Column::ExpiresAt).lte(self.now()))
                .exec(&self.0)
        })
        .await?;
        Ok(())
    }
}

impl TokenStore for DatabaseStore {
    fn save<'a>(
        &'a self,
        new: Hashes,
        user_id: &'a str,
        lifetime: Duration,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            if self.flying(user_id).await? >= PER_USER as u64 {
                return Err(full());
            }
            let insert = Query::insert()
                .into_table(Entity)
                .columns([
                    Column::Hash,
                    Column::Family,
                    Column::UserId,
                    Column::SignedInAt,
                    Column::ExpiresAt,
                ])
                .values_panic([
                    Expr::value(new.token.to_vec()),
                    Expr::value(new.family.to_vec()),
                    Expr::value(user_id.as_bytes().to_vec()),
                    self.now(),
                    self.now().add(millis(lifetime)),
                ])
                .to_owned();
            retried(|| self.0.execute(&insert)).await?;
            let victims = self.victims(user_id, new.token).await?;
            self.evict(victims).await
        })
    }

    fn begin<'a>(
        &'a self,
        hash: TokenHash,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Begun>, ApiError>> {
        Box::pin(async move {
            let marked = retried(|| {
                Entity::update_many()
                    .col_expr(Column::RedeemingSince, self.now())
                    .filter(Column::Hash.eq(hash.as_slice()))
                    .filter(Column::UserId.eq(user_id.as_bytes()))
                    .filter(Column::RedeemingSince.is_null())
                    .filter(Expr::col(Column::ExpiresAt).gt(self.now()))
                    .exec(&self.0)
            })
            .await?;
            if marked.rows_affected != 1 {
                return Ok(None);
            }
            // MySQL cannot return the row from the update. Gone by now means revoked.
            self.user_of(Entity::find().filter(Column::Hash.eq(hash.as_slice())))
                .await
        })
    }

    fn find<'a>(
        &'a self,
        hash: TokenHash,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, ApiError>> {
        Box::pin(async move {
            let live = Entity::find()
                .filter(Column::Hash.eq(hash.as_slice()))
                .filter(Column::UserId.eq(user_id.as_bytes()))
                .filter(Expr::col(Column::ExpiresAt).gt(self.now()));
            Ok(self.user_of(live).await?.map(|found| found.user_id))
        })
    }

    fn replace<'a>(
        &'a self,
        old: TokenHash,
        new: Hashes,
        lifetime: Lifetime,
    ) -> BoxFuture<'a, Result<bool, ApiError>> {
        Box::pin(async move {
            // MySQL gives an expression what the ones before it have set, which is the same here.
            let signed_in_at = || {
                let known = Expr::col(Column::SignedInAt);
                Expr::expr(Func::coalesce([known, self.now()]))
            };
            let token_ends = || self.now().add(millis(lifetime.token));
            let expires_at = match lifetime.sign_in {
                None => token_ends(),
                Some(sign_in) => {
                    let sign_in_ends = || signed_in_at().add(millis(sign_in));
                    Expr::case(sign_in_ends().lt(token_ends()), sign_in_ends())
                        .finally(token_ends())
                        .into()
                }
            };
            let replaced = retried(|| {
                Entity::update_many()
                    .col_expr(Column::Hash, Expr::value(new.token.to_vec()))
                    .col_expr(Column::Family, Expr::value(new.family.to_vec()))
                    .col_expr(Column::Previous, Expr::value(old.to_vec()))
                    .col_expr(Column::ReplacedAt, self.now())
                    .col_expr(Column::SignedInAt, signed_in_at())
                    .col_expr(Column::ExpiresAt, expires_at.clone())
                    .col_expr(Column::RedeemingSince, Expr::value(None::<i64>))
                    .filter(Column::Hash.eq(old.as_slice()))
                    .filter(Column::RedeemingSince.is_not_null())
                    .exec(&self.0)
            })
            .await?;
            Ok(replaced.rows_affected == 1)
        })
    }

    fn end_if_used<'a>(
        &'a self,
        used: Hashes,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, ApiError>> {
        Box::pin(async move {
            let token = used.token.as_slice();
            let long_ago = |column| Expr::col(column).lt(self.now().sub(GRACE));
            let its_own = Condition::all()
                .add(Column::Hash.eq(token))
                .add(long_ago(Column::RedeemingSince));
            let older = Condition::all().add(Column::Hash.ne(token)).add(
                Condition::any()
                    .add(Column::Previous.ne(token))
                    .add(long_ago(Column::ReplacedAt)),
            );
            let record = Entity::find()
                .filter(Column::Family.eq(used.family.as_slice()))
                .filter(Column::UserId.eq(user_id.as_bytes()))
                .filter(Condition::any().add(its_own).add(older));
            self.remove_found(record).await
        })
    }

    fn end<'a>(&'a self, of: Hashes, user_id: &'a str) -> BoxFuture<'a, Result<bool, ApiError>> {
        Box::pin(async move {
            let its = Condition::any()
                .add(Column::Family.eq(of.family.as_slice()))
                .add(Column::Hash.eq(of.token.as_slice()));
            let record = Entity::find()
                .filter(its)
                .filter(Column::UserId.eq(user_id.as_bytes()))
                .filter(Expr::col(Column::ExpiresAt).gt(self.now()));
            self.remove_found(record).await
        })
    }

    fn lives<'a>(
        &'a self,
        family: TokenHash,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, ApiError>> {
        Box::pin(async move {
            let record = Entity::find()
                .filter(Column::Family.eq(family.as_slice()))
                .filter(Column::UserId.eq(user_id.as_bytes()))
                .filter(Expr::col(Column::ExpiresAt).gt(self.now()));
            Ok(self.id_of(record).await?.is_some())
        })
    }

    fn revoke<'a>(&'a self, user_id: &'a str) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            retried(|| {
                Entity::delete_many()
                    .filter(Column::UserId.eq(user_id.as_bytes()))
                    .exec(&self.0)
            })
            .await?;
            Ok(())
        })
    }

    // A batch for each statement, so that no lock is held for long.
    fn sweep(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(async move {
            loop {
                let expired = self.expired().await?;
                if !expired.is_empty() {
                    self.remove_expired(&expired).await?;
                }
                if expired.len() < BATCH {
                    return Ok(());
                }
            }
        })
    }
}
