//! ADR-0056 step 8l-6b: the realized net of a balance-account venue's
//! cohort month M (8l PLAN-r4 §6.1, v16 C7) from the ledger, through 8l-6a's
//! [`cohort_month_net`]. One read-only statement ([`COHORT_FACTS`]) on the
//! caller's connection, inside the REPEATABLE READ snapshot in which the
//! caller also read 8l-2's barrier settled and M valid: 8l-8 composes both
//! and applies [`month_net`](robson_exec::boundary_carry::month_net) with 8p's
//! carried consumption. Inert: no production caller until 8l-8.
//!
//! The reader is not a barrier. It refuses only the facts that would make
//! its own arithmetic wrong (incomplete fills, a sell commission outside the
//! quote asset, an unproven close, a D that disagrees with the partition);
//! unknown orders, unrowed intents, suspension, invalidations and month
//! lives are the barrier's alone. Every refusal is no answer, never zero.
use std::ops::Range;

use chrono::{DateTime, Datelike as _, Months, NaiveDate, NaiveTime, Utc};
use robson_exec::{
    boundary_carry::Fill,
    trade_accounting::{cohort_month_net, CohortRefusal, LegClose, LegEconomics, NetRefusal},
    venue::VenueId,
    venue_ledger::{LedgerError, LegPartition},
};
use rust_decimal::Decimal;
use serde::Deserialize;
use sqlx::{types::Json, PgConnection, Row as _};
use thiserror::Error;
use uuid::Uuid;

use super::{
    backend,
    settlement::{asset_columns, CommissionAssets},
};

/// The statement; `trade_accounting.sql` documents its parameters and rules.
pub const COHORT_FACTS: &str = include_str!("trade_accounting.sql");

#[derive(Debug, Clone, Copy)]
pub struct CohortNetQuery<'a> {
    pub tenant_id: Uuid,
    pub venue: &'a VenueId,
    /// The first day of the UTC month M.
    pub month: NaiveDate,
    /// Every symbol the venue's legs trade, with its quote asset (a sell's
    /// commission asset under fee policy `base`).
    pub assets: &'a [CommissionAssets<'a>],
}

/// Why M has no cohort net. Each is no answer: never read as zero.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CohortNetError {
    #[error(transparent)]
    Store(#[from] LedgerError),
    #[error("read outside a REPEATABLE READ snapshot ({0})")]
    Snapshot(String),
    #[error("leg {position_id}: {reason}")]
    Refused {
        position_id: Uuid,
        reason: LegRefusal,
    },
    #[error("the cohort's net is not representable")]
    Overflow,
}

/// Why one leg of cohort M has no net.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum LegRefusal {
    #[error("the current admission has no single entry order")]
    EntryNotSingle,
    #[error("the entry has no recorded fill")]
    EntryUnfilled,
    #[error("an order's fills are incomplete")]
    IncompleteFills,
    #[error("a sell's commission is not in the quote asset")]
    UnexpectedAsset,
    #[error("closed without a dust row, or a dust row on an open leg")]
    CloseMismatch,
    #[error("the close's clock verdict is not valid")]
    CloseUnproven,
    #[error("the dust row's D is not Q - B - X")]
    DustDisagrees,
    #[error(transparent)]
    Net(NetRefusal),
}

/// The realized net of cohort M on the venue: Σ E1–E4 dated in M over the
/// legs with `cohort_month = M` (8l-6a's arithmetic). Any refusal or store
/// error is no answer: M stays without a net.
///
/// Precondition (the caller's, not checked here beyond the isolation level):
/// one explicit REPEATABLE READ transaction whose first statement after BEGIN
/// sets lock ≤ 300 ms, statement ≤ 1 s and idle ≤ 1 s (PLAN-r4 §7.2), in
/// which [`read_settlement`](super::settlement::read_settlement) for M found
/// the venue settled and M not invalid. Only then is the number M's net.
pub async fn read_cohort_net(
    connection: &mut PgConnection,
    query: &CohortNetQuery<'_>,
) -> Result<Decimal, CohortNetError> {
    let month = month_range(query.month)?;
    let [symbols, _, quotes] = asset_columns(query.assets)?;
    let row = sqlx::query(COHORT_FACTS)
        .bind(query.tenant_id)
        .bind(query.venue.as_str())
        .bind(query.month)
        .bind(&symbols)
        .bind(&quotes)
        .fetch_one(connection)
        .await
        .map_err(backend)?;
    let isolation: String = row.try_get("isolation").map_err(backend)?;
    if !matches!(isolation.as_str(), "repeatable read" | "serializable") {
        return Err(CohortNetError::Snapshot(isolation));
    }
    // An unknown venue has no ledger, so no cohort: never an empty one.
    if !row.try_get::<bool, _>("venue_known").map_err(backend)? {
        return Err(LedgerError::NoAccountingRow.into());
    }
    let Json(legs): Json<Vec<LegFacts>> = row.try_get("legs").map_err(backend)?;
    let mut counted = Vec::with_capacity(legs.len());
    let mut economics = Vec::with_capacity(legs.len());
    for leg in &legs {
        if let Some(facts) = leg.economics()? {
            counted.push(leg.position_id);
            economics.push(facts);
        }
    }
    cohort_month_net(&economics, &month).map_err(|refusal| match refusal {
        CohortRefusal::Leg(index, reason) => CohortNetError::Refused {
            position_id: counted[index],
            reason: LegRefusal::Net(reason),
        },
        CohortRefusal::Overflow => CohortNetError::Overflow,
    })
}

