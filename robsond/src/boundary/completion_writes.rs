//! ADR-0056 step 8p-5: the writes of month K's completion (8p PLAN-r3 §6.5
//! step 9). On the caller's completion transaction, which holds the bounds,
//! the certificate's shared key, the bump and the CAS, the qualified context
//! ([`super::context`]), the leg facts and the final gate qualification: the
//! revision row, the carried legs in one multi-row insert (none when nothing
//! is carried), and K's snapshot row moved to `complete` from the state and
//! revision the context locked, its effective basis the minimum of the
//! revisions. At most three statements and no loop of statements; each is
//! held to its exact row count, and any refusal means the caller rolls back
//! and K stays pending. No venue call and no Rust lock. No production caller
//! until 8p-5's transaction.
//!
//! Nothing here computes a fact: 8p-3's snapshot is accepted only when it is
//! the calculus of the very inputs given, and what 8p-3's types do not hold
//! (the input hash and digest, the completion clock, and each leg's trade,
//! cancel intent and lookup sample ids, its exclusions and its VWAP) comes
//! from the caller, required where the row requires it and refused where the
//! leg's proof does not use it.
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use robson_domain::{MonthlyBudgetModel, PositionId};
use robson_eventlog::certificate::Participating;
use robson_exec::{
    boundary_carry::{
        snapshot, CandidateLeg, CarriedLeg, OpenAfterB, Protection, RobsonTime, Snapshot,
    },
    venue_ledger::{ClockEvidence, ClockVerdict, LegOrderKind, VenueIntId},
};
use rust_decimal::Decimal;
use serde_json::Value;
use sqlx::PgConnection;
use tracing::Instrument as _;
use uuid::Uuid;

use super::{context::BoundaryContext, io};
use crate::balance_accounting::BalanceAccounting;

/// Revision n of month K ($3), immutable: the kline's times are B's own.
const REVISION: &str = "INSERT INTO public.boundary_snapshot_revisions (tenant_id, venue_id, month, \
    revision, as_of, anchor_id, anchor_as_of, quote_b, mark_price, mark_kline_open_time, \
    mark_kline_close_time, floor_total, downside_total, basis, carried_count, budget_model, \
    completed_version, evidence_hash, d_fills, d_flows, d_legs, reason, reopen_seq, computed_at, \
    computed_clock_sample_id, computed_clock_wall_delta_ms, computed_clock_mono_delta_ms, \
    computed_clock_verdict) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $5 - INTERVAL '60 seconds', \
    $5 - INTERVAL '1 millisecond', $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, \
    $23, $24, $25, 'valid')";

