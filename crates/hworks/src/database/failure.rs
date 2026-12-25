//! What a database error is to a response: one from a transaction is the error inside it, and
//! getting no connection is told apart from the rest.

use std::fmt;

use sea_orm::sqlx::{self, error::DatabaseError};
use sea_orm::{DbErr, RuntimeErr, TransactionError};

use crate::errors::{ApiError, BoxError};

/// The database error inside a transaction's, or as an `Err` the closure's own `ApiError`.
pub(crate) fn out_of_transaction(cause: BoxError) -> Result<BoxError, ApiError> {
    let cause = match cause.downcast::<TransactionError<DbErr>>() {
        Ok(error) => {
            return Ok(match *error {
                TransactionError::Connection(error) | TransactionError::Transaction(error) => {
                    Box::new(error)
                }
            });
        }
        Err(cause) => cause,
    };
    match cause.downcast::<TransactionError<ApiError>>() {
        Ok(error) => match *error {
            TransactionError::Connection(error) => Ok(Box::new(error)),
            TransactionError::Transaction(error) => Err(error),
        },
        Err(cause) => Ok(cause),
    }
}

/// Why there is no connection, in words that cannot quote the URL, as a server's can. `None`
/// for an error whose own words are needed.
pub(super) fn reason(error: &sqlx::Error) -> Option<String> {
    match error {
        sqlx::Error::PoolTimedOut => Some("no connection in time".to_owned()),
        sqlx::Error::Database(error) => Some(answer(&**error)),
        sqlx::Error::Io(error) => Some(error.to_string()),
        _ => None,
    }
}

// The server's or the file's error, by its code alone.
fn answer(error: &(dyn DatabaseError + 'static)) -> String {
    #[cfg(feature = "mysql")]
    if let Some(error) = error.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
        return match error.number() {
            1045 => "the server refused the user or password".to_owned(),
            1044 => "the user may not use that database".to_owned(),
            1049 => "the server has no database of that name".to_owned(),
            1040 => "the server has too many connections".to_owned(),
            number => format!("the server answered with error {number}"),
        };
    }
    match error.code().as_deref() {
        Some("28P01" | "28000") => "the server refused the user or password".to_owned(),
        Some("3D000") => "the server has no database of that name".to_owned(),
        Some("53300") => "the server has too many connections".to_owned(),
        Some("14") => "the file cannot be opened".to_owned(),
        code => format!(
            "the database answered with error {}",
            code.unwrap_or("without a code")
        ),
    }
}

/// An error of a statement as a response, without the server's words: they can quote a row.
pub(crate) fn without_values(error: DbErr) -> ApiError {
    let why = match &error {
        // No connection is a 503, as elsewhere, and what a hook refuses is the application's own.
        DbErr::ConnectionAcquire(_) | DbErr::Conn(_) | DbErr::Custom(_) => return error.into(),
        DbErr::Exec(RuntimeErr::SqlxError(cause)) | DbErr::Query(RuntimeErr::SqlxError(cause)) => {
            reason(cause)
        }
        _ => None,
    };
    ApiError::internal(why.unwrap_or_else(|| "a database call failed".to_owned()))
}

// The pool gave none: the database is down or busy, or the request holds the connection itself.
#[derive(Debug)]
struct NoConnection(String);

impl fmt::Display for NoConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "no database connection: the database may be down or busy (inside a transaction, \
             use the transaction, not `self.db`): {}",
            self.0
        )
    }
}

impl std::error::Error for NoConnection {}

/// `Ok` with the cause to log when it is that there was no connection, `Err` with any other.
pub(crate) fn no_connection(cause: BoxError) -> Result<BoxError, BoxError> {
    let why = match cause.downcast_ref::<DbErr>() {
        Some(DbErr::ConnectionAcquire(error)) => error.to_string(),
        Some(DbErr::Conn(RuntimeErr::SqlxError(error))) => {
            reason(error).unwrap_or_else(|| "the driver could not connect".to_owned())
        }
        Some(DbErr::Conn(_)) => "the driver could not connect".to_owned(),
        _ => return Err(cause),
    };
    Ok(Box::new(NoConnection(why)))
}
