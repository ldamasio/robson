//! ADR-0056 step 8l-6d2: the valuation of a balance-account venue's open
//! legs (8l PLAN-r4 §6.1) and its written-off pools, from the ledger. One
//! read-only statement ([`VALUATION_FACTS`]) on the caller's connection,
//! inside the REPEATABLE READ snapshot in which 8l-8 also reads 8l-2's
//! barrier and 8l-6b's cohort net; robson-exec's
//! [`value_open_legs`](robson_exec::balance_valuation::value_open_legs) does
//! the arithmetic. Inert: no production caller until 8l-8.
//!
//! The reader reads only `balance_legs`, `balance_leg_admissions`,
//! `venue_orders` and `dust_ledger` (§6.2's isolation: never the legacy
//! latent resolver or `find_risk_open`). Every refusal is no answer, never
//! zero.
use chrono::{Datelike as _, NaiveDate};
use robson_exec::{
    balance_valuation::{value_open_legs, OpenLeg, Valuation, ValuationRefusal},
    venue::VenueId,
    venue_ledger::LedgerError,
};
use rust_decimal::Decimal;
use serde::Deserialize;
use sqlx::{types::Json, PgConnection, Row as _};
use thiserror::Error;
use uuid::Uuid;

use super::backend;

/// The statement; `valuation.sql` documents its parameters and rules.
pub const VALUATION_FACTS: &str = include_str!("valuation.sql");

/// The most open legs one read values; one more refuses (8k-2's cap). The
/// four budget slots are a minimum, not a ceiling on open legs, so the cap is
/// a bound of its own.
pub const OPEN_LEG_CAP: usize = 64;

/// The most non-terminal stops of one leg the read prices at; one more
/// refuses. R1 allows the validated stop and one being replaced.
pub const STOP_CAP: usize = 8;

/// The most (scope, symbol) pools one read returns; one more refuses.
pub const POOL_CAP: usize = 64;

#[derive(Debug, Clone, Copy)]
pub struct ValuationQuery<'a> {
    pub tenant_id: Uuid,
    pub venue: &'a VenueId,
    /// The first day of the UTC month K whose own cohort carries latent risk.
    pub month: NaiveDate,
    /// The caller's fresh mark per symbol (the valuation port's).
    pub marks: &'a [(&'a str, Decimal)],
}

/// The written-off pool W_pool of one scope and symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pool {
    pub scope: String,
    pub symbol: String,
    pub w_pool: Decimal,
}

/// The venue's open book for month K and its written-off pools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenBook {
    pub valuation: Valuation,
    pub pools: Vec<Pool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ValuationError {
    #[error(transparent)]
    Store(#[from] LedgerError),
    #[error("read outside a REPEATABLE READ snapshot ({0})")]
    Snapshot(String),
    #[error(
        "more than {OPEN_LEG_CAP} open legs, {STOP_CAP} live stops of a leg or {POOL_CAP} pools"
    )]
    Cap,
    #[error("{0} open legs have a dust row")]
    PooledOpen(i64),
    #[error("{0} closed legs have no dust row and are not proven never to have executed")]
    UnpooledClosed(i64),
    #[error("a written-off pool is not representable")]
    Unrepresentable,
    #[error(transparent)]
    Refused(#[from] ValuationRefusal),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolRow {
    scope: String,
    symbol: String,
    w_pool: Option<Decimal>,
}

/// Values the venue's open legs for month K at the caller's marks and reads
/// its written-off pools. Any error is no answer.
///
/// Precondition (the caller's, not checked here beyond the isolation level):
/// one explicit REPEATABLE READ transaction whose first statement after BEGIN
/// sets lock ≤ 300 ms, statement ≤ 1 s and idle ≤ 1 s (PLAN-r4 §7.2).
pub async fn read_valuation(
    connection: &mut PgConnection,
    query: &ValuationQuery<'_>,
) -> Result<OpenBook, ValuationError> {
    if query.month.day() != 1 {
        return Err(LedgerError::InvalidEvidence("a month is named by its first day".into()).into());
    }
    let row = sqlx::query(VALUATION_FACTS)
        .bind(query.tenant_id)
        .bind(query.venue.as_str())
        .fetch_one(connection)
        .await
        .map_err(backend)?;
    let isolation: String = row.try_get("isolation").map_err(backend)?;
    if !matches!(isolation.as_str(), "repeatable read" | "serializable") {
        return Err(ValuationError::Snapshot(isolation));
    }
    if !row.try_get::<bool, _>("venue_known").map_err(backend)? {
        return Err(LedgerError::NoAccountingRow.into());
    }
    let Json(legs): Json<Vec<OpenLeg>> = row.try_get("legs").map_err(backend)?;
    let Json(rows): Json<Vec<PoolRow>> = row.try_get("pools").map_err(backend)?;
    if legs.len() > OPEN_LEG_CAP
        || legs.iter().any(|leg| leg.stop_triggers.len() > STOP_CAP)
        || rows.len() > POOL_CAP
    {
        return Err(ValuationError::Cap);
    }
    let pooled_open: i64 = row.try_get("pooled_open").map_err(backend)?;
    if pooled_open != 0 {
        return Err(ValuationError::PooledOpen(pooled_open));
    }
    let unpooled_closed: i64 = row.try_get("unpooled_closed").map_err(backend)?;
    if unpooled_closed != 0 {
        return Err(ValuationError::UnpooledClosed(unpooled_closed));
    }
    let pools = rows
        .into_iter()
        .map(|row| {
            let w_pool = row.w_pool.ok_or(ValuationError::Unrepresentable)?;
            Ok(Pool {
                scope: row.scope,
                symbol: row.symbol,
                w_pool,
            })
        })
        .collect::<Result<Vec<_>, ValuationError>>()?;
    let valuation = value_open_legs(&legs, query.month, query.marks)?;
    Ok(OpenBook { valuation, pools })
}

#[cfg(test)]
mod pg_tests;
