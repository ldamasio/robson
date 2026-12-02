//! ADR-0056 step 8l-8c2 (DESIGN-r6 §4.5): the month view's capacity on a
//! balance account. The current month's capacity and slots are its balance
//! snapshot's (`capacity_invalid` when the snapshot is invalid or failed);
//! a historical month never reads the snapshot and meters no capacity; a
//! month before the certified activation, or with none, is `uncertified`.
//! Cells stay as today (positions are presentation, not budget inputs); no
//! legacy realized loss or monthly row is read.
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use robson_exec::ExchangePort;
use robson_store::Store;
use tracing::warn;

use super::{
    apply_tech_stop_audit, load_positions_for_month_positions, position_summary_without_audit,
    ApiState, MonthlyPositionsResponse,
};
use crate::{
    balance_accounting::BalanceAccounting, error::DaemonError, position_manager::PositionManager,
};

/// A balance account's month capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BalanceMonth {
    pub(super) capacity_invalid: bool,
    pub(super) new_slots: usize,
    pub(super) uncertified: bool,
}

fn month_of(at: DateTime<Utc>) -> NaiveDate {
    NaiveDate::from_ymd_opt(at.year(), at.month(), 1).expect("the first of a month")
}

/// The month view of a balance account: the month's positions (from the
/// projection, as on a position account) with their audits in one batched
/// read; capacity from `balance_month`; every presented position occupies a
/// cell, and the empty cells are the snapshot's new slots (as `/status`).
pub(super) async fn month_view<E, S>(
    state: &ApiState<E, S>,
    manager: &PositionManager<E, S>,
    accounting: &BalanceAccounting,
    requested: DateTime<Utc>,
) -> Result<MonthlyPositionsResponse, DaemonError>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let mut positions = load_positions_for_month_positions(manager, requested, state).await?;
    positions.sort_by_key(|position| position.created_at);
    let ids: Vec<_> = positions.iter().map(|position| position.id).collect();
    let mut audits = manager.tech_stop_audits_for(&ids).await;
    let mut summaries = Vec::with_capacity(positions.len());
    for position in &positions {
        let mut summary = position_summary_without_audit(manager, position).await;
        apply_tech_stop_audit(&mut summary, audits.remove(&position.id));
        summaries.push(summary);
    }
    let month = balance_month(manager, accounting, requested).await;
    let occupied_slots = summaries.len();
    Ok(MonthlyPositionsResponse {
        month: format!("{:04}-{:02}", requested.year(), requested.month()),
        positions: summaries,
        occupied_slots,
        slot_cells_total: occupied_slots.saturating_add(month.new_slots),
        capacity_invalid: month.capacity_invalid,
        uncertified: month.uncertified,
    })
}

pub(super) async fn balance_month<E, S>(
    manager: &PositionManager<E, S>,
    accounting: &BalanceAccounting,
    requested: DateTime<Utc>,
) -> BalanceMonth
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let none = BalanceMonth {
        capacity_invalid: true,
        new_slots: 0,
        uncertified: false,
    };
    let month = month_of(requested);
    let certified = match manager.certified_activation_month(accounting).await {
        Ok(certified) => certified,
        Err(error) => {
            warn!(%error, "month view: the certified activation is unknown; no capacity");
            return none;
        },
    };
    if certified.is_none_or(|certified| month < certified) {
        return BalanceMonth { uncertified: true, ..none };
    }
    // One instant: the month is checked and the snapshot read at it, so a
    // UTC rollover between them invalidates the read (MonthChanged) instead
    // of lending the next month's capacity.
    let now = manager.balance_now();
    if month != month_of(now) {
        return none;
    }
    #[cfg(test)]
    tests::after_month_check();
    let figures = manager.balance_status_figures_at(accounting, now).await;
    BalanceMonth {
        capacity_invalid: !figures.valid,
        new_slots: figures.new_slots as usize,
        uncertified: false,
    }
}

#[cfg(test)]
#[path = "balance_month_tests.rs"]
mod tests;
