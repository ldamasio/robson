//! ADR-0056 step 8p-6: month K's first boundary reset over its complete
//! revision (8p PLAN-r3 §6.6), its apply and its heal. No production caller
//! until the boundary tick composes it; the breaker reconciliation, the
//! broadcast, the recalibration, its pointer heal and engine capital are
//! later 8p-6 and 8p-8 work.
//!
//! Everything runs under the month's system stream lock (`system:
//! month_boundary:YYYY-MM`), never on a suspended stream. First one
//! read-only statement ([`VIEW`]) decides what the month owes:
//! - nothing yet: K's snapshot is pending or reopened (8p-5's, 8p-7's);
//! - the append: K is complete and no reset is recorded. One transaction within
//!   the client deadline: `BEGIN`, the bounds, the certificate's shared key,
//!   the bump and the CAS, the guard ([`GUARD`]: K's row locked, still complete
//!   at revision n with no reset recorded, R2's month with no landed reset,
//!   revision n's stored digest equal to the observed one), `E(B)` on revision
//!   n's anchor, unimpaired and equal to its `quote_B`, then the append of
//!   `MonthBoundaryReset{max(0, effective), Σ D_B}` with the month's command id
//!   and the reset and publication pointers, in that transaction, then
//!   `COMMIT`. Any failed clause rolls back with nothing appended. A digest
//!   that moved or an `E(B)` that no longer holds is a reopen cause, whose
//!   durable reopen is 8p-7's: until it lands the month stays complete but
//!   unpublished, so invalid, and the refusal names it;
//! - the heal: the reset is recorded and the month's `monthly_state` does not
//!   carry it. Only the one event stored under the command id and bound to the
//!   recorded reset is replayed, and never under a publication pointer past the
//!   reset;
//! - nothing: `monthly_state` carries that very event.
//!
//! The apply is the projector's guarded first-reset write on a connection
//! it owns, within the client deadline: it lands only on a month no reset
//! landed in, so another writer's reset is never overwritten; a failed apply
//! suspends the stream as 8p-2's does. A lost `COMMIT` answer of the append
//! is retired raw; the next poll finds the pointers it landed, or none, and
//! heals or appends. Crash point `BOUNDARY_AFTER_RESET_APPEND`: after the
//! append's `COMMIT`, before the apply.
use chrono::{DateTime, Datelike as _, NaiveDate, NaiveTime, SubsecRound as _, Utc};
use robson_eventlog::{
    append::append_event_tx, certificate::Participating, ActorType, EventEnvelope, EventLogError,
};
use robson_exec::order_journal::OrderJournal;
use robson_projector::{
    apply::{apply_first_boundary_reset_on, GuardedWrite},
    error::ProjectionError,
};
use rust_decimal::Decimal;
use sqlx::{postgres::PgRow, PgPool, Postgres, Row as _, Transaction};
use tracing::Instrument as _;
use uuid::Uuid;

// The test-only standalone first reset (C-3a §3.2) names these.
#[cfg(test)]
use super::reset_command_id;
use super::{begin, bounded, io, Failure, ENVELOPE};
#[cfg(test)]
use crate::event_streams::MONTH_STREAM_PREFIX;
use crate::{
    balance_accounting::{AccountingRefusal, BalanceAccounting},
    event_streams::EventStreams,
    ledger_connection::LedgerConnection,
    operation_observation::{job, Job},
    venue_ledger_store::{
        cash::{read_cash_state, CashQuery, CashState},
        definite_commit_rejection,
        settlement::CommissionAssets,
    },
};

/// The statement; `first_reset_view.sql` documents its parameters and row.
const VIEW: &str = include_str!("first_reset_view.sql");

/// The statement; `first_reset_guard.sql` documents its parameters and row.
const GUARD: &str = concat!(
    include_str!("first_reset_guard.sql"),
    include_str!("digest.sql"),
    "SELECT l.state, l.revision, l.effective_basis, l.reset_revision,
            l.anchor_id, l.anchor_as_of, l.quote_b, l.downside_total, l.d_fills, l.d_flows, l.d_legs,
            d.fills AS observed_fills, d.flows AS observed_flows, d.legs AS observed_legs,
            (SELECT m.boundary_reset_at FROM public.monthly_state m
             WHERE (m.year, m.month) = ($4, $5)) AS month_reset_at,
            NOT EXISTS (SELECT 1 FROM public.stream_suspensions u
             WHERE u.tenant_id = $1 AND u.stream_key = $6 AND u.cleared_at IS NULL) AS unsuspended
     FROM locked l CROSS JOIN boundary_digest d",
);

