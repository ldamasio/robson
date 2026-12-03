//! Monthly state projection handlers.
//!
//! Maintains the `monthly_state` materialized view used by runtime risk logic.
//!
//! INVARIANT: `monthly_state` is a ledger (historical accounting only).
//! It does NOT store live execution state — that lives in `positions_current`.
//!
//! INVARIANT: only an event that carries a `capital_base` creates a month row
//! here. The fill and close counters update an existing row and never create
//! one, because a missing row means the base is still unknown:
//! `load_monthly_state` falls back to configured capital until the reset writes
//! the month's base, and a zero would read as an invalid budget basis.

use std::convert::TryFrom;

use chrono::{DateTime, Datelike, Utc};
use robson_eventlog::{
    certificate::{participate, Participating},
    EventEnvelope,
};
use rust_decimal::Decimal;
use sqlx::{
    postgres::{PgArguments, PgQueryResult},
    query::Query,
    Acquire, PgConnection, PgExecutor, PgPool, Postgres,
};
use tracing::Instrument as _;

use crate::{
    accounting::AccountingStep,
    error::{ProjectionError, Result},
    types::{CapitalBaseRecalibrated, EntryFilled, MonthBoundaryReset, PositionClosedDomain},
};

const INHERIT_BUDGET_MODEL: &str = r#"COALESCE(
    (SELECT monthly_budget_model
     FROM monthly_state
     WHERE (year, month) < ($1::SMALLINT, $2::SMALLINT)
     ORDER BY year DESC, month DESC
     LIMIT 1),
    'hwm_v1'
)"#;

/// The step every `monthly_state` transaction takes first, right after
/// `BEGIN`: on a balance-account daemon its accounting step (ADR-0056 step
/// 8l-4), whose `advance` takes the cutover certificate's shared key before
/// the accounting rows; otherwise the key alone (8m-2b, 8m PLAN-r4 §6.7). A
/// refused step writes nothing.
async fn step(
    connection: &mut PgConnection,
    accounting: Option<&dyn AccountingStep>,
) -> Result<()> {
    match accounting {
        Some(step) => step.run(connection).await.map_err(ProjectionError::Accounting),
        None => participate(connection).await.map(drop).map_err(ProjectionError::from),
    }
}

/// One `monthly_state` statement, formerly autocommit, as one transaction:
/// `BEGIN`, [`step`], the statement and `COMMIT`, so the key and, on a
/// balance-account daemon, the accounting rows are taken before
/// `monthly_state`. `on` is the pool, or (8p-2) a connection its caller owns
/// and retires.
async fn write<'c>(
    on: impl Acquire<'c, Database = Postgres> + PgExecutor<'c>,
    accounting: Option<&dyn AccountingStep>,
    statement: Query<'_, Postgres, PgArguments>,
) -> Result<PgQueryResult> {
    let mut tx = on
        .begin()
        .instrument(
            tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 2_u64),
        )
        .await?;
    let mut rollback_observation = RollbackObservation::new();
    step(&mut tx, accounting).await?;
    let written = statement
        .execute(&mut *tx)
        .instrument(
            tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 1_u64),
        )
        .await?;
    tx.commit()
        .instrument(
            tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 3_u64),
        )
        .await?;
    rollback_observation.disarm();
    Ok(written)
}

/// The reset's payload, its year and its month.
fn reset_payload(envelope: &EventEnvelope) -> Result<(MonthBoundaryReset, i16, i16)> {
    let payload: MonthBoundaryReset =
        serde_json::from_value(envelope.payload.clone()).map_err(|e| {
            ProjectionError::InvalidPayload {
                event_type: envelope.event_type.clone(),
                reason: e.to_string(),
            }
        })?;

    let year = i16::try_from(payload.year).map_err(|_| ProjectionError::InvalidPayload {
        event_type: envelope.event_type.clone(),
        reason: format!("year out of range for SMALLINT: {}", payload.year),
    })?;
    let month = i16::try_from(payload.month).map_err(|_| ProjectionError::InvalidPayload {
        event_type: envelope.event_type.clone(),
        reason: format!("month out of range for SMALLINT: {}", payload.month),
    })?;
    Ok((payload, year, month))
}

pub(crate) async fn handle_month_boundary_reset<'c>(
    on: impl Acquire<'c, Database = Postgres> + PgExecutor<'c>,
    envelope: &EventEnvelope,
    accounting: Option<&dyn AccountingStep>,
) -> Result<()> {
    let (payload, year, month) = reset_payload(envelope)?;
    write(
        on,
        accounting,
        sqlx::query(include_str!("month_boundary_reset.sql"))
            .bind(year)
            .bind(month)
            .bind(payload.capital_base)
            .bind(payload.carried_positions_risk)
            .bind(payload.timestamp),
    )
    .await?;

    Ok(())
}

