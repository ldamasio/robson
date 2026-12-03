//! 8l-8c1 proofs (DESIGN-r6 §4.4, §6 8l-8c tests 1-4, 7): the engine's
//! capital on a balance account is the snapshot's effective basis, applied
//! only under a strictly greater `(month, version)` stamp; an invalid,
//! unanswered or zero-basis snapshot leaves it; the arm keeps it; the tick's
//! throttle slot asks for an observation instead of the legacy budget read;
//! every balance-reachable capital write is the owner's.
use std::sync::Arc;

use anyhow::{anyhow, ensure, Result};
use chrono::{NaiveDate, TimeZone as _, Utc};
use proptest::prelude::*;
use robson_domain::{
    ApprovalPolicy as DomainApprovalPolicy, EntryPolicy, EntryPolicyConfig, Price, RiskConfig,
    Side, Symbol, TechnicalStopDistance, TradingPolicy,
};
use robson_engine::Engine;
use robson_exec::{Executor, IntentJournal, StubExchange};
use robson_store::MemoryStore;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sqlx::PgPool;
use uuid::Uuid;

use super::{CapitalObservation, CapitalSync};
use crate::{
    balance_snapshot::pg_tests::Rig,
    event_bus::{EventBus, MarketData},
    position_manager::{
        balance_budget::pg_tests::{balance_manager, in_december, january_reset, leg},
        PositionManager,
    },
    query_engine::TracingQueryRecorder,
};

type Manager = PositionManager<StubExchange, MemoryStore>;

fn december() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()
}

fn january() -> NaiveDate {
    NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()
}

/// A manager with no ledger, its clock in December 2026, its engine's
/// capital 10,000 with a stop buffer of 15 bps (an execution-cost
/// parameter the syncs must keep).
fn plain_manager() -> Manager {
    let exchange = Arc::new(StubExchange::new(dec!(95000)));
    let store = Arc::new(MemoryStore::new());
    let executor = Arc::new(Executor::new(exchange, Arc::new(IntentJournal::new()), store.clone()));
    let config = RiskConfig::new(dec!(10000)).unwrap().with_stop_buffer(dec!(15)).unwrap();
    let manager = PositionManager::new(
        Engine::new(config),
        executor,
        store,
        Arc::new(EventBus::new(8)),
        Arc::new(TracingQueryRecorder),
        TradingPolicy::default(),
    );
    manager.set_balance_clock(Some(in_december()));
    manager
}

fn observed(month: NaiveDate, version: i64, basis: Option<Decimal>) -> CapitalObservation {
    CapitalObservation { month, version, basis }
}

/// DESIGN-r6 §6 8l-8c tests 1, 2 and 4: a zero basis (the cutover month's)
/// and an invalid snapshot leave the capital; the first valid one sets it
/// and keeps the execution-cost parameters; an invalid one after it leaves
/// it; a snapshot of another month does nothing.
#[test]
fn engine_capital_unchanged_at_zero_basis_and_on_invalid() {
    let manager = plain_manager();
    let buffer = manager.risk_config_snapshot().stop_buffer_bps();
    assert_eq!(
        manager.sync_balance_capital(observed(december(), 1, Some(dec!(0)))),
        CapitalSync::Refused
    );
    assert_eq!(
        manager.sync_balance_capital(observed(december(), 2, None)),
        CapitalSync::Invalid
    );
    assert_eq!(manager.engine_capital(), dec!(10000));
    assert_eq!(
        manager.sync_balance_capital(observed(december(), 3, Some(dec!(1805)))),
        CapitalSync::Applied
    );
    assert_eq!(manager.engine_capital(), dec!(1805));
    assert_eq!(manager.risk_config_snapshot().stop_buffer_bps(), buffer);
    assert_eq!(
        manager.sync_balance_capital(observed(december(), 4, None)),
        CapitalSync::Invalid
    );
    assert_eq!(
        manager.sync_balance_capital(observed(january(), 5, Some(dec!(10)))),
        CapitalSync::OtherMonth
    );
    assert_eq!(manager.engine_capital(), dec!(1805));
}

