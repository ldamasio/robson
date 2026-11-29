//! The cutover certificate's completion writes (ADR-0056 step 8m-5b; 8m
//! PLAN-r4 §6.4 steps 6a and 6b), on the completion transaction its caller
//! owns. The caller has already set the bounds, taken the certificate key
//! exclusive (its proof lent as the [`Participating`] each writer takes),
//! bumped from v₁ + 2 conditionally, re-read G1–G7 and the run's rows
//! unchanged, and checked the gate synchronously; nothing here takes a key or
//! a connection, begins, commits or awaits anything but its two statements:
//! - (a) one statement of chained data-modifying CTEs: the run `complete` with
//!   the audited O1 and O2; the cutover anchor's `as_of`, observation (O2's)
//!   and hull [O1's cut, O2's end]; the activation basis `certified` at the
//!   same `as_of`, its amounts (zero included) unchanged; the venue account
//!   bound to the run. Each write reads the one before it, so a guard that
//!   fails writes nothing after it, and each must return exactly one row;
//! - (b) the opening checkpoint, copied from the anchor as (a) left it, so its
//!   foreign key to the anchor's `(kind, as_of)` holds and the cut and
//!   observation are the anchor's. It must land exactly once for the run's
//!   tenant and venue. It bumps no version (v16:1980).
//!
//! On any error or count mismatch the caller must not commit: dropping or
//! rolling back the transaction leaves nothing written. Inert: its one caller
//! is the completion transaction (`cutover_tx/tx2/completion.rs`), which
//! nothing in production calls before 8m-6.
use chrono::{DateTime, Utc};
use robson_eventlog::certificate::Participating;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sqlx::{Postgres, Transaction};
use tracing::Instrument as _;
use uuid::Uuid;

use crate::{
    cutover_observation::{Observation, Observations},
    venue_ledger_store::cash::writer::Observed,
};

#[cfg(all(test, feature = "postgres"))]
#[path = "cutover_completion_writes_tests.rs"]
mod tests;

/// 6a. $1 tenant, $2 venue, $3 run, $4 account scope, $5 uid, $6 anchor;
/// O2's $7 cut, $8 send, $9 receive, $10 u, $11 sample, $12 epoch, $13 end;
/// $14 O1's cut (the hull's start); $15 the audited observations. The run
/// is guarded by no open discrepancy of the venue in any direction and no
/// account already bound at the run's venue and scope.
const COMPLETE: &str = "WITH run AS (
    UPDATE public.venue_cutovers r SET state = 'complete', completed_at = now(), observations = $15
    WHERE r.cutover_id = $3 AND (r.tenant_id, r.venue_id, r.account_scope, r.uid) = ($1, $2, $4, $5)
      AND r.state = 'pending' AND r.completed_at IS NULL AND r.abandoned_at IS NULL
      AND r.month = (date_trunc('month', $7::timestamptz AT TIME ZONE 'UTC'))::date
      AND NOT EXISTS (SELECT 1 FROM public.cash_discrepancies d
                      WHERE (d.tenant_id, d.venue_id) = ($1, $2) AND d.state = 'open')
      AND NOT EXISTS (SELECT 1 FROM public.venue_accounts va
                      WHERE (va.venue_id, va.account_scope) = ($2, $4))
    RETURNING r.cutover_id, r.tenant_id, r.venue_id, r.account_scope, r.uid, r.month, r.previous_basis,
              r.quote_total, r.basis
), anchor AS (
    UPDATE public.cash_anchors a
    SET (as_of, send_at, receive_at, u_ns, sample_id, epoch_id, interval_start, interval_end, depends_start,
         depends_end) = ($7, $8, $9, $10, $11, $12, $7, $13, $14, $13)
    FROM run
    WHERE a.anchor_id = $6 AND (a.tenant_id, a.venue_id, a.cutover_id) = (run.tenant_id, run.venue_id, run.cutover_id)
      AND a.kind = 'cutover' AND a.as_of IS NULL AND a.quote = run.quote_total
    RETURNING a.as_of, run.*
), activation AS (
    UPDATE public.activation_bases b SET state = 'certified', as_of = anchor.as_of, certified_at = now()
    FROM anchor
    WHERE (b.tenant_id, b.venue_id, b.cutover_id) = (anchor.tenant_id, anchor.venue_id, anchor.cutover_id)
      AND b.state = 'pending' AND b.as_of IS NULL AND b.certified_at IS NULL AND b.month = anchor.month
      AND (b.previous_basis, b.quote_total, b.basis) = (anchor.previous_basis, anchor.quote_total, anchor.basis)
    RETURNING anchor.tenant_id, anchor.venue_id, anchor.account_scope, anchor.uid, anchor.cutover_id
), account AS (
    INSERT INTO public.venue_accounts (venue_id, account_scope, tenant_id, uid, bound_at, cutover_id)
    SELECT venue_id, account_scope, tenant_id, uid, now(), cutover_id FROM activation
    RETURNING cutover_id
)
SELECT (SELECT count(*) FROM run), (SELECT count(*) FROM anchor), (SELECT count(*) FROM activation),
       (SELECT count(*) FROM account)";