/// What a guarded boundary write on a caller-owned connection did (ADR-0056
/// step 8p-6, C-3 §1.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardedWrite {
    /// The month row was written and committed.
    Written,
    /// Another reset already landed in the month (R2): nothing written.
    ResetLanded,
    /// The event's stream has an open durable suspension: nothing written.
    Suspended,
}

/// [`handle_month_boundary_reset`]'s write as one statement guarded by the
/// durable suspension clause S: no open `stream_suspensions` row of the
/// event's tenant ($6) and stream ($7). `$CONFLICT` is the extra condition
/// of the conflict arm (8p-6's first reset: no reset landed). The row is the
/// clause's value and how many rows the write wrote.
const GUARDED_RESET: &str = r#"
WITH s AS (
    SELECT NOT EXISTS (
        SELECT 1 FROM stream_suspensions
        WHERE tenant_id = $6 AND stream_key = $7 AND cleared_at IS NULL
    ) AS open
), w AS (
    INSERT INTO monthly_state (
        year, month, capital_base, carried_risk, realized_loss, trades_opened,
        month_peak_net, monthly_budget_model, boundary_reset_at, created_at
    )
    SELECT $1, $2, $3, $4, 0, 0, 0,
        COALESCE(
            (SELECT monthly_budget_model
             FROM monthly_state
             WHERE (year, month) < ($1::SMALLINT, $2::SMALLINT)
             ORDER BY year DESC, month DESC
             LIMIT 1),
            'hwm_v1'
        ),
        $5, $5
    FROM s WHERE s.open
    ON CONFLICT (year, month) DO UPDATE SET
        capital_base = EXCLUDED.capital_base,
        carried_risk = EXCLUDED.carried_risk,
        realized_loss = 0,
        trades_opened = 0,
        month_peak_net = 0,
        boundary_reset_at = EXCLUDED.boundary_reset_at
    $CONFLICT
    RETURNING 1
)
SELECT s.open, (SELECT count(*) FROM w) AS written FROM s
"#;

/// A boundary reset's guarded write on a connection its caller owns:
/// `BEGIN`, [`step`], the one guarded statement, then `COMMIT` when it wrote
/// the row, else `ROLLBACK`, so a refused write moves no version. `landed`
/// adds R2: only onto a month whose `boundary_reset_at` is unset. S is
/// evaluated after the step, whose rows a suspension's writer also takes, so
/// a suspension committed before the step is seen and one committed after it
/// waits.
async fn guarded_reset(
    connection: &mut PgConnection,
    envelope: &EventEnvelope,
    accounting: &dyn AccountingStep,
    landed: bool,
) -> Result<GuardedWrite> {
    let (payload, year, month) = reset_payload(envelope)?;
    let statement = GUARDED_RESET.replace(
        "$CONFLICT",
        if landed {
            "WHERE monthly_state.boundary_reset_at IS NULL"
        } else {
            ""
        },
    );
    let mut tx = connection
        .begin()
        .instrument(
            tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 2_u64),
        )
        .await?;
    let mut rollback_observation = RollbackObservation::new();
    step(&mut tx, Some(accounting)).await?;
    if !landed {
        // 8p-2's zero reset may run before any accounting row exists, when
        // the step serializes nothing: wait for any uncommitted suspension
        // and hold back new ones, so the clause below sees what committed.
        sqlx::query("LOCK TABLE stream_suspensions IN SHARE MODE")
            .execute(&mut *tx)
            .instrument(
                tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 1_u64),
            )
            .await?;
    }
    let (open, written): (bool, i64) = sqlx::query_as(&statement)
        .bind(year)
        .bind(month)
        .bind(payload.capital_base)
        .bind(payload.carried_positions_risk)
        .bind(payload.timestamp)
        .bind(envelope.tenant_id)
        .bind(&envelope.stream_key)
        .fetch_one(&mut *tx)
        .instrument(
            tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 1_u64),
        )
        .await?;
    let outcome = match (open, written) {
        (true, 1) => GuardedWrite::Written,
        (false, _) => GuardedWrite::Suspended,
        _ => GuardedWrite::ResetLanded,
    };
    if outcome == GuardedWrite::Written {
        tx.commit()
            .instrument(
                tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 3_u64),
            )
            .await
            .map_err(ProjectionError::FirstBoundaryCommit)?;
        rollback_observation.disarm();
    } else {
        // Its own attempt is the rollback's observation.
        rollback_observation.disarm();
        tx.rollback()
            .instrument(
                tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 4_u64),
            )
            .await?;
    }
    Ok(outcome)
}