/// DESIGN-r6 §6 8l-8c test 7a: a snapshot that read version v (basis 2,000)
/// and syncs after one of v+2 (basis 1,950) is stale; an equal stamp is
/// stale; a new month's snapshot applies whatever its version.
#[test]
fn an_older_stamp_never_overwrites_a_newer_basis() {
    let manager = plain_manager();
    assert_eq!(manager.apply_capital_stamp(december(), 7, dec!(1950)), CapitalSync::Applied);
    assert_eq!(manager.apply_capital_stamp(december(), 5, dec!(2000)), CapitalSync::Stale);
    assert_eq!(manager.apply_capital_stamp(december(), 7, dec!(2000)), CapitalSync::Stale);
    assert_eq!(manager.engine_capital(), dec!(1950));
    assert_eq!(manager.apply_capital_stamp(january(), 1, dec!(1900)), CapitalSync::Applied);
    assert_eq!(manager.engine_capital(), dec!(1900));
}

/// DESIGN-r6 §6 8l-8c test 7b, the owner's half: the arm's config keeps the
/// engine's capital and applies the operator's other parameters.
#[test]
fn the_arm_keeps_the_owners_capital() {
    let manager = plain_manager();
    manager.apply_capital_stamp(december(), 9, dec!(1950));
    let operator = RiskConfig::new(dec!(2000)).unwrap().with_stop_buffer(dec!(40)).unwrap();
    assert!(manager.apply_arm_config_keeping_capital(operator));
    let config = manager.risk_config_snapshot();
    assert_eq!(config.capital(), dec!(1950));
    assert_eq!(config.stop_buffer_bps(), dec!(40));
}

proptest! {
    /// DESIGN-r6 §6 8l-8c test 7c: concurrent syncs and arms over random
    /// (month, version, basis) end with the basis of the greatest stamp.
    #[test]
    fn concurrent_syncs_and_arms_end_on_the_greatest_stamp(
        ops in proptest::collection::vec((1u32..=3, 0i64..8, 1u32..5000, any::<bool>()), 1..24)
    ) {
        let manager = plain_manager();
        std::thread::scope(|scope| {
            for chunk in ops.chunks(6) {
                let manager = &manager;
                scope.spawn(move || {
                    for &(month, version, basis, arm) in chunk {
                        if arm {
                            let operator = RiskConfig::new(Decimal::from(basis)).unwrap();
                            manager.apply_arm_config_keeping_capital(operator);
                        } else {
                            let month = NaiveDate::from_ymd_opt(2026, month, 1).unwrap();
                            manager.apply_capital_stamp(month, version, Decimal::from(basis));
                        }
                    }
                });
            }
        });
        let greatest = ops
            .iter()
            .filter(|op| !op.3)
            .map(|&(month, version, basis, _)| ((month, version), basis))
            .max_by_key(|(stamp, _)| *stamp);
        match greatest {
            // Equal stamps: the first to land wins, any of their bases.
            Some((stamp, _)) => {
                let bases: Vec<Decimal> = ops
                    .iter()
                    .filter(|op| !op.3 && (op.0, op.1) == stamp)
                    .map(|op| Decimal::from(op.2))
                    .collect();
                prop_assert!(bases.contains(&manager.engine_capital()));
            },
            None => prop_assert_eq!(manager.engine_capital(), dec!(10000)),
        }
    }
}

/// The ledger's month: every write bumps the accounting version as the
/// writers do.
async fn bump(rig: &Rig, statements: &str) -> Result<()> {
    rig.script(
        &format!(
            "{statements}; UPDATE accounting_state SET version = version + 1 WHERE tenant_id = $1"
        ),
        rig.tenant,
    )
    .await
}

