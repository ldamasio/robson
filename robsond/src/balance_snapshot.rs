#![cfg_attr(
    not(test),
    allow(dead_code, reason = "8l-8b and 8l-8c consume the snapshot")
)]
//! ADR-0056 step 8l-8a2: the balance-account budget snapshot (DESIGN-r6 §2,
//! v16 §3.7.3 "Snapshot"). One `REPEATABLE READ READ ONLY` transaction reads
//! the month's validity facts, the settlement barrier without this process's
//! proven-unsent intents, the cash state, the cohort net and the open-leg
//! valuation; a version re-read after `COMMIT` and the gate's marks, taken in
//! the gate's critical section before and after, decide whether the figures
//! may be used. Nine statements, a 2 s client deadline, no row lock, no write.
//!
//! No production caller yet: 8l-8b (admission, MonthlyHalt, `/status`) and
//! 8l-8c (engine capital, producers, the month view) consume it. It never
//! reads a position-account reader nor the month's peak (SD14).
use std::{sync::LazyLock, time::Duration};

use chrono::{DateTime, Datelike as _, NaiveDate, Utc};
use robson_exec::{
    balance_valuation::LegValue,
    gate::{InvalidityMarks, PendingEvidence},
    order_journal::OrderJournal,
    venue::VenueId,
};
use rust_decimal::Decimal;
use sqlx::{Connection as _, FromRow as _, PgPool, Row as _};
use tracing::Instrument as _;
use uuid::Uuid;

use crate::{
    balance_accounting::{BalanceAccounting, BOUNDS},
    boundary::{
        io, reset_command_id,
        validity::{self, Facts, Invalid, FACTS_DIGEST, FACTS_HEAD, FACTS_TAIL},
        Failure,
    },
    event_streams::EventStreams,
    ledger_connection::LedgerConnection,
    venue_ledger_store::{
        cash::{read_cash_state, CashQuery},
        settlement::{read_settlement_excluding, CommissionAssets, SettlementQuery},
        trade_accounting::{read_cohort_net, CohortNetError, CohortNetQuery},
        valuation::{read_valuation, ValuationError, ValuationQuery},
    },
};

/// The whole read's client deadline (DESIGN-r6 §2.3).
pub(crate) const CLIENT_DEADLINE: Duration = Duration::from_secs(2);

/// FACTS′: 8p-8's FACTS with, in the same statement, the version row's
/// version, the transaction's timestamp, the bound account's uid and the
/// month's carried legs at any revision. $1 tenant, $2 venue, $3 month, $4 B,
/// $5 the first reset's command, $6 its stream, $7 the account scope.
static SNAPSHOT_FACTS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{FACTS_HEAD}{FACTS_DIGEST}, validity AS (\n{FACTS_TAIL})\n\
         SELECT v.*, g.version, transaction_timestamp() AS read_at,\n\
         (SELECT a.uid FROM public.venue_accounts a\n\
          WHERE (a.tenant_id, a.venue_id, a.account_scope) = ($1, $2, $7)) AS account_uid,\n\
         (SELECT count(*) FROM public.boundary_carried_legs c\n\
          WHERE (c.tenant_id, c.venue_id, c.month) = ($1, $2, $3)) AS carried\n\
         FROM validity v\n\
         LEFT JOIN public.accounting_state g ON (g.tenant_id, g.venue_id) = ($1, $2)\n"
    )
});

/// Step 10: the version again, after `COMMIT`, in a fresh statement snapshot.
const VERSION: &str =
    "SELECT version FROM public.accounting_state WHERE (tenant_id, venue_id) = ($1, $2)";

/// Why a snapshot's figures may not be used. Every applicable reason is
/// collected; none is ever read as a zero figure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SnapshotInvalid {
    /// 8p-8's month validity (its first reason).
    Month(Invalid),
    /// The transaction's or the end check's clock is in another month.
    MonthChanged,
    /// K's published revision has a carried leg, open or closed (D2′, until
    /// 8p-9's carried-excess readers).
    Carried,
    /// An open leg whose latent is the carried excess's, with no carried row.
    CarriedOpen,
    /// The cohort net refused (a leg's facts, or not representable).
    CohortNet(String),
    /// The valuation refused (a cap, a leg, a mark, a pool).
    Valuation(String),
    /// Venue evidence pending at the capture or the end check.
    Pending,
    /// A stream suspended in memory at the capture or the end check.
    Suspended,
    /// The invalidity generation moved between the capture and the end check.
    Moved,
    /// A writer committed after the read's snapshot was fixed.
    VersionMoved,
}

