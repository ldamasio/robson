//! ADR-0056 step 8p-5: the read side of month K's completion (8p PLAN-r3
//! §6.5 steps 3 to 5). On the caller's completion transaction, after its
//! bounds, the certificate's shared key, the bump and the CAS (step 2), three
//! read-only statements: the context ([`BOUNDARY_COMPLETION_CONTEXT`]), locking
//! only K's snapshot row; 8l-2's barrier; 8l-3's `E(B)` and V6. Each is
//! qualified before the next is sent, and any refusal leaves K pending without
//! a write: the caller rolls back and the next poll retries. No venue call, no
//! Rust lock and no loop of statements. No production caller until 8p-5's
//! transaction.
//!
//! What it returns is what 8p-3's common computation and the revision row
//! need: B, the revision to compute and its reopening, the certified
//! activation, the anchor `E(B)` rests on, `quote_B = E(B)` and the mark's
//! input, the kline's (month, clock) or revision n's stored mark. A zero
//! activation basis changes none of it: `quote_B` is `E(B)` (ZB test 4).
use chrono::{DateTime, Datelike as _, NaiveDate, NaiveTime, TimeDelta, Utc};
use robson_domain::MonthlyBudgetModel;
use robson_eventlog::certificate::Participating;
use robson_exec::{
    boundary_carry::{Boundary, RobsonTime},
    venue_ledger::{ClockVerdict, LedgerError},
};
use rust_decimal::Decimal;
use sqlx::{postgres::PgRow, PgConnection, Row as _};
use tracing::Instrument as _;
use uuid::Uuid;

use super::io;
use crate::{
    balance_accounting::BalanceAccounting,
    venue_ledger_store::{
        cash::{read_cash_state, CashQuery, CashState},
        settlement::{read_settlement, CommissionAssets, SettlementBarrier, SettlementQuery},
    },
};

/// The statement; `boundary_completion_context.sql` documents its parameters
/// and rows.
pub(crate) const BOUNDARY_COMPLETION_CONTEXT: &str =
    include_str!("boundary_completion_context.sql");

#[derive(Debug, thiserror::Error)]
pub(crate) enum Refusal {
    #[error("boundary context: {0}")]
    Database(#[from] sqlx::Error),
    #[error("boundary context: {0}")]
    Ledger(#[from] LedgerError),
    #[error("boundary context refused: no valid clock at B + 60 s")]
    Clock,
    #[error("boundary context refused: the month has no snapshot row")]
    NoSnapshot,
    #[error("boundary context refused: the snapshot is {0}, not pending or reopened")]
    NotOwed(String),
    #[error("boundary context refused: the snapshot row does not match its month")]
    Snapshot,
    #[error("boundary context refused: budget model {0} is not the approved one")]
    Model(String),
    #[error("boundary context refused: no single certified activation before B")]
    Activation,
    #[error("boundary context refused: the anchor for B is outside the certified activation")]
    Anchor,
    #[error("boundary context refused: {0} unsettled legs")]
    Unsettled(u64),
    #[error("boundary context refused: E(B) is impaired")]
    Impaired,
    #[error("boundary context refused: E(B) has no value")]
    Undefined,
    #[error("boundary context refused: open missing cash before B (V6)")]
    MissingCash,
}

/// The mark seam's input: [`super::mark::kline_at`] at (month, now), or a
/// recomputation's stored mark, a fixed fact of B.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mark {
    Fetch { month: NaiveDate, now: RobsonTime },
    Stored(Decimal),
}

/// The certified activation basis and its cutover anchor's id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Activation {
    pub(crate) cutover_id: Uuid,
    pub(crate) month: NaiveDate,
    pub(crate) as_of: DateTime<Utc>,
    pub(crate) basis: Decimal,
    pub(crate) anchor_id: Uuid,
}

/// Month K's qualified context, under its locked snapshot row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundaryContext {
    pub(crate) month: NaiveDate,
    pub(crate) b: DateTime<Utc>,
    /// The revision to compute: 1 from pending, n + 1 from reopened.
    pub(crate) revision: i32,
    /// The reopening it follows (`reopen_count`), only from reopened.
    pub(crate) reopen_seq: Option<i32>,
    pub(crate) activation: Activation,
    /// A, the anchor `E(B)` rests on: its id and `as_of` (< B).
    pub(crate) anchor: (Uuid, DateTime<Utc>),
    pub(crate) quote_b: Decimal,
    pub(crate) mark: Mark,
    pub(crate) barrier: SettlementBarrier,
    pub(crate) cash: CashState,
}

