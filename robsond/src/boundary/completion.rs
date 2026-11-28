//! ADR-0056 step 8p-5: month K's completion of revision n, one bounded
//! transaction (8p PLAN-r3 §6.5). The caller owns what is proven outside it:
//! Robson's clock and its evidence at B + 60 s or later, the mark P_B
//! ([`super::mark::kline_at`]'s close, or revision n's stored mark on a
//! recomputation), the owner's (b1) answers for the stops a hold named, each
//! carried leg's evidence 8p-3's types do not hold, and the gate's invalidity
//! marks read before the attempt (8l PLAN-r4 §6.4's pattern).
//!
//! On a connection it owns, within [`DEADLINE`]: `BEGIN`, the ledger's bounds
//! and the certificate's shared key ([`super::begin`]); the bump and the CAS
//! (step 2); the context, 8l-2's barrier and 8l-3's `E(B)` and V6 (steps 3 to
//! 5, [`super::context`]); 8p-4's leg facts (step 6); the input digest
//! (`digest.sql`, §6.7); 8p-3's snapshot on them, in Rust (step 7); the gate's
//! final qualification, synchronously, holding the rows (step 8); the guarded
//! writes ([`super::completion_writes`], step 9); `COMMIT` (step 10). No venue
//! call, no Rust lock and no loop of statements inside.
//!
//! Any refusal before `COMMIT` returns with the connection unfinished, so it
//! is retired raw and the server rolls everything back, the bump included: K
//! stays pending and the next poll retries. A `COMMIT` whose answer is lost,
//! or late past the deadline, is `Uncertain`: the next poll reads the row.
//! No production caller until the 5a composition binds the mark venue, the
//! owner and the gate to the boundary tick.
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use robson_domain::PositionId;
use robson_exec::{
    boundary_carry::{snapshot, CandidateLeg, Hold, RobsonTime},
    gate::{InvalidityMarks, OperationGate},
    venue_ledger::{ClockEvidence, LedgerError, LegOrderKind},
};
use rust_decimal::Decimal;
use sha2::{Digest as _, Sha256};
use sqlx::{PgConnection, PgPool};
use tracing::Instrument as _;

use super::{
    begin,
    completion_writes::{
        self, write_snapshot_completion, Completion, Digest, LegEvidence, RevisionEvidence, Written,
    },
    context::{self, qualify_clock, read_context, BoundaryContext},
    io,
    mark::{BoundaryLookup, LookupAnswer},
    DEADLINE,
};
use crate::{
    balance_accounting::{AccountingRefusal, BalanceAccounting},
    ledger_connection::LedgerConnection,
    venue_ledger_store::{commit_error, leg_facts::read_leg_facts, settlement::CommissionAssets},
};

/// The statement; `digest.sql` documents its parameters and counts.
const DIGEST: &str = concat!(
    "WITH digest_scope AS (
        SELECT $1::uuid AS tenant_id, $2::text AS venue_id,
               $3::timestamptz AS b, $4::timestamptz AS anchor_cut
    )",
    include_str!("digest.sql"),
    " SELECT fills, flows, legs FROM boundary_digest",
);

/// The version of [`evidence_hash`]'s encoding, its first field.
const EVIDENCE_V1: &str = "boundary_evidence_v1";

