//! The cutover certificate's tx2, its resume and its abandonment (ADR-0056
//! step 8m-4; 8m PLAN-r4 §6.3 steps 5-8, §6.5, §7.2).
//!
//! Everything here is rebuilt from the run tx1 stored, read durably by
//! [`read_pending`]: the recalibration `CapitalBaseRecalibrated{previous,
//! basis, quote_total, carried_risk 0, "spot_cutover_basis",
//! "spot_cutover:<id>:<report_hash>"}` stamped with tx1's `created_at`, on the
//! run month's system stream, under the run's command id. So a resume rebuilds
//! the identical payload and idempotency key, and an event under the command
//! id is reused only when it is that envelope (type and payload); any other
//! abandons the run (`check_failed`), and an idempotency record naming no such
//! event is never reused.
//!
//! - **tx2a** (9 statements), under the month stream's lock and never on a
//!   suspended stream: `BEGIN`, the bounds, the certificate key's try-lock
//!   (refused while completion holds or waits for it, nothing written), the
//!   guard (run pending, the venue's version at v₁, the stream's events under
//!   the command id, no receipt of the run, the live UTC month the run's), the
//!   append (4) only when there is none, `COMMIT`. Crash point
//!   `CUTOVER_AFTER_TX2_APPEND`.
//! - **Its apply** (8, + the CAS when a generation is installed; 8m-4 PLAN-r2
//!   split C): `BEGIN`, the bounds, the exact event (its UUID, tenant, stream
//!   and command id), the key, the conditional bump from v₁, the projector's
//!   recalibration statement on this transaction, the receipt, `COMMIT`: v₁ + 1
//!   and the receipt land together or not at all. The receipt is the
//!   `projection_checkpoints` row `spot-cutover-apply:<run>:<event>` at the
//!   event's tenant, stream and seq; this module is its one writer and only
//!   inserts it, in the live UTC month of the run. A definite failure suspends
//!   the system stream as every append path does (the next resume then fails C7
//!   and abandons); an unanswered `COMMIT` suspends nothing.
//! - **tx2b** (7, + the CAS): `BEGIN`, the bounds, the key, the conditional
//!   bump from v₁ + 1, one statement guarding the run pending at the
//!   recalibrated base, with its exact receipt, in the live UTC month, and
//!   inserting the cutover anchor (`as_of` NULL) and the pending activation
//!   basis, a re-read of both, `COMMIT`: v₁ + 2. Crash point
//!   `CUTOVER_AFTER_TX2`. No certificate is completed here (8m-5).
//! - **Resume** (8, + 1 at v₁ + 2), one `REPEATABLE READ, READ ONLY` snapshot:
//!   the run, the report's database part, the generation, the guard's read and
//!   the expected-generation comparison. The report must pass with the stored
//!   uid, month and quote total; the observed version, the recalibration's
//!   presence and its receipt give the stage (§6.5's table): v₁ + 1 and v₁ + 2
//!   need the run's receipt of its exact event, so another writer's bump never
//!   stands in for the apply, even when it leaves G2-G7 unchanged (a zero
//!   basis). The generation must equal the run's as that stage leaves it, and
//!   the last statement must still see the run's UTC month. Any difference
//!   abandons.
//! - **Abandonment** (4): `BEGIN`, the bounds, the run ended `abandoned` if
//!   pending, `COMMIT`. It writes only the run, so it takes no key and bumps no
//!   version; the anchor keeps `as_of` NULL and the activation stays pending
//!   (ZB test 9).
//!
//! Each transaction runs within [`TX2_BOUND`] on a connection it owns: a
//! refusal before `COMMIT` drops it raw with nothing written; an unanswered
//! `COMMIT` is `Uncertain`, and the next resume reads the version. Single
//! flight is the certificate task's (8m-6); nothing in production calls this
//! before it. O1, O2 and the exclusive completion (8m-5b) are [`completion`]'s,
//! on this module's run state and SQL fragments.
use std::{
    future::Future,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use chrono::{DateTime, Datelike as _, NaiveDate, Utc};
use robson_domain::Symbol;
use robson_eventlog::{
    append::append_event_tx_in_utc_month,
    certificate::{participate, try_participate},
    ActorType, EventEnvelope, EventLogError,
};
use robson_exec::order_journal::OrderJournal;
use robson_projector::apply::apply_capital_base_recalibration_participating;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use sqlx::{types::Json, Connection as _, PgConnection, PgExecutor, PgPool};
use tracing::Instrument as _;
use uuid::Uuid;

use super::{commit_rejected, io, run_command_id, GENERATION};
use crate::{
    balance_accounting::{AccountingRefusal, BalanceAccounting, BOUNDS},
    cutover_report::{self, RuntimeFacts, VenueFacts},
    event_streams::{EventStreams, MONTH_STREAM_PREFIX},
    ledger_connection::LedgerConnection,
};

/// The outer bound of each transaction here, as tx1's.
const TX2_BOUND: Duration = Duration::from_secs(2);
/// The resume's snapshot: it only reads.
const READ: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";
/// The recalibration's machine-readable reason (PLAN-r4 §6.3 step 5).
const REASON: &str = "spot_cutover_basis";

/// The venue's pending run, with what tx2 rebuilds from.
const PENDING_RUN: &str =
    "SELECT cutover_id, month, uid, report_hash, v1, previous_basis, quote_total, basis,
        command_id, epoch_id, created_at
    FROM public.venue_cutovers WHERE tenant_id = $1 AND venue_id = $2 AND state = 'pending'";

/// The apply receipt's namespace in `projection_checkpoints` (8m-4 PLAN-r2
/// option A): `spot-cutover-apply:<cutover_id>:<event_id>`, at the event's
/// tenant, stream and seq. The projection worker's cursor is another name.
macro_rules! receipt_prefix {
    () => {
        "spot-cutover-apply:"
    };
}

/// The live UTC month, from `clock_timestamp()` (never the transaction's
/// `now()`), equal to run `c`'s stored month.
macro_rules! fresh_month {
    () => {
        "(EXTRACT(YEAR FROM c.month), EXTRACT(MONTH FROM c.month)) = (SELECT EXTRACT(YEAR FROM clock.t), \
         EXTRACT(MONTH FROM clock.t) FROM (SELECT pg_catalog.clock_timestamp() AT TIME ZONE 'UTC' AS t) clock)"
    };
}

/// The events of tenant `$tenant`'s stream `$stream` under command id
/// `$command`, in seq order, as [`Existing`]s: tx2a's guard's and
/// completion's fresh read's (8m-5b).
macro_rules! command_events {
    ($tenant:literal, $stream:literal, $command:literal) => {
        concat!(
            "(SELECT COALESCE(jsonb_agg(jsonb_build_object('event_id', e.event_id, 'event_type', e.event_type,
            'payload', e.payload, 'seq', e.seq) ORDER BY e.seq), '[]'::JSONB)
        FROM public.event_log e WHERE e.tenant_id = ",
            $tenant,
            " AND e.stream_key = ",
            $stream,
            " AND e.command_id = ",
            $command,
            ")"
        )
    };
}