impl BoundaryContext {
    /// 8p-3's month K at `mark`; a recomputation accepts only its stored mark.
    pub(crate) fn boundary(&self, mark: Decimal) -> Option<Boundary> {
        match self.mark {
            Mark::Stored(stored) if stored != mark => None,
            _ => Boundary::new(self.month, mark),
        }
    }
}

/// One row of [`BOUNDARY_COMPLETION_CONTEXT`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContextRow {
    pub(crate) as_of: DateTime<Utc>,
    pub(crate) state: String,
    pub(crate) revision: i32,
    pub(crate) reopen_count: i32,
    pub(crate) budget_model: String,
    pub(crate) cutover_id: Option<Uuid>,
    pub(crate) activation_month: Option<NaiveDate>,
    pub(crate) activation_as_of: Option<DateTime<Utc>>,
    pub(crate) activation_basis: Option<Decimal>,
    pub(crate) cutover_anchor_id: Option<Uuid>,
    pub(crate) cutover_anchor_as_of: Option<DateTime<Utc>>,
    pub(crate) stored_mark: Option<Decimal>,
    pub(crate) anchor_id: Option<Uuid>,
    pub(crate) anchor_as_of: Option<DateTime<Utc>>,
    pub(crate) anchor_kind: Option<String>,
    pub(crate) anchor_cutover_id: Option<Uuid>,
}

impl ContextRow {
    fn decode(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            as_of: row.try_get("as_of")?,
            state: row.try_get("state")?,
            revision: row.try_get("revision")?,
            reopen_count: row.try_get("reopen_count")?,
            budget_model: row.try_get("budget_model")?,
            cutover_id: row.try_get("cutover_id")?,
            activation_month: row.try_get("activation_month")?,
            activation_as_of: row.try_get("activation_as_of")?,
            activation_basis: row.try_get("activation_basis")?,
            cutover_anchor_id: row.try_get("cutover_anchor_id")?,
            cutover_anchor_as_of: row.try_get("cutover_anchor_as_of")?,
            stored_mark: row.try_get("stored_mark")?,
            anchor_id: row.try_get("anchor_id")?,
            anchor_as_of: row.try_get("anchor_as_of")?,
            anchor_kind: row.try_get("anchor_kind")?,
            anchor_cutover_id: row.try_get("anchor_cutover_id")?,
        })
    }
}

/// What [`qualify_row`] established, before the barrier and the cash read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Scoped {
    pub(crate) b: DateTime<Utc>,
    pub(crate) revision: i32,
    pub(crate) reopen_seq: Option<i32>,
    pub(crate) activation: Activation,
    pub(crate) anchor: (Uuid, DateTime<Utc>),
    pub(crate) mark: Mark,
}

/// B, the first instant of `month`, once Robson's clock reads B + 60 s or
/// later with a valid verdict; refused before any statement otherwise.
pub(crate) fn qualify_clock(month: NaiveDate, now: RobsonTime) -> Result<DateTime<Utc>, Refusal> {
    let b = month.and_time(NaiveTime::MIN).and_utc();
    let valid = now.verdict == Some(ClockVerdict::Valid) && now.at >= b + TimeDelta::seconds(60);
    (month.day() == 1 && valid).then_some(b).ok_or(Refusal::Clock)
}