/// 6b. $1 tenant, $2 venue, $3 run, $4 anchor, $5 O2's cut: the anchor's own
/// observation, only once (a) has set its `as_of` to that cut.
const CHECKPOINT: &str = "INSERT INTO public.cash_checkpoints (tenant_id, venue_id, cut, send_at, receive_at,
        u_ns, sample_id, epoch_id, interval_start, interval_end, source, anchor_id)
    SELECT a.tenant_id, a.venue_id, a.as_of, a.send_at, a.receive_at, a.u_ns, a.sample_id, a.epoch_id,
           a.interval_start, a.interval_end, 'cutover', a.anchor_id
    FROM public.cash_anchors a
    WHERE a.anchor_id = $4 AND (a.tenant_id, a.venue_id, a.cutover_id) = ($1, $2, $3) AND a.kind = 'cutover'
      AND a.as_of = $5
    ON CONFLICT (tenant_id, venue_id) DO UPDATE
        SET (cut, send_at, receive_at, u_ns, sample_id, epoch_id, interval_start, interval_end, source, anchor_id)
            = (EXCLUDED.cut, EXCLUDED.send_at, EXCLUDED.receive_at, EXCLUDED.u_ns, EXCLUDED.sample_id,
               EXCLUDED.epoch_id, EXCLUDED.interval_start, EXCLUDED.interval_end, 'cutover', EXCLUDED.anchor_id)";

/// The exact run completion certifies, captured after revalidation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Scope<'a> {
    pub(crate) tenant_id: Uuid,
    pub(crate) venue_id: &'a str,
    pub(crate) account_scope: &'a str,
    pub(crate) cutover_id: Uuid,
    /// `venue_cutovers.uid`, as O1 and O2 showed it.
    pub(crate) uid: &'a str,
    /// The run's cutover anchor (tx2b's).
    pub(crate) anchor_id: Uuid,
}

/// What (a) and (b) write from O1 and O2.
#[derive(Debug, Clone)]
struct Stamp {
    /// O2 as stored: its cut is the anchor's, the activation's and the
    /// checkpoint's `as_of`.
    observed: Observed,
    u_ns: i64,
    sample_id: Uuid,
    epoch_id: Uuid,
    /// The hull's start: O1's cut. Its end is O2's `observed.end`.
    depends_start: DateTime<Utc>,
    /// `venue_cutovers.observations`.
    audit: Value,
}