/// Tenant `$tenant`'s apply receipts of run `$run`, as [`Receipt`]s: tx2a's
/// guard's and completion's fresh read's (8m-5b).
macro_rules! run_receipts {
    ($run:literal, $tenant:literal) => {
        concat!(
            "(SELECT COALESCE(jsonb_agg(jsonb_build_object('projection_name', p.projection_name,
            'stream_key', p.stream_key, 'last_seq', p.last_seq) ORDER BY p.projection_name), '[]'::JSONB)
        FROM public.projection_checkpoints p
        WHERE p.tenant_id = ",
            $tenant,
            " AND starts_with(p.projection_name, '",
            receipt_prefix!(),
            "' || ",
            $run,
            "::UUID::TEXT || ':'))"
        )
    };
}

/// tx2a's guard, read only: run $1's state, the venue's version, the events
/// of stream $4 under command id $5 in seq order, the tenant's apply receipts
/// of run $1, and whether the live UTC month is still the run's.
const GUARD: &str = concat!(
    "SELECT (SELECT state FROM public.venue_cutovers WHERE cutover_id = $1),
    (SELECT version FROM public.accounting_state WHERE tenant_id = $2 AND venue_id = $3),
    ",
    command_events!("$2", "$4", "$5"),
    ",
    ",
    run_receipts!("$1", "$2"),
    ",
    COALESCE((SELECT ",
    fresh_month!(),
    " FROM public.venue_cutovers c WHERE c.cutover_id = $1), FALSE)"
);

/// The apply's exact event: event $1's stored envelope, only as the run's
/// recalibration on tenant $2, stream $3 and command id $4.
const ENVELOPE: &str = "SELECT event_id, tenant_id, stream_key, seq, event_type, payload, \
    payload_schema_version, occurred_at, ingested_at, idempotency_key, trace_id, causation_id, \
    command_id, workflow_id, actor_type, actor_id, prev_hash, hash FROM public.event_log \
    WHERE event_id = $1 AND tenant_id = $2 AND stream_key = $3 AND command_id = $4 \
    AND event_type = 'capital_base_recalibrated'";

/// The apply's last statement, after its recalibration: run $1 pending in
/// the live UTC month and event $2 its command's at tenant $3, stream $4 and
/// seq $5, then the receipt inserted at exactly those. Never updated: a second
/// receipt of the event is a key violation. The run's state, whether the
/// month is fresh, and the receipts inserted.
const RECEIPT: &str = concat!(
    "WITH c AS (SELECT cutover_id, tenant_id, command_id, month, state FROM public.venue_cutovers
        WHERE cutover_id = $1),
    exact AS (
        SELECT e.tenant_id, e.stream_key, e.seq FROM c JOIN public.event_log e
            ON (e.event_id, e.tenant_id, e.stream_key, e.seq, e.command_id) = ($2, $3, $4, $5, c.command_id)
                AND e.tenant_id = c.tenant_id
        WHERE c.state = 'pending' AND ",
    fresh_month!(),
    "),
    receipt AS (
        INSERT INTO public.projection_checkpoints (projection_name, tenant_id, stream_key, last_seq, updated_at)
        SELECT '",
    receipt_prefix!(),
    "' || $1::UUID::TEXT || ':' || $2::UUID::TEXT, tenant_id, stream_key, seq, now() FROM exact
        RETURNING 1)
    SELECT (SELECT state FROM c), COALESCE((SELECT ",
    fresh_month!(),
    " FROM c), FALSE), (SELECT count(*) FROM receipt)"
);

/// tx2b's one write statement: run $1 pending in the live UTC month, its
/// apply receipt naming its exact event on stream $3, and its month's base at
/// the basis; then the cutover anchor $2 at the quote total with no
/// observation and the pending activation basis, each only once per run. Its
/// run's state, whether the guard held, whether the month was fresh, whether
/// the receipt was there, and the rows each insert added. One literal, as
/// the source guard reads a writer's SQL; its month and receipt fragments are
/// `fresh_month!`'s and `receipt_prefix!`'s (`tx2_tests.rs`).
const ANCHOR_AND_ACTIVATION: &str = "WITH fresh AS (
        SELECT 1 FROM public.venue_cutovers c WHERE c.cutover_id = $1
            AND (EXTRACT(YEAR FROM c.month), EXTRACT(MONTH FROM c.month)) = (SELECT EXTRACT(YEAR FROM clock.t), EXTRACT(MONTH FROM clock.t) FROM (SELECT pg_catalog.clock_timestamp() AT TIME ZONE 'UTC' AS t) clock)),
    events AS (
        SELECT e.event_id, e.tenant_id, e.stream_key, e.seq, e.event_type, e.payload
        FROM public.venue_cutovers c JOIN public.event_log e
            ON e.tenant_id = c.tenant_id AND e.stream_key = $3 AND e.command_id = c.command_id
        WHERE c.cutover_id = $1),
    receipts AS (
        SELECT p.projection_name, p.tenant_id, p.stream_key, p.last_seq
        FROM public.venue_cutovers c JOIN public.projection_checkpoints p
            ON p.tenant_id = c.tenant_id
            AND starts_with(p.projection_name, 'spot-cutover-apply:' || c.cutover_id::TEXT || ':')
        WHERE c.cutover_id = $1),
    witnessed AS (
        SELECT 1 FROM events e JOIN receipts p
            ON p.projection_name = 'spot-cutover-apply:' || $1::UUID::TEXT || ':' || e.event_id::TEXT
            AND (p.tenant_id, p.stream_key, p.last_seq) = (e.tenant_id, e.stream_key, e.seq)
        WHERE (SELECT count(*) FROM events) = 1 AND (SELECT count(*) FROM receipts) = 1
            AND e.event_type = 'capital_base_recalibrated' AND e.payload = $4::JSONB),
    run AS (
        SELECT c.tenant_id, c.venue_id, c.cutover_id, c.month, c.previous_basis, c.quote_total, c.basis
        FROM public.venue_cutovers c JOIN public.monthly_state s
            ON (s.year, s.month) = (EXTRACT(YEAR FROM c.month)::SMALLINT, EXTRACT(MONTH FROM c.month)::SMALLINT)
        WHERE c.cutover_id = $1 AND c.state = 'pending' AND s.capital_base = c.basis
            AND EXISTS (SELECT 1 FROM fresh) AND EXISTS (SELECT 1 FROM witnessed)),
    anchor AS (
        INSERT INTO public.cash_anchors (anchor_id, tenant_id, venue_id, kind, cutover_id, quote)
        SELECT $2::UUID, tenant_id, venue_id, 'cutover', cutover_id, quote_total FROM run
        ON CONFLICT (tenant_id, venue_id, cutover_id) DO NOTHING RETURNING 1),
    activation AS (
        INSERT INTO public.activation_bases (tenant_id, venue_id, cutover_id, month, previous_basis,
            quote_total, basis, state, created_at)
        SELECT tenant_id, venue_id, cutover_id, month, previous_basis, quote_total, basis, 'pending', now()
        FROM run
        ON CONFLICT (tenant_id, venue_id, cutover_id) DO NOTHING RETURNING 1)
    SELECT (SELECT state FROM public.venue_cutovers WHERE cutover_id = $1), (SELECT count(*) FROM run) = 1,
        EXISTS (SELECT 1 FROM fresh), EXISTS (SELECT 1 FROM witnessed),
        (SELECT count(*) FROM anchor), (SELECT count(*) FROM activation)";

/// Whether run `c`'s anchor and activation basis are as tx2b writes them:
/// the amounts as the run's, compared as text, with no observation and
/// pending. [`ROWS`]'s and completion's fresh read's (8m-5b).
macro_rules! tx2_rows {
    () => {
        "EXISTS (SELECT 1 FROM public.cash_anchors a
            WHERE (a.tenant_id, a.venue_id, a.cutover_id) = (c.tenant_id, c.venue_id, c.cutover_id)
                AND a.kind = 'cutover' AND a.quote::TEXT = c.quote_total::TEXT AND a.as_of IS NULL)
        AND EXISTS (SELECT 1 FROM public.activation_bases b
            WHERE (b.tenant_id, b.venue_id, b.cutover_id) = (c.tenant_id, c.venue_id, c.cutover_id)
                AND b.state = 'pending' AND b.as_of IS NULL AND b.month = c.month
                AND b.previous_basis::TEXT = c.previous_basis::TEXT
                AND b.quote_total::TEXT = c.quote_total::TEXT AND b.basis::TEXT = c.basis::TEXT)"
    };
}

/// Run $1's anchor and activation basis as tx2b writes them (`tx2_rows!`);
/// then whether the live UTC month is still the run's (a resumed `Done`'s
/// last check).
const ROWS: &str = concat!(
    "SELECT ",
    tx2_rows!(),
    ",
        COALESCE(",
    fresh_month!(),
    ", FALSE)
    FROM public.venue_cutovers c WHERE c.cutover_id = $1"
);

/// The guard's row: the run's state, the venue's version, the events under
/// the command id, the run's receipts, and whether the month is fresh.
type Guarded = (Option<String>, Option<i64>, Json<Vec<Existing>>, Json<Vec<Receipt>>, bool);

/// Run `r`'s stored generation as a stage leaves it: G1 at v₁ + `$bumps`,
/// G4 one more when `$appended`, G2's base at the basis and its carried risk
/// 0 when `$applied`; [`STAGE`]'s and completion's fresh read's (8m-5b).
macro_rules! expected_generation {
    ($bumps:literal, $appended:literal, $applied:literal) => {
        concat!(
            "r.generation
            || jsonb_build_object('g1', (r.generation -> 'g1') || jsonb_build_object('version', r.v1 + ",
            $bumps,
            "))
            || CASE WHEN ",
            $appended,
            " THEN jsonb_build_object('g4', (r.generation ->> 'g4')::BIGINT + 1)
                    ELSE '{}'::JSONB END
            || CASE WHEN ",
            $applied,
            " THEN jsonb_build_object('g2', (r.generation -> 'g2')
                        || jsonb_build_object('capital_base', r.basis, 'carried_risk', 0))
                    ELSE '{}'::JSONB END"
        )
    };
}

/// The expected generation `e.doc` equal to the fresh one `f.doc`: G6's
/// durable part always, its gate counter equal when `$same_epoch`, else
/// zero (§6.11.3); [`STAGE`]'s and completion's fresh read's (8m-5b).
macro_rules! same_generation {
    ($same_epoch:literal) => {
        concat!(
            "(e.doc - 'g6') = (f.doc - 'g6')
            AND ((e.doc -> 'g6') - 'gate_counter') = ((f.doc -> 'g6') - 'gate_counter')
            AND CASE WHEN ",
            $same_epoch,
            " THEN (e.doc -> 'g6' -> 'gate_counter') = (f.doc -> 'g6' -> 'gate_counter')
                     ELSE (f.doc -> 'g6' ->> 'gate_counter')::BIGINT = 0 END"
        )
    };
}

/// The fresh generation $2 against run $1's as a stage of tx2 leaves it
/// (§6.5): G1 at v₁ + $3; G4 one more once the recalibration is appended
/// ($4); G2's base at the basis and its carried risk 0 once it is applied
/// ($5); everything else equal. G6's durable part always; its gate counter
/// equal within the run's process ($6), else zero (§6.11.3). Then whether the
/// live UTC month is still the run's: the last check of a resume short of
/// `Done` (8m-4 PLAN-r2, month validation).
const STAGE: &str = concat!(
    "WITH r AS (SELECT generation, v1, basis FROM public.venue_cutovers WHERE cutover_id = $1),
    e AS (SELECT ",
    expected_generation!("$3::BIGINT", "$4::BOOLEAN", "$5::BOOLEAN"),
    " AS doc
        FROM r),
    f AS (SELECT $2::JSONB AS doc)
    SELECT COALESCE((SELECT ",
    same_generation!("$6::BOOLEAN"),
    "
        FROM e, f), FALSE),
        COALESCE((SELECT ",
    fresh_month!(),
    " FROM public.venue_cutovers c WHERE c.cutover_id = $1), FALSE)"
);

/// A pending run ended, with its reason, once.
const ABANDON: &str = "UPDATE public.venue_cutovers SET state = 'abandoned', abandoned_at = now(),
        abandon_reason = $2
    WHERE cutover_id = $1 AND state = 'pending'";

/// What tx2 and its resume run with: the daemon's pool, balance context,
/// stream registry and journal (whose retry set records a suspension).
#[derive(Clone, Copy)]
pub(crate) struct Tx2Context<'a> {
    pub pool: &'a PgPool,
    pub accounting: &'a BalanceAccounting,
    pub streams: &'a EventStreams,
    pub journal: &'a OrderJournal,
}

/// What a resume revalidates with: the process epoch and gate counter, and
/// the venue and process evidence evaluated now.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ResumeInput<'a> {
    pub epoch: Uuid,
    pub symbol: &'a Symbol,
    pub venue: &'a VenueFacts,
    pub runtime: RuntimeFacts,
    pub gate_generation: i64,
}

/// The pending run as tx1 stored it.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub(crate) struct StoredRun {
    pub cutover_id: Uuid,
    pub month: NaiveDate,
    pub uid: String,
    pub report_hash: String,
    pub v1: i64,
    pub previous_basis: Decimal,
    pub quote_total: Decimal,
    pub basis: Decimal,
    pub command_id: Uuid,
    pub epoch_id: Uuid,
    pub created_at: DateTime<Utc>,
}

/// tx2 done: the run's anchor and pending activation basis are written at
/// `version` (v₁ + 2), which completion's conditional bump starts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tx2Done {
    pub cutover_id: Uuid,
    pub version: i64,
}

/// Where a run stands, by the observed version and the recalibration's
/// presence (§6.5's table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    /// v₁, no recalibration: tx2a appends it, then the apply and tx2b.
    Append,
    /// v₁, the recalibration stored: tx2a reuses it, then the apply and tx2b.
    Apply,
    /// v₁ + 1, applied: tx2b.
    Anchor,
    /// v₁ + 2: tx2 complete; O1, O2 and completion follow (8m-5).
    Done,
}

impl Stage {
    /// Bumps since tx1, whether the recalibration is appended, and whether
    /// it is applied: what the expected generation differs by.
    fn deltas(self) -> (i64, bool, bool) {
        match self {
            Self::Append => (0, false, false),
            Self::Apply => (0, true, false),
            Self::Anchor => (1, true, true),
            Self::Done => (2, true, true),
        }
    }
}

/// The reasons this module and completion (8m-5b) end a run with (migration
/// 55's CHECK).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AbandonReason {
    CheckFailed,
    ReportChanged,
    GenerationChanged,
    MonthChanged,
    VersionMismatch,
    Operator,
    /// O1 or O2 unread, partial, of another uid, or holding the base asset.
    ObservationFailed,
    /// A total more than 0.01 from the run's, or from the other observation's.
    ObservationsDisagree,
    /// Clock evidence invalid, stale, or O1 and O2 under 5 s apart.
    ClockInvalid,
    /// A cash discrepancy of the venue is open at completion.
    DiscrepancyOpen,
    /// Completion's key wait, a statement or its client deadline expired.
    Timeout,
}