/// DESIGN-r6 §6 8l-8c tests 2-4 on the ledger: the first snapshot sets the
/// capital; a correction lowering the effective basis lowers it on the next
/// snapshot; a withdrawal fence leaves it; an invalid snapshot after a valid
/// one leaves it; an unanswered one too.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_capital_follows_the_snapshot(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    rig.complete_january().await?;
    let at = Utc.with_ymd_and_hms(2027, 1, 1, 0, 5, 0).unwrap();
    let (manager, _) = balance_manager(&rig, at, Some(rig.pool.clone())).await?;
    january_reset(&rig, &manager).await?;
    manager.update_engine_capital(dec!(1));
    let observe = || async { manager.observe_balance_capital().await.expect("a balance account") };
    // The admission's own snapshot syncs (as MonthlyHalt's and /status').
    manager.build_admission_context().await.map_err(|e| anyhow!("{e}"))?;
    ensure!(manager.engine_capital() == dec!(1805), "{}", manager.engine_capital());
    ensure!(observe().await.map_err(|e| anyhow!(e))? == CapitalSync::Stale);

    bump(
        &rig,
        "UPDATE boundary_snapshots SET effective_basis = 1700, published_basis = 1700, \
         corrected_at = now() WHERE tenant_id = $1 AND month = '2027-01-01'; \
         UPDATE monthly_state SET capital_base = 1700 WHERE (year, month) = (2027, 1)",
    )
    .await?;
    let probe = manager.read_snapshot_unsynced(&rig.accounting, at, None).await;
    ensure!(probe.as_ref().is_ok_and(|s| s.valid()), "{probe:?}");
    ensure!(observe().await.map_err(|e| anyhow!(e))? == CapitalSync::Applied);
    ensure!(manager.engine_capital() == dec!(1700));

    bump(
        &rig,
        &format!(
            "INSERT INTO cash_attested_flows (tenant_id, venue_id, economic_date, flow_id, reanchor_id, \
             direction, amount, date_rule, attributed_month, reanchor_mode) VALUES ($1, 'binance:spot', \
             '2027-01-01T00:01:00Z', '{}', '{}', 'withdrawal', 100, 'checkpoint_cut', '2027-01-01', 'attested')",
            Uuid::now_v7(),
            Uuid::now_v7()
        ),
    )
    .await?;
    let fenced = observe().await.map_err(|e| anyhow!(e))?;
    ensure!(manager.engine_capital() == dec!(1700), "the fence leaves the basis: {fenced:?}");

    bump(&rig, "UPDATE accounting_state SET budget_model = 'hwm_v1' WHERE tenant_id = $1").await?;
    ensure!(observe().await.map_err(|e| anyhow!(e))? == CapitalSync::Invalid);
    ensure!(manager.engine_capital() == dec!(1700));

    let (unanswered, _) = balance_manager(&rig, at, None).await?;
    unanswered.update_engine_capital(dec!(1234));
    ensure!(matches!(unanswered.observe_balance_capital().await, Some(Err(_))));
    ensure!(unanswered.engine_capital() == dec!(1234));
    Ok(())
}

/// DESIGN-r6 §6 8l-8c test 7b, interleaved: the arm's basis is read (1,805),
/// a correction lowers the basis and a snapshot syncs 1,700, then the arm
/// writes its config: the capital stays 1,700 with the arm's parameters.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn an_arm_after_a_lowered_basis_keeps_it(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    rig.complete_january().await?;
    let at = Utc.with_ymd_and_hms(2027, 1, 1, 0, 5, 0).unwrap();
    let (manager, _) = balance_manager(&rig, at, Some(rig.pool.clone())).await?;
    january_reset(&rig, &manager).await?;
    let basis = manager.arm_balance_basis(&rig.accounting).await.map_err(|e| anyhow!("{e}"))?;
    ensure!(basis == dec!(1805));

    bump(
        &rig,
        "UPDATE boundary_snapshots SET effective_basis = 1700, published_basis = 1700, \
         corrected_at = now() WHERE tenant_id = $1 AND month = '2027-01-01'; \
         UPDATE monthly_state SET capital_base = 1700 WHERE (year, month) = (2027, 1)",
    )
    .await?;
    manager.observe_balance_capital().await;
    ensure!(manager.engine_capital() == dec!(1700));

    let operator = RiskConfig::new(basis).unwrap().with_stop_buffer(dec!(40)).unwrap();
    manager
        .arm_position_with_policy(
            Symbol::from_pair("BTCUSDT").unwrap(),
            Side::Long,
            operator,
            Some(TechnicalStopDistance::from_entry_and_stop(
                Price::new(dec!(95000)).unwrap(),
                Price::new(dec!(85500)).unwrap(),
            )),
            Uuid::now_v7(),
            EntryPolicyConfig::new(EntryPolicy::Immediate, DomainApprovalPolicy::Automatic),
        )
        .await
        .map_err(|e| anyhow!("arm: {e}"))?;
    let config = manager.risk_config_snapshot();
    ensure!(
        config.capital() == dec!(1700) && config.stop_buffer_bps() == dec!(40),
        "{config:?}"
    );

    // An invalid snapshot refuses the arm's basis.
    bump(&rig, "UPDATE accounting_state SET budget_model = 'hwm_v1' WHERE tenant_id = $1").await?;
    ensure!(matches!(
        manager.arm_balance_basis(&rig.accounting).await,
        Err(crate::error::DaemonError::AdmissionsClosed { .. })
    ));
    Ok(())
}