/// K's reset recorded once at revision $4 as $5 = max(0, effective), the
/// publication pointer equal to it, only from the row the guard locked.
const POINTERS: &str = "UPDATE public.boundary_snapshots SET reset_revision = $4, \
    reset_basis = $5, published_revision = $4, published_basis = $5 \
    WHERE (tenant_id, venue_id, month) = ($1, $2, $3) AND state = 'complete' AND revision = $4 \
    AND reset_revision IS NULL";

#[derive(Debug, thiserror::Error)]
pub(crate) enum Refusal {
    #[error("first reset refused: {0} is not the first day of a month")]
    Month(NaiveDate),
    #[error("first reset refused: {0} is before the month's boundary")]
    Early(DateTime<Utc>),
    #[error("first reset refused: {0} is suspended")]
    Suspended(String),
    #[error("first reset refused: the month has no snapshot row")]
    NoSnapshot,
    #[error("first reset refused: the snapshot is {state} at revision {revision}, not complete at {expected}")]
    Stale {
        state: String,
        revision: i32,
        expected: i32,
    },
    #[error("first reset refused: the month's reset is already recorded at revision {0}")]
    Recorded(i32),
    #[error(
        "first reset refused: another writer's reset is the month's (R2); it is never overwritten"
    )]
    Foreign,
    #[error("first reset refused: revision {0} has no stored row")]
    NoRevision(i32),
    #[error("first reset refused: revision {0} cannot be represented exactly in monthly_state")]
    Inexact(i32),
    #[error(
        "first reset refused: revision {revision}'s inputs changed (stored digest {stored:?}, \
         observed {observed:?}); its durable reopen is 8p-7's, not wired here, so nothing is \
         appended and the month stays invalid"
    )]
    InputsChanged {
        revision: i32,
        stored: (i64, i64, i64),
        observed: (i64, i64, i64),
    },
    #[error(
        "first reset refused: E(B) is impaired, undefined or no longer revision {0}'s quote_B; \
         its durable reopen is 8p-7's, not wired here, so nothing is appended and the month \
         stays invalid"
    )]
    CashChanged(i32),
    #[error("first reset refused: an event is already stored under the month's command id")]
    Duplicate,
    #[error("first reset refused: {0} snapshot rows took the reset where one was expected")]
    Pointers(u64),
    #[error(
        "first reset heal refused: {events} events under the month's command id, {bound} bound \
         to the recorded reset"
    )]
    Unbound { events: i64, bound: usize },
    #[error(
        "first reset heal refused: the publication pointer moved past the reset of revision {0} \
         and monthly_state does not carry it; the reset is never replayed under it"
    )]
    NewerPointer(i32),
}

/// What a call found and did, under the month's stream lock.
/// Test-only with [`first_reset`] (C-3a §3.2): production composes
/// `publication::publish`.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// No reset is owed yet: no snapshot row, or one pending or reopened
    /// with no reset recorded.
    NotDue,
    /// Appended with its pointers, then applied.
    Appended,
    /// The recorded reset's event, not yet carried, applied.
    Healed,
    /// `monthly_state` already carries the recorded reset's event.
    Reflected,
}

#[cfg(test)]
impl Outcome {
    /// The month's first reset is applied: the later breaker reconciliation
    /// and broadcast read this, whichever path applied it.
    pub(crate) fn applied(self) -> bool {
        !matches!(self, Self::NotDue)
    }
}

/// One row of [`VIEW`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ViewRow {
    pub(crate) state: String,
    pub(crate) revision: i32,
    pub(crate) reset_revision: Option<i32>,
    pub(crate) reset_basis: Option<Decimal>,
    pub(crate) published_revision: Option<i32>,
    pub(crate) published_basis: Option<Decimal>,
    pub(crate) reset_risk: Option<Decimal>,
    pub(crate) month_reset_at: Option<DateTime<Utc>>,
    pub(crate) month_base: Option<Decimal>,
    pub(crate) month_risk: Option<Decimal>,
    pub(crate) events: i64,
    /// The bound events' ids and timestamps, in stream order.
    pub(crate) bound: Vec<(Uuid, DateTime<Utc>)>,
}