impl AbandonReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::CheckFailed => "check_failed",
            Self::ReportChanged => "report_changed",
            Self::GenerationChanged => "generation_changed",
            Self::MonthChanged => "month_changed",
            Self::VersionMismatch => "version_mismatch",
            Self::Operator => "operator",
            Self::ObservationFailed => "observation_failed",
            Self::ObservationsDisagree => "observations_disagree",
            Self::ClockInvalid => "clock_invalid",
            Self::DiscrepancyOpen => "discrepancy_open",
            Self::Timeout => "timeout",
        }
    }
}

impl std::fmt::Display for AbandonReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Tx2Refusal {
    #[error("cutover tx2: the venue has no pending run")]
    NoPendingRun,
    #[error("cutover tx2: the venue's pending run is {0}, not the one named")]
    OtherRun(Uuid),
    #[error("cutover tx2: run {0} is no longer pending")]
    RunEnded(Uuid),
    #[error("cutover tx2: the stored run is unusable: {0}")]
    UnreadableRun(String),
    #[error("cutover tx2a: the venue's version is {0:?}, not v1; nothing written")]
    Moved(Option<i64>),
    #[error("cutover tx2: {0} is suspended; nothing written")]
    Suspended(String),
    #[error("cutover tx2a: the certificate is completing; nothing written")]
    CertificateInProgress,
    #[error(
        "cutover tx2a: idempotency record of event {0} is no event of the run; nothing reused"
    )]
    UnknownAppend(Uuid),
    #[error("cutover tx2a: the append failed, nothing landed: {0}")]
    Append(String),
    #[error("cutover tx2: the recalibration's apply failed and its stream is suspended: {0}")]
    ApplyFailed(String),
    #[error("cutover tx2b: accounting refused, nothing landed: {0}")]
    Accounting(AccountingRefusal),
    #[error("cutover run abandoned ({0})")]
    Abandoned(AbandonReason),
    #[error("cutover run: abandoning it ({0}) failed: {1}")]
    AbandonFailed(AbandonReason, Box<Tx2Refusal>),
    #[error("cutover tx2 failed, nothing landed: {0}")]
    Database(#[from] sqlx::Error),
    #[error("cutover {0} exceeded its 2 s bound before COMMIT, nothing landed")]
    Timeout(&'static str),
    #[error("cutover {0}'s COMMIT is unanswered and may have landed; resume reads the version")]
    Uncertain(&'static str),
}

/// The venue's pending run, one statement on `executor` (the pool, or a
/// resume's snapshot); `None` when no run is pending.
pub(crate) async fn read_pending(
    executor: impl PgExecutor<'_>,
    tenant: Uuid,
    venue: &str,
) -> Result<Option<StoredRun>, sqlx::Error> {
    sqlx::query_as::<_, StoredRun>(PENDING_RUN)
        .bind(tenant)
        .bind(venue)
        .fetch_optional(executor)
        .instrument(io(1))
        .await
}

/// The recalibration of a run, rebuilt from its stored row only.
#[derive(Debug, Clone)]
pub(crate) struct Rebuilt {
    pub stream_key: String,
    pub event_type: &'static str,
    pub payload: Value,
    pub event: robson_eventlog::Event,
}

/// Rebuild run's recalibration, refusing a run whose command id is not its
/// own mapping.
pub(crate) fn rebuild(tenant: Uuid, run: &StoredRun) -> Result<Rebuilt, Tx2Refusal> {
    if run.command_id != run_command_id(run.cutover_id) {
        return Err(Tx2Refusal::UnreadableRun(format!(
            "command id {} is not run {}'s",
            run.command_id, run.cutover_id
        )));
    }
    let (year, month) = (run.month.year(), run.month.month());
    let recalibration = robson_domain::Event::CapitalBaseRecalibrated {
        previous_capital_base: run.previous_basis,
        new_capital_base: run.basis,
        wallet_balance: run.quote_total,
        carried_risk: Decimal::ZERO,
        reason: REASON.to_string(),
        evidence: format!("spot_cutover:{}:{}", run.cutover_id, run.report_hash),
        month,
        year,
        timestamp: run.created_at,
    };
    let payload = serde_json::to_value(&recalibration)
        .map_err(|error| Tx2Refusal::UnreadableRun(error.to_string()))?;
    let stream_key = format!("{MONTH_STREAM_PREFIX}{year:04}-{month:02}");
    let event_type = recalibration.event_type();
    let mut event = robson_eventlog::Event::new(tenant, &stream_key, event_type, payload.clone())
        .with_actor(ActorType::Daemon, Some("robsond".to_string()))
        .with_command_id(run.command_id);
    event.occurred_at = run.created_at;
    Ok(Rebuilt { stream_key, event_type, payload, event })
}

/// An event stored under the run's command id on its stream.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct Existing {
    pub event_id: Uuid,
    pub event_type: String,
    pub payload: Value,
    pub seq: i64,
}

/// An apply receipt of the run, on the tenant (the guard's read).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct Receipt {
    pub projection_name: String,
    pub stream_key: String,
    pub last_seq: i64,
}