/// The tick's throttle slot on a balance account asks for one capital
/// observation per window and never reads the legacy budget (no peak write).
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_tick_asks_for_an_observation_not_a_peak(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let (manager, _) = balance_manager(&rig, in_december(), Some(rig.pool.clone())).await?;
    rig.script(
        "UPDATE monthly_state SET month_peak_net = 9999 WHERE (year, month) = (2026, 12)",
        rig.tenant,
    )
    .await?;
    let tick = || MarketData {
        venue: robson_exec::venue::VenueId::new(robson_exec::venue::VenueId::BINANCE_SPOT),
        symbol: Symbol::from_pair("BTCUSDT").unwrap(),
        price: Price::new(dec!(80000)).unwrap(),
        timestamp: Utc::now(),
        source: crate::event_bus::MarketDataSource::Ws,
    };
    manager.process_market_data(tick()).await.map_err(|e| anyhow!("{e}"))?;
    ensure!(manager.take_capital_observation_due(), "the slot asks");
    ensure!(!manager.take_capital_observation_due(), "once");
    manager.process_market_data(tick()).await.map_err(|e| anyhow!("{e}"))?;
    ensure!(!manager.take_capital_observation_due(), "inside the window");
    let peak: Option<Decimal> = sqlx::query_scalar(
        "SELECT month_peak_net FROM monthly_state WHERE (year, month) = (2026, 12)",
    )
    .fetch_one(&rig.pool)
    .await?;
    ensure!(peak == Some(dec!(9999)), "no legacy budget read: {peak:?}");
    Ok(())
}

/// DESIGN-r6 §7 (8p-O): the capital observation is one counted operation,
/// the ledger's leg symbols and the snapshot (10: eight statements, its
/// BEGIN and COMMIT), the same at 1 and at 64 legs, under 15.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_observation_is_one_counted_operation(pool: PgPool) -> Result<()> {
    use tracing::instrument::WithSubscriber as _;
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = Rig::new(pool).await?;
    let (manager, _) = balance_manager(&rig, in_december(), Some(rig.pool.clone())).await?;
    let probe = crate::operation_observation::probe::Probe::new();
    let mut seen = Vec::new();
    for extra in [1, 63] {
        for _ in 0..extra {
            leg(&rig, dec!(1)).await?;
        }
        let observed = manager.observe_balance_capital().with_subscriber(probe.dispatch()).await;
        ensure!(matches!(observed, Some(Ok(_))), "{observed:?}");
        seen.push(probe.take_jobs());
    }
    probe.release();
    let one = ("capital_observation", [8, 1, 1, 0], 10, false, false, 1);
    ensure!(seen == [vec![one], vec![one]], "{seen:?}");
    Ok(())
}

/// r1 finding 2: ONE client deadline bounds the whole read, so the manager's
/// lock holder waits at most that long: a lookup that answered, 1.5 s, then
/// a snapshot that never answers end together at the deadline, the stalled
/// connection retired, the capital unchanged.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn one_deadline_bounds_the_whole_read(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool.clone()).await?;
    let (proxy, proxied) = crate::balance_snapshot::pg_tests::through_proxy(&pool).await?;
    let proxy = Arc::new(proxy);
    let (manager, _) = balance_manager(&rig, in_december(), Some(proxied.clone())).await?;
    manager.update_engine_capital(dec!(1234));
    let size = crate::balance_snapshot::pg_tests::settled(&proxied).await?;
    let stall = Arc::clone(&proxy);
    let seen = Arc::new(std::sync::Mutex::new((0u32, 0usize)));
    let (at_seam, pool_at_seam) = (Arc::clone(&seen), proxied.clone());
    manager.set_snapshot_symbols_seam(std::time::Duration::from_millis(1500), move || {
        *at_seam.lock().unwrap() = (pool_at_seam.size(), pool_at_seam.num_idle());
        stall.set_mode(robson_testkit::db_proxy::ProxyMode::Blackhole)
    });
    let started = std::time::Instant::now();
    let observed = manager.observe_balance_capital().await;
    let elapsed = started.elapsed();
    proxy.set_mode(robson_testkit::db_proxy::ProxyMode::Pass);
    ensure!(matches!(observed, Some(Err(_))), "{observed:?}");
    let deadline = crate::balance_snapshot::CLIENT_DEADLINE;
    ensure!(
        elapsed >= deadline && elapsed < deadline + std::time::Duration::from_millis(900),
        "{elapsed:?}"
    );
    ensure!(
        proxied.size() + 1 == size,
        "retired: {} of {size}, idle {}, at the seam {:?}, stats {:?}",
        proxied.size(),
        proxied.num_idle(),
        seen.lock().unwrap(),
        proxy.stats()
    );
    ensure!(manager.engine_capital() == dec!(1234));
    Ok(())
}

