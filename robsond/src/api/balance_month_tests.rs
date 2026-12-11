//! 8l-8c2 proofs (DESIGN-r6 §4.5, §6 8l-8c test 6, §7): the month view on
//! a balance account. The current month's capacity is its snapshot's
//! (valid and invalid); a historical month never reads the snapshot and
//! meters nothing; a month before the certified activation, or with none, is
//! uncertified; the statements do not grow with the legs; the handler's
//! balance branch reads no legacy loss or monthly row.
use anyhow::{ensure, Result};
use chrono::{DateTime, TimeZone as _, Utc};
use robson_domain::TradingPolicy;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sqlx::PgPool;

use super::{balance_month, BalanceMonth};

thread_local! {
    /// A test's action between the month check and the snapshot read.
    static AFTER_MONTH_CHECK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn after_month_check() {
    if let Some(act) = AFTER_MONTH_CHECK.with(|hook| hook.borrow_mut().take()) {
        act();
    }
}
use crate::{
    balance_snapshot::pg_tests::{through_proxy, Rig},
    position_manager::balance_budget::pg_tests::{
        balance_manager, in_december, january_reset, leg,
    },
};

fn first(year: i32, month: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, 1, 0, 0, 0).unwrap()
}

/// The current month, valid then invalid; then, with the clock in January,
/// December as history (no snapshot statement); November, before the
/// certified activation; and the current month once the activation is no
/// longer certified. Statement counts through the proxy: the certified
/// lookup alone for history and uncertified months, plus the snapshot's ten
/// for the current one, the same at 1 and at 64 legs.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_month_view_reads_the_snapshot_for_the_current_month_only(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool.clone()).await?;
    let (proxy, proxied) = through_proxy(&pool).await?;
    let (manager, _) = balance_manager(&rig, in_december(), Some(proxied)).await?;
    let (proxy, manager, accounting) = (&proxy, &manager, &rig.accounting);
    let view = move |requested: DateTime<Utc>| async move {
        proxy.enable_exact_query_trace(64);
        let month = balance_month(manager, accounting, requested).await;
        let statements = proxy.query_trace().len();
        proxy.disable_query_trace();
        (month, statements)
    };

    leg(&rig, dec!(10)).await?;
    let slots = TradingPolicy::default().slots_available(dec!(1805), Decimal::ZERO, dec!(10));
    let current = BalanceMonth {
        capacity_invalid: false,
        new_slots: slots as usize,
        uncertified: false,
    };
    ensure!(view(first(2026, 12)).await == (current, 11));
    for _ in 0..63 {
        leg(&rig, dec!(0.01)).await?;
    }
    let (month, statements) = view(first(2026, 12)).await;
    ensure!(!month.capacity_invalid && statements == 11, "{month:?} {statements}");

    let none = BalanceMonth {
        capacity_invalid: true,
        new_slots: 0,
        uncertified: false,
    };
    let uncertified = BalanceMonth { uncertified: true, ..none };
    ensure!(view(first(2026, 11)).await == (uncertified, 1), "before the activation");

    rig.script(
        "UPDATE accounting_state SET budget_model = 'hwm_v1', version = version + 1 WHERE tenant_id = $1",
        rig.tenant,
    )
    .await?;
    ensure!(view(first(2026, 12)).await == (none, 11), "an invalid snapshot");

    manager.set_balance_clock(Some(Utc.with_ymd_and_hms(2027, 1, 1, 0, 5, 0).unwrap()));
    ensure!(view(first(2026, 12)).await == (none, 1), "history never reads the snapshot");

    manager.set_balance_clock(Some(in_december()));
    rig.script(
        "UPDATE activation_bases SET state = 'pending', certified_at = NULL, as_of = NULL \
         WHERE tenant_id = $1",
        rig.tenant,
    )
    .await?;
    ensure!(view(first(2026, 12)).await == (uncertified, 1), "no certified activation");
    Ok(())
}

/// r2 finding: a UTC rollover between the month check and the snapshot read
/// never lends the next month's capacity. December is checked at 23:59:59;
/// the clock then moves into a January whose snapshot is valid: the read is
/// December's at the checked instant, invalid (MonthChanged), so December
/// shows no capacity.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_rollover_never_lends_the_next_months_capacity(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    rig.complete_january().await?;
    let january = Utc.with_ymd_and_hms(2027, 1, 1, 0, 5, 0).unwrap();
    let (manager, _) = balance_manager(&rig, january, Some(rig.pool.clone())).await?;
    january_reset(&rig, &manager).await?;
    ensure!(!balance_month(&manager, &rig.accounting, first(2027, 1)).await.capacity_invalid);

    let manager = std::sync::Arc::new(manager);
    manager.set_balance_clock(Some(Utc.with_ymd_and_hms(2026, 12, 31, 23, 59, 59).unwrap()));
    let rolled = std::sync::Arc::clone(&manager);
    AFTER_MONTH_CHECK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || rolled.set_balance_clock(Some(january))))
    });
    let december = balance_month(&manager, &rig.accounting, first(2026, 12)).await;
    let none = BalanceMonth {
        capacity_invalid: true,
        new_slots: 0,
        uncertified: false,
    };
    ensure!(december == none, "{december:?}");
    Ok(())
}

/// DESIGN-r6 §4.5's source fence: the handler's balance branch returns
/// before the monthly row and the legacy loss are read, and the view names
/// neither.
#[test]
fn the_balance_month_view_reads_no_legacy_source() {
    let view = include_str!("balance_month.rs");
    let view = &view[..view.find("#[cfg(test)]\n#[path").unwrap()];
    for forbidden in [
        "governed_monthly_realized_loss",
        "load_monthly_state",
        "monthly_state",
    ] {
        assert!(!view.contains(forbidden), "{forbidden}");
    }
    assert_eq!(view.matches("balance_status_figures_at(accounting, now)").count(), 1);
    assert!(!view.contains("balance_status_figures(accounting)"));
    let api = include_str!("../api.rs");
    let start = api.find("async fn month_positions_handler<").unwrap();
    let handler = &api[start..start + api[start..].find("\n}\n").unwrap()];
    let branch = handler.find("balance_month::month_view(").unwrap();
    for later in [
        "load_monthly_state(",
        "governed_monthly_realized_loss(",
        "load_positions_for_month(",
    ] {
        assert!(handler.find(later).is_some_and(|at| at > branch), "{later}");
    }
}