/// The receipt's name for run `cutover_id`'s apply of event `event_id`.
pub(crate) fn receipt_name(cutover_id: Uuid, event_id: Uuid) -> String {
    format!(concat!(receipt_prefix!(), "{}:{}"), cutover_id, event_id)
}

impl Receipt {
    /// Whether this is the run's receipt of exactly `event`: its name, the
    /// run's stream and the event's seq. The tenant is the guard's filter.
    fn witnesses(&self, cutover_id: Uuid, rebuilt: &Rebuilt, event: &Existing) -> bool {
        self.projection_name == receipt_name(cutover_id, event.event_id)
            && self.stream_key == rebuilt.stream_key
            && self.last_seq == event.seq
    }
}

/// The stream's events under the command id against the rebuilt one: none,
/// exactly it (reused), or anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Identity {
    None,
    Same(Uuid),
    Different,
}

pub(crate) fn identity(existing: &[Existing], rebuilt: &Rebuilt) -> Identity {
    match existing {
        [] => Identity::None,
        [one] if one.event_type == rebuilt.event_type && one.payload == rebuilt.payload => {
            Identity::Same(one.event_id)
        },
        _ => Identity::Different,
    }
}

/// §6.5's table: the observed version, the only arbiter, with the
/// recalibration's presence and the run's apply receipt of it (8m-4 PLAN-r2).
/// A different event under the command id, or a receipt of the run that is
/// not exactly its event's (another event, stream or seq, or a second
/// receipt), abandons `check_failed`. Any version but v₁, v₁ + 1 or v₁ + 2, a
/// bump without the recalibration, v₁ + 1 or v₁ + 2 without the receipt
/// (another writer's bump, even one that leaves G2-G7 unchanged), or a
/// receipt at v₁, abandons `version_mismatch`.
pub(crate) fn classify(
    cutover_id: Uuid,
    v1: i64,
    observed: Option<i64>,
    existing: &[Existing],
    receipts: &[Receipt],
    rebuilt: &Rebuilt,
) -> Result<Stage, AbandonReason> {
    let appended = match identity(existing, rebuilt) {
        Identity::None => None,
        Identity::Same(_) => existing.first(),
        Identity::Different => return Err(AbandonReason::CheckFailed),
    };
    let applied = match (receipts, appended) {
        ([], _) => false,
        ([receipt], Some(event)) if receipt.witnesses(cutover_id, rebuilt, event) => true,
        _ => return Err(AbandonReason::CheckFailed),
    };
    match (
        observed.and_then(|version| version.checked_sub(v1)),
        appended.is_some(),
        applied,
    ) {
        (Some(0), false, false) => Ok(Stage::Append),
        (Some(0), true, false) => Ok(Stage::Apply),
        (Some(1), true, true) => Ok(Stage::Anchor),
        (Some(2), true, true) => Ok(Stage::Done),
        _ => Err(AbandonReason::VersionMismatch),
    }
}