/// Revision $4's carried legs, one row per array element; each leg's scope
/// and symbol are its own `balance_legs` row's, so a leg of another tenant or
/// venue writes nothing and the count refuses.
const LEGS: &str = "INSERT INTO public.boundary_carried_legs (tenant_id, venue_id, month, revision, \
    position_id, account_scope, symbol, cohort_month, kind, g_b, vwap, protected_at_b, stop_order_id, \
    trigger_b, open_after_b, stop_live_seen_at, stop_live_clock_verdict, lookup_sent_at, \
    lookup_clock_sample_id, lookup_clock_verdict, lookup_status, stop_trade_id, cancel_intent_id, \
    cancel_attempt_at, cancel_attempt_clock_verdict, exclusions, gap_bps, fee_bps, reserve_qty, \
    admission_charge, adverse_fill_b, floor_price_b, floor_quote, mark_value, downside) \
    SELECT $1, $2, $3, $4, x.position_id, l.account_scope, l.symbol, x.cohort_month, x.kind, x.g_b, \
    x.vwap, x.protected_at_b, x.stop_order_id, x.trigger_b, x.open_after_b, x.stop_live_seen_at, \
    x.stop_live_clock_verdict, x.lookup_sent_at, x.lookup_clock_sample_id, x.lookup_clock_verdict, \
    x.lookup_status, x.stop_trade_id, x.cancel_intent_id, x.cancel_attempt_at, \
    x.cancel_attempt_clock_verdict, x.exclusions::jsonb, x.gap_bps, x.fee_bps, x.reserve_qty, \
    x.admission_charge, x.adverse_fill_b, x.floor_price_b, x.floor_quote, x.mark_value, x.downside \
    FROM unnest($5::uuid[], $6::date[], $7::text[], $8::numeric[], $9::numeric[], $10::boolean[], \
    $11::text[], $12::numeric[], $13::text[], $14::timestamptz[], $15::text[], $16::timestamptz[], \
    $17::uuid[], $18::text[], $19::text[], $20::text[], $21::uuid[], $22::timestamptz[], $23::text[], \
    $24::text[], $25::numeric[], $26::numeric[], $27::numeric[], $28::numeric[], $29::numeric[], \
    $30::numeric[], $31::numeric[], $32::numeric[], $33::numeric[]) AS x(position_id, cohort_month, \
    kind, g_b, vwap, protected_at_b, stop_order_id, trigger_b, open_after_b, stop_live_seen_at, \
    stop_live_clock_verdict, lookup_sent_at, lookup_clock_sample_id, lookup_clock_verdict, \
    lookup_status, stop_trade_id, cancel_intent_id, cancel_attempt_at, cancel_attempt_clock_verdict, \
    exclusions, gap_bps, fee_bps, reserve_qty, admission_charge, adverse_fill_b, floor_price_b, \
    floor_quote, mark_value, downside) \
    JOIN public.balance_legs l ON (l.position_id, l.tenant_id, l.venue_id) = (x.position_id, $1, $2)";

/// K's snapshot to `complete` at revision $4, only from the state, revision
/// and reopen count ($7) the context read: pending at 0 for revision 1,
/// reopened at $4 − 1 otherwise. The effective basis is basis_1, then
/// min(previous effective, basis_n).
const COMPLETE: &str = "UPDATE public.boundary_snapshots SET state = 'complete', revision = $4, \
    effective_basis = CASE WHEN state = 'pending' THEN $5 ELSE LEAST(effective_basis, $5) END, \
    completed_at = $6 WHERE (tenant_id, venue_id, month) = ($1, $2, $3) AND revision = $4 - 1 \
    AND reopen_count = $7 AND state = CASE WHEN $4 = 1 THEN 'pending' ELSE 'reopened' END \
    RETURNING effective_basis";

/// The 2 s margin of a Robson time on the sound side of B (v16 §C4).
const MARGIN: TimeDelta = TimeDelta::seconds(2);

/// The one verdict a stored proof carries.
const VALID: &str = "valid";

#[derive(Debug, thiserror::Error)]
pub(crate) enum Refusal {
    #[error("completion writes: {0}")]
    Database(#[from] sqlx::Error),
    #[error("completion writes refused: the mark is not the context's")]
    Mark,
    #[error("completion writes refused: the snapshot is not the calculus of its inputs")]
    Snapshot,
    #[error("completion writes refused: the revision does not follow its reopening")]
    Revision,
    #[error("completion writes refused: no valid completion clock at B + 60 s")]
    Clock,
    #[error("completion writes refused: a digest count does not fit")]
    Digest,
    #[error("completion writes refused: {evidence} leg evidence rows for {carried} carried legs")]
    Legs { carried: usize, evidence: usize },
    #[error("completion writes refused: leg {0}'s evidence is not its proof's")]
    Evidence(PositionId),
    #[error("completion writes refused: {written} {table} rows where {expected} were expected")]
    Rows {
        table: &'static str,
        written: u64,
        expected: usize,
    },
    #[error("completion writes refused: the snapshot row left the state the context read")]
    Stale,
}

/// §6.7's input digest, counted by the caller on the completion transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Digest {
    pub(crate) fills: u64,
    pub(crate) flows: u64,
    pub(crate) legs: u64,
}

