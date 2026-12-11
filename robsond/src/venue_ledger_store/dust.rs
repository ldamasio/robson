//! ADR-0056 step 8l-6c: the dust close writer of a balance-account leg (8l
//! PLAN-r4 §4.3, §6.1, §6.5; v16 §3.7.2, §3.7.4). One transaction under the
//! tenant's accounting rows: the leg's facts read exactly, the version bumped
//! and the installed generation advanced, then the leg closed and its
//! immutable `dust_ledger` row (D, R, W = D + R, the close's valid clock
//! evidence, the last fill's venue time and a covered write-off's evidence)
//! written by one statement. Inert: no production caller until 8j's close
//! path.
//!
//! A write-off R > 0 is written only when it is covered (v16 §3.7.4): the
//! leg's loss including it is at most the admission charge a, the venue's
//! current minNotional is the persisted one, and R × max(mark, AF) × (1 − m)
//! is below it. Otherwise nothing is written and the leg stays open: its
//! owner keeps it unresolved. Every refusal writes nothing.
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use chrono::{DateTime, Utc};
use robson_exec::venue_ledger::{ClockEvidence, ClockVerdict, LedgerError};
use rust_decimal::Decimal;
use sqlx::{postgres::PgRow, Connection as _, PgPool, Row as _};
use thiserror::Error;
use uuid::Uuid;

use super::{backend, commit_error, settlement::CommissionAssets, LedgerConnection};
use crate::balance_accounting::{AccountingRefusal, BalanceAccounting, ACCOUNTING_ROWS, BOUNDS};

#[cfg(test)]
mod pg_tests;
#[cfg(test)]
mod tests;

/// The leg's facts, one read-only statement; `context.sql` documents it.
const CONTEXT: &str = include_str!("dust/context.sql");
/// The close and its dust row, one statement; `write.sql` documents it.
const WRITE: &str = include_str!("dust/write.sql");

const CLIENT_BOUND: Duration = Duration::from_secs(2);

/// One close, as the leg's owner asks for it.
#[derive(Debug, Clone)]
pub(crate) struct DustClose<'a> {
    pub(crate) position_id: Uuid,
    /// The leg's symbol and its commission assets (a buy's base, a sell's
    /// quote), as 8l-2's barrier takes them.
    pub(crate) assets: CommissionAssets<'a>,
    /// Robson's wall clock at the close and its evidence, which must be valid.
    pub(crate) close_at: DateTime<Utc>,
    pub(crate) clock: ClockEvidence,
    /// Needed only for a write-off (R > 0).
    pub(crate) envelope: Option<Envelope>,
}

/// The caller's validated mark and the venue's current minNotional.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Envelope {
    pub(crate) mark: Decimal,
    pub(crate) min_notional: Decimal,
}