/// tx2 right after tx1 (`cutover_id` its run): the run read back, then tx2a,
/// the apply and tx2b. A version moved since tx1 is refused with nothing
/// written; [`resume`] classifies it.
pub(crate) async fn continue_run(
    ctx: Tx2Context<'_>,
    cutover_id: Uuid,
) -> Result<Tx2Done, Tx2Refusal> {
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
    if run.cutover_id != cutover_id {
        return Err(Tx2Refusal::OtherRun(run.cutover_id));
    }
    from_append(ctx, &run).await
}

/// A pending run of the venue (`named`, when the operator names one)
/// resumed: revalidated in one snapshot, then acted on at its stage, or
/// abandoned with its reason.
pub(crate) async fn resume(
    ctx: Tx2Context<'_>,
    input: ResumeInput<'_>,
    named: Option<Uuid>,
) -> Result<Tx2Done, Tx2Refusal> {
    let verdict =
        bounded("revalidation", &AtomicBool::new(false), revalidate(ctx, input, named)).await?;
    match verdict {
        Verdict::Abandon(cutover_id, reason) => Err(settle(ctx.pool, cutover_id, reason).await),
        Verdict::Proceed(run, Stage::Append | Stage::Apply) => from_append(ctx, &run).await,
        Verdict::Proceed(run, Stage::Anchor) => anchor(ctx, &run).await,
        Verdict::Proceed(run, Stage::Done) => done(&run),
    }
}

/// The operator's or a refusal's abandonment of a pending run: whether this
/// call ended it (`false`: it was not pending).
pub(crate) async fn abandon(
    pool: &PgPool,
    cutover_id: Uuid,
    reason: AbandonReason,
) -> Result<bool, Tx2Refusal> {
    let committing = AtomicBool::new(false);
    let end = end_run(pool, cutover_id, reason, &committing);
    bounded("abandonment", &committing, end).await
}

enum Verdict {
    Proceed(StoredRun, Stage),
    Abandon(Uuid, AbandonReason),
}