impl ViewRow {
    fn decode(row: &PgRow) -> Result<Self, sqlx::Error> {
        let ids: Option<Vec<Uuid>> = row.try_get("bound_ids")?;
        let at: Option<Vec<DateTime<Utc>>> = row.try_get("bound_at")?;
        Ok(Self {
            state: row.try_get("state")?,
            revision: row.try_get("revision")?,
            reset_revision: row.try_get("reset_revision")?,
            reset_basis: row.try_get("reset_basis")?,
            published_revision: row.try_get("published_revision")?,
            published_basis: row.try_get("published_basis")?,
            reset_risk: row.try_get("reset_risk")?,
            month_reset_at: row.try_get("month_reset_at")?,
            month_base: row.try_get("month_base")?,
            month_risk: row.try_get("month_risk")?,
            events: row.try_get("events")?,
            bound: ids.unwrap_or_default().into_iter().zip(at.unwrap_or_default()).collect(),
        })
    }
}

/// What [`classify`] decided the month owes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    NotDue,
    Append { revision: i32 },
    Heal { event_id: Uuid },
    Reflected,
}

/// The month's step from its view: the append only onto a complete row with
/// no reset recorded and no reset landed; the heal only of the one event
/// bound to the recorded reset, with the pointer still at it and the month
/// not reset by anyone; reflected only when the month carries that event.
pub(crate) fn classify(row: Option<&ViewRow>) -> Result<Step, Refusal> {
    let Some(row) = row else {
        return Ok(Step::NotDue);
    };
    let Some(reset) = row.reset_revision else {
        if row.state != "complete" {
            return Ok(Step::NotDue);
        }
        if row.month_reset_at.is_some() {
            return Err(Refusal::Foreign);
        }
        return Ok(Step::Append { revision: row.revision });
    };
    let (event_id, at) = match (row.events, row.bound.as_slice()) {
        (1, [one]) => *one,
        (events, bound) => {
            return Err(Refusal::Unbound { events, bound: bound.len() });
        },
    };
    let carried = row.month_reset_at == Some(at);
    if row.published_revision != Some(reset) {
        // A later publication follows only an applied reset; its own heal
        // is not this step's.
        return if carried {
            Ok(Step::Reflected)
        } else {
            Err(Refusal::NewerPointer(reset))
        };
    }
    let same = (row.month_base, row.month_risk) == (row.reset_basis, row.reset_risk);
    match row.month_reset_at {
        None => Ok(Step::Heal { event_id }),
        Some(_) if carried && same => Ok(Step::Reflected),
        Some(_) => Err(Refusal::Foreign),
    }
}

/// One row of [`GUARD`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuardRow {
    pub(crate) state: String,
    pub(crate) revision: i32,
    pub(crate) effective_basis: Option<Decimal>,
    pub(crate) reset_revision: Option<i32>,
    pub(crate) anchor: Option<(Uuid, DateTime<Utc>)>,
    pub(crate) quote_b: Option<Decimal>,
    pub(crate) downside_total: Option<Decimal>,
    pub(crate) stored: Option<(i64, i64, i64)>,
    pub(crate) observed: (i64, i64, i64),
    pub(crate) month_reset_at: Option<DateTime<Utc>>,
    /// C-3 §1.7's S: no open durable suspension of the month's stream.
    pub(crate) unsuspended: bool,
}

impl GuardRow {
    fn decode(row: &PgRow) -> Result<Self, sqlx::Error> {
        let anchor_id: Option<Uuid> = row.try_get("anchor_id")?;
        let anchor_as_of: Option<DateTime<Utc>> = row.try_get("anchor_as_of")?;
        let d_fills: Option<i64> = row.try_get("d_fills")?;
        let d_flows: Option<i64> = row.try_get("d_flows")?;
        let d_legs: Option<i64> = row.try_get("d_legs")?;
        Ok(Self {
            state: row.try_get("state")?,
            revision: row.try_get("revision")?,
            effective_basis: row.try_get("effective_basis")?,
            reset_revision: row.try_get("reset_revision")?,
            anchor: anchor_id.zip(anchor_as_of),
            quote_b: row.try_get("quote_b")?,
            downside_total: row.try_get("downside_total")?,
            stored: d_fills.zip(d_flows).zip(d_legs).map(|((f, w), l)| (f, w, l)),
            observed: (
                row.try_get("observed_fills")?,
                row.try_get("observed_flows")?,
                row.try_get("observed_legs")?,
            ),
            month_reset_at: row.try_get("month_reset_at")?,
            unsuspended: row.try_get("unsuspended")?,
        })
    }
}

