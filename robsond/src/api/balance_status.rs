//! ADR-0056 step 8l-8b2 (DESIGN-r6 §4.2): `/status` on a balance account,
//! from its balance snapshot only. No futures balance (`wallet_balance` is
//! the ledger's `E(now)`), no futures positions (no exchange sync), no
//! position-account budget reader; the gross realized loss is not a budget
//! input there and shows 0. Positions and pending approvals are presented as
//! on a position account. An invalid or failed snapshot shows every budget
//! figure zero, no slots and the basis invalid, with its reasons.
use axum::{http::StatusCode, Json};
use robson_exec::ExchangePort;
use robson_store::Store;
use rust_decimal::Decimal;

use super::{
    apply_tech_stop_audit, position_summary_without_audit, to_error_response, ApiState,
    BalanceAccountStatus, ErrorResponse, PendingApprovalSummary, PositionSummary,
    ReconciliationBlockerSummary, StatusResponse,
};
use crate::{balance_accounting::BalanceAccounting, position_manager::PositionManager};

pub(super) async fn balance_status<E, S>(
    state: &ApiState<E, S>,
    manager: &PositionManager<E, S>,
    accounting: &BalanceAccounting,
) -> Result<StatusResponse, (StatusCode, Json<ErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let positions = manager.get_open_positions().await.map_err(to_error_response)?;
    let pending_approvals = manager.get_pending_approvals().await;
    let figures = manager.balance_status_figures(accounting).await;

    // One batched read for the technical-stop audits the cache misses; no
    // futures sync check (no futures positions on a balance account).
    let ids: Vec<_> = positions.iter().map(|position| position.id).collect();
    let mut audits = manager.tech_stop_audits_for(&ids).await;
    let mut summaries: Vec<PositionSummary> = Vec::with_capacity(positions.len());
    for position in &positions {
        let mut summary = position_summary_without_audit(manager, position).await;
        apply_tech_stop_audit(&mut summary, audits.remove(&position.id));
        summaries.push(summary);
    }
    let reconciliation_blockers: Vec<ReconciliationBlockerSummary> = summaries
        .iter()
        .filter(|summary| {
            summary.exchange_sync_state.as_deref() == Some("stale_missing_on_exchange")
        })
        .map(|summary| ReconciliationBlockerSummary {
            position_id: summary.id,
            symbol: summary.symbol.clone(),
            side: summary.side.clone(),
            reason: "stale_missing_on_exchange".to_string(),
        })
        .collect();
    let stale_active_count = reconciliation_blockers.len();
    let occupied_slots = summaries.len();
    let new_slots_available = figures.new_slots;
    let slot_cells_total = occupied_slots.saturating_add(new_slots_available as usize);
    crate::metrics::ACTIVE_POSITIONS.set(summaries.len() as f64);
    crate::metrics::STALE_ACTIVE_POSITIONS.set(stale_active_count as f64);
    let pending_summaries: Vec<PendingApprovalSummary> = pending_approvals
        .into_iter()
        .filter_map(|query| {
            let approval = query.approval?;
            Some(PendingApprovalSummary {
                query_id: query.id,
                position_id: query.position_id,
                state: format!("{:?}", query.state),
                reason: approval.reason,
                expires_at: approval.expires_at,
            })
        })
        .collect();
    let unmatched_income_count = if let Some(pool) = &state.pg_pool {
        crate::income_ledger::count_confirmed_anomalies(pool, chrono::Duration::minutes(5))
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "failed to query income ledger unmatched count");
                0
            })
    } else {
        0
    };
    let utilization = if figures.budget > Decimal::ZERO {
        figures.consumed / figures.budget * Decimal::from(100u32)
    } else {
        Decimal::ZERO
    };
    let wallet_balance = figures.expected_now;

    Ok(StatusResponse {
        active_positions: summaries.len(),
        positions: summaries,
        pending_approvals: pending_summaries,
        stale_active_count,
        reconciliation_blockers,
        new_slots_available,
        occupied_slots,
        slot_cells_total,
        monthly_realized_loss: Decimal::ZERO,
        monthly_realized_loss_pct: Decimal::ZERO,
        monthly_budget_model: robson_domain::MonthlyBudgetModel::NetFromStartNonExpandingV1
            .as_str()
            .to_string(),
        month_governed_realized_net: figures.realized_net,
        monthly_net_loss_consumed: figures.consumed,
        monthly_open_risk_reserved: figures.reserved,
        monthly_budget_amount: figures.budget,
        month_equity_net: figures.realized_net + figures.unrealized,
        month_peak_net: None,
        monthly_giveback_pct: None,
        monthly_budget_utilization_pct: utilization,
        monthly_budget_remaining: figures.remaining,
        capital_base: figures.effective_basis,
        monthly_budget_basis_invalid: !figures.valid,
        wallet_balance: wallet_balance.unwrap_or(Decimal::ZERO),
        unmatched_income_count,
        balance_account: Some(BalanceAccountStatus {
            account_kind: "balance".to_string(),
            wallet_balance_available: wallet_balance.is_some(),
            exchange_sync: "not_applicable".to_string(),
            realized_loss_source: "not_used_on_balance_account".to_string(),
            halt_basis: figures.halt_basis,
            withdrawal_fence: figures.withdrawal_fence,
            budget_closed_by_correction: figures.correction_closed,
            snapshot_invalid_reasons: figures.reasons,
        }),
    })
}

#[cfg(test)]
#[path = "balance_status_tests.rs"]
mod tests;