/// The resume's snapshot: BEGIN (REPEATABLE READ, READ ONLY), the bounds,
/// the run, the report's database part, the generation, the guard's read,
/// the stage's comparison, at v₁ + 2 the rows', COMMIT.
async fn revalidate(
    ctx: Tx2Context<'_>,
    input: ResumeInput<'_>,
    named: Option<Uuid>,
) -> Result<Verdict, Tx2Refusal> {
    let (tenant, venue) = (ctx.accounting.tenant_id, ctx.accounting.venue.as_str());
    let mut held = LedgerConnection::new(ctx.pool.acquire().await?);
    let mut tx = held.connection().begin_with(READ).instrument(io(2)).await?;
    sqlx::query(BOUNDS).execute(&mut *tx).instrument(io(1)).await?;
    let run = read_pending(&mut *tx, tenant, venue).await?.ok_or(Tx2Refusal::NoPendingRun)?;
    if named.is_some_and(|named| named != run.cutover_id) {
        return Err(Tx2Refusal::OtherRun(run.cutover_id));
    }
    let rebuilt = rebuild(tenant, &run)?;
    let facts = cutover_report::read_facts(&mut tx, tenant, venue, input.epoch)
        .instrument(io(1))
        .await?;
    let (generation, _, _, _): (String, String, Option<i64>, Option<String>) =
        sqlx::query_as(GENERATION)
            .bind(tenant)
            .bind(venue)
            .bind(input.gate_generation & i64::from(u32::MAX))
            .fetch_one(&mut *tx)
            .instrument(io(1))
            .await?;
    let (_, observed, Json(existing), Json(receipts), _): Guarded = sqlx::query_as(GUARD)
        .bind(run.cutover_id)
        .bind(tenant)
        .bind(venue)
        .bind(&rebuilt.stream_key)
        .bind(run.command_id)
        .fetch_one(&mut *tx)
        .instrument(io(1))
        .await?;
    let now = Utc::now();
    let report = cutover_report::evaluate(&facts, input.venue, input.runtime, input.symbol, now);
    let stage = classify(run.cutover_id, run.v1, observed, &existing, &receipts, &rebuilt);
    let unapplied_basis = stage == Ok(Stage::Apply)
        && run.basis < run.previous_basis
        && facts.previous == Some(run.previous_basis)
        && facts.values.get("reset_landed").and_then(Value::as_bool) == Some(true)
        && report_amount(&facts, "month_peak_net") == Some(Decimal::ZERO)
        && report_amount(&facts, "event_capital") == Some(run.basis);
    if let Some(reason) = changed(&run, &report, unapplied_basis) {
        return Ok(Verdict::Abandon(run.cutover_id, reason));
    }
    let stage = match stage {
        Ok(stage) => stage,
        Err(reason) => return Ok(Verdict::Abandon(run.cutover_id, reason)),
    };
    let (bumps, appended, applied) = stage.deltas();
    let (same, fresh): (bool, bool) = sqlx::query_as(STAGE)
        .bind(run.cutover_id)
        .bind(&generation)
        .bind(bumps)
        .bind(appended)
        .bind(applied)
        .bind(input.epoch == run.epoch_id)
        .fetch_one(&mut *tx)
        .instrument(io(1))
        .await?;
    if !same {
        return Ok(Verdict::Abandon(run.cutover_id, AbandonReason::GenerationChanged));
    }
    // The last statement's UTC month decides: the stage's, or `Done`'s rows'.
    let fresh = if stage == Stage::Done {
        let (written, fresh) = rows_written(&mut tx, run.cutover_id).await?;
        if !written {
            return Ok(Verdict::Abandon(run.cutover_id, AbandonReason::CheckFailed));
        }
        fresh
    } else {
        fresh
    };
    if !fresh {
        return Ok(Verdict::Abandon(run.cutover_id, AbandonReason::MonthChanged));
    }
    tx.commit().instrument(io(3)).await?;
    held.finished = true;
    Ok(Verdict::Proceed(run, stage))
}

fn report_amount(facts: &cutover_report::DatabaseFacts, key: &str) -> Option<Decimal> {
    facts.values.get(key)?.as_str()?.parse().ok()
}

/// Revalidate all report checks. Between a proved exact append and its apply,
/// C9c can see the new event before the month's base changes. The caller
/// still compares the complete generation, including the unchanged month
/// row, before resuming that exact append.
pub(crate) fn changed(
    run: &StoredRun,
    report: &cutover_report::Report,
    unapplied_basis: bool,
) -> Option<AbandonReason> {
    let decision = &report.decision;
    if decision.month != run.month {
        return Some(AbandonReason::MonthChanged);
    }
    if report
        .checks
        .iter()
        .any(|(id, verdict)| !(verdict.pass || *id == "c9c" && unapplied_basis))
    {
        return Some(AbandonReason::CheckFailed);
    }
    if decision.uid.as_deref() != Some(run.uid.as_str())
        || decision.quote_total != Some(run.quote_total)
    {
        return Some(AbandonReason::ReportChanged);
    }
    None
}

/// Whether run's rows are tx2b's, and whether the live UTC month is still the
/// run's; both false for no run.
async fn rows_written(
    connection: &mut sqlx::PgConnection,
    cutover_id: Uuid,
) -> Result<(bool, bool), sqlx::Error> {
    sqlx::query_as::<_, (bool, bool)>(ROWS)
        .bind(cutover_id)
        .fetch_optional(connection)
        .instrument(io(1))
        .await
        .map(|rows| rows.unwrap_or((false, false)))
}

/// tx2a, the apply and tx2b, holding the month stream's lock through the
/// append and the apply as every append path does.
async fn from_append(ctx: Tx2Context<'_>, run: &StoredRun) -> Result<Tx2Done, Tx2Refusal> {
    let rebuilt = rebuild(ctx.accounting.tenant_id, run)?;
    let stream = ctx.streams.lock(&rebuilt.stream_key).await;
    if ctx.streams.is_suspended(&rebuilt.stream_key) {
        return Err(Tx2Refusal::Suspended(rebuilt.stream_key));
    }
    let committing = AtomicBool::new(false);
    let append = tx2a(ctx, run, &rebuilt, &committing);
    let event_id = match bounded("tx2a", &committing, append).await? {
        Appended::New(event_id) => {
            robson_exec::crash_point!(CUTOVER_AFTER_TX2_APPEND);
            event_id
        },
        Appended::Reused(event_id) => event_id,
        Appended::Abandon(reason) => return Err(settle(ctx.pool, run.cutover_id, reason).await),
    };
    apply(ctx, run, &rebuilt, event_id).await?;
    drop(stream);
    anchor(ctx, run).await
}

/// What tx2a found under its guard: the event appended or reused, or a run
/// to abandon (another event under the command id, a receipt already there,
/// or a month crossed).
#[derive(Debug)]
enum Appended {
    New(Uuid),
    Reused(Uuid),
    Abandon(AbandonReason),
}

/// BEGIN, the bounds, the try-lock, the guard, the append (4), COMMIT. Any
/// refusal before COMMIT drops the transaction and retires its connection;
/// a reuse ends it the same way, having written nothing.
async fn tx2a(
    ctx: Tx2Context<'_>,
    run: &StoredRun,
    rebuilt: &Rebuilt,
    committing: &AtomicBool,
) -> Result<Appended, Tx2Refusal> {
    let accounting = ctx.accounting;
    let mut held = LedgerConnection::new(ctx.pool.acquire().await?);
    let mut tx = held.connection().begin().instrument(io(2)).await?;
    sqlx::query(BOUNDS).execute(&mut *tx).instrument(io(1)).await?;
    if try_participate(&mut tx).await?.is_none() {
        // Nothing was written whether or not the rollback is answered.
        if tx.rollback().instrument(io(4)).await.is_ok() {
            held.finished = true;
        }
        return Err(Tx2Refusal::CertificateInProgress);
    }
    let (state, version, Json(existing), Json(receipts), fresh): Guarded = sqlx::query_as(GUARD)
        .bind(run.cutover_id)
        .bind(accounting.tenant_id)
        .bind(accounting.venue.as_str())
        .bind(&rebuilt.stream_key)
        .bind(run.command_id)
        .fetch_one(&mut *tx)
        .instrument(io(1))
        .await?;
    if state.as_deref() != Some("pending") {
        return Err(Tx2Refusal::RunEnded(run.cutover_id));
    }
    if version != Some(run.v1) {
        return Err(Tx2Refusal::Moved(version));
    }
    if !fresh {
        return Ok(Appended::Abandon(AbandonReason::MonthChanged));
    }
    // At v₁ no apply of the run has landed, so no receipt of it can exist.
    if !receipts.is_empty() {
        return Ok(Appended::Abandon(AbandonReason::CheckFailed));
    }
    match identity(&existing, rebuilt) {
        Identity::None => {},
        Identity::Same(event_id) => return Ok(Appended::Reused(event_id)),
        Identity::Different => return Ok(Appended::Abandon(AbandonReason::CheckFailed)),
    }
    let appended = append_event_tx_in_utc_month(
        &mut tx,
        &rebuilt.stream_key,
        rebuilt.event.clone(),
        run.month,
    )
    .await;
    let event_id = match appended {
        Ok(event_id) => event_id,
        Err(EventLogError::AppendMonthChanged) => {
            return Ok(Appended::Abandon(AbandonReason::MonthChanged))
        },
        // The key names this run's stream and command id, and the guard saw
        // no such event: a record without its event is never reused.
        Err(EventLogError::IdempotentDuplicate(event_id)) => {
            return Err(Tx2Refusal::UnknownAppend(event_id))
        },
        Err(EventLogError::Database(error)) => return Err(Tx2Refusal::Database(error)),
        Err(error) => return Err(Tx2Refusal::Append(error.to_string())),
    };
    committing.store(true, Ordering::Relaxed);
    tx.commit()
        .instrument(io(3))
        .await
        .map_err(|error| commit_refusal(error, "tx2a"))?;
    held.finished = true;
    Ok(Appended::New(event_id))
}