/// What the guard approved for revision n's reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Approved {
    pub(crate) revision: i32,
    /// max(0, effective basis): the reset's `capital_base` and its pointers.
    pub(crate) basis: Decimal,
    /// Σ D_B of revision n: the reset's `carried_positions_risk`.
    pub(crate) risk: Decimal,
    pub(crate) anchor: (Uuid, DateTime<Utc>),
    pub(crate) quote_b: Decimal,
}

/// The guard's row: K complete at exactly revision `n` with no reset
/// recorded, no reset landed in the month (R2), revision n's row present and
/// its stored digest the observed one.
pub(crate) fn qualify_guard(rows: &[GuardRow], n: i32) -> Result<Approved, Refusal> {
    let [row] = rows else {
        return Err(Refusal::NoSnapshot);
    };
    if row.state != "complete" || row.revision != n {
        return Err(Refusal::Stale {
            state: row.state.clone(),
            revision: row.revision,
            expected: n,
        });
    }
    if let Some(recorded) = row.reset_revision {
        return Err(Refusal::Recorded(recorded));
    }
    if row.month_reset_at.is_some() {
        return Err(Refusal::Foreign);
    }
    let (Some(effective), Some(anchor), Some(quote_b), Some(risk), Some(stored)) =
        (row.effective_basis, row.anchor, row.quote_b, row.downside_total, row.stored)
    else {
        return Err(Refusal::NoRevision(n));
    };
    if stored != row.observed {
        return Err(Refusal::InputsChanged {
            revision: n,
            stored,
            observed: row.observed,
        });
    }
    let basis = effective.max(Decimal::ZERO);
    let exact = |amount: Decimal| {
        amount.normalize().scale() <= 8 && amount.abs() < Decimal::from(10_i64.pow(12))
    };
    if !exact(basis) || !exact(risk) {
        return Err(Refusal::Inexact(n));
    }
    Ok(Approved {
        revision: n,
        basis,
        risk,
        anchor,
        quote_b,
    })
}

/// `E(B)` still revision n's: on its anchor, unimpaired, equal to `quote_B`.
pub(crate) fn qualify_cash(approved: &Approved, cash: &CashState) -> Result<(), Refusal> {
    let expected = &cash.expected;
    let holds = expected.anchor == Some(approved.anchor)
        && !expected.impaired
        && expected.value == Some(approved.quote_b);
    holds.then_some(()).ok_or(Refusal::CashChanged(approved.revision))
}

/// Month `month`'s first reset, appended, healed or found carried, under its
/// stream lock; `assets` are the venue rules' exact commission assets, as
/// `E(B)` takes them. `now` is the reset's timestamp, kept to the
/// microsecond the database stores. Test-only (C-3a §3.2): production
/// composes `publication::publish`, which appends and applies this reset.
#[cfg(test)]
pub(crate) async fn first_reset(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    streams: &EventStreams,
    journal: &OrderJournal,
    month: NaiveDate,
    now: DateTime<Utc>,
    assets: &[CommissionAssets<'_>],
) -> Result<Outcome, Failure> {
    let b = boundary(month)?;
    if now < b {
        return Err(Refusal::Early(now).into());
    }
    let (year, number) = (month.year(), month.month());
    let stream = format!("{MONTH_STREAM_PREFIX}{year:04}-{number:02}");
    let _stream = streams.lock(&stream).await;
    if streams.is_suspended(&stream) {
        return Err(Refusal::Suspended(stream).into());
    }
    let command = reset_command_id(accounting.venue.as_str(), year, number);
    let row = view(pool, accounting, month, &stream, command).await?;
    let (event_id, outcome) = match classify(row.as_ref())? {
        Step::NotDue => return Ok(Outcome::NotDue),
        Step::Reflected => return Ok(Outcome::Reflected),
        Step::Heal { event_id } => (event_id, Outcome::Healed),
        Step::Append { revision } => {
            let reset = Reset {
                month,
                revision,
                stream: &stream,
                command,
                now,
                assets,
            };
            (append(pool, accounting, &reset).await?, Outcome::Appended)
        },
    };
    apply(pool, accounting, streams, journal, month, &stream, command, event_id).await?;
    if outcome == Outcome::Healed {
        // Durable evidence is the pointer and monthly_state; this logs which
        // stored event the heal replayed.
        tracing::warn!(%event_id, %month, "Boundary first reset healed: its stored event applied");
    }
    Ok(outcome)
}

/// B, the first instant of `month`.
pub(crate) fn boundary(month: NaiveDate) -> Result<DateTime<Utc>, Refusal> {
    let first = month.with_day(1) == Some(month);
    first
        .then(|| month.and_time(NaiveTime::MIN).and_utc())
        .ok_or(Refusal::Month(month))
}

/// [`VIEW`], one read-only statement on the pool within the client deadline.
async fn view(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    month: NaiveDate,
    stream: &str,
    command: Uuid,
) -> Result<Option<ViewRow>, Failure> {
    let read = async {
        let row = sqlx::query(VIEW)
            .bind(accounting.tenant_id)
            .bind(accounting.venue.as_str())
            .bind(month)
            .bind(month.year() as i16)
            .bind(month.month() as i16)
            .bind(stream)
            .bind(command)
            .fetch_optional(pool)
            .instrument(io(1))
            .await?;
        row.as_ref().map(ViewRow::decode).transpose()
    };
    bounded(read).await
}

/// One append's inputs.
pub(crate) struct Reset<'a> {
    pub(crate) month: NaiveDate,
    /// The revision the view found complete.
    pub(crate) revision: i32,
    pub(crate) stream: &'a str,
    pub(crate) command: Uuid,
    pub(crate) now: DateTime<Utc>,
    pub(crate) assets: &'a [CommissionAssets<'a>],
}

