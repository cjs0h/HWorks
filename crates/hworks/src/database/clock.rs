//! The database server's clock, so that what several instances write and compare is never set by
//! their own.

use sea_orm::DbBackend;
use sea_orm::sea_query::Expr;

// The server's time as the statement runs, in milliseconds since 1970 in UTC. It is the same
// throughout one statement, so an index can look for it, and it moves on within a transaction.
pub(crate) fn now_millis(backend: DbBackend) -> Expr {
    Expr::cust(match backend {
        DbBackend::Postgres => "CAST(EXTRACT(EPOCH FROM statement_timestamp()) * 1000 AS BIGINT)",
        // The difference of two times in UTC, which no time zone and no change of clocks for
        // summer touches.
        DbBackend::MySql => "TIMESTAMPDIFF(MICROSECOND, '1970-01-01', UTC_TIMESTAMP(6)) DIV 1000",
        _ => "CAST(ROUND((julianday('now') - 2440587.5) * 86400000.0) AS INTEGER)",
    })
}
