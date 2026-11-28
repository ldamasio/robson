//! The cutover certificate's exclusive completion (ADR-0056 step 8m-5b; 8m
//! PLAN-r4 §6.4 steps 1-7, §6.7, §6.11.4, §7.2), from the run's durable tx2
//! state (8m-4: `Done` at v₁ + 2) and 8m-5a's qualified O1 and O2.
//!
//! O1 and O2 are read for the run as stored (its uid and quote total, this
//! process's epoch) and matched against it again before the attempt; O2's
//! receipt is judged again immediately before the transaction. The
//! transaction runs on a pooled connection held as a [`LedgerConnection`]
//! within a 30 s client deadline (the acquisition included), in at most 9
//! statements:
//! 1. `BEGIN ISOLATION LEVEL READ COMMITTED`; the bounds 2 s / 5 s / 5 s, the
//!    balance pool's own and never looser (§6.11.4);
//! 2. the certificate key exclusive ([`exclude`]) before any row lock: it waits
//!    for every shared participant's `COMMIT`, and every participant asking
//!    after the grant waits for (or refuses before) this `COMMIT`;
//! 3. the conditional bump from v₁ + 2 on the key's lent proof
//!    (`advance_from`), with the CAS when a generation is installed;
//! 4. one fresh read after the key and the bump, so it sees every commit before
//!    the grant: the run pending at its scope and uid; v₁ + 3; the
//!    recalibration and its exact apply receipt (8m-4's `classify` at `Done`);
//!    G1-G7 (8m-4's generation read) against the post-tx2 state plus this bump
//!    (8m-4's stage comparison, G6's counter by its epoch rule); the anchor and
//!    activation basis as tx2b wrote them; no open discrepancy of the venue; no
//!    account bound at its scope; C7's durable clauses (no unreleased incident,
//!    no suspension row, boundary B empty, the latest epoch this process's and
//!    its predecessor clean at marker 2); and, last, the live UTC month
//!    (`clock_timestamp()`, after every wait) the run's;
//! 5. no stream suspended in memory, then the gate's check in one critical
//!    section of its mutex (generation unmoved, latch clear, no incident, no
//!    pending evidence), synchronous while the rows are held;
//! 6. the completion writes (2, `write_completion`, on the lent proof);
//! 7. `COMMIT`. Crash point `CUTOVER_AFTER_COMPLETE`.
//!
//! Any refusal before `COMMIT`, a definitely rejected `COMMIT` or the
//! deadline before `COMMIT` retires the connection raw (nothing landed) and
//! then abandons the run with its reason (8m-4's bounded abandonment). An
//! unanswered `COMMIT`, or the deadline after it was sent, abandons nothing:
//! [`status`] reads whether that exact run completed. No Rust lock is awaited
//! inside the transaction and no participant is called. Inert: nothing in
//! production calls this before 8m-6.
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use robson_domain::Symbol;
use robson_eventlog::certificate::exclude;
use robson_exec::gate::CertificateGateRefusal;
use sqlx::{types::Json, Connection as _, PgPool};
use tracing::Instrument as _;
use uuid::Uuid;

use super::{
    bounded, bounded_by, classify, commit_rejected, done, io, read_pending, rebuild, settle,
    AbandonReason, Existing, Expired, Rebuilt, Receipt, Stage, StoredRun, Tx2Context, Tx2Done,
    Tx2Refusal,
};
use crate::{
    balance_accounting::AccountingRefusal,
    cutover_completion_writes::{write_completion, CompletionWriteError, Scope},
    cutover_observation::{
        observe_both, Expected, ObservationRefusal, ObservationVenue, Observations, TOLERANCE,
    },
    ledger_connection::LedgerConnection,
};

/// The client deadline of one attempt, from the acquisition to `COMMIT`'s
/// answer (§6.4).
const COMPLETION_BOUND: Duration = Duration::from_secs(30);
/// Completion's transaction-local bounds, the first statement after `BEGIN`
/// (§6.11.4, §7.2): the balance pool's (`db_session.rs`), never looser.
const BOUNDS: &str = "SELECT set_config('lock_timeout', '2s', true), set_config('statement_timeout', '5s', true), set_config('idle_in_transaction_session_timeout', '5s', true)";