/// The recalibration applied with its receipt in one transaction within
/// [`TX2_BOUND`] (8m-4 PLAN-r2 split C). A run guard's refusal (another
/// writer's bump, the month crossed, no exact event) abandons the run with
/// nothing landed. A deadline before `COMMIT`, nothing landed, and an
/// unanswered `COMMIT`, which may have landed both, suspend nothing: the
/// connection is retired raw and the next resume reads the receipt and the
/// version. Any definite failure, a rejected `COMMIT` included, suspends the
/// month's stream and records it, as every apply does.
async fn apply(
    ctx: Tx2Context<'_>,
    run: &StoredRun,
    rebuilt: &Rebuilt,
    event_id: Uuid,
) -> Result<(), Tx2Refusal> {
    let mut failed_seq = None;
    let committing = AtomicBool::new(false);
    let applying = apply_tx(ctx, run, rebuilt, event_id, &mut failed_seq, &committing);
    let outcome = bounded("apply", &committing, applying).await;
    let error = match outcome {
        Ok(Applied::Landed) => return Ok(()),
        Ok(Applied::Abandon(reason)) => return Err(settle(ctx.pool, run.cutover_id, reason).await),
        Err(
            refusal @ (Tx2Refusal::Uncertain(_) | Tx2Refusal::Timeout(_) | Tx2Refusal::RunEnded(_)),
        ) => return Err(refusal),
        Err(refusal) => refusal,
    };
    let message = format!("applying the cutover recalibration {event_id}: {error}");
    if let Some(suspension) =
        ctx.streams
            .suspend(ctx.journal.gate(), &rebuilt.stream_key, failed_seq, &message)
    {
        // The journal's retry loop writes it, uncounted, as the boundary's.
        io(7).in_scope(|| {});
        ctx.journal.record_suspension(suspension);
    }
    Err(Tx2Refusal::ApplyFailed(message))
}

/// What the apply's transaction did.
enum Applied {
    /// v₁ + 1, the recalibration and its receipt committed together.
    Landed,
    /// A run guard refused before `COMMIT`; nothing landed.
    Abandon(AbandonReason),
}

/// BEGIN, the bounds, the exact event, the key, the conditional bump from v₁
/// (and the CAS), the recalibration's statement, the receipt, COMMIT. Any
/// refusal before COMMIT drops the transaction and retires its connection.
async fn apply_tx(
    ctx: Tx2Context<'_>,
    run: &StoredRun,
    rebuilt: &Rebuilt,
    event_id: Uuid,
    failed_seq: &mut Option<i64>,
    committing: &AtomicBool,
) -> Result<Applied, Tx2Refusal> {
    let accounting = ctx.accounting;
    // This bounded attempt owns its socket. An unfinished SQLx transaction
    // may queue a rollback on drop, but dropping the raw socket never flushes it.
    let mut connection = PgConnection::connect_with(&ctx.pool.connect_options()).await?;
    let mut tx = connection.begin().instrument(io(2)).await?;
    sqlx::query(BOUNDS).execute(&mut *tx).instrument(io(1)).await?;
    let envelope = sqlx::query_as::<_, EventEnvelope>(ENVELOPE)
        .bind(event_id)
        .bind(accounting.tenant_id)
        .bind(&rebuilt.stream_key)
        .bind(run.command_id)
        .fetch_optional(&mut *tx)
        .instrument(io(1))
        .await?;
    let Some(envelope) = envelope else {
        return Ok(Applied::Abandon(AbandonReason::CheckFailed));
    };
    *failed_seq = Some(envelope.seq);
    if envelope.payload != rebuilt.payload {
        return Ok(Applied::Abandon(AbandonReason::CheckFailed));
    }
    let key = participate(&mut tx).await?;
    // Another writer's bump since the guard is refused here, before the apply.
    match accounting.advance_from(&mut tx, &key, run.v1).await {
        Ok(_) => {},
        Err(AccountingRefusal::VersionMoved) => {
            return Ok(Applied::Abandon(AbandonReason::VersionMismatch))
        },
        Err(AccountingRefusal::Database(error)) => return Err(Tx2Refusal::Database(error)),
        Err(refusal) => return Err(Tx2Refusal::Accounting(refusal)),
    }
    apply_capital_base_recalibration_participating(&mut tx, &key, &envelope)
        .await
        .map_err(|error| Tx2Refusal::ApplyFailed(error.to_string()))?;
    let (state, fresh, receipts): (Option<String>, bool, i64) = sqlx::query_as(RECEIPT)
        .bind(run.cutover_id)
        .bind(event_id)
        .bind(accounting.tenant_id)
        .bind(&rebuilt.stream_key)
        .bind(envelope.seq)
        .fetch_one(&mut *tx)
        .instrument(io(1))
        .await?;
    if state.as_deref() != Some("pending") {
        return Err(Tx2Refusal::RunEnded(run.cutover_id));
    }
    if receipts != 1 {
        let reason = if fresh {
            AbandonReason::CheckFailed
        } else {
            AbandonReason::MonthChanged
        };
        return Ok(Applied::Abandon(reason));
    }
    committing.store(true, Ordering::Relaxed);
    tx.commit()
        .instrument(io(3))
        .await
        .map_err(|error| commit_refusal(error, "apply"))?;
    Ok(Applied::Landed)
}