/// M's half-open UTC range from its first day.
fn month_range(month: NaiveDate) -> Result<Range<DateTime<Utc>>, LedgerError> {
    let next = (month.day() == 1).then(|| month.checked_add_months(Months::new(1))).flatten();
    let next = next
        .ok_or_else(|| LedgerError::InvalidEvidence("a month is named by its first day".into()))?;
    Ok(month.and_time(NaiveTime::MIN).and_utc()..next.and_time(NaiveTime::MIN).and_utc())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegFacts {
    position_id: Uuid,
    partition: Option<PartitionFacts>,
    entry_orders: i64,
    entry_complete: bool,
    entry_unexecuted: bool,
    entry_last_fill: Option<DateTime<Utc>>,
    sells: Vec<Fill>,
    sells_complete: bool,
    sell_assets_quote: bool,
    closed: bool,
    dust: Option<DustFacts>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartitionFacts {
    gross: Decimal,
    cost: Decimal,
    base_fee: Decimal,
    base_fee_final: bool,
    executable: Decimal,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DustFacts {
    write_off: Decimal,
    /// D equals the partition's Q − B − X, compared in exact NUMERIC.
    pools_d: bool,
    close_at: DateTime<Utc>,
    verdict: Option<String>,
}

impl LegFacts {
    /// The leg's economics, or `None` when it is proven never to have
    /// executed: no partition, its entry terminal with nothing executed and
    /// nothing booked, no sell fill and no dust row. Such a leg moved no cash
    /// and has no event; a terminal entry with no execution never gets a
    /// partition (`entry_partition`), so refusing it would leave M without an
    /// answer forever. Any other leg without a partition refuses.
    fn economics(&self) -> Result<Option<LegEconomics<'_>>, CohortNetError> {
        let refuse = |reason| CohortNetError::Refused { position_id: self.position_id, reason };
        if self.entry_orders != 1 {
            return Err(refuse(LegRefusal::EntryNotSingle));
        }
        if !self.entry_complete || !self.sells_complete {
            return Err(refuse(LegRefusal::IncompleteFills));
        }
        if !self.sell_assets_quote {
            return Err(refuse(LegRefusal::UnexpectedAsset));
        }
        let never_executed = self.partition.is_none()
            && self.entry_unexecuted
            && self.entry_last_fill.is_none()
            && self.sells.is_empty()
            && self.dust.is_none();
        if never_executed {
            return Ok(None);
        }
        let entry_filled_at = self.entry_last_fill.ok_or(refuse(LegRefusal::EntryUnfilled))?;
        let partition = self.partition.as_ref().map(|p| LegPartition {
            gross: p.gross,
            cost: p.cost,
            base_fee: p.base_fee,
            base_fee_final: p.base_fee_final,
            executable: p.executable,
        });
        let close = match (&self.dust, self.closed) {
            (None, false) => None,
            (Some(dust), true) => {
                if dust.verdict.as_deref() != Some("valid") {
                    return Err(refuse(LegRefusal::CloseUnproven));
                }
                if !dust.pools_d {
                    return Err(refuse(LegRefusal::DustDisagrees));
                }
                Some(LegClose {
                    at: dust.close_at,
                    write_off: dust.write_off,
                })
            },
            _ => return Err(refuse(LegRefusal::CloseMismatch)),
        };
        Ok(Some(LegEconomics {
            partition,
            entry_filled_at,
            sells: &self.sells,
            close,
        }))
    }
}

#[cfg(test)]
mod pg_tests;
