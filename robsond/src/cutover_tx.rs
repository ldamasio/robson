//! The cutover certificate's tx1 (ADR-0056 step 8m-4, tx1 only; 8m PLAN-r4
//! §6.3): the venue's accounting row ensured at net-from-start (step 1, the
//! ledger's own keyed transaction), then one REPEATABLE READ transaction that
//! re-reads the report's database part, re-evaluates it over the approved
//! venue and process evidence, requires it green at the approved hash, reads
//! the generation and v₁ in the same snapshot and inserts the run pending.
//!
//! tx1 writes only `venue_cutovers`, which is no certification input: it takes
//! no certificate key, locks no row (the run's foreign key takes only a key
//! share of its accounting row, which no bump conflicts with) and bumps no
//! version (migration 55). One pending run per venue is
//! `idx_venue_cutovers_pending`'s (migration 56): a concurrent tx1 whose
//! snapshot missed the other's run is refused at its insert. A venue whose run
//! is pending or complete is refused before any write. An unanswered `COMMIT`
//! may have landed the run: the caller's next tx1 is refused with the pending
//! run's id, which is its own when it landed.
//!
//! tx2 (the recalibration's append and apply, the cutover anchor, the pending
//! activation basis), resume and abandonment are [`tx2`]'s. O1, O2 and
//! completion are 8m-5's. Nothing in production calls either before 8m-6.
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use chrono::Utc;
use robson_domain::{MonthlyBudgetModel, Symbol};
use robson_exec::venue_ledger::LedgerError;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{types::Json, Connection, PgPool};
use tracing::Instrument as _;
use uuid::Uuid;

use crate::{
    balance_accounting::{BalanceAccounting, BOUNDS},
    cutover_report::{self, DatabaseFacts, Report, RuntimeFacts, VenueFacts},
    ledger_connection::LedgerConnection,
    venue_ledger_store::{definite_commit_rejection, PgVenueLedger},
};

/// The outer bound of tx1's transaction, as the ledger's writes.
const TX1_BOUND: Duration = Duration::from_secs(2);
const NET_FROM_START: MonthlyBudgetModel = MonthlyBudgetModel::NetFromStartNonExpandingV1;
/// tx1's snapshot: read-write, for its one insert.
const BEGIN: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ";
const GENERATION: &str = include_str!("cutover_generation.sql");
/// The run, born pending (migration 55's guard); `created_at` is the
/// transaction's own time, the snapshot's month's.
const INSERT_PENDING: &str = "INSERT INTO public.venue_cutovers (cutover_id, tenant_id, venue_id, account_scope,
        state, month, uid, report, report_hash, generation, generation_hash, v1, budget_model, previous_basis,
        quote_total, basis, command_id, epoch_id, created_at)
    VALUES ($1, $2, $3, $4, 'pending', $5, $6, $7, $8, $9::JSONB, $10, $11, $12, $13, $14, $15, $16, $17, now())";
/// The one-pending index's name, in its refusal.
const ONE_PENDING: &str = "idx_venue_cutovers_pending";

/// What tx1 certifies from: the daemon's balance context, its process epoch,
/// the venue and process evidence the approved report was evaluated over, the
/// approved hash and the gate generation captured with that evidence.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tx1Input<'a> {
    pub accounting: &'a BalanceAccounting,
    pub epoch: Uuid,
    pub symbol: &'a Symbol,
    pub venue: &'a VenueFacts,
    pub runtime: RuntimeFacts,
    pub approved_hash: &'a str,
    pub gate_generation: i64,
}

