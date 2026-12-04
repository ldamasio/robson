//! C-3a §1.5: month K's completion in a balance account's ordinary boundary
//! tick, composed from 8p-4's mark and 8p-5's completion; no SQL of its own.
//! Under its own `boundary_completion` root, in order: the clock at
//! B + 60 s or later with a valid verdict (else a refusal before any request
//! or statement); the mark, one unsigned kline under its own
//! `boundary_mark` root; the clock again, extracted immediately before the
//! transaction, whose wall is the completion's instant and whose evidence is
//! the revision's (Root's ruling §8.2: a fact of its own capture); then the
//! transaction, with the gate's invalidity marks read before it. No owner
//! lookup and no carried-leg evidence before 8j: a leg that needs them
//! refuses, and K stays pending.
use std::future::Future;

use chrono::{DateTime, NaiveDate, Utc};
use robson_exec::{boundary_carry::RobsonTime, gate::OperationGate, venue_ledger::ClockEvidence};
use sqlx::PgPool;

use super::{
    completion::{self, Attempt},
    completion_writes::Written,
    context::qualify_clock,
    mark::{self, MarkVenue},
    Failure,
};
use crate::{
    balance_accounting::BalanceAccounting,
    operation_observation::{job, Job},
    venue_ledger_store::settlement::CommissionAssets,
};

/// Completion's clock on the boundary's reads: Robson's instant, and the
/// evidence of that instant against the published sample it was judged on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundaryClock {
    pub(crate) at: DateTime<Utc>,
    pub(crate) evidence: ClockEvidence,
}

/// The reads an ordinary tick completes K on: the mark's venue and the
/// clock. Production's are the non-trading start's budgeted reads.
pub(crate) trait BoundaryReads: MarkVenue {
    fn boundary_clock(&self) -> Result<BoundaryClock, Failure>;
}

/// What an ordinary tick asks of its reads (C-3a §1.4 step d): month K's
/// completion on them, every [`BoundaryReads`]' through
/// [`complete_current`].
pub(crate) trait CompleteCurrent: Send + Sync {
    fn complete_current<'a>(
        &'a self,
        pool: &'a PgPool,
        accounting: &'a BalanceAccounting,
        gate: &'a OperationGate,
        month: NaiveDate,
        assets: &'a [CommissionAssets<'a>],
    ) -> impl Future<Output = Result<Written, Failure>> + Send + 'a;
}

impl<R: BoundaryReads + Send + Sync> CompleteCurrent for R {
    fn complete_current<'a>(
        &'a self,
        pool: &'a PgPool,
        accounting: &'a BalanceAccounting,
        gate: &'a OperationGate,
        month: NaiveDate,
        assets: &'a [CommissionAssets<'a>],
    ) -> impl Future<Output = Result<Written, Failure>> + Send + 'a {
        complete_current(pool, accounting, gate, self, month, assets)
    }
}

/// Month `month`'s revision 1 from `pending`, under the `boundary_completion`
/// root: committed, or an error with nothing committed but
/// [`completion::Refusal::Uncertain`], which the next tick's month view
/// resolves.
pub(crate) async fn complete_current(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    gate: &OperationGate,
    reads: &(impl BoundaryReads + Sync),
    month: NaiveDate,
    assets: &[CommissionAssets<'_>],
) -> Result<Written, Failure> {
    let work = async {
        let clock = reads.boundary_clock()?;
        let at = RobsonTime {
            at: clock.at,
            verdict: Some(clock.evidence.verdict),
        };
        qualify_clock(month, at)?;
        let kline = mark::kline_at(reads, month, at);
        let mark = job(Job::BoundaryMark, kline).await?;
        let clock = reads.boundary_clock()?;
        let attempt = Attempt {
            month,
            now: clock.at,
            clock: clock.evidence,
            mark,
            marks: gate.invalidity_marks(),
            lookups: &[],
            legs: &[],
            assets,
        };
        Ok::<_, Failure>(completion::complete(pool, accounting, gate, &attempt).await?)
    };
    job(Job::BoundaryCompletion, work).await
}

#[cfg(test)]
#[path = "tick_tests.rs"]
pub(crate) mod tests;