/// The context's rows: one, of a pending or reopened snapshot at B, under
/// the approved model, with the single certified activation of an earlier
/// month before B, its cutover anchor at its `as_of`, and A in its scope: the
/// cutover anchor or a later re-anchor, with `as_of` < B.
pub(crate) fn qualify_row(
    rows: &[ContextRow],
    b: DateTime<Utc>,
    month: NaiveDate,
    now: RobsonTime,
) -> Result<Scoped, Refusal> {
    let row = match rows {
        [] => return Err(Refusal::NoSnapshot),
        [row] => row,
        _ => return Err(Refusal::Activation),
    };
    if row.as_of != b {
        return Err(Refusal::Snapshot);
    }
    let (revision, reopen_seq, mark) = match (row.state.as_str(), row.stored_mark) {
        ("pending", None) if row.revision == 0 => (1, None, Mark::Fetch { month, now }),
        ("reopened", Some(stored)) if row.revision >= 1 && row.reopen_count >= 1 => {
            let next = row.revision.checked_add(1).ok_or(Refusal::Snapshot)?;
            (next, Some(row.reopen_count), Mark::Stored(stored))
        },
        ("pending" | "reopened", _) => return Err(Refusal::Snapshot),
        (state, _) => return Err(Refusal::NotOwed(state.to_string())),
    };
    if row.budget_model != MonthlyBudgetModel::NetFromStartNonExpandingV1.as_str() {
        return Err(Refusal::Model(row.budget_model.clone()));
    }
    let activation = match (
        row.cutover_id,
        row.activation_month,
        row.activation_as_of,
        row.activation_basis,
        row.cutover_anchor_id,
    ) {
        (Some(cutover_id), Some(at_month), Some(as_of), Some(basis), Some(anchor_id))
            if at_month < month && as_of < b && row.cutover_anchor_as_of == Some(as_of) =>
        {
            Activation {
                cutover_id,
                month: at_month,
                as_of,
                basis,
                anchor_id,
            }
        },
        _ => return Err(Refusal::Activation),
    };
    let anchor = row.anchor_id.zip(row.anchor_as_of).ok_or(Refusal::Anchor)?;
    let cutover = anchor.0 == activation.anchor_id
        && anchor.1 == activation.as_of
        && row.anchor_kind.as_deref() == Some("cutover")
        && row.anchor_cutover_id == Some(activation.cutover_id);
    let reanchor = row.anchor_kind.as_deref() == Some("reanchor")
        && row.anchor_cutover_id.is_none()
        && anchor.1 > activation.as_of;
    if anchor.1 >= b || !(cutover || reanchor) {
        return Err(Refusal::Anchor);
    }
    Ok(Scoped {
        b,
        revision,
        reopen_seq,
        activation,
        anchor,
        mark,
    })
}

/// Step 4: the venue settled, whatever the month.
pub(crate) fn qualify_barrier(barrier: &SettlementBarrier) -> Result<(), Refusal> {
    if !barrier.settled() {
        return Err(Refusal::Unsettled(barrier.unsettled.total));
    }
    Ok(())
}

/// Step 5: `E(B)` defined on the context's own anchor, and no open missing
/// cash with a clean sighting and a checkpoint cut before B (V6).
pub(crate) fn qualify_cash(scoped: &Scoped, cash: &CashState) -> Result<Decimal, Refusal> {
    if cash.expected.anchor != Some(scoped.anchor) {
        return Err(Refusal::Anchor);
    }
    if cash.expected.impaired {
        return Err(Refusal::Impaired);
    }
    if cash.missing_before_t {
        return Err(Refusal::MissingCash);
    }
    cash.expected.value.ok_or(Refusal::Undefined)
}

/// Month K's context on the caller's completion transaction, which holds
/// the accounting rows and the certificate's key; `assets` are the venue
/// rules' exact commission assets, given to the barrier and to `E(B)` alike.
/// Three statements at most, each qualified before the next; nothing here
/// writes, so on a refusal the caller rolls back with nothing to undo.
pub(crate) async fn read_context(
    connection: &mut PgConnection,
    _key: &Participating,
    accounting: &BalanceAccounting,
    month: NaiveDate,
    now: RobsonTime,
    assets: &[CommissionAssets<'_>],
) -> Result<BoundaryContext, Refusal> {
    let b = qualify_clock(month, now)?;
    let rows = sqlx::query(BOUNDARY_COMPLETION_CONTEXT)
        .bind(accounting.tenant_id)
        .bind(accounting.venue.as_str())
        .bind(month)
        .fetch_all(&mut *connection)
        .instrument(io(1))
        .await?;
    let rows = rows.iter().map(ContextRow::decode).collect::<Result<Vec<_>, _>>()?;
    let scoped = qualify_row(&rows, b, month, now)?;
    let settlement = SettlementQuery {
        tenant_id: accounting.tenant_id,
        venue: &accounting.venue,
        month,
        now: now.at,
        assets,
    };
    let barrier = read_settlement(&mut *connection, &settlement).instrument(io(1)).await?;
    qualify_barrier(&barrier)?;
    let query = CashQuery {
        tenant_id: accounting.tenant_id,
        venue: &accounting.venue,
        t: b,
        now: now.at,
        assets,
    };
    let cash = read_cash_state(connection, &query).instrument(io(1)).await?;
    let quote_b = qualify_cash(&scoped, &cash)?;
    Ok(BoundaryContext {
        month,
        b,
        revision: scoped.revision,
        reopen_seq: scoped.reopen_seq,
        activation: scoped.activation,
        anchor: scoped.anchor,
        quote_b,
        mark: scoped.mark,
        barrier,
        cash,
    })
}

#[cfg(test)]
#[path = "context_tests.rs"]
mod tests;