/// What a snapshot read; its figures are meaningful only when `invalid` is
/// empty (DESIGN-r6 §2.2), and are filled whenever the statements answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BalanceSnapshot {
    pub(crate) snapshot_id: Uuid,
    pub(crate) month: NaiveDate,
    pub(crate) read_at: DateTime<Utc>,
    pub(crate) version: i64,
    pub(crate) generation: u64,
    pub(crate) invalid: Vec<SnapshotInvalid>,
    pub(crate) effective_basis: Option<Decimal>,
    pub(crate) halt_basis: Option<Decimal>,
    pub(crate) correction_closed: bool,
    pub(crate) withdrawal_fence: bool,
    pub(crate) realized_net: Option<Decimal>,
    pub(crate) latent: Option<Decimal>,
    pub(crate) unrealized: Option<Decimal>,
    pub(crate) marked_inventory: Option<Decimal>,
    pub(crate) legs: Vec<LegValue>,
    pub(crate) expected_now: Option<Decimal>,
    pub(crate) source: SourceIdentity,
    /// The symbols the read valued and settled (its commission-asset
    /// inputs), for 8l-8c2's producers.
    pub(crate) operated: Vec<String>,
}

impl BalanceSnapshot {
    pub(crate) fn valid(&self) -> bool {
        self.invalid.is_empty()
    }
}

/// The account the snapshot's ledger is bound to (DESIGN-r6 §4.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceIdentity {
    pub(crate) tenant: Uuid,
    pub(crate) venue: VenueId,
    pub(crate) scope: String,
    pub(crate) uid: Option<String>,
}

/// A point inside the read where a test pauses it (DESIGN-r6 §6 test 2).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    clippy::enum_variant_names,
    reason = "each names the point after which the read pauses"
)]
pub(crate) enum Step {
    AfterCapture,
    AfterBegin,
    AfterBounds,
    AfterFacts,
    AfterSettlement,
    AfterCash,
    AfterCohort,
    AfterValuation,
    AfterCommit,
    AfterVersion,
}

#[cfg(test)]
pub(crate) type Seam = tokio::sync::mpsc::UnboundedSender<(Step, tokio::sync::oneshot::Sender<()>)>;

pub(crate) struct SnapshotInputs<'a> {
    pub(crate) now: DateTime<Utc>,
    pub(crate) assets: &'a [CommissionAssets<'a>],
    pub(crate) marks: &'a [(&'a str, Decimal)],
    /// The end check's clock (step 11); `Utc::now` in production.
    pub(crate) clock: &'a (dyn Fn() -> DateTime<Utc> + Send + Sync),
    #[cfg(test)]
    pub(crate) seam: Option<Seam>,
}

#[cfg(test)]
async fn pause(inputs: &SnapshotInputs<'_>, step: Step) {
    if let Some(seam) = &inputs.seam {
        let (resume, resumed) = tokio::sync::oneshot::channel();
        if seam.send((step, resume)).is_ok() {
            let _ = resumed.await;
        }
    }
}