/// The run tx1 inserted, with what tx2 and completion rebuild from.
#[derive(Debug, Clone)]
pub(crate) struct PendingRun {
    pub cutover_id: Uuid,
    pub command_id: Uuid,
    pub v1: i64,
    pub generation_hash: String,
    pub report: Report,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Tx1Refusal {
    #[error("cutover tx1: the venue's accounting row is {0}, not net-from-start")]
    BudgetModel(String),
    #[error("cutover tx1: the venue has no accounting row in the snapshot")]
    NoAccountingRow,
    #[error("cutover tx1: a run of the venue is pending ({0:?}); resume or abandon it first")]
    Pending(Option<Uuid>),
    #[error("cutover tx1: the venue is certified ({0:?})")]
    Certified(Option<Uuid>),
    #[error("cutover tx1: the venue's run is unreadable: {0}")]
    UnreadableRun(String),
    #[error("cutover tx1: checks failed: {0:?}")]
    CheckFailed(Vec<&'static str>),
    #[error("cutover tx1: the report is not the approved one")]
    ReportChanged,
    #[error("cutover tx1: the report decides no uid or basis")]
    Undecided,
    #[error("cutover tx1: accounting row: {0}")]
    Ledger(LedgerError),
    #[error("cutover tx1 failed, nothing landed: {0}")]
    Database(sqlx::Error),
    #[error("cutover tx1 exceeded its 2 s bound before COMMIT, nothing landed")]
    Timeout,
    #[error("cutover tx1's COMMIT is unanswered; run {0} may have landed")]
    Uncertain(Uuid),
}

fn io(kind: u64) -> tracing::Span {
    tracing::info_span!(target: "robson_operation", "operation_io", io_kind = kind)
}

/// tx1: the accounting row, then the run inserted pending in one bounded
/// snapshot, or a refusal with nothing of the run written.
pub(crate) async fn tx1(pool: &PgPool, input: Tx1Input<'_>) -> Result<PendingRun, Tx1Refusal> {
    let row = PgVenueLedger::new(pool, input.accounting.tenant_id)
        .ensure_accounting_row(&input.accounting.venue, NET_FROM_START)
        .await
        .map_err(Tx1Refusal::Ledger)?;
    if row.budget_model != NET_FROM_START {
        return Err(Tx1Refusal::BudgetModel(row.budget_model.as_str().to_string()));
    }
    let cutover_id = Uuid::now_v7();
    let committing = AtomicBool::new(false);
    match tokio::time::timeout(TX1_BOUND, insert_pending(pool, input, cutover_id, &committing))
        .await
    {
        Ok(result) => result,
        Err(_) if committing.load(Ordering::Relaxed) => Err(Tx1Refusal::Uncertain(cutover_id)),
        Err(_) => Err(Tx1Refusal::Timeout),
    }
}

/// BEGIN (REPEATABLE READ), the bounds, the report's read, the generation's,
/// the insert and COMMIT: six statements. Any refusal before COMMIT drops the
/// transaction and retires its connection.
async fn insert_pending(
    pool: &PgPool,
    input: Tx1Input<'_>,
    cutover_id: Uuid,
    committing: &AtomicBool,
) -> Result<PendingRun, Tx1Refusal> {
    let accounting = input.accounting;
    let (tenant, venue) = (accounting.tenant_id, accounting.venue.as_str());
    let connection = pool.acquire().await.map_err(Tx1Refusal::Database)?;
    let mut held = LedgerConnection::new(connection);
    let mut tx = held
        .connection()
        .begin_with(BEGIN)
        .instrument(io(2))
        .await
        .map_err(Tx1Refusal::Database)?;
    sqlx::query(BOUNDS)
        .execute(&mut *tx)
        .instrument(io(1))
        .await
        .map_err(Tx1Refusal::Database)?;
    let facts = cutover_report::read_facts(&mut tx, tenant, venue, input.epoch)
        .instrument(io(1))
        .await
        .map_err(Tx1Refusal::Database)?;
    let report = approved(&facts, input)?;
    let (generation, generation_hash, v1, model): (String, String, Option<i64>, Option<String>) =
        sqlx::query_as(GENERATION)
            .bind(tenant)
            .bind(venue)
            .bind(input.gate_generation & i64::from(u32::MAX))
            .fetch_one(&mut *tx)
            .instrument(io(1))
            .await
            .map_err(Tx1Refusal::Database)?;
    let v1 = v1.ok_or(Tx1Refusal::NoAccountingRow)?;
    match model.as_deref() {
        Some(model) if model == NET_FROM_START.as_str() => {},
        other => return Err(Tx1Refusal::BudgetModel(other.unwrap_or("absent").to_string())),
    }
    let decision = &report.decision;
    let command_id = run_command_id(cutover_id);
    let (Some(uid), Some(previous), Some(quote_total), Some(basis)) =
        (&decision.uid, decision.previous, decision.quote_total, decision.basis)
    else {
        return Err(Tx1Refusal::Undecided);
    };
    sqlx::query(INSERT_PENDING)
        .bind(cutover_id)
        .bind(tenant)
        .bind(venue)
        .bind(&accounting.account_scope)
        .bind(decision.month)
        .bind(uid)
        .bind(Json(&report))
        .bind(&report.hash)
        .bind(&generation)
        .bind(&generation_hash)
        .bind(v1)
        .bind(NET_FROM_START.as_str())
        .bind(previous)
        .bind(quote_total)
        .bind(basis)
        .bind(command_id)
        .bind(input.epoch)
        .execute(&mut *tx)
        .instrument(io(1))
        .await
        .map_err(insert_refusal)?;
    committing.store(true, Ordering::Relaxed);
    tx.commit()
        .instrument(io(3))
        .await
        .map_err(|error| commit_refusal(error, cutover_id))?;
    held.finished = true;
    robson_exec::crash_point!(CUTOVER_AFTER_TX1);
    Ok(PendingRun {
        cutover_id,
        command_id,
        v1,
        generation_hash,
        report,
    })
}

/// Map the run key like 8p-6's boundary command keys: 128 SHA-256 bits,
/// with the RFC 4122 variant bits set. A resume rebuilds this same id.
fn run_command_id(cutover_id: Uuid) -> Uuid {
    let digest = Sha256::digest(format!("spot_cutover:{cutover_id}"));
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// The venue's run allows a new one, and the report re-evaluated in this
/// snapshot passes at the approved hash: the report to record.
fn approved(facts: &DatabaseFacts, input: Tx1Input<'_>) -> Result<Report, Tx1Refusal> {
    no_open_run(facts.run.as_ref())?;
    let report =
        cutover_report::evaluate(facts, input.venue, input.runtime, input.symbol, Utc::now());
    if !report.passed() {
        let failed = report.checks.iter().filter(|(_, v)| !v.pass).map(|(id, _)| *id).collect();
        return Err(Tx1Refusal::CheckFailed(failed));
    }
    if report.hash != input.approved_hash {
        return Err(Tx1Refusal::ReportChanged);
    }
    Ok(report)
}

/// The report's run of the venue (its complete one, else its pending one,
/// else its last abandoned one): only none or an abandoned one lets tx1 start.
fn no_open_run(run: Option<&Value>) -> Result<(), Tx1Refusal> {
    let Some(run) = run else {
        return Ok(());
    };
    let id = run["cutover_id"].as_str().and_then(|id| id.parse().ok());
    match run["state"].as_str() {
        Some("abandoned") => Ok(()),
        Some("pending") => Err(Tx1Refusal::Pending(id)),
        Some("complete") => Err(Tx1Refusal::Certified(id)),
        _ => Err(Tx1Refusal::UnreadableRun(run.to_string())),
    }
}

/// The one-pending index's refusal is a pending run tx1's snapshot did not
/// see; anything else failed the insert.
fn insert_refusal(error: sqlx::Error) -> Tx1Refusal {
    let pending = matches!(
        &error,
        sqlx::Error::Database(database)
            if database.code().as_deref() == Some("23505") && database.constraint() == Some(ONE_PENDING)
    );
    if pending {
        return Tx1Refusal::Pending(None);
    }
    Tx1Refusal::Database(error)
}

/// Only a definite rejection proves the COMMIT rolled back (the ledger's
/// rule); anything else may have landed the run.
fn commit_refusal(error: sqlx::Error, cutover_id: Uuid) -> Tx1Refusal {
    if commit_rejected(&error) {
        Tx1Refusal::Database(error)
    } else {
        Tx1Refusal::Uncertain(cutover_id)
    }
}

/// Whether a failed `COMMIT` is a definite rejection, so nothing landed: the
/// rule of every cutover transaction (tx1, tx2a, tx2b, abandonment).
fn commit_rejected(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Database(database) => database
            .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
            .is_some_and(|database| {
                definite_commit_rejection(database.severity(), database.code())
            }),
        _ => false,
    }
}

// tx2, resume and abandonment (8m-4).
pub(crate) mod tx2;

#[cfg(test)]
#[path = "cutover_tx_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "cutover_tx_pg_tests.rs"]
mod pg_tests;

#[cfg(all(test, feature = "crash-points"))]
#[path = "cutover_tx/rehearsal_pg_tests.rs"]
mod rehearsal_pg_tests;
#[cfg(all(test, feature = "crash-points"))]
pub(crate) use rehearsal_pg_tests::{rehearse_daemon_first_boundary, seed_daemon_rehearsal};


// 8m-6: the same zero-basis run through the daemon's router and service, on
// the loopback wire (its harness URL needs `crash-points`).
#[cfg(all(test, feature = "crash-points"))]
#[path = "cutover_tx/api_pg_tests.rs"]
mod api_pg_tests;