/// What revision n records of its own computation besides 8p-3's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RevisionEvidence {
    /// SHA-256 over the revision's inputs, stored as lowercase hex.
    pub(crate) evidence_hash: [u8; 32],
    pub(crate) digest: Digest,
    /// The venue's version after the caller's bump in this transaction.
    pub(crate) completed_version: i64,
    /// Robson's completion time and its clock evidence, valid at B + 60 s
    /// or later; also the snapshot's `completed_at`.
    pub(crate) computed_at: DateTime<Utc>,
    pub(crate) computed_clock: ClockEvidence,
}

/// One carried leg's evidence that 8p-3's types do not hold, in the order
/// of the snapshot's legs. A proof branch's id is required by its branch and
/// refused by any other; `exclusions` is a JSON array of at most 64 entries.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "never constructed before 8j's lookups and carried legs"
    )
)]
pub(crate) struct LegEvidence {
    pub(crate) position_id: PositionId,
    pub(crate) vwap: Option<Decimal>,
    /// (b1): the clock sample of the owner's lookup.
    pub(crate) lookup_sample_id: Option<Uuid>,
    /// (b2): the stop's trade at or after B.
    pub(crate) stop_trade_id: Option<VenueIntId>,
    /// (b3): Robson's cancel intent and its first attempt.
    pub(crate) cancel: Option<(Uuid, RobsonTime)>,
    pub(crate) exclusions: Value,
}

/// The completion's inputs, all held by the caller's transaction.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Completion<'a> {
    pub(crate) context: &'a BoundaryContext,
    /// P_B: the kline's close, or revision n's stored mark.
    pub(crate) mark: Decimal,
    /// 8p-4's leg facts, with the owner's (b1) answers attached.
    pub(crate) candidates: &'a [CandidateLeg],
    /// 8p-3's result on them.
    pub(crate) snapshot: &'a Snapshot,
    pub(crate) legs: &'a [LegEvidence],
    pub(crate) evidence: &'a RevisionEvidence,
}