/// The append transaction within the client deadline: committed only with
/// the event and both pointers, rolled back on any refusal, its connection
/// retired raw when it ends unfinished. The appended event's id.
pub(crate) async fn append(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    reset: &Reset<'_>,
) -> Result<Uuid, Failure> {
    job(Job::BoundaryFirstReset, bounded(append_transaction(pool, accounting, reset))).await
}

async fn append_transaction(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    reset: &Reset<'_>,
) -> Result<Uuid, Failure> {
    let mut held = LedgerConnection::new(pool.acquire().await?);
    let (mut tx, key) = begin(&mut held).await?;
    // A certified month has its accounting row (the cutover wrote it):
    // without it the step would serialize nothing.
    accounting
        .advance_participating(&mut tx, &key)
        .await?
        .ok_or(AccountingRefusal::NoAccountingRow)?;
    let decided = guarded_append(&mut tx, &key, accounting, reset).await?;
    match decided {
        Ok(_) => tx.commit().instrument(io(3)).await?,
        Err(_) => tx.rollback().instrument(io(4)).await?,
    }
    held.finished = true;
    let event_id = decided?;
    robson_exec::crash_point!(BOUNDARY_AFTER_RESET_APPEND);
    Ok(event_id)
}

/// The guard, `E(B)`, the append and the pointers on the append's
/// transaction. A qualification refusal is `Ok(Err)`, for the caller to roll
/// back; a database error is `Err`, and the connection is retired.
async fn guarded_append(
    tx: &mut Transaction<'_, Postgres>,
    _key: &Participating,
    accounting: &BalanceAccounting,
    reset: &Reset<'_>,
) -> Result<Result<Uuid, Refusal>, Failure> {
    let (tenant, venue) = (accounting.tenant_id, accounting.venue.as_str());
    let (year, number) = (reset.month.year(), reset.month.month());
    let rows = sqlx::query(GUARD)
        .bind(tenant)
        .bind(venue)
        .bind(reset.month)
        .bind(year as i16)
        .bind(number as i16)
        .bind(reset.stream)
        .fetch_all(&mut **tx)
        .instrument(io(1))
        .await?;
    let rows = rows.iter().map(GuardRow::decode).collect::<Result<Vec<_>, _>>()?;
    if rows.iter().any(|row| !row.unsuspended) {
        // C-3 §1.7: another process's durable suspension, after the step.
        return Ok(Err(Refusal::Suspended(reset.stream.to_string())));
    }
    let approved = match qualify_guard(&rows, reset.revision) {
        Ok(approved) => approved,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let query = CashQuery {
        tenant_id: tenant,
        venue: &accounting.venue,
        t: boundary(reset.month)?,
        now: reset.now,
        assets: reset.assets,
    };
    let cash = read_cash_state(tx, &query).instrument(io(1)).await?;
    if let Err(refusal) = qualify_cash(&approved, &cash) {
        return Ok(Err(refusal));
    }
    let event = robson_domain::Event::MonthBoundaryReset {
        capital_base: approved.basis,
        carried_positions_risk: approved.risk,
        month: number,
        year,
        timestamp: reset.now.trunc_subsecs(6),
    };
    let payload = serde_json::to_value(&event)?;
    let stored = robson_eventlog::Event::new(tenant, reset.stream, event.event_type(), payload)
        .with_actor(ActorType::Daemon, Some("robsond".to_string()))
        .with_command_id(reset.command);
    let event_id = match append_event_tx(&mut *tx, reset.stream, None, stored).await {
        Ok(event_id) => event_id,
        Err(EventLogError::IdempotentDuplicate(_)) => return Ok(Err(Refusal::Duplicate)),
        Err(error) => return Err(error.into()),
    };
    let written = sqlx::query(POINTERS)
        .bind(tenant)
        .bind(venue)
        .bind(reset.month)
        .bind(approved.revision)
        .bind(approved.basis)
        .execute(&mut **tx)
        .instrument(io(1))
        .await?
        .rows_affected();
    if written != 1 {
        return Ok(Err(Refusal::Pointers(written)));
    }
    Ok(Ok(event_id))
}

/// The stored event's guarded apply on a connection it owns, within the
/// client deadline: only the month's reset under its command id, only onto a
/// month no reset landed in. A failed apply suspends the stream and records
/// it; a refused one (another writer's reset landed first) writes nothing.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    streams: &EventStreams,
    journal: &OrderJournal,
    month: NaiveDate,
    stream: &str,
    command: Uuid,
    event_id: Uuid,
) -> Result<(), Failure> {
    let mut failed_seq = None;
    let work = async {
        let mut held = LedgerConnection::new(pool.acquire().await?);
        let fetch = sqlx::query_as::<_, EventEnvelope>(ENVELOPE).bind(event_id);
        let envelope = fetch.fetch_one(held.connection()).instrument(io(1)).await?;
        if envelope.stream_key != stream || envelope.command_id != Some(command) {
            held.finished = true;
            return Ok(Err(Refusal::Unbound { events: 1, bound: 0 }));
        }
        failed_seq = Some(envelope.seq);
        let written =
            apply_first_boundary_reset_on(held.connection(), &envelope, accounting).await?;
        held.finished = true;
        Ok::<_, Failure>(match written {
            GuardedWrite::Written => Ok(()),
            GuardedWrite::ResetLanded => Err(Refusal::Foreign),
            // C-3 §1.7: a durable suspension is never another writer's reset.
            GuardedWrite::Suspended => Err(Refusal::Suspended(stream.to_string())),
        })
    };
    match job(Job::BoundaryApply, bounded(work)).await {
        Ok(applied) => Ok(applied?),
        Err(error) => {
            let message = format!("applying the month's first reset {event_id}: {error}");
            if apply_may_have_committed(error.as_ref()) {
                // The first connection is retired. Only a fresh read binding
                // the same event to its projection resolves the uncertainty.
                let durable = view(pool, accounting, month, stream, command).await;
                if let Ok(Some(row)) = durable {
                    if matches!(row.bound.as_slice(), [(id, _)] if *id == event_id)
                        && matches!(classify(Some(&row)), Ok(Step::Reflected))
                    {
                        return Ok(());
                    }
                }
                return Err(message.into());
            }
            if let Some(suspension) = streams.suspend(journal.gate(), stream, failed_seq, &message)
            {
                // The journal's retry loop writes it, uncounted, as 8p-2's.
                io(7).in_scope(|| {});
                journal.record_suspension(suspension);
            }
            Err(message.into())
        },
    }
}

fn apply_may_have_committed(error: &(dyn std::error::Error + 'static)) -> bool {
    if error.is::<tokio::time::error::Elapsed>() {
        return true;
    }
    let Some(ProjectionError::FirstBoundaryCommit(error)) = error.downcast_ref() else {
        return false;
    };
    !matches!(error, sqlx::Error::Database(database)
        if database.try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
            .is_some_and(|pg| definite_commit_rejection(pg.severity(), pg.code())))
}

#[cfg(test)]
#[path = "first_reset_tests.rs"]
pub(in crate::boundary) mod tests;