/// ADR-0056 step 8p-6: [`handle_month_boundary_reset`] only onto a month no
/// reset landed in (8p PLAN-r3 §6.6, the zero-basis PLAN's R2) and only on a
/// stream with no open durable suspension (C-3 §1.7), both checked by the
/// write itself under the accounting step's rows. `Suspended` is never
/// another writer's reset.
pub(crate) async fn handle_first_boundary_reset(
    connection: &mut PgConnection,
    envelope: &EventEnvelope,
    accounting: &dyn AccountingStep,
) -> Result<GuardedWrite> {
    guarded_reset(connection, envelope, accounting, true).await
}

/// ADR-0056 step 8p-2's zero reset apply on a caller-owned connection, with
/// C-3's durable suspension clause: `Written` or `Suspended`.
pub(crate) async fn handle_owned_month_boundary_reset(
    connection: &mut PgConnection,
    envelope: &EventEnvelope,
    accounting: &dyn AccountingStep,
) -> Result<GuardedWrite> {
    guarded_reset(connection, envelope, accounting, false).await
}

/// The recalibration's one statement, [`INHERIT_BUDGET_MODEL`] inlined: the
/// projector's own transaction and 8m-4's caller-owned one send this same
/// text.
const RECALIBRATE: &str = r#"
        INSERT INTO monthly_state (
            year, month, capital_base, carried_risk, realized_loss, trades_opened,
            month_peak_net, monthly_budget_model, created_at
        )
        VALUES (
            $1, $2, $3, $4, 0, 0, 0,
            COALESCE(
    (SELECT monthly_budget_model
     FROM monthly_state
     WHERE (year, month) < ($1::SMALLINT, $2::SMALLINT)
     ORDER BY year DESC, month DESC
     LIMIT 1),
    'hwm_v1'
),
            $5
        )
        ON CONFLICT (year, month) DO UPDATE SET
            capital_base = EXCLUDED.capital_base,
            carried_risk = EXCLUDED.carried_risk
        "#;

/// A recalibration's year, month and payload, refused when they do not fit.
fn recalibration(envelope: &EventEnvelope) -> Result<(i16, i16, CapitalBaseRecalibrated)> {
    let payload: CapitalBaseRecalibrated = serde_json::from_value(envelope.payload.clone())
        .map_err(|e| ProjectionError::InvalidPayload {
            event_type: envelope.event_type.clone(),
            reason: e.to_string(),
        })?;

    let year = i16::try_from(payload.year).map_err(|_| ProjectionError::InvalidPayload {
        event_type: envelope.event_type.clone(),
        reason: format!("year out of range for SMALLINT: {}", payload.year),
    })?;
    let month = i16::try_from(payload.month).map_err(|_| ProjectionError::InvalidPayload {
        event_type: envelope.event_type.clone(),
        reason: format!("month out of range for SMALLINT: {}", payload.month),
    })?;
    Ok((year, month, payload))
}

pub(crate) async fn handle_capital_base_recalibrated(
    pool: &PgPool,
    envelope: &EventEnvelope,
    accounting: Option<&dyn AccountingStep>,
) -> Result<()> {
    let (year, month, payload) = recalibration(envelope)?;
    write(
        pool,
        accounting,
        sqlx::query(RECALIBRATE)
            .bind(year)
            .bind(month)
            .bind(payload.new_capital_base)
            .bind(payload.carried_risk)
            .bind(payload.timestamp),
    )
    .await?;

    Ok(())
}

/// [`handle_capital_base_recalibrated`]'s statement alone, on a transaction
/// that already holds the certificate's key (ADR-0056 step 8m-4, 8m-4
/// PLAN-r2 split C): no `BEGIN`, step or `COMMIT`. Its caller made its own
/// conditional bump before it and commits the write with its receipt, or
/// drops both.
pub(crate) async fn handle_capital_base_recalibrated_participating(
    connection: &mut PgConnection,
    _key: &Participating,
    envelope: &EventEnvelope,
) -> Result<()> {
    let (year, month, payload) = recalibration(envelope)?;
    sqlx::query(RECALIBRATE)
        .bind(year)
        .bind(month)
        .bind(payload.new_capital_base)
        .bind(payload.carried_risk)
        .bind(payload.timestamp)
        .execute(connection)
        .instrument(
            tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 1_u64),
        )
        .await?;

    Ok(())
}