/// DESIGN-r6 §4.4's source fence: every write of the engine's `RiskConfig`
/// is listed; the balance-reachable ones are the owner's; the futures-only
/// ones sit behind a position-account guard; the preview's is a clone.
#[test]
fn every_balance_reachable_capital_write_is_the_owners() {
    fn production(source: &str) -> &str {
        [
            "\n#[cfg(test)]\nmod tests",
            "\n#[cfg(test)]\npub(crate) mod tests",
        ]
        .iter()
        .find_map(|marker| source.find(marker))
        .map_or(source, |at| &source[..at])
    }
    let owner = include_str!("capital_owner.rs");
    let owner = production(owner);
    let manager = production(include_str!("../position_manager.rs"));
    let api = production(include_str!("../api.rs"));
    let daemon = production(include_str!("../daemon.rs"));
    let saga = production(include_str!("../funding/saga.rs"));
    let count = |code: &str, needle: &str| code.matches(needle).count();

    // The owner's two writers, each after the stamp lock.
    assert_eq!(count(owner, "update_risk_config("), 2);
    for writer in [
        "fn apply_capital_stamp",
        "fn apply_arm_config_keeping_capital",
    ] {
        let body = &owner[owner.find(writer).unwrap()..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        let stamp = body.find("self.capital_stamp.lock()").expect(writer);
        assert!(
            stamp < body.find("self.engine.lock()").unwrap()
                && stamp < body.find("update_risk_config(").unwrap()
        );
    }
    // The manager: update_engine_capital's body, the arm's position-account
    // branch (after the balance branch), the preview's cloned engine.
    assert_eq!(
        count(manager, "update_risk_config("),
        3,
        "{}",
        count(manager, "update_risk_config(")
    );
    let arm = &manager[manager.find("pub async fn arm_position_with_policy").unwrap()..];
    let arm = &arm[..arm.find("// MonthlyHalt check").unwrap()];
    assert!(
        arm.find("apply_arm_config_keeping_capital(").unwrap()
            < arm.find("update_risk_config(").unwrap()
    );
    assert!(arm.contains("if balance_owned {"));
    let preview = &manager[manager.find("let mut engine = engine;").unwrap()..];
    assert!(preview[..200].contains("engine.update_risk_config(risk_config);"));
    // update_engine_capital's callers: the futures refresh (behind
    // require_position_account) and the funding saga (futures only).
    assert_eq!(count(manager, "update_engine_capital("), 1, "its definition");
    assert_eq!(count(api, "update_engine_capital("), 1);
    let refresh = &api[api.find("pub(crate) async fn refresh_capital_from_exchange").unwrap()..];
    assert!(
        refresh.find("require_position_account").unwrap()
            < refresh.find("update_engine_capital(").unwrap()
    );
    assert_eq!(count(api, "update_risk_config("), 0);
    assert_eq!(
        count(daemon, "update_engine_capital(") + count(daemon, "update_risk_config("),
        0
    );
    assert_eq!(count(saga, "update_engine_capital("), 1);
    // The balance branches come first: startup, /capital/refresh, the tick.
    let startup = &daemon[daemon.find("async fn initialize_capital").unwrap()..];
    assert!(
        startup.find("balance_accounting().is_some()").unwrap()
            < startup.find("refresh_capital_from_exchange").unwrap()
    );
    let balance_startup = &daemon[daemon.find("async fn initialize_balance_capital").unwrap()..];
    assert!(balance_startup[..600].contains("observe_balance_capital()"));
    let run = &daemon[daemon.find("// 0b. A balance account's capital").unwrap()..];
    assert!(run[..300].contains("self.initialize_balance_capital().await;"));
    assert!(
        daemon.find("// 0a. The streams earlier processes").unwrap()
            < daemon.find("// 0b. A balance account's capital").unwrap()
    );
    let handler = &api[api.find("async fn capital_refresh_handler").unwrap()..];
    assert!(
        handler.find("observe_balance_capital()").unwrap()
            < handler.find("refresh_capital_from_exchange").unwrap()
    );
    let slot = &manager[manager.find("if should_refresh_peak {").unwrap()..];
    assert!(
        slot.find("request_capital_observation()").unwrap()
            < slot.find("canonical_budget_snapshot").unwrap()
    );
}

/// C-3 (8p-6 row): the boundary's capital sync moves the engine only on a
/// valid month. January completed but not yet reset is invalid: the capital
/// stays; after the reset it is the published basis.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn engine_capital_moves_only_on_a_valid_month(pool: PgPool) -> Result<()> {
    use crate::boundary::publication::sync_engine_capital;
    let rig = Rig::new(pool).await?;
    rig.complete_january().await?;
    let at = Utc.with_ymd_and_hms(2027, 1, 1, 0, 5, 0).unwrap();
    let (manager, _) = balance_manager(&rig, at, Some(rig.pool.clone())).await?;
    manager.update_engine_capital(dec!(1));
    let before = sync_engine_capital(&manager).await.expect("a balance account");
    ensure!(before.as_ref().is_ok_and(|s| *s == CapitalSync::Invalid), "{before:?}");
    ensure!(manager.engine_capital() == dec!(1));
    january_reset(&rig, &manager).await?;
    manager.update_engine_capital(dec!(1));
    let after = sync_engine_capital(&manager).await.expect("a balance account");
    ensure!(
        after
            .as_ref()
            .is_ok_and(|s| matches!(s, CapitalSync::Applied | CapitalSync::Stale)),
        "{after:?}"
    );
    ensure!(manager.engine_capital() == dec!(1805), "{}", manager.engine_capital());
    Ok(())
}

