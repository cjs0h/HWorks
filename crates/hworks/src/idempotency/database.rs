use std::time::Duration;

use axum::body::Bytes;
use futures_util::future::BoxFuture;
use sea_orm::sea_query::{Alias, Expr, ExprTrait, Func, Query};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbBackend, DbErr, EntityTrait, QueryFilter, QuerySelect,
    RuntimeErr, Set, SqlErr,
};

use super::compare::Digest;
use super::store::{CLAIMED_FOR, Cap, Claim, Found, PER_CALLER, Store, Ticket};
use crate::database::Db;
use crate::database::clock::now_millis;
use crate::errors::BoxError;

#[cfg(test)]
mod tests;

// The table, with `$long` as the type of the column that holds an outcome.
macro_rules! table {
    ($name:ident, $long:literal) => {
        // SeaORM generates more than these queries use.
        #[allow(dead_code)]
        pub(super) mod $name {
            use sea_orm::entity::prelude::*;

            // The key is a number of its own, and `key_hash` is what identifies a record.
            #[sea_orm::model]
            #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
            #[sea_orm(table_name = "hworks_idempotency")]
            pub struct Model {
                #[sea_orm(primary_key)]
                pub id: i64,
                #[sea_orm(unique, column_type = "VarBinary(StringLen::N(32))")]
                pub key_hash: Vec<u8>,
                #[sea_orm(indexed, column_type = "VarBinary(StringLen::N(32))")]
                pub caller_hash: Vec<u8>,
                #[sea_orm(column_type = "VarBinary(StringLen::N(32))")]
                pub request_hash: Vec<u8>,
                #[sea_orm(column_type = "VarBinary(StringLen::N(16))")]
                pub owner: Vec<u8>,
                // Milliseconds since 1970.
                #[sea_orm(indexed)]
                pub expires_at: i64,
                // Sealed, and null while the request runs.
                #[sea_orm(column_type = $long)]
                pub outcome: Option<Vec<u8>>,
                // Of the outcome, for the cap on one caller.
                pub size: i32,
            }

            impl ActiveModelBehavior for ActiveModel {}
        }
    };
}

table!(table, "Blob");
// Their `blob` ends at 64 KiB.
table!(mysql, "custom(\"mediumblob\")");

use table::{ActiveModel, Column, Entity};

// Expired records removed by one statement.
const BATCH: usize = 500;
const ATTEMPTS: usize = 10;

// Every time that is compared with now, and every one written from it, is the database server's:
// the instances that share the table may disagree about theirs.
pub(super) struct DatabaseStore {
    db: Db,
    pub(super) cap: Cap,
}

// MySQL, MariaDB and PostgreSQL break a deadlock by undoing one of the statements, which then
// has to be run again. Inserts and deletes of neighbouring keys can deadlock.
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

impl DatabaseStore {
    pub(super) fn new(db: Db) -> Self {
        Self {
            db,
            cap: PER_CALLER,
        }
    }

    fn now(&self) -> Expr {
        now_millis(self.db.get_database_backend())
    }

    // The server's time `length` from now.
    fn later(&self, length: Duration) -> Expr {
        self.now().add(length.as_millis() as i64)
    }

    // A record counts until its time has passed.
    fn live(&self) -> Expr {
        Expr::col(Column::ExpiresAt).gt(self.now())
    }

    fn expired(&self) -> Expr {
        Expr::col(Column::ExpiresAt).lte(self.now())
    }

    // How many live records `caller` has, and the bytes of their responses.
    async fn held(&self, caller: Digest) -> Result<(usize, usize), DbErr> {
        let integer = match self.db.get_database_backend() {
            DbBackend::MySql => "signed",
            _ => "bigint",
        };
        let bytes = Func::cast_as(Func::sum(Expr::col(Column::Size)), Alias::new(integer));
        let (records, bytes): (i64, Option<i64>) = Entity::find()
            .select_only()
            .column_as(Column::Id.count(), "records")
            .column_as(Expr::from(bytes), "bytes")
            .filter(Column::CallerHash.eq(caller.as_slice()))
            .filter(self.live())
            .into_tuple()
            .one(&self.db)
            .await?
            .unwrap_or_default();
        Ok((records as usize, bytes.unwrap_or(0) as usize))
    }

    async fn claimed(&self, ticket: Ticket) -> Result<Claim, DbErr> {
        // Whether the key has a record, and whether that one is live: each is 0 or 1.
        let (records, live): (i64, i64) = Entity::find()
            .select_only()
            .column_as(Column::Id.count(), "records")
            .column_as(Expr::from(Func::count(Expr::case(self.live(), 1))), "live")
            .filter(Column::KeyHash.eq(ticket.id.as_slice()))
            .into_tuple()
            .one(&self.db)
            .await?
            .unwrap_or_default();
        if live > 0 {
            return Ok(Claim::Taken);
        }
        // Read before the claim is made, so requests at the same moment may go a little over.
        let (held, bytes) = self.held(ticket.caller).await?;
        if held >= self.cap.records || bytes >= self.cap.bytes {
            return Ok(Claim::Full);
        }
        if records > 0 {
            let running = ActiveModel {
                // Also for a record taken over, whose bytes and number are its new caller's.
                caller_hash: Set(ticket.caller.to_vec()),
                request_hash: Set(ticket.request.to_vec()),
                owner: Set(ticket.owner.to_vec()),
                outcome: Set(None),
                size: Set(0),
                ..Default::default()
            };
            // Of those who find it expired, only one still does when it writes.
            let taken = retried(|| {
                Entity::update_many()
                    .set(running.clone())
                    .col_expr(Column::ExpiresAt, self.later(CLAIMED_FOR))
                    .filter(Column::KeyHash.eq(ticket.id.as_slice()))
                    .filter(self.expired())
                    .exec(&self.db)
            })
            .await?;
            if taken.rows_affected == 1 {
                return Ok(Claim::Started);
            }
        }
        Ok(match self.inserted(ticket, CLAIMED_FOR, None).await? {
            true => Claim::Started,
            false => Claim::Taken,
        })
    }