/// Add to the counters of the month's row, if it has one.
///
/// A fill or close before the row exists is not counted. The reset zeroes these
/// counters anyway, and neither the budget nor the API reads them: both charge
/// closes from `positions_current`. A replay from before the reset converges on
/// the same row, but a duplicate of one event after it counts twice.
///
/// A writer may be inserting the row right now, where the first UPDATE cannot
/// see it. Wait for it and look again, so the counter is not lost to a row that
/// commits a moment later. Only events before the month's first row take this
/// path. Each of the two transactions takes [`step`] first: the accounting
/// step on a balance-account daemon (ADR-0056 step 8l-4), else the
/// certificate's key alone (8m-2b), before `LOCK TABLE`.
async fn add_to_month_counters(
    pool: &PgPool,
    accounting: Option<&dyn AccountingStep>,
    occurred_at: DateTime<Utc>,
    trades_opened: i32,
    realized_loss: Decimal,
) -> Result<()> {
    const ADD: &str = "UPDATE monthly_state \
         SET trades_opened = trades_opened + $3, realized_loss = realized_loss + $4 \
         WHERE year = $1 AND month = $2";
    let year = occurred_at.year() as i16;
    let month = occurred_at.month() as i16;

    let updated = write(
        pool,
        accounting,
        sqlx::query(ADD).bind(year).bind(month).bind(trades_opened).bind(realized_loss),
    )
    .await?;
    if updated.rows_affected() > 0 {
        return Ok(());
    }

    let mut tx = pool
        .begin()
        .instrument(
            tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 2_u64),
        )
        .await?;
    let mut rollback_observation = RollbackObservation::new();
    step(&mut tx, accounting).await?;
    sqlx::query("LOCK TABLE monthly_state IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .instrument(
            tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 1_u64),
        )
        .await?;
    sqlx::query(ADD)
        .bind(year)
        .bind(month)
        .bind(trades_opened)
        .bind(realized_loss)
        .execute(&mut *tx)
        .instrument(
            tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 1_u64),
        )
        .await?;
    tx.commit()
        .instrument(
            tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 3_u64),
        )
        .await?;
    rollback_observation.disarm();

    Ok(())
}

/// Increment `trades_opened` for the month when an entry is filled.
///
/// Extracts year/month from the event timestamp.
pub(crate) async fn handle_entry_filled_monthly(
    pool: &PgPool,
    envelope: &EventEnvelope,
    accounting: Option<&dyn AccountingStep>,
) -> Result<()> {
    let _payload: EntryFilled = serde_json::from_value(envelope.payload.clone()).map_err(|e| {
        ProjectionError::InvalidPayload {
            event_type: envelope.event_type.clone(),
            reason: e.to_string(),
        }
    })?;

    add_to_month_counters(pool, accounting, envelope.occurred_at, 1, Decimal::ZERO).await
}

/// Add realized loss from a closed position to `monthly_state`.
///
/// Only net losses (realized_pnl - total_fees < 0) are counted, matching
/// ADR-0024. Wins do NOT offset losses.
pub(crate) async fn handle_position_closed_monthly(
    pool: &PgPool,
    envelope: &EventEnvelope,
    accounting: Option<&dyn AccountingStep>,
) -> Result<()> {
    let payload: PositionClosedDomain =
        serde_json::from_value(envelope.payload.clone()).map_err(|e| {
            ProjectionError::InvalidPayload {
                event_type: envelope.event_type.clone(),
                reason: e.to_string(),
            }
        })?;

    // ADR-0024: only count losses. Wins do NOT offset losses.
    let net = payload.realized_pnl - payload.total_fees;
    if net >= Decimal::ZERO {
        return Ok(());
    }

    add_to_month_counters(pool, accounting, envelope.occurred_at, 0, net.abs()).await
}

// The public SQLx Transaction Drop queues rollback while open. This only counts
// that application cleanup request; it never claims server acknowledgement.
struct RollbackObservation {
    origin: tracing::Span,
    armed: bool,
}
impl RollbackObservation {
    fn new() -> Self {
        Self {
            origin: tracing::Span::current(),
            armed: true,
        }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}
impl Drop for RollbackObservation {
    fn drop(&mut self) {
        if self.armed {
            tracing::info_span!(target: "robson_operation", parent: &self.origin, "operation_io", io_kind = 4_u64).in_scope(|| {});
        }
    }
}

#[cfg(test)]
mod tests {
    /// The shared recalibration statement is the one the handler formatted
    /// before 8m-4: the inherited budget model in place, unchanged.
    #[test]
    fn the_recalibration_statement_inlines_the_inherited_model() {
        let inlined = format!("            {},\n", super::INHERIT_BUDGET_MODEL);
        assert_eq!(super::RECALIBRATE.matches(&inlined).count(), 1);
    }
}