/// C-3 (8p-6 row): the engine follows the snapshot when a barrier releases
/// with no boundary event published: the settlement barrier (an unattributed
/// fill) keeps the capital, its release lets the next sync apply the lowered
/// basis, and the event log never moved.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn engine_capital_follows_a_barrier_release_without_publication(pool: PgPool) -> Result<()> {
    use crate::boundary::publication::sync_engine_capital;
    let rig = Rig::new(pool).await?;
    rig.complete_january().await?;
    let at = Utc.with_ymd_and_hms(2027, 1, 1, 0, 5, 0).unwrap();
    let (manager, _) = balance_manager(&rig, at, Some(rig.pool.clone())).await?;
    january_reset(&rig, &manager).await?;
    let sync = || async { sync_engine_capital(&manager).await.expect("a balance account") };
    sync().await.map_err(|e| anyhow!(e))?;
    ensure!(manager.engine_capital() == dec!(1805));
    let events = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM event_log WHERE tenant_id = $1")
            .bind(rig.tenant)
            .fetch_one(&rig.pool)
            .await
    };
    let published = events().await?;
    let invalidation = Uuid::now_v7();
    bump(
        &rig,
        &format!(
            "INSERT INTO accounting_invalidations (invalidation_id, tenant_id, venue_id, month, reason, \
             evidence_key, account_scope, symbol, exchange_order_id, trade_id, trade_time) VALUES \
             ('{invalidation}', $1, 'binance:spot', '2027-01-01', 'unattributed_fill', 'k', 'x', \
             'BTCUSDT', '1', '1', '2027-01-01T00:02:00Z'); \
             UPDATE boundary_snapshots SET effective_basis = 1700, published_basis = 1700, \
             corrected_at = now() WHERE tenant_id = $1 AND month = '2027-01-01'; \
             UPDATE monthly_state SET capital_base = 1700 WHERE (year, month) = (2027, 1)"
        ),
    )
    .await?;
    let barred = sync().await.map_err(|e| anyhow!(e))?;
    ensure!(barred == CapitalSync::Invalid, "the barrier keeps the capital: {barred:?}");
    ensure!(manager.engine_capital() == dec!(1805));
    bump(
        &rig,
        &format!("DELETE FROM accounting_invalidations WHERE invalidation_id = '{invalidation}'"),
    )
    .await?;
    let released = sync().await.map_err(|e| anyhow!(e))?;
    ensure!(released == CapitalSync::Applied, "{released:?}");
    ensure!(manager.engine_capital() == dec!(1700));
    ensure!(events().await? == published, "no boundary event was published");
    Ok(())
}