impl Stamp {
    fn of(observations: &Observations) -> Self {
        let (o1, o2) = (&observations.o1, &observations.o2);
        let audited =
            |o: &Observation| audit(&o.observed, o.u_ns, o.sample_id, o.epoch_id, o.quote_total);
        Self {
            observed: o2.observed,
            u_ns: o2.u_ns,
            sample_id: o2.sample_id,
            epoch_id: o2.epoch_id,
            depends_start: observations.hull().0,
            audit: json!({ "o1": audited(o1), "o2": audited(o2) }),
        }
    }
}

/// One observation as audited: its stored times and evidence, its total
/// exactly as text.
#[derive(serde::Serialize)]
struct ObservationAudit {
    cut: DateTime<Utc>,
    send_at: DateTime<Utc>,
    receive_at: DateTime<Utc>,
    end: DateTime<Utc>,
    u_ns: i64,
    sample_id: Uuid,
    epoch_id: Uuid,
    quote_total: String,
}

fn audit(
    observed: &Observed,
    u_ns: i64,
    sample_id: Uuid,
    epoch_id: Uuid,
    total: Decimal,
) -> ObservationAudit {
    ObservationAudit {
        cut: observed.cut,
        send_at: observed.send_at,
        receive_at: observed.receive_at,
        end: observed.end,
        u_ns,
        sample_id,
        epoch_id,
        quote_total: total.to_string(),
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CompletionWriteError {
    #[error("completion write failed: {0}")]
    Database(#[from] sqlx::Error),
    #[error(
        "completion wrote run {run}, anchor {anchor}, activation {activation}, account {account}, \
         checkpoint {checkpoint} rows; each must be 1"
    )]
    Counts {
        run: i64,
        anchor: i64,
        activation: i64,
        account: i64,
        checkpoint: u64,
    },
}

/// Steps 6a and 6b on the caller's completion transaction, which holds the
/// certificate key (`key`), for `scope`'s run from the qualified
/// `observations`. Exactly two statements; any `Err` means the caller must
/// roll back.
pub(crate) async fn write_completion(
    tx: &mut Transaction<'_, Postgres>,
    key: &Participating,
    scope: &Scope<'_>,
    observations: &Observations,
) -> Result<(), CompletionWriteError> {
    write(tx, key, scope, &Stamp::of(observations)).await
}

async fn write(
    tx: &mut Transaction<'_, Postgres>,
    _key: &Participating,
    scope: &Scope<'_>,
    stamp: &Stamp,
) -> Result<(), CompletionWriteError> {
    let statement = || {
        tracing::info_span!(
            target: "robson_operation", "operation_io", io_kind = 1_u64,
        )
    };
    let o2 = &stamp.observed;
    let (run, anchor, activation, account): (i64, i64, i64, i64) = sqlx::query_as(COMPLETE)
        .bind(scope.tenant_id)
        .bind(scope.venue_id)
        .bind(scope.cutover_id)
        .bind(scope.account_scope)
        .bind(scope.uid)
        .bind(scope.anchor_id)
        .bind(o2.cut)
        .bind(o2.send_at)
        .bind(o2.receive_at)
        .bind(stamp.u_ns)
        .bind(stamp.sample_id)
        .bind(stamp.epoch_id)
        .bind(o2.end)
        .bind(stamp.depends_start)
        .bind(&stamp.audit)
        .fetch_one(&mut **tx)
        .instrument(statement())
        .await?;
    let counts = |checkpoint| CompletionWriteError::Counts {
        run,
        anchor,
        activation,
        account,
        checkpoint,
    };
    if (run, anchor, activation, account) != (1, 1, 1, 1) {
        return Err(counts(0));
    }
    let checkpoint = sqlx::query(CHECKPOINT)
        .bind(scope.tenant_id)
        .bind(scope.venue_id)
        .bind(scope.cutover_id)
        .bind(scope.anchor_id)
        .bind(o2.cut)
        .execute(&mut **tx)
        .instrument(statement())
        .await?
        .rows_affected();
    if checkpoint != 1 {
        return Err(counts(checkpoint));
    }
    Ok(())
}