/// C7's epochs as the report reads them (`cutover_report.sql`, pinned by a
/// test): the tenant's latest two, newest first, each with whether it
/// stopped clean at marker 2.
macro_rules! c7_epochs {
    () => {
        "SELECT epoch_id, clean_stop_at IS NOT NULL AND marker_version = 2 AS clean, row_number() OVER (ORDER BY epoch_seq DESC) AS n
    FROM public.process_epochs WHERE tenant_id = $1 ORDER BY epoch_seq DESC LIMIT 2"
    };
}

/// Step 4, one statement: $1 tenant, $2 venue, $3 the gate counter (the
/// generation read's own parameters), $4 the run, $5 its month stream, $6
/// this process's epoch, $7 the account scope, $8 the run's uid. Read only.
const FRESH: &str = concat!(
    "WITH g AS (",
    include_str!("../../cutover_generation.sql"),
    "),
    c AS (SELECT * FROM public.venue_cutovers WHERE cutover_id = $4 AND (tenant_id, venue_id) = ($1, $2)),
    r AS (SELECT generation, v1, basis FROM c),
    e AS (SELECT ",
    expected_generation!("3::BIGINT", "TRUE", "TRUE"),
    " AS doc FROM r),
    f AS (SELECT g.generation::JSONB AS doc FROM g),
    epochs AS (",
    c7_epochs!(),
    ")
    SELECT (SELECT state FROM c) AS state, (SELECT v1 FROM g) AS version,
        ",
    command_events!("$1", "$5", "(SELECT command_id FROM c)"),
    " AS events,
        ",
    run_receipts!("$4", "$1"),
    " AS receipts,
        COALESCE((SELECT ",
    same_generation!("(SELECT epoch_id = $6 FROM c)"),
    " FROM e, f), FALSE) AS same,
        COALESCE((SELECT ",
    tx2_rows!(),
    " FROM c), FALSE) AS written,
        (SELECT a.anchor_id FROM public.cash_anchors a, c
            WHERE (a.tenant_id, a.venue_id, a.cutover_id) = (c.tenant_id, c.venue_id, c.cutover_id)
                AND a.kind = 'cutover') AS anchor_id,
        NOT EXISTS (SELECT 1 FROM public.cash_discrepancies d
            WHERE (d.tenant_id, d.venue_id) = ($1, $2) AND d.state = 'open') AS no_discrepancy,
        NOT EXISTS (SELECT 1 FROM public.venue_accounts va
            WHERE (va.venue_id, va.account_scope) = ($2, $7)) AS unbound,
        COALESCE((SELECT (account_scope, uid) = ($7, $8) FROM c), FALSE) AS scoped,
        (SELECT count(*) FROM public.recovery_incidents WHERE tenant_id = $1 AND released_at IS NULL) = 0
            AND (SELECT count(*) FROM public.stream_suspensions WHERE tenant_id = $1) = 0
            AND (SELECT count(*) FROM public.order_intents_blocking_rollback) = 0
            AND COALESCE((SELECT epoch_id = $6 FROM epochs WHERE n = 1), FALSE)
            AND COALESCE((SELECT clean FROM epochs WHERE n = 2), FALSE) AS c7,
        COALESCE((SELECT ",
    fresh_month!(),
    " FROM c), FALSE) AS fresh_month"
);

/// The exact run's state; complete only with its activation basis certified
/// and its account bound to it, as completion's one statement leaves them.
const STATUS: &str = "SELECT r.state, r.abandon_reason,
        r.state = 'complete'
            AND EXISTS (SELECT 1 FROM public.activation_bases b WHERE (b.tenant_id, b.venue_id, b.cutover_id)
                = (r.tenant_id, r.venue_id, r.cutover_id) AND b.state = 'certified' AND b.as_of IS NOT NULL)
            AND EXISTS (SELECT 1 FROM public.venue_accounts va WHERE (va.tenant_id, va.venue_id, va.cutover_id)
                = (r.tenant_id, r.venue_id, r.cutover_id))
    FROM public.venue_cutovers r WHERE r.cutover_id = $1 AND (r.tenant_id, r.venue_id) = ($2, $3)";

/// What completion runs with besides tx2's context: this process's epoch,
/// the operated pair, and the gate generation captured before the attempt.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CompletionInput<'a> {
    pub epoch: Uuid,
    pub symbol: &'a Symbol,
    pub gate_generation: i64,
}

/// The run completed at `version` (v₁ + 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, allow(dead_code, reason = "8m-6's certificate task reads it"))]
pub(crate) struct Completed {
    pub cutover_id: Uuid,
    pub version: i64,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CompletionRefusal {
    /// The run's read or its abandonment, as 8m-4 reports them.
    #[error(transparent)]
    Run(#[from] Tx2Refusal),
    #[error(
        "cutover completion of run {0}: COMMIT is unanswered and may have landed; read its status"
    )]
    Uncertain(Uuid),
}

/// The exact run, as [`status`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(test, allow(dead_code, reason = "8m-6's status read reads it"))]
pub(crate) enum RunStatus {
    Absent,
    Pending,
    /// Complete, its activation basis certified and its account bound to it.
    Complete,
    Abandoned(String),
}

/// Step 4's row.
#[derive(Debug, sqlx::FromRow)]
struct Fresh {
    state: Option<String>,
    version: Option<i64>,
    events: Json<Vec<Existing>>,
    receipts: Json<Vec<Receipt>>,
    same: bool,
    written: bool,
    anchor_id: Option<Uuid>,
    no_discrepancy: bool,
    unbound: bool,
    scoped: bool,
    c7: bool,
    fresh_month: bool,
}

/// How an attempt ended short of its `COMMIT`'s success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    /// Nothing landed; the run is abandoned with this reason.
    Refused(AbandonReason),
    /// The run is no longer pending; nothing landed, nothing to abandon.
    Ended,
    /// `COMMIT` sent and unanswered: it may have landed.
    Uncertain,
}

impl From<ObservationRefusal> for AbandonReason {
    /// 8m-5a's reasons (`ObservationRefusal::abandon_reason`), typed.
    fn from(refusal: ObservationRefusal) -> Self {
        use ObservationRefusal as R;
        match refusal {
            R::Read | R::Partial | R::Uid | R::Quote | R::Base => Self::ObservationFailed,
            R::Total | R::Disagree => Self::ObservationsDisagree,
            R::Clock | R::Stale | R::Spacing => Self::ClockInvalid,
        }
    }
}

/// O1, O2 and the completion of the run tx2 left at `tx2` (8m-4's direct
/// continuation or its resume at `Done`), the run re-read durably first.
#[cfg_attr(test, allow(dead_code, reason = "8m-6's certificate task calls it"))]
pub(crate) async fn complete(
    ctx: Tx2Context<'_>,
    input: CompletionInput<'_>,
    tx2: Tx2Done,
    venue: &impl ObservationVenue,
) -> Result<Completed, CompletionRefusal> {
    let run = pending_run(ctx, tx2).await?;
    let observations = match observe_both(venue, &expected(&run, &input)).await {
        Ok(observations) => observations,
        Err(refusal) => return Err(settle(ctx.pool, run.cutover_id, refusal.into()).await.into()),
    };
    enter(ctx, input, &run, &observations, venue).await
}

/// One completion attempt of `run` with `observations`: matched against the
/// run again, O2 judged again, then the transaction within its deadline. A
/// refusal abandons the run; an unanswered `COMMIT` does not.
async fn enter(
    ctx: Tx2Context<'_>,
    input: CompletionInput<'_>,
    run: &StoredRun,
    observations: &Observations,
    venue: &impl ObservationVenue,
) -> Result<Completed, CompletionRefusal> {
    let checked = matches(run, input.epoch, observations)
        .and_then(|()| observations.o2.still_holds(venue).map_err(AbandonReason::from));
    if let Err(reason) = checked {
        return Err(settle(ctx.pool, run.cutover_id, reason).await.into());
    }
    let committing = AtomicBool::new(false);
    let attempt = transaction(ctx, input, run, observations, venue, &committing);
    let reason = match bounded_by(COMPLETION_BOUND, &committing, attempt).await {
        Ok(Ok(completed)) => return Ok(completed),
        Ok(Err(Expired::Committing)) | Err(Attempt::Uncertain) => {
            return Err(CompletionRefusal::Uncertain(run.cutover_id))
        },
        Err(Attempt::Ended) => return Err(Tx2Refusal::RunEnded(run.cutover_id).into()),
        Ok(Err(Expired::Before)) => AbandonReason::Timeout,
        Err(Attempt::Refused(reason)) => reason,
    };
    Err(settle(ctx.pool, run.cutover_id, reason).await.into())
}

/// The exact run's state (one bounded statement): how a caller resolves an
/// unanswered completion `COMMIT`, or reads a completed run later.
#[cfg_attr(test, allow(dead_code, reason = "8m-6's status read calls it"))]
pub(crate) async fn status(
    pool: &PgPool,
    tenant: Uuid,
    venue: &str,
    cutover_id: Uuid,
) -> Result<RunStatus, Tx2Refusal> {
    let read = async {
        let mut held = LedgerConnection::new(pool.acquire().await?);
        let row: Option<(String, Option<String>, bool)> = sqlx::query_as(STATUS)
            .bind(cutover_id)
            .bind(tenant)
            .bind(venue)
            .fetch_optional(held.connection())
            .instrument(io(1))
            .await?;
        held.finished = true;
        Ok(row)
    };
    let Some((state, reason, exact)) =
        bounded("status read", &AtomicBool::new(false), read).await?
    else {
        return Ok(RunStatus::Absent);
    };
    match (state.as_str(), exact) {
        ("pending", _) => Ok(RunStatus::Pending),
        ("complete", true) => Ok(RunStatus::Complete),
        ("abandoned", _) => Ok(RunStatus::Abandoned(reason.unwrap_or_default())),
        _ => Err(Tx2Refusal::UnreadableRun(format!("run {cutover_id} is {state}, not exactly"))),
    }
}

/// The venue's pending run, which must be `tx2`'s run at its version.
async fn pending_run(ctx: Tx2Context<'_>, tx2: Tx2Done) -> Result<StoredRun, Tx2Refusal> {
    let (tenant, venue) = (ctx.accounting.tenant_id, ctx.accounting.venue.as_str());
    let read = async {
        let mut held = LedgerConnection::new(ctx.pool.acquire().await?);
        let run = read_pending(held.connection(), tenant, venue).await?;
        held.finished = true;
        Ok(run)
    };
    let run = bounded("pending read", &AtomicBool::new(false), read)
        .await?
        .ok_or(Tx2Refusal::NoPendingRun)?;
    if run.cutover_id != tx2.cutover_id {
        return Err(Tx2Refusal::OtherRun(run.cutover_id));
    }
    if done(&run)? != tx2 {
        return Err(Tx2Refusal::UnreadableRun(format!(
            "run {} is not at version {}",
            run.cutover_id, tx2.version
        )));
    }
    Ok(run)
}

/// What every observation must show, from the stored run: its uid and quote
/// total, this process's epoch.
fn expected<'a>(run: &'a StoredRun, input: &CompletionInput<'a>) -> Expected<'a> {
    Expected {
        uid: &run.uid,
        quote_total: run.quote_total,
        epoch: input.epoch,
        pair: input.symbol,
    }
}

/// `observations` are still this run's in this process, whoever qualified
/// them and however often the attempt is retried: both of `epoch`, both
/// receipts showing the run's uid, both totals within 0.01 of the run's.
fn matches(run: &StoredRun, epoch: Uuid, observations: &Observations) -> Result<(), AbandonReason> {
    for observation in [&observations.o1, &observations.o2] {
        if observation.epoch_id != epoch {
            return Err(AbandonReason::ClockInvalid);
        }
        if observation.uid() != run.uid.as_str() {
            return Err(AbandonReason::ObservationFailed);
        }
        let off = observation.quote_total.checked_sub(run.quote_total);
        if off.is_none_or(|off| off.abs() > TOLERANCE) {
            return Err(AbandonReason::ObservationsDisagree);
        }
    }
    Ok(())
}

/// Steps 1-7 on a connection this attempt owns. Any `Err` before `COMMIT`
/// drops the transaction and retires its connection raw.
async fn transaction(
    ctx: Tx2Context<'_>,
    input: CompletionInput<'_>,
    run: &StoredRun,
    observations: &Observations,
    venue_reads: &impl ObservationVenue,
    committing: &AtomicBool,
) -> Result<Completed, Attempt> {
    let accounting = ctx.accounting;
    let (tenant, venue) = (accounting.tenant_id, accounting.venue.as_str());
    let refused = |error: sqlx::Error| Attempt::Refused(reason_of(&error));
    let (Some(from), Some(version)) = (run.v1.checked_add(2), run.v1.checked_add(3)) else {
        return Err(Attempt::Refused(AbandonReason::CheckFailed));
    };
    let rebuilt = rebuild(tenant, run).map_err(|_| Attempt::Refused(AbandonReason::CheckFailed))?;
    let mut held = LedgerConnection::new(ctx.pool.acquire().await.map_err(refused)?);
    let mut tx = held
        .connection()
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .instrument(io(2))
        .await
        .map_err(refused)?;
    sqlx::query(BOUNDS).execute(&mut *tx).instrument(io(1)).await.map_err(refused)?;
    let key = exclude(&mut tx).await.map_err(refused)?;
    match accounting.advance_from(&mut tx, key.participating(), from).await {
        Ok(_) => {},
        Err(AccountingRefusal::Database(error)) => return Err(refused(error)),
        Err(refusal) => return Err(Attempt::Refused(accounting_reason(&refusal))),
    }
    let fresh: Fresh = sqlx::query_as(FRESH)
        .bind(tenant)
        .bind(venue)
        .bind(input.gate_generation & i64::from(u32::MAX))
        .bind(run.cutover_id)
        .bind(&rebuilt.stream_key)
        .bind(input.epoch)
        .bind(&accounting.account_scope)
        .bind(&run.uid)
        .fetch_one(&mut *tx)
        .instrument(io(1))
        .await
        .map_err(refused)?;
    let anchor_id = verdict(run, &rebuilt, fresh)?;
    if ctx.streams.any_suspended() {
        return Err(Attempt::Refused(AbandonReason::CheckFailed));
    }
    ctx.journal
        .gate()
        .certificate_unmoved(input.gate_generation)
        .map_err(|refusal| Attempt::Refused(gate_reason(refusal)))?;
    // A lock or a database read may have invalidated the second receipt
    // since entry. This check is synchronous and sends no venue request.
    observations
        .o2
        .still_holds(venue_reads)
        .map_err(|refusal| Attempt::Refused(refusal.into()))?;
    let scope = Scope {
        tenant_id: tenant,
        venue_id: venue,
        account_scope: &accounting.account_scope,
        cutover_id: run.cutover_id,
        uid: &run.uid,
        anchor_id,
    };
    match write_completion(&mut tx, key.participating(), &scope, observations).await {
        Ok(()) => {},
        Err(CompletionWriteError::Database(error)) => return Err(refused(error)),
        Err(CompletionWriteError::Counts { .. }) => {
            return Err(Attempt::Refused(AbandonReason::CheckFailed))
        },
    }
    committing.store(true, Ordering::Relaxed);
    tx.commit().instrument(io(3)).await.map_err(|error| {
        if commit_rejected(&error) {
            refused(error)
        } else {
            Attempt::Uncertain
        }
    })?;
    held.finished = true;
    robson_exec::crash_point!(CUTOVER_AFTER_COMPLETE);
    Ok(Completed { cutover_id: run.cutover_id, version })
}

/// Step 4's row judged: the run's anchor, or the attempt's end. The run must
/// still be pending in its month at its scope, at v₁ + 3 with its exact
/// recalibration and receipt (`Done` as of v₁ + 2), its generation the
/// expected one, its rows tx2b's, no discrepancy open, no account bound at
/// its scope and C7 clean.
fn verdict(run: &StoredRun, rebuilt: &Rebuilt, fresh: Fresh) -> Result<Uuid, Attempt> {
    use AbandonReason as A;
    let refuse = |reason| Err(Attempt::Refused(reason));
    if fresh.state.as_deref() != Some("pending") {
        return Err(Attempt::Ended);
    }
    if !fresh.fresh_month {
        return refuse(A::MonthChanged);
    }
    if !fresh.scoped {
        return refuse(A::CheckFailed);
    }
    let tx2 = run.v1.checked_add(2);
    if fresh.version.is_none() || fresh.version != tx2.and_then(|v| v.checked_add(1)) {
        return refuse(A::VersionMismatch);
    }
    match classify(run.cutover_id, run.v1, tx2, &fresh.events, &fresh.receipts, rebuilt) {
        Ok(Stage::Done) => {},
        Ok(_) => return refuse(A::VersionMismatch),
        Err(reason) => return refuse(reason),
    }
    if !fresh.same {
        return refuse(A::GenerationChanged);
    }
    let Some(anchor_id) = fresh.anchor_id.filter(|_| fresh.written) else {
        return refuse(A::CheckFailed);
    };
    if !fresh.no_discrepancy {
        return refuse(A::DiscrepancyOpen);
    }
    if !fresh.unbound || !fresh.c7 {
        return refuse(A::CheckFailed);
    }
    Ok(anchor_id)
}

/// A conditional bump's refusal: another writer's bump (or no row) is a
/// moved version, a stale order-set generation a moved generation.
fn accounting_reason(refusal: &AccountingRefusal) -> AbandonReason {
    match refusal {
        AccountingRefusal::VersionMoved | AccountingRefusal::NoAccountingRow => {
            AbandonReason::VersionMismatch
        },
        AccountingRefusal::StaleGeneration => AbandonReason::GenerationChanged,
        AccountingRefusal::Binding | AccountingRefusal::Database(_) => AbandonReason::CheckFailed,
    }
}

/// The gate's refusal: a moved generation is G6's; anything else C7's.
fn gate_reason(refusal: CertificateGateRefusal) -> AbandonReason {
    match refusal {
        CertificateGateRefusal::Moved => AbandonReason::GenerationChanged,
        CertificateGateRefusal::Latched
        | CertificateGateRefusal::Incident
        | CertificateGateRefusal::Pending => AbandonReason::CheckFailed,
    }
}

/// A failed statement's reason: an expired wait or statement (the key's
/// `lock_timeout`, `statement_timeout`, the idle bound) or the pool's
/// acquisition is `timeout`; any other failure `check_failed`.
fn reason_of(error: &sqlx::Error) -> AbandonReason {
    let expired = match error {
        sqlx::Error::PoolTimedOut => true,
        sqlx::Error::Database(database) => {
            matches!(database.code().as_deref(), Some("55P03" | "57014" | "25P03"))
        },
        _ => false,
    };
    if expired {
        AbandonReason::Timeout
    } else {
        AbandonReason::CheckFailed
    }
}

#[cfg(test)]
#[path = "completion_tests.rs"]
mod tests;

#[cfg(all(test, feature = "postgres"))]
#[path = "completion_pg_tests.rs"]
mod pg_tests;

#[cfg(all(test, feature = "crash-points"))]
pub(in crate::cutover_tx) use pg_tests::complete_at_armed_crash_point;