    async fn found(&self, id: Digest) -> Result<Option<Found>, BoxError> {
        let row: Option<(Vec<u8>, Option<Vec<u8>>)> = Entity::find()
            .select_only()
            .columns([Column::RequestHash, Column::Outcome])
            .filter(Column::KeyHash.eq(id.as_slice()))
            .filter(self.live())
            .into_tuple()
            .one(&self.db)
            .await?;
        let Some((request, outcome)) = row else {
            return Ok(None);
        };
        Ok(Some(Found {
            request: request
                .try_into()
                .map_err(|_| "a request hash is cut short")?,
            outcome: outcome.map(Bytes::from),
        }))
    }

    async fn finished(&self, ticket: Ticket, outcome: Bytes) -> Result<bool, DbErr> {
        let record = ActiveModel {
            request_hash: Set(ticket.request.to_vec()),
            owner: Set(ticket.owner.to_vec()),
            size: Set(outcome.len() as i32),
            outcome: Set(Some(outcome.to_vec())),
            ..Default::default()
        };
        let stored = retried(|| {
            Entity::update_many()
                .set(record.clone())
                .col_expr(Column::ExpiresAt, self.later(ticket.keep))
                .filter(Column::KeyHash.eq(ticket.id.as_slice()))
                .filter(Column::Owner.eq(ticket.owner.as_slice()))
                .exec(&self.db)
        })
        .await?;
        if stored.rows_affected == 1 {
            return Ok(true);
        }
        // The claim's time passed and it was removed. Unless another holds the key by now, the
        // outcome takes its place.
        self.inserted(ticket, ticket.keep, Some(outcome.into()))
            .await
    }

    // Writes a record of `ticket` that lasts `length` from now. `false` when there is a record
    // for the key already.
    async fn inserted(
        &self,
        ticket: Ticket,
        length: Duration,
        outcome: Option<Vec<u8>>,
    ) -> Result<bool, DbErr> {
        let size = outcome.as_ref().map_or(0, |outcome| outcome.len() as i32);
        let mut insert = Query::insert();
        insert.into_table(Entity).columns([
            Column::KeyHash,
            Column::CallerHash,
            Column::RequestHash,
            Column::Owner,
            Column::ExpiresAt,
            Column::Outcome,
            Column::Size,
        ]);
        insert.values_panic([
            ticket.id.to_vec().into(),
            ticket.caller.to_vec().into(),
            ticket.request.to_vec().into(),
            ticket.owner.to_vec().into(),
            self.later(length),
            outcome.into(),
            size.into(),
        ]);
        match retried(|| self.db.execute(&insert)).await {
            Ok(_) => Ok(true),
            Err(error) if matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) => {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    // A batch for each statement, so that no lock is held for long.
    async fn swept(&self) -> Result<(), DbErr> {
        loop {
            let expired: Vec<i64> = Entity::find()
                .select_only()
                .column(Column::Id)
                .filter(self.expired())
                .limit(BATCH as u64)
                .into_tuple()
                .all(&self.db)
                .await?;
            let found = expired.len();
            if found > 0 {
                retried(|| {
                    Entity::delete_many()
                        .filter(Column::Id.is_in(expired.iter().copied()))
                        // Not one claimed again since it was read.
                        .filter(self.expired())
                        .exec(&self.db)
                })
                .await?;
            }
            if found < BATCH {
                return Ok(());
            }
        }
    }
}

impl Store for DatabaseStore {
    fn claim(&self, ticket: Ticket) -> BoxFuture<'_, Result<Claim, BoxError>> {
        Box::pin(async move { Ok(self.claimed(ticket).await?) })
    }

    fn find(&self, id: Digest) -> BoxFuture<'_, Result<Option<Found>, BoxError>> {
        Box::pin(self.found(id))
    }

    fn renew(&self, ticket: Ticket) -> BoxFuture<'_, Result<bool, BoxError>> {
        Box::pin(async move {
            let renewed = retried(|| {
                Entity::update_many()
                    .col_expr(Column::ExpiresAt, self.later(CLAIMED_FOR))
                    .filter(Column::KeyHash.eq(ticket.id.as_slice()))
                    .filter(Column::Owner.eq(ticket.owner.as_slice()))
                    .filter(Column::Outcome.is_null())
                    .exec(&self.db)
            })
            .await?;
            Ok(renewed.rows_affected == 1)
        })
    }

    fn finish(&self, ticket: Ticket, outcome: Bytes) -> BoxFuture<'_, Result<bool, BoxError>> {
        Box::pin(async move { Ok(self.finished(ticket, outcome).await?) })
    }

    fn release(&self, ticket: Ticket) -> BoxFuture<'_, Result<bool, BoxError>> {
        Box::pin(async move {
            let released = retried(|| {
                Entity::delete_many()
                    .filter(Column::KeyHash.eq(ticket.id.as_slice()))
                    .filter(Column::Owner.eq(ticket.owner.as_slice()))
                    .exec(&self.db)
            })
            .await?;
            Ok(released.rows_affected == 1)
        })
    }

    fn sweep(&self) -> BoxFuture<'_, Result<(), BoxError>> {
        Box::pin(async move { Ok(self.swept().await?) })
    }
}