#[cfg(not(test))]
async fn pause(_: &SnapshotInputs<'_>, _: ()) {}

macro_rules! seam {
    ($inputs:expr, $step:ident) => {{
        #[cfg(test)]
        pause($inputs, Step::$step).await;
        #[cfg(not(test))]
        pause($inputs, ()).await;
    }};
}

#[derive(sqlx::FromRow)]
struct Extra {
    version: Option<i64>,
    read_at: DateTime<Utc>,
    account_uid: Option<String>,
    carried: i64,
}

/// The statements' answers, before the memory end check.
struct Read {
    facts: Facts,
    extra: Extra,
    settlement: crate::venue_ledger_store::settlement::SettlementBarrier,
    cash: crate::venue_ledger_store::cash::CashState,
    cohort: Result<Decimal, String>,
    valuation: Result<robson_exec::balance_valuation::Valuation, String>,
    version_after: Option<i64>,
}

/// Read one snapshot of `inputs.now`'s UTC month (DESIGN-r6 §2.1). `Err` is
/// no answer (the database, the deadline, a statement): every consumer reads
/// it as invalid. The connection of a failed read is retired.
pub(crate) async fn read(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    streams: &EventStreams,
    journal: &OrderJournal,
    inputs: &SnapshotInputs<'_>,
) -> Result<BalanceSnapshot, Failure> {
    let month = inputs.now.date_naive().with_day(1).expect("a month has a first day");
    let gate = journal.gate();
    // Step 1: the marks and the suspensions in one gate critical section,
    // then the proven-unsent set under the journal's memory (not nested).
    let (start, suspended_at_start) = streams.marks_and_suspended(gate);
    let proven_unsent = journal.proven_unsent();
    seam!(inputs, AfterCapture);

    let read = tokio::time::timeout(
        CLIENT_DEADLINE,
        statements(pool, accounting, month, &proven_unsent, inputs),
    )
    .await
    .map_err(|_| -> Failure { "the balance snapshot passed its client deadline".into() })??;

    // Step 11: the end check, in one gate critical section.
    let (end, suspended_at_end) = streams.marks_and_suspended(gate);
    let clock_month = (inputs.clock)().date_naive().with_day(1).expect("a first day");
    Ok(conclude(accounting, month, inputs, read, Memory {
        start,
        end,
        suspended: suspended_at_start || suspended_at_end,
        clock_month,
    }))
}

struct Memory {
    start: InvalidityMarks,
    end: InvalidityMarks,
    suspended: bool,
    clock_month: NaiveDate,
}

/// Steps 1 and 11's verdict: pending evidence at either end, a suspension
/// at either end, a generation move between them.
fn memory_reasons(memory: &Memory) -> Vec<SnapshotInvalid> {
    let mut invalid = Vec::new();
    if memory.start.pending == PendingEvidence::Pending
        || memory.end.pending == PendingEvidence::Pending
    {
        invalid.push(SnapshotInvalid::Pending);
    }
    if memory.suspended {
        invalid.push(SnapshotInvalid::Suspended);
    }
    if memory.end.generation != memory.start.generation {
        invalid.push(SnapshotInvalid::Moved);
    }
    invalid
}

/// Steps 2 to 10 on one connection, retired unless all of them answered.
async fn statements(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    month: NaiveDate,
    proven_unsent: &[Uuid],
    inputs: &SnapshotInputs<'_>,
) -> Result<Read, Failure> {
    let b = month.and_hms_opt(0, 0, 0).expect("midnight").and_utc();
    let venue = accounting.venue.as_str();
    let settlement_query = SettlementQuery {
        tenant_id: accounting.tenant_id,
        venue: &accounting.venue,
        month,
        now: inputs.now,
        assets: inputs.assets,
    };
    let mut held = LedgerConnection::new(pool.acquire().await?);
    let mut tx = held
        .connection()
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .instrument(io(2))
        .await?;
    seam!(inputs, AfterBegin);
    // BOUNDS is the transaction's first statement: it fixes the snapshot.
    sqlx::query(BOUNDS).execute(&mut *tx).instrument(io(1)).await?;
    seam!(inputs, AfterBounds);
    let row = sqlx::query(SNAPSHOT_FACTS.as_str())
        .bind(accounting.tenant_id)
        .bind(venue)
        .bind(month)
        .bind(b)
        .bind(reset_command_id(venue, month.year(), month.month()))
        .bind(format!("system:month_boundary:{}", month.format("%Y-%m")))
        .bind(&accounting.account_scope)
        .fetch_one(&mut *tx)
        .instrument(io(1))
        .await?;
    let facts = Facts::from_row(&row)?;
    let extra = Extra::from_row(&row)?;
    seam!(inputs, AfterFacts);
    let settlement = read_settlement_excluding(&mut tx, &settlement_query, proven_unsent)
        .instrument(io(1))
        .await?;
    seam!(inputs, AfterSettlement);
    let cash = read_cash_state(&mut tx, &CashQuery {
        tenant_id: accounting.tenant_id,
        venue: &accounting.venue,
        t: b,
        now: inputs.now,
        assets: inputs.assets,
    })
    .instrument(io(1))
    .await?;
    seam!(inputs, AfterCash);
    let cohort = match read_cohort_net(&mut tx, &CohortNetQuery {
        tenant_id: accounting.tenant_id,
        venue: &accounting.venue,
        month,
        assets: inputs.assets,
    })
    .instrument(io(1))
    .await
    {
        Ok(net) => Ok(net),
        Err(error @ (CohortNetError::Store(_) | CohortNetError::Snapshot(_))) => {
            return Err(error.into())
        },
        Err(refusal) => Err(refusal.to_string()),
    };
    seam!(inputs, AfterCohort);
    let valuation = match read_valuation(&mut tx, &ValuationQuery {
        tenant_id: accounting.tenant_id,
        venue: &accounting.venue,
        month,
        marks: inputs.marks,
    })
    .instrument(io(1))
    .await
    {
        Ok(book) => Ok(book.valuation),
        Err(error @ (ValuationError::Store(_) | ValuationError::Snapshot(_))) => {
            return Err(error.into())
        },
        Err(refusal) => Err(refusal.to_string()),
    };
    seam!(inputs, AfterValuation);
    tx.commit().instrument(io(3)).await?;
    seam!(inputs, AfterCommit);
    let version_after: Option<i64> = sqlx::query(VERSION)
        .bind(accounting.tenant_id)
        .bind(venue)
        .fetch_optional(held.connection())
        .instrument(io(1))
        .await?
        .map(|row| row.try_get("version"))
        .transpose()?;
    seam!(inputs, AfterVersion);
    held.finished = true;
    Ok(Read {
        facts,
        extra,
        settlement,
        cash,
        cohort,
        valuation,
        version_after,
    })
}

fn conclude(
    accounting: &BalanceAccounting,
    month: NaiveDate,
    inputs: &SnapshotInputs<'_>,
    read: Read,
    memory: Memory,
) -> BalanceSnapshot {
    let Read {
        facts,
        extra,
        settlement,
        cash,
        cohort,
        valuation,
        version_after,
    } = read;
    let withdrawal_fence = cash.withdrawal_fence;
    let expected_now = cash.expected_now;
    let query = SettlementQuery {
        tenant_id: accounting.tenant_id,
        venue: &accounting.venue,
        month,
        now: inputs.now,
        assets: inputs.assets,
    };
    let validity = validity::qualify(facts, &query, settlement, cash);
    let mut invalid = Vec::new();
    if let Some(reason) = validity.invalid {
        invalid.push(SnapshotInvalid::Month(reason));
    }
    if memory.clock_month != month {
        invalid.push(SnapshotInvalid::MonthChanged);
    }
    if extra.carried != 0 {
        invalid.push(SnapshotInvalid::Carried);
    }
    if let Err(reason) = &cohort {
        invalid.push(SnapshotInvalid::CohortNet(reason.clone()));
    }
    match &valuation {
        Ok(valued) if valued.legs.iter().any(|leg| leg.latent.is_none()) => {
            invalid.push(SnapshotInvalid::CarriedOpen)
        },
        Ok(_) => {},
        Err(reason) => invalid.push(SnapshotInvalid::Valuation(reason.clone())),
    }
    invalid.extend(memory_reasons(&memory));
    let version = extra.version.unwrap_or_default();
    if extra.version.is_none() || version_after != extra.version {
        invalid.push(SnapshotInvalid::VersionMoved);
    }
    let (latent, unrealized, marked_inventory, legs) = match valuation {
        Ok(valued) => (
            Some(valued.latent),
            Some(valued.unrealized),
            Some(valued.marked_inventory),
            valued.legs,
        ),
        Err(_) => (None, None, None, Vec::new()),
    };
    BalanceSnapshot {
        snapshot_id: Uuid::now_v7(),
        month,
        read_at: extra.read_at,
        version,
        generation: memory.start.generation,
        invalid,
        effective_basis: validity.effective_basis,
        halt_basis: validity.halt_basis,
        correction_closed: validity.correction_closed,
        withdrawal_fence,
        realized_net: cohort.ok(),
        latent,
        unrealized,
        marked_inventory,
        legs,
        expected_now,
        source: SourceIdentity {
            tenant: accounting.tenant_id,
            venue: accounting.venue.clone(),
            scope: accounting.account_scope.clone(),
            uid: extra.account_uid,
        },
        operated: inputs.assets.iter().map(|assets| assets.symbol.to_string()).collect(),
    }
}

#[cfg(test)]
#[path = "balance_snapshot_pg_tests.rs"]
pub(crate) mod pg_tests;