#[derive(Debug, thiserror::Error)]
pub(crate) enum Refusal {
    #[error("boundary completion refused: no valid clock at B + 60 s")]
    Clock,
    #[error(
        "boundary completion refused: the gate's invalidity marks moved or evidence is pending"
    )]
    Marks,
    #[error("boundary completion: {0}")]
    Database(#[from] sqlx::Error),
    #[error("boundary completion: {0}")]
    Accounting(#[from] AccountingRefusal),
    #[error("boundary completion refused: the venue has no accounting row")]
    NoAccountingRow,
    #[error(transparent)]
    Context(#[from] context::Refusal),
    #[error("boundary completion: {0}")]
    Ledger(#[from] LedgerError),
    #[error("boundary completion refused: the mark is not the context's")]
    Mark,
    #[error("boundary completion refused: {0:?} answers no candidate stop, or answers it twice")]
    Lookup(BoundaryLookup),
    #[error("boundary completion held: {0:?}")]
    Hold(Hold),
    #[error("boundary completion refused: no evidence for carried leg {0}")]
    LegEvidence(PositionId),
    #[error(transparent)]
    Writes(#[from] completion_writes::Refusal),
    #[error("boundary completion refused: the client deadline passed before COMMIT")]
    Deadline,
    #[error("boundary completion uncertain: {0}")]
    Uncertain(String),
}

/// What the caller proved before the transaction.
#[derive(Debug, Clone)]
pub(crate) struct Attempt<'a> {
    /// Month K, by its first day.
    pub(crate) month: NaiveDate,
    /// Robson's completion time and its clock evidence: valid, at B + 60 s
    /// or later. Also the revision's `computed_at` and `completed_at`.
    pub(crate) now: DateTime<Utc>,
    pub(crate) clock: ClockEvidence,
    /// P_B: the kline's close, or revision n's stored mark.
    pub(crate) mark: Decimal,
    /// The gate's marks, read before the attempt.
    pub(crate) marks: InvalidityMarks,
    /// The owner's (b1) answers, each for the stop of the leg it names.
    pub(crate) lookups: &'a [(BoundaryLookup, LookupAnswer)],
    /// Evidence for the legs the snapshot may carry, by position; one not
    /// carried is unused.
    pub(crate) legs: &'a [LegEvidence],
    /// The venue rules' exact commission assets, for the barrier and `E(B)`.
    pub(crate) assets: &'a [CommissionAssets<'a>],
}

/// Revision n of month K, committed; any error commits nothing, but
/// [`Refusal::Uncertain`], which may have.
pub(crate) async fn complete(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    gate: &OperationGate,
    attempt: &Attempt<'_>,
) -> Result<Written, Refusal> {
    let now = RobsonTime {
        at: attempt.now,
        verdict: Some(attempt.clock.verdict),
    };
    qualify_clock(attempt.month, now).map_err(|_| Refusal::Clock)?;
    if attempt.marks.pending.blocks_publication() {
        return Err(Refusal::Marks);
    }
    let committing = AtomicBool::new(false);
    let work = transact(pool, accounting, gate, attempt, now, &committing);
    let written = match tokio::time::timeout(DEADLINE, work).await {
        Ok(result) => result?,
        Err(_) if committing.load(Ordering::Relaxed) => {
            return Err(Refusal::Uncertain(
                "boundary completion acknowledgement exceeded the client deadline".into(),
            ));
        },
        Err(_) => return Err(Refusal::Deadline),
    };
    tracing::info!(month = %attempt.month, revision = written.revision,
        effective_basis = %written.effective_basis, carried = written.carried,
        "boundary snapshot completed");
    Ok(written)
}

async fn transact(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    gate: &OperationGate,
    attempt: &Attempt<'_>,
    now: RobsonTime,
    committing: &AtomicBool,
) -> Result<Written, Refusal> {
    let mut held = LedgerConnection::new(pool.acquire().await?);
    let (mut tx, key) = begin(&mut held).await?;
    let version = accounting.advance_participating(&mut tx, &key).await?;
    let version = version.ok_or(Refusal::NoAccountingRow)?;
    let context =
        read_context(&mut tx, &key, accounting, attempt.month, now, attempt.assets).await?;
    let read = read_leg_facts(&mut tx, accounting.tenant_id, &accounting.venue, attempt.month);
    let mut candidates = read.instrument(io(1)).await?;
    let digest = read_digest(&mut tx, accounting, &context).await?;
    attach(&mut candidates, attempt.lookups)?;
    let k = context.boundary(attempt.mark).ok_or(Refusal::Mark)?;
    let computed = snapshot(context.quote_b, &candidates, &k).map_err(Refusal::Hold)?;
    let legs = computed
        .0
        .iter()
        .map(|leg| {
            let given = attempt.legs.iter().find(|e| e.position_id == leg.position_id);
            given.cloned().ok_or(Refusal::LegEvidence(leg.position_id))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let evidence = RevisionEvidence {
        evidence_hash: evidence_hash(accounting, &context, attempt.mark, &candidates, &digest),
        digest,
        completed_version: version,
        computed_at: attempt.now,
        computed_clock: attempt.clock.clone(),
    };
    // Step 8, holding the rows, under the gate mutex: a memory invalidator
    // is ordered before (refused here) or after this completion.
    let marks = gate.invalidity_marks();
    if marks.generation != attempt.marks.generation || marks.pending.blocks_publication() {
        return Err(Refusal::Marks);
    }
    let completion = Completion {
        context: &context,
        mark: attempt.mark,
        candidates: &candidates,
        snapshot: &computed,
        legs: &legs,
        evidence: &evidence,
    };
    let written = write_snapshot_completion(&mut tx, &key, accounting, &completion).await?;
    committing.store(true, Ordering::Relaxed);
    tx.commit().instrument(io(3)).await.map_err(|error| match commit_error(error) {
        LedgerError::Uncertain(reason) => Refusal::Uncertain(reason),
        rejected => Refusal::Ledger(rejected),
    })?;
    held.finished = true;
    robson_exec::crash_point!(BOUNDARY_AFTER_COMPLETE);
    Ok(written)
}

/// §6.7's digest at B from A's `as_of`, one statement.
async fn read_digest(
    connection: &mut PgConnection,
    accounting: &BalanceAccounting,
    context: &BoundaryContext,
) -> Result<Digest, Refusal> {
    let (fills, flows, legs): (i64, i64, i64) = sqlx::query_as(DIGEST)
        .bind(accounting.tenant_id)
        .bind(accounting.venue.as_str())
        .bind(context.b)
        .bind(context.anchor.1)
        .fetch_one(connection)
        .instrument(io(1))
        .await?;
    let count = |n: i64| u64::try_from(n).map_err(|_| completion_writes::Refusal::Digest);
    Ok(Digest {
        fills: count(fills)?,
        flows: count(flows)?,
        legs: count(legs)?,
    })
}

/// Each owner answer on the stop of the leg it names, once; an answer for
/// no candidate stop refuses, so an answer is never silently dropped.
fn attach(
    candidates: &mut [CandidateLeg],
    lookups: &[(BoundaryLookup, LookupAnswer)],
) -> Result<(), Refusal> {
    for (request, answer) in lookups {
        let leg = candidates.iter_mut().find(|leg| leg.position_id == request.position_id);
        let order = leg.and_then(|leg| {
            leg.orders.iter_mut().find(|o| {
                o.kind == LegOrderKind::Stop && o.exchange_order_id == request.exchange_order_id
            })
        });
        match order {
            Some(order) if order.lookup.is_none() => order.lookup = Some(answer.lookup()),
            _ => return Err(Refusal::Lookup(*request)),
        }
    }
    Ok(())
}

/// SHA-256 over revision n's inputs: labelled, length-prefixed fields in a
/// fixed order, amounts normalized and times at nanoseconds. The venue, K,
/// the revision and its reopening, the certified activation, A, `quote_B`,
/// the mark, the digest, then every candidate leg as read, the owner's
/// answers attached. The venue's own order times are not inputs.
fn evidence_hash(
    accounting: &BalanceAccounting,
    context: &BoundaryContext,
    mark: Decimal,
    candidates: &[CandidateLeg],
    digest: &Digest,
) -> [u8; 32] {
    let amount = |value: Decimal| value.normalize().to_string();
    let time = |at: DateTime<Utc>| at.to_rfc3339_opts(SecondsFormat::Nanos, true);
    let robson = |t: RobsonTime| format!("{} {:?}", time(t.at), t.verdict);
    let given = |value: Option<String>| value.map_or("~".to_string(), |v| format!("+{v}"));
    let mut fields: Vec<(&str, String)> = vec![
        ("encoding", EVIDENCE_V1.to_string()),
        ("tenant", accounting.tenant_id.to_string()),
        ("venue", accounting.venue.as_str().to_string()),
        ("month", context.month.to_string()),
        ("revision", context.revision.to_string()),
        ("reopen_seq", given(context.reopen_seq.map(|seq| seq.to_string()))),
        ("cutover", context.activation.cutover_id.to_string()),
        ("activation_as_of", time(context.activation.as_of)),
        ("activation_basis", amount(context.activation.basis)),
        ("anchor", context.anchor.0.to_string()),
        ("anchor_as_of", time(context.anchor.1)),
        ("quote_b", amount(context.quote_b)),
        ("mark", amount(mark)),
        ("d_fills", digest.fills.to_string()),
        ("d_flows", digest.flows.to_string()),
        ("d_legs", digest.legs.to_string()),
        ("legs", candidates.len().to_string()),
    ];
    for leg in candidates {
        let terms = leg.terms;
        let dust = leg.dust.map(|d| {
            format!("{} {} {}", amount(d.write_off), robson(d.close_at), time(d.last_fill_at))
        });
        fields.extend([
            ("position", leg.position_id.to_string()),
            ("cohort", given(leg.cohort_month.map(|m| m.to_string()))),
            ("executable", given(leg.executable.map(amount))),
            ("gap_bps", amount(terms.gap_bps)),
            ("taker_bps", amount(terms.taker_bps)),
            ("remainder_reserve", amount(terms.remainder_reserve)),
            ("admission_charge", amount(terms.admission_charge)),
            ("summarized", amount(leg.summarized_sold_before_b)),
            ("dust", given(dust)),
            ("orders", leg.orders.len().to_string()),
        ]);
        for order in &leg.orders {
            let lookup = order.lookup.as_ref().map(|l| format!("{} {}", l.status, robson(l.sent)));
            fields.extend([
                ("order", order.exchange_order_id.to_string()),
                ("kind", format!("{:?}", order.kind)),
                ("status", order.status.clone()),
                ("phase", format!("{:?}", order.phase)),
                ("orig_qty", amount(order.orig_qty)),
                ("stop_price", given(order.stop_price.map(amount))),
                ("live_seen", robson(order.live_seen)),
                ("terminal_seen", given(order.terminal_seen.map(robson))),
                ("first_attempt", given(order.first_attempt.map(robson))),
                ("lookup", given(lookup)),
                ("fills", order.fills.len().to_string()),
            ]);
            for fill in &order.fills {
                let traded = [fill.qty, fill.price, fill.commission].map(amount).join(" ");
                fields.push(("fill", format!("{} {traded}", time(fill.trade_time))));
            }
        }
        fields.push(("cancels", leg.cancels.len().to_string()));
        for cancel in &leg.cancels {
            fields.extend([
                ("cancel", format!("{} {}", cancel.position_id, cancel.cancels_order_id)),
                ("outcome", given(cancel.venue_outcome.clone())),
                ("class", given(cancel.cancel_class.clone())),
                ("attempt", given(cancel.first_attempt.map(robson))),
            ]);
        }
    }
    let mut hash = Sha256::new();
    for part in fields.iter().flat_map(|(label, value)| [*label, value.as_str()]) {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().into()
}

#[cfg(test)]
#[path = "completion_tests.rs"]
mod tests;