/// A durable close.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DustRow {
    pub(crate) entry_dust: Decimal,
    pub(crate) write_off: Decimal,
    pub(crate) pooled: Decimal,
    pub(crate) close_at: DateTime<Utc>,
    pub(crate) last_fill_at: DateTime<Utc>,
    /// A covered write-off's minNotional and price; `None` when R = 0.
    pub(crate) covered: Option<Covered>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Covered {
    pub(crate) min_notional: Decimal,
    pub(crate) write_off_price: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DustClosed {
    /// This call closed the leg; the venue's version after its bump.
    Written { row: DustRow, version: i64 },
    /// The leg was already closed by an identical close (a retry after a lost
    /// COMMIT answer): the stored row, nothing written.
    Replayed { row: DustRow },
}

/// Why nothing was written.
#[derive(Debug, Error)]
pub(crate) enum DustRefusal {
    #[error("no leg of this tenant, venue, scope, symbol and position")]
    NotFound,
    #[error("the leg has no entry partition")]
    NoPartition,
    #[error("the entry partition's Q or C is not positive")]
    EmptyPartition,
    #[error("the leg has no cohort month")]
    NoCohort,
    #[error("the entry's base commission is provisional")]
    ProvisionalFee,
    #[error("the leg's recovery state is {0}")]
    RecoveryState(String),
    #[error("the current admission has no single entry order")]
    EntryNotSingle,
    #[error("the entry has no booked fill")]
    EntryUnfilled,
    #[error("an order of the leg is not terminal")]
    OrderOpen,
    #[error("an intent of the leg has no venue order")]
    UnrowedIntent,
    #[error("an order's fills are incomplete")]
    IncompleteFills,
    #[error("a fill's commission is in an unexpected asset")]
    UnexpectedAsset,
    #[error("the leg's bookkeeping is suspended")]
    Suspended,
    #[error("the leg sold more than its executable quantity")]
    Deficit,
    #[error("consumed_cum differs from the leg's sold fills")]
    SoldMismatch,
    #[error("a month's net of the leg could exceed a decimal")]
    NetUnrepresentable,
    #[error("the close's clock evidence is not valid")]
    ClockInvalid,
    #[error("a write-off needs the mark and the current minNotional")]
    EnvelopeMissing,
    #[error("the venue's minNotional is not the persisted one")]
    MinNotionalChanged,
    #[error("the remainder is sellable inside the envelope")]
    Sellable,
    #[error("the loss including the write-off exceeds the admission charge")]
    LossAboveCharge,
    #[error("the leg's durable close is not this one")]
    Conflict,
    #[error(transparent)]
    Accounting(#[from] AccountingRefusal),
    #[error(transparent)]
    Ledger(#[from] LedgerError),
}

/// The context row, decoded.
#[derive(Debug, Clone, Default)]
struct Facts {
    venue_known: bool,
    found: bool,
    partitioned: bool,
    positive: bool,
    cohort: bool,
    fee_final: bool,
    recovery_state: Option<String>,
    closed: bool,
    entry_orders: i64,
    entry_filled: bool,
    order_open: bool,
    incomplete: bool,
    odd_asset: bool,
    unrowed_intent: bool,
    suspended: bool,
    deficit: bool,
    sold_mismatch: bool,
    net_bounded: bool,
    last_fill_at: Option<DateTime<Utc>>,
    entry_dust: Option<Decimal>,
    write_off: Option<Decimal>,
    pooled: Option<Decimal>,
    min_unchanged: Option<bool>,
    min_notional: Option<Decimal>,
    /// The covered write-off's price as exact text, decoded only when a fresh
    /// write-off needs it: an AF finer than a `Decimal` must not refuse a
    /// replay or a close with no write-off.
    price: Option<String>,
    price_fits: Option<bool>,
    unsellable: Option<bool>,
    within_charge: Option<bool>,
    /// X, consumed_cum and B as read: the write closes the leg only if they
    /// are unchanged.
    guard: Option<[Decimal; 3]>,
    stored: Option<Stored>,
}

/// The existing dust row, and whether it is the recomputed close with a
/// valid verdict.
#[derive(Debug, Clone)]
struct Stored {
    close_at: DateTime<Utc>,
    min_notional: Option<Decimal>,
    price: Option<Decimal>,
    replays: bool,
}

/// What the writer does once the facts are read.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    Write(DustRow),
    Replay(DustRow),
}

/// The recovery states that close nothing: the entry is unknown, or orders
/// or a cancel are still in flight.
const BUSY: [&str; 3] = ["entry_unknown", "orders_outstanding", "cancel_uncertain"];

/// The design's refusal order (DESIGN-r3 §3), on facts already read.
fn decide(facts: &Facts, request: &DustClose<'_>) -> Result<Decision, DustRefusal> {
    if !facts.venue_known {
        return Err(LedgerError::NoAccountingRow.into());
    }
    if !facts.found {
        return Err(DustRefusal::NotFound);
    }
    let checks = [
        (!facts.partitioned, DustRefusal::NoPartition),
        (!facts.positive, DustRefusal::EmptyPartition),
        (!facts.cohort, DustRefusal::NoCohort),
        (!facts.fee_final, DustRefusal::ProvisionalFee),
    ];
    if let Some((_, refusal)) = checks.into_iter().find(|(refused, _)| *refused) {
        return Err(refusal);
    }
    if let Some(state) = facts.recovery_state.as_deref().filter(|state| BUSY.contains(state)) {
        return Err(DustRefusal::RecoveryState(state.to_string()));
    }
    let checks = [
        (facts.entry_orders != 1, DustRefusal::EntryNotSingle),
        (!facts.entry_filled, DustRefusal::EntryUnfilled),
        (facts.order_open, DustRefusal::OrderOpen),
        (facts.unrowed_intent, DustRefusal::UnrowedIntent),
        (facts.incomplete, DustRefusal::IncompleteFills),
        (facts.odd_asset, DustRefusal::UnexpectedAsset),
        (facts.suspended, DustRefusal::Suspended),
        (facts.deficit, DustRefusal::Deficit),
        (facts.sold_mismatch, DustRefusal::SoldMismatch),
        (!facts.net_bounded, DustRefusal::NetUnrepresentable),
    ];
    if let Some((_, refusal)) = checks.into_iter().find(|(refused, _)| *refused) {
        return Err(refusal);
    }
    let amount = |value: Option<Decimal>| value.ok_or(LedgerError::Unrepresentable);
    // A booked entry fill was required above, so the leg has a last fill.
    let last_fill_at = facts.last_fill_at.ok_or(LedgerError::Unrepresentable)?;
    let (entry_dust, write_off, pooled) =
        (amount(facts.entry_dust)?, amount(facts.write_off)?, amount(facts.pooled)?);
    if facts.closed || facts.stored.is_some() {
        // D4: only the leg's own valid close replays; anything else conflicts.
        let stored = facts.stored.as_ref().filter(|stored| facts.closed && stored.replays);
        let stored = stored.ok_or(DustRefusal::Conflict)?;
        let covered = match (stored.min_notional, stored.price) {
            (Some(min_notional), Some(write_off_price)) => {
                Some(Covered { min_notional, write_off_price })
            },
            _ => None,
        };
        return Ok(Decision::Replay(DustRow {
            entry_dust,
            write_off,
            pooled,
            close_at: stored.close_at,
            last_fill_at,
            covered,
        }));
    }
    if request.clock.verdict != ClockVerdict::Valid {
        return Err(DustRefusal::ClockInvalid);
    }
    let covered = match write_off > Decimal::ZERO {
        false => None,
        true => {
            let envelope = request.envelope.ok_or(DustRefusal::EnvelopeMissing)?;
            if envelope.mark <= Decimal::ZERO || envelope.min_notional <= Decimal::ZERO {
                return Err(LedgerError::InvalidEvidence("a non-positive envelope".into()).into());
            }
            if facts.min_unchanged != Some(true) {
                return Err(DustRefusal::MinNotionalChanged);
            }
            if facts.price_fits != Some(true) {
                return Err(LedgerError::Unrepresentable.into());
            }
            if facts.unsellable != Some(true) {
                return Err(DustRefusal::Sellable);
            }
            if facts.within_charge != Some(true) {
                return Err(DustRefusal::LossAboveCharge);
            }
            Some(Covered {
                min_notional: amount(facts.min_notional)?,
                write_off_price: facts
                    .price
                    .as_deref()
                    .and_then(|text| Decimal::from_str_exact(text).ok())
                    .ok_or(LedgerError::Unrepresentable)?,
            })
        },
    };
    Ok(Decision::Write(DustRow {
        entry_dust,
        write_off,
        pooled,
        close_at: stored_instant(request.close_at)?,
        last_fill_at,
        covered,
    }))
}

/// The instant as PostgreSQL stores it: microseconds, the finer part
/// dropped, so the written row, the stored one and a replayed one agree.
fn stored_instant(at: DateTime<Utc>) -> Result<DateTime<Utc>, LedgerError> {
    DateTime::from_timestamp_micros(at.timestamp_micros())
        .ok_or_else(|| LedgerError::InvalidEvidence("a close time out of range".into()))
}

fn exact(row: &PgRow, column: &str) -> Result<Option<Decimal>, LedgerError> {
    let text: Option<String> = row.try_get(column).map_err(backend)?;
    text.map(|text| Decimal::from_str_exact(&text).map_err(|_| LedgerError::Unrepresentable))
        .transpose()
}

fn read_facts(row: &PgRow) -> Result<Facts, LedgerError> {
    let flag = |column: &str| row.try_get::<Option<bool>, _>(column).map_err(backend);
    let set = |column: &str| flag(column).map(|value| value.unwrap_or(false));
    let stored = match set("dust_row")? {
        false => None,
        true => Some(Stored {
            close_at: row.try_get("dust_close_at").map_err(backend)?,
            min_notional: exact(row, "dust_min_notional")?,
            price: exact(row, "dust_price")?,
            replays: set("replays")?,
        }),
    };
    Ok(Facts {
        venue_known: set("venue_known")?,
        found: set("found")?,
        partitioned: set("partitioned")?,
        positive: set("positive")?,
        cohort: set("cohort")?,
        fee_final: set("fee_final")?,
        recovery_state: row.try_get("recovery_state").map_err(backend)?,
        closed: row.try_get::<Option<DateTime<Utc>>, _>("closed_at").map_err(backend)?.is_some(),
        entry_orders: row.try_get::<Option<i64>, _>("entry_orders").map_err(backend)?.unwrap_or(0),
        entry_filled: set("entry_filled")?,
        order_open: set("order_open")?,
        incomplete: set("incomplete")?,
        odd_asset: set("odd_asset")?,
        unrowed_intent: set("unrowed_intent")?,
        suspended: set("suspended")?,
        deficit: set("deficit")?,
        sold_mismatch: set("sold_mismatch")?,
        net_bounded: set("net_bounded")?,
        last_fill_at: row.try_get("last_fill_at").map_err(backend)?,
        entry_dust: exact(row, "entry_dust")?,
        write_off: exact(row, "write_off")?,
        pooled: exact(row, "pooled")?,
        min_unchanged: flag("min_unchanged")?,
        min_notional: exact(row, "min_notional")?,
        price: row.try_get("price").map_err(backend)?,
        price_fits: flag("price_fits")?,
        unsellable: flag("unsellable")?,
        within_charge: flag("within_charge")?,
        guard: match (exact(row, "executable")?, exact(row, "consumed")?, exact(row, "base_fee")?) {
            (Some(x), Some(consumed), Some(b)) => Some([x, consumed, b]),
            _ => None,
        },
        stored,
    })
}

/// The dust close writer of one balance-account daemon, on its accounting
/// context.
pub(crate) struct DustWriter<'a> {
    pub(crate) pool: &'a PgPool,
    pub(crate) accounting: &'a BalanceAccounting,
}

impl DustWriter<'_> {
    /// Close the leg, replay an identical durable close, or refuse with
    /// nothing written. Written: BEGIN, the bounds, the certificate's shared
    /// key, the accounting rows, the context read, the bump, the generation
    /// CAS when one is installed, the write and COMMIT. A refusal returns
    /// unfinished, so the connection is retired and the server rolls back; a
    /// lost COMMIT answer, or the client bound passing after COMMIT was sent,
    /// is `Uncertain`, and the retry reads the durable close.
    pub(crate) async fn close(&self, request: &DustClose<'_>) -> Result<DustClosed, DustRefusal> {
        let committing = AtomicBool::new(false);
        tokio::time::timeout(CLIENT_BOUND, self.publish(request, &committing))
            .await
            .unwrap_or_else(|_| {
                let reason = "dust close exceeded 2000 ms".to_string();
                Err(match committing.load(Ordering::Relaxed) {
                    true => LedgerError::Uncertain(reason).into(),
                    false => LedgerError::Backend(reason).into(),
                })
            })
    }

    async fn publish(
        &self,
        request: &DustClose<'_>,
        committing: &AtomicBool,
    ) -> Result<DustClosed, DustRefusal> {
        let accounting = self.accounting;
        let assets = &request.assets;
        let mut held = LedgerConnection::new(self.pool.acquire().await.map_err(backend)?);
        let mut tx = held.connection().begin().await.map_err(backend)?;
        sqlx::query(BOUNDS).execute(&mut *tx).await.map_err(backend)?;
        // The certificate's shared key before the row lock (8m PLAN-r4 §6.7).
        let key = robson_eventlog::certificate::participate(&mut tx).await.map_err(backend)?;
        sqlx::query(ACCOUNTING_ROWS)
            .bind(accounting.tenant_id)
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        let envelope = request.envelope;
        let row = sqlx::query(CONTEXT)
            .bind(accounting.tenant_id)
            .bind(accounting.venue.as_str())
            .bind(&accounting.account_scope)
            .bind(assets.symbol)
            .bind(request.position_id)
            .bind(assets.base)
            .bind(assets.quote)
            .bind(envelope.map(|e| e.mark))
            .bind(envelope.map(|e| e.min_notional))
            .fetch_one(&mut *tx)
            .await
            .map_err(backend)?;
        let facts = read_facts(&row)?;
        let dust = match decide(&facts, request)? {
            Decision::Replay(row) => {
                tx.rollback().await.map_err(backend)?;
                held.finished = true;
                return Ok(DustClosed::Replayed { row });
            },
            Decision::Write(row) => row,
        };
        let version = accounting
            .advance_participating(&mut tx, &key)
            .await?
            .ok_or(LedgerError::NoAccountingRow)?;
        let guard = facts.guard.ok_or(LedgerError::Unrepresentable)?;
        let written = sqlx::query(WRITE)
            .bind(accounting.tenant_id)
            .bind(accounting.venue.as_str())
            .bind(&accounting.account_scope)
            .bind(assets.symbol)
            .bind(request.position_id)
            .bind(dust.close_at)
            .bind(request.clock.sample_id)
            .bind(request.clock.wall_delta_ms)
            .bind(request.clock.mono_delta_ms)
            .bind(guard[0])
            .bind(guard[1])
            .bind(guard[2])
            .bind(dust.last_fill_at)
            .bind(dust.covered.map(|c| c.min_notional))
            .bind(dust.covered.map(|c| c.write_off_price))
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        if written.rows_affected() != 1 {
            return Err(LedgerError::Invariant("the leg moved under the close".into()).into());
        }
        committing.store(true, Ordering::Relaxed);
        tx.commit().await.map_err(commit_error)?;
        held.finished = true;
        Ok(DustClosed::Written { row: dust, version })
    }
}