/// What landed, uncommitted: the caller commits only on this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Written {
    pub(crate) revision: i32,
    pub(crate) effective_basis: Decimal,
    pub(crate) carried: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StopRow {
    order: VenueIntId,
    trigger: Decimal,
    open_after_b: &'static str,
    live_seen_at: DateTime<Utc>,
    /// Sent at, its sample, the answered status.
    lookup: Option<(DateTime<Utc>, Uuid, String)>,
    trade: Option<VenueIntId>,
    /// The intent and its first attempt.
    cancel: Option<(Uuid, DateTime<Utc>)>,
    adverse_fill: Decimal,
    floor_price: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LegRow {
    position_id: PositionId,
    cohort_month: NaiveDate,
    kind: &'static str,
    g_b: Decimal,
    vwap: Option<Decimal>,
    /// Protected at B exactly when present.
    stop: Option<StopRow>,
    exclusions: String,
    gap_bps: Decimal,
    fee_bps: Decimal,
    reserve_qty: Decimal,
    admission_charge: Decimal,
    floor_quote: Decimal,
    mark_value: Decimal,
    downside: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Prepared {
    reason: &'static str,
    carried_count: i32,
    evidence_hash: String,
    digest: (i64, i64, i64),
    rows: Vec<LegRow>,
}

/// Revision n, its carried legs and K's snapshot row, on the caller's
/// transaction that holds `_key`. Every input is qualified before the first
/// statement; then the revision, the legs when any, and the conditional
/// completion, each held to its row count. `Ok` is the only answer under
/// which the caller may commit.
pub(crate) async fn write_snapshot_completion(
    connection: &mut PgConnection,
    _key: &Participating,
    accounting: &BalanceAccounting,
    completion: &Completion<'_>,
) -> Result<Written, Refusal> {
    let prepared = prepare(completion)?;
    let (context, evidence) = (completion.context, completion.evidence);
    let (_, totals) = completion.snapshot;
    let (tenant, venue) = (accounting.tenant_id, accounting.venue.as_str());
    let (d_fills, d_flows, d_legs) = prepared.digest;
    let clock = &evidence.computed_clock;
    let revision = sqlx::query(REVISION)
        .bind(tenant)
        .bind(venue)
        .bind(context.month)
        .bind(context.revision)
        .bind(context.b)
        .bind(context.anchor.0)
        .bind(context.anchor.1)
        .bind(context.quote_b)
        .bind(completion.mark)
        .bind(totals.floors)
        .bind(totals.downside)
        .bind(totals.basis)
        .bind(prepared.carried_count)
        .bind(MonthlyBudgetModel::NetFromStartNonExpandingV1.as_str())
        .bind(evidence.completed_version)
        .bind(&prepared.evidence_hash)
        .bind(d_fills)
        .bind(d_flows)
        .bind(d_legs)
        .bind(prepared.reason)
        .bind(context.reopen_seq)
        .bind(evidence.computed_at)
        .bind(clock.sample_id)
        .bind(clock.wall_delta_ms)
        .bind(clock.mono_delta_ms)
        .execute(&mut *connection)
        .instrument(io(1))
        .await?;
    exact("boundary_snapshot_revisions", revision.rows_affected(), 1)?;
    let rows = &prepared.rows;
    if !rows.is_empty() {
        let stop = |r: &LegRow| r.stop.clone();
        let proven = |r: &LegRow| r.stop.as_ref().map(|_| VALID.to_string());
        let legs = sqlx::query(LEGS)
            .bind(tenant)
            .bind(venue)
            .bind(context.month)
            .bind(context.revision)
            .bind(col(rows, |r| r.position_id))
            .bind(col(rows, |r| r.cohort_month))
            .bind(col(rows, |r| r.kind.to_string()))
            .bind(col(rows, |r| r.g_b))
            .bind(col(rows, |r| r.vwap))
            .bind(col(rows, |r| r.stop.is_some()))
            .bind(col(rows, |r| stop(r).map(|s| s.order.to_string())))
            .bind(col(rows, |r| stop(r).map(|s| s.trigger)))
            .bind(col(rows, |r| stop(r).map(|s| s.open_after_b.to_string())))
            .bind(col(rows, |r| stop(r).map(|s| s.live_seen_at)))
            .bind(col(rows, proven))
            .bind(col(rows, |r| stop(r).and_then(|s| s.lookup).map(|l| l.0)))
            .bind(col(rows, |r| stop(r).and_then(|s| s.lookup).map(|l| l.1)))
            .bind(col(rows, |r| stop(r).and_then(|s| s.lookup).map(|_| VALID.to_string())))
            .bind(col(rows, |r| stop(r).and_then(|s| s.lookup).map(|l| l.2)))
            .bind(col(rows, |r| stop(r).and_then(|s| s.trade).map(|t| t.to_string())))
            .bind(col(rows, |r| stop(r).and_then(|s| s.cancel).map(|c| c.0)))
            .bind(col(rows, |r| stop(r).and_then(|s| s.cancel).map(|c| c.1)))
            .bind(col(rows, |r| stop(r).and_then(|s| s.cancel).map(|_| VALID.to_string())))
            .bind(col(rows, |r| r.exclusions.clone()))
            .bind(col(rows, |r| r.gap_bps))
            .bind(col(rows, |r| r.fee_bps))
            .bind(col(rows, |r| r.reserve_qty))
            .bind(col(rows, |r| r.admission_charge))
            .bind(col(rows, |r| stop(r).map(|s| s.adverse_fill)))
            .bind(col(rows, |r| stop(r).map(|s| s.floor_price)))
            .bind(col(rows, |r| r.floor_quote))
            .bind(col(rows, |r| r.mark_value))
            .bind(col(rows, |r| r.downside))
            .execute(&mut *connection)
            .instrument(io(1))
            .await?;
        exact("boundary_carried_legs", legs.rows_affected(), rows.len())?;
    }
    let effective: Option<Decimal> = sqlx::query_scalar(COMPLETE)
        .bind(tenant)
        .bind(venue)
        .bind(context.month)
        .bind(context.revision)
        .bind(totals.basis)
        .bind(evidence.computed_at)
        .bind(context.reopen_seq.unwrap_or(0))
        .fetch_optional(connection)
        .instrument(io(1))
        .await?;
    Ok(Written {
        revision: context.revision,
        effective_basis: effective.ok_or(Refusal::Stale)?,
        carried: rows.len(),
    })
}

/// Every refusal that needs no statement: the mark is the context's, the
/// snapshot is 8p-3's on these inputs, the revision follows its reopening,
/// the completion clock is valid at B + 60 s, and each carried leg's
/// evidence is exactly what its proof used.
fn prepare(completion: &Completion<'_>) -> Result<Prepared, Refusal> {
    let context = completion.context;
    let k = context.boundary(completion.mark).ok_or(Refusal::Mark)?;
    let recomputed = snapshot(context.quote_b, completion.candidates, &k);
    if recomputed.as_ref().ok() != Some(completion.snapshot) {
        return Err(Refusal::Snapshot);
    }
    let reason = match (context.revision, context.reopen_seq) {
        (1, None) => "initial",
        (revision, Some(seq)) if revision > 1 && seq >= 1 => "reopened",
        _ => return Err(Refusal::Revision),
    };
    let evidence = completion.evidence;
    let clocked = evidence.computed_clock.verdict == ClockVerdict::Valid
        && evidence.computed_at >= context.b + TimeDelta::seconds(60);
    if !clocked {
        return Err(Refusal::Clock);
    }
    let count = |n: u64| i64::try_from(n).map_err(|_| Refusal::Digest);
    let digest = &evidence.digest;
    let digest = (count(digest.fills)?, count(digest.flows)?, count(digest.legs)?);
    let (carried, _) = completion.snapshot;
    if carried.len() != completion.legs.len() {
        return Err(Refusal::Legs {
            carried: carried.len(),
            evidence: completion.legs.len(),
        });
    }
    let rows = carried
        .iter()
        .zip(completion.legs)
        .map(|(leg, evidence)| {
            let candidate = completion.candidates.iter().find(|c| c.position_id == leg.position_id);
            let candidate = candidate.ok_or(Refusal::Evidence(leg.position_id))?;
            leg_row(leg, candidate, evidence, context.b)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Prepared {
        reason,
        carried_count: i32::try_from(rows.len()).map_err(|_| Refusal::Snapshot)?,
        evidence_hash: evidence.evidence_hash.iter().map(|byte| format!("{byte:02x}")).collect(),
        digest,
        rows,
    })
}

/// One carried leg's row: 8p-3's result, its candidate's cohort and terms,
/// and the caller's evidence for its proof branch, nothing else.
fn leg_row(
    leg: &CarriedLeg,
    candidate: &CandidateLeg,
    evidence: &LegEvidence,
    b: DateTime<Utc>,
) -> Result<LegRow, Refusal> {
    let refused = || Refusal::Evidence(leg.position_id);
    let listed = matches!(&evidence.exclusions, Value::Array(items) if items.len() <= 64);
    if evidence.position_id != leg.position_id || !listed {
        return Err(refused());
    }
    let stop = match &leg.protection {
        None => {
            let unused = evidence.lookup_sample_id.is_none()
                && evidence.stop_trade_id.is_none()
                && evidence.cancel.is_none();
            unused.then_some(None).ok_or_else(refused)?
        },
        Some(protection) => Some(stop_row(protection, candidate, evidence, b).ok_or_else(refused)?),
    };
    let terms = candidate.terms;
    Ok(LegRow {
        position_id: leg.position_id,
        cohort_month: candidate.cohort_month.ok_or_else(refused)?,
        kind: if leg.g_b.is_zero() {
            "entry_in_flight"
        } else {
            "inventory"
        },
        g_b: leg.g_b,
        vwap: evidence.vwap,
        stop,
        exclusions: evidence.exclusions.to_string(),
        gap_bps: terms.gap_bps,
        fee_bps: terms.taker_bps,
        reserve_qty: terms.remainder_reserve,
        admission_charge: terms.admission_charge,
        floor_quote: leg.floor,
        mark_value: leg.mark_value,
        downside: leg.downside,
    })
}

/// The protecting stop's stored proof: (a) its acknowledgement, and the one
/// (b) branch 8p-3 found, with the caller's id for it and none for another.
fn stop_row(
    protection: &Protection,
    candidate: &CandidateLeg,
    evidence: &LegEvidence,
    b: DateTime<Utc>,
) -> Option<StopRow> {
    let proven = |time: RobsonTime| (time.verdict == Some(ClockVerdict::Valid)).then_some(time.at);
    let order = candidate
        .orders
        .iter()
        .find(|o| o.kind == LegOrderKind::Stop && o.exchange_order_id == protection.stop)?;
    let live_seen_at = proven(order.live_seen)?;
    let (lookup_id, trade_id, cancel_id) = (
        evidence.lookup_sample_id.is_some(),
        evidence.stop_trade_id.is_some(),
        evidence.cancel.is_some(),
    );
    let mut row = StopRow {
        order: protection.stop,
        trigger: protection.trigger,
        open_after_b: "",
        live_seen_at,
        lookup: None,
        trade: None,
        cancel: None,
        adverse_fill: protection.floor.adverse_fill,
        floor_price: protection.floor.price,
    };
    match protection.open_after_b {
        OpenAfterB::NewAtCompletion if !trade_id && !cancel_id => {
            let answer = order.lookup.as_ref().filter(|l| l.status == "NEW")?;
            let sent = proven(answer.sent).filter(|at| *at >= b + MARGIN)?;
            row.lookup = Some((sent, evidence.lookup_sample_id?, answer.status.clone()));
            row.open_after_b = "new_at_completion";
        },
        OpenAfterB::TradeAfterB if !lookup_id && !cancel_id => {
            row.trade = Some(evidence.stop_trade_id?);
            row.open_after_b = "trade_after_b";
        },
        OpenAfterB::RobsonCancelAfterB if !lookup_id && !trade_id => {
            let (intent, attempt) = evidence.cancel?;
            let at = proven(attempt).filter(|at| *at >= b + MARGIN)?;
            let ours = candidate.cancels.iter().any(|c| {
                c.position_id == candidate.position_id
                    && c.cancels_order_id == protection.stop
                    && c.venue_outcome.as_deref() == Some("success")
                    && c.cancel_class.as_deref() == Some("cancelled")
                    && c.first_attempt == Some(attempt)
            });
            if !ours {
                return None;
            }
            row.cancel = Some((intent, at));
            row.open_after_b = "robson_cancel_after_b";
        },
        _ => return None,
    }
    Some(row)
}

/// One column of the legs' rows, as the array the statement unnests.
fn col<T>(rows: &[LegRow], field: impl Fn(&LegRow) -> T) -> Vec<T> {
    rows.iter().map(field).collect()
}

/// The statement wrote exactly `expected` rows, or the caller must roll back.
fn exact(table: &'static str, written: u64, expected: usize) -> Result<(), Refusal> {
    let matched = usize::try_from(written).ok() == Some(expected);
    matched.then_some(()).ok_or(Refusal::Rows { table, written, expected })
}

#[cfg(test)]
#[path = "completion_writes_tests.rs"]
mod tests;