/// tx2b within its bound, abandoning the run on a moved version, a version
/// with no receipt of the run's apply, a crossed UTC month, a month base
/// other than the basis or rows other than the run's.
async fn anchor(ctx: Tx2Context<'_>, run: &StoredRun) -> Result<Tx2Done, Tx2Refusal> {
    let committing = AtomicBool::new(false);
    let written = tx2b(ctx, run, &committing);
    match bounded("tx2b", &committing, written).await? {
        Anchored::Written => {
            robson_exec::crash_point!(CUTOVER_AFTER_TX2);
            done(run)
        },
        Anchored::Abandon(reason) => Err(settle(ctx.pool, run.cutover_id, reason).await),
    }
}

enum Anchored {
    Written,
    Abandon(AbandonReason),
}

/// BEGIN, the bounds, the key, the conditional bump from v₁ + 1 (and the
/// CAS), the guarded inserts, the re-read, COMMIT.
async fn tx2b(
    ctx: Tx2Context<'_>,
    run: &StoredRun,
    committing: &AtomicBool,
) -> Result<Anchored, Tx2Refusal> {
    let expected = run
        .v1
        .checked_add(1)
        .ok_or_else(|| Tx2Refusal::UnreadableRun(format!("v1 {}", run.v1)))?;
    let rebuilt = rebuild(ctx.accounting.tenant_id, run)?;
    let mut held = LedgerConnection::new(ctx.pool.acquire().await?);
    let mut tx = held.connection().begin().instrument(io(2)).await?;
    sqlx::query(BOUNDS).execute(&mut *tx).instrument(io(1)).await?;
    let key = participate(&mut tx).await?;
    match ctx.accounting.advance_from(&mut tx, &key, expected).await {
        Ok(_) => {},
        Err(AccountingRefusal::VersionMoved) => {
            return Ok(Anchored::Abandon(AbandonReason::VersionMismatch))
        },
        Err(AccountingRefusal::Database(error)) => return Err(Tx2Refusal::Database(error)),
        Err(refusal) => return Err(Tx2Refusal::Accounting(refusal)),
    }
    let (state, guarded, fresh, witnessed, _, _): (Option<String>, bool, bool, bool, i64, i64) =
        sqlx::query_as(ANCHOR_AND_ACTIVATION)
            .bind(run.cutover_id)
            .bind(Uuid::now_v7())
            .bind(&rebuilt.stream_key)
            .bind(&rebuilt.payload)
            .fetch_one(&mut *tx)
            .instrument(io(1))
            .await?;
    if state.as_deref() != Some("pending") {
        return Err(Tx2Refusal::RunEnded(run.cutover_id));
    }
    if !fresh {
        return Ok(Anchored::Abandon(AbandonReason::MonthChanged));
    }
    // v₁ + 1 without the run's receipt is another writer's bump, not its apply.
    if !witnessed {
        return Ok(Anchored::Abandon(AbandonReason::VersionMismatch));
    }
    if !guarded {
        return Ok(Anchored::Abandon(AbandonReason::GenerationChanged));
    }
    // Inserted now or already there, each row must be the run's.
    if !rows_written(&mut tx, run.cutover_id).await?.0 {
        return Ok(Anchored::Abandon(AbandonReason::CheckFailed));
    }
    committing.store(true, Ordering::Relaxed);
    tx.commit()
        .instrument(io(3))
        .await
        .map_err(|error| commit_refusal(error, "tx2b"))?;
    held.finished = true;
    Ok(Anchored::Written)
}

/// BEGIN, the bounds, the run ended if pending, COMMIT.
async fn end_run(
    pool: &PgPool,
    cutover_id: Uuid,
    reason: AbandonReason,
    committing: &AtomicBool,
) -> Result<bool, Tx2Refusal> {
    let mut held = LedgerConnection::new(pool.acquire().await?);
    let mut tx = held.connection().begin().instrument(io(2)).await?;
    sqlx::query(BOUNDS).execute(&mut *tx).instrument(io(1)).await?;
    let ended = sqlx::query(ABANDON)
        .bind(cutover_id)
        .bind(reason.as_str())
        .execute(&mut *tx)
        .instrument(io(1))
        .await?
        .rows_affected()
        == 1;
    committing.store(true, Ordering::Relaxed);
    tx.commit()
        .instrument(io(3))
        .await
        .map_err(|error| commit_refusal(error, "abandonment"))?;
    held.finished = true;
    Ok(ended)
}

/// A refusal that ends the run: abandoned now, already ended by someone
/// else, or still pending when the abandonment itself failed.
async fn settle(pool: &PgPool, cutover_id: Uuid, reason: AbandonReason) -> Tx2Refusal {
    match abandon(pool, cutover_id, reason).await {
        Ok(true) => Tx2Refusal::Abandoned(reason),
        Ok(false) => Tx2Refusal::RunEnded(cutover_id),
        Err(error) => Tx2Refusal::AbandonFailed(reason, Box::new(error)),
    }
}

fn done(run: &StoredRun) -> Result<Tx2Done, Tx2Refusal> {
    let version = run
        .v1
        .checked_add(2)
        .ok_or_else(|| Tx2Refusal::UnreadableRun(format!("v1 {}", run.v1)))?;
    Ok(Tx2Done { cutover_id: run.cutover_id, version })
}

async fn bounded<T>(
    what: &'static str,
    committing: &AtomicBool,
    work: impl Future<Output = Result<T, Tx2Refusal>>,
) -> Result<T, Tx2Refusal> {
    bounded_by(TX2_BOUND, committing, work).await?.map_err(|expired| match expired {
        Expired::Committing => Tx2Refusal::Uncertain(what),
        Expired::Before => Tx2Refusal::Timeout(what),
    })
}

/// Where a client deadline expired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expired {
    /// Before `COMMIT` was sent: nothing landed.
    Before,
    /// With `COMMIT` sent: it may have landed.
    Committing,
}

/// `work` within `bound`, its future (and so its connection) dropped raw at
/// the deadline; the inner result, or where the deadline found it.
async fn bounded_by<T, E>(
    bound: Duration,
    committing: &AtomicBool,
    work: impl Future<Output = Result<T, E>>,
) -> Result<Result<T, Expired>, E> {
    match tokio::time::timeout(bound, work).await {
        Ok(result) => result.map(Ok),
        Err(_) if committing.load(Ordering::Relaxed) => Ok(Err(Expired::Committing)),
        Err(_) => Ok(Err(Expired::Before)),
    }
}

/// Only a definite rejection proves the COMMIT rolled back.
fn commit_refusal(error: sqlx::Error, what: &'static str) -> Tx2Refusal {
    if commit_rejected(&error) {
        Tx2Refusal::Database(error)
    } else {
        Tx2Refusal::Uncertain(what)
    }
}

// The exclusive completion (8m-5b), on this module's run state and SQL.
pub(crate) mod completion;

#[cfg(test)]
#[path = "tx2_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tx2_pg_tests.rs"]
mod pg_tests;
