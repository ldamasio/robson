//! 8l-8b1 proofs (DESIGN-r6 §6, 8l-8b tests 1-8). A position manager on a
//! balance account reads only its balance snapshot: the admission's risk
//! context (effective basis, the exact reservation, the fence and the
//! correction closure before the gate) and MonthlyHalt (halt basis, a final
//! snapshot of the same month, the breaker's month checked after its lock),
//! through both admission sites (`handle_signal`, `approve_query`) and the
//! automatic evaluation. Fixture rows are 8l-8a2's `Rig`; the manager's own
//! journal and streams are the snapshot's.
use std::{sync::Arc, time::Instant};

use anyhow::{anyhow, ensure, Result};
use chrono::{DateTime, NaiveDate, TimeZone as _, Utc};
use robson_domain::{
    ApprovalPolicy as DomainApprovalPolicy, DetectorSignal, EntryPolicy, EntryPolicyConfig,
    Position, Price, RiskConfig, Side, StopPolicy, Symbol, TechnicalStopDistance, TradingPolicy,
};
use robson_engine::{Engine, ProposedTrade, RiskGate, RiskVerdict};
use robson_exec::{
    balance_valuation::ExactSum, venue::VenueId, Executor, IntentJournal, StubExchange,
};
use robson_store::MemoryStore;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sqlx::PgPool;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use super::{super::PositionManager, HaltNotConfirmed, HaltPoint, LatchOutcome, PendingTerm};
use crate::{
    balance_snapshot::pg_tests::Rig,
    error::DaemonError,
    event_bus::{DaemonEvent, EventBus, FeedKey},
};

type Manager = PositionManager<StubExchange, MemoryStore>;

/// Every query transition, with the query's state then (8l-8b1's
/// diagnostics and its reclassification proof).
#[derive(Default)]
struct Transitions(std::sync::Mutex<Vec<(String, String)>>);

#[async_trait::async_trait]
impl crate::query_engine::QueryRecorder for Transitions {
    async fn record_transition(
        &self,
        query: &crate::query::ExecutionQuery,
        cause: &str,
    ) -> Result<(), crate::query_engine::QueryRecorderError> {
        self.0.lock().unwrap().push((cause.to_owned(), format!("{:?}", query.state)));
        Ok(())
    }
}

impl Transitions {
    fn seen(&self) -> Vec<(String, String)> {
        self.0.lock().unwrap().clone()
    }
}

thread_local! {
    static RECORDER: std::cell::RefCell<Option<Arc<Transitions>>> = const { std::cell::RefCell::new(None) };
}

/// The transitions the last manager built on this thread recorded.
fn transitions() -> Vec<(String, String)> {
    RECORDER.with(|r| r.borrow().as_ref().map(|t| t.seen()).unwrap_or_default())
}

fn december() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()
}

pub(crate) fn in_december() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap()
}

fn in_january() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 1, 0, 5, 0).unwrap()
}

pub(crate) fn btc() -> Symbol {
    Symbol::from_pair("BTCUSDT").unwrap()
}

/// A balance-account manager on `rig`'s tenant (through `pool` when given,
/// else no ledger), its clock at `at`, a fresh BTCUSDT mark of 80,000.
async fn manager_on(rig: &Rig, at: DateTime<Utc>, pool: Option<PgPool>) -> Result<Arc<Manager>> {
    Ok(Arc::new(balance_manager(rig, at, pool).await?.0))
}

/// `manager_on`'s manager, unshared, with its venue (8l-8b2's `/status`
/// router owns it).
pub(crate) async fn balance_manager(
    rig: &Rig,
    at: DateTime<Utc>,
    pool: Option<PgPool>,
) -> Result<(Manager, Arc<StubExchange>)> {
    // The venue's price at the signal's entry (as the manager's other
    // signal tests); the valuation's mark is the cached 80,000 tick below.
    let exchange = Arc::new(StubExchange::new(dec!(95000)));
    // The symbol's validated rules, which an ExecutableSpan arm needs (as
    // the manager's budget tests install them).
    exchange.set_trading_rules(
        robson_domain::SymbolTradingRules::new(
            btc(),
            dec!(0.01),
            Decimal::ZERO,
            dec!(0.001),
            dec!(0.001),
            dec!(1000000),
            Decimal::ZERO,
            2,
            3,
        )
        .map_err(|e| anyhow!("{e:?}"))?,
    );
    let store = Arc::new(MemoryStore::new());
    let executor = Arc::new(Executor::new(
        Arc::clone(&exchange),
        Arc::new(IntentJournal::new()),
        store.clone(),
    ));
    let engine = Engine::new(RiskConfig::new(dec!(1805)).map_err(|e| anyhow!("{e:?}"))?);
    let transitions = Arc::new(Transitions::default());
    RECORDER.with(|r| *r.borrow_mut() = Some(Arc::clone(&transitions)));
    let recorder: Arc<dyn crate::query_engine::QueryRecorder> = transitions;
    let mut manager = PositionManager::with_approval_policy(
        engine,
        executor,
        store,
        Arc::new(EventBus::new(100)),
        recorder,
        crate::query_engine::ApprovalPolicy::new(Decimal::from(100u32), 300),
        TradingPolicy::default(),
    )
    .with_venue_id(VenueId::new(VenueId::BINANCE_SPOT))
    .with_balance_accounting(Some(rig.accounting.clone()));
    if let Some(pool) = pool {
        manager = manager.with_event_log(pool, rig.tenant);
    }
    manager.set_balance_clock(Some(at));
    manager.last_market_price.write().await.insert(
        FeedKey::new(VenueId::new(VenueId::BINANCE_SPOT), btc()),
        (Price::new(dec!(80000)).map_err(|e| anyhow!("{e:?}"))?, Instant::now()),
    );
    Ok((manager, exchange))
}

async fn manager(rig: &Rig, at: DateTime<Utc>) -> Result<Arc<Manager>> {
    manager_on(rig, at, Some(rig.pool.clone())).await
}

/// An open in-flight ETHUSDT leg (the signals admit BTCUSDT, so no leg is
/// a duplicate) whose admission charge, its latent, is `charge`; its
/// admission intent's id.
pub(crate) async fn leg(rig: &Rig, charge: Decimal) -> Result<Uuid> {
    let (position, intent) = (Uuid::now_v7(), Uuid::now_v7());
    rig.unsent_leg(position, intent).await?;
    for statement in [
        format!(
            "UPDATE balance_leg_admissions SET admission_charge = {charge}, symbol = 'ETHUSDT' \
             WHERE entry_intent_id = $1"
        ),
        "UPDATE balance_legs SET symbol = 'ETHUSDT' WHERE admission_intent_id = $1".to_string(),
    ] {
        rig.raw(&statement, intent).await?;
    }
    Ok(intent)
}

/// The leg of `intent` proven never sent, durably: it then holds nothing.
pub(crate) async fn release(rig: &Rig, intent: Uuid) -> Result<()> {
    rig.script(
        &format!(
            "INSERT INTO order_intents (intent_id, tenant_id, venue_id, account_scope, client_order_id, \
             position_id, kind, params, not_sent, created_at) SELECT '{intent}', $1, l.venue_id, \
             l.account_scope, 'rb-{intent}', l.position_id, 'entry', '{{}}', true, \
             '2026-12-18T12:00:00Z' FROM balance_legs l WHERE l.admission_intent_id = '{intent}'"
        ),
        rig.tenant,
    )
    .await
}

pub(crate) fn budget(capital: Decimal) -> Decimal {
    TradingPolicy::default().monthly_budget(capital)
}

/// Arm a BTCUSDT long at the fixture's basis under `approval` and send its
/// entry signal through `handle_signal`.
pub(crate) async fn arm_and_signal(
    manager: &Manager,
    approval: DomainApprovalPolicy,
) -> Result<Uuid> {
    let tech_stop = TechnicalStopDistance::from_entry_and_stop(
        Price::new(dec!(95000)).unwrap(),
        Price::new(dec!(85500)).unwrap(),
    );
    let position = manager
        .arm_position_with_policy(
            btc(),
            Side::Long,
            RiskConfig::new(dec!(1805)).unwrap(),
            Some(tech_stop),
            Uuid::now_v7(),
            // As the manager's own signal tests: Immediate when automatic,
            // ConfirmedTrend under human confirmation.
            EntryPolicyConfig::new(
                match approval {
                    DomainApprovalPolicy::Automatic => EntryPolicy::Immediate,
                    DomainApprovalPolicy::HumanConfirmation => EntryPolicy::ConfirmedTrend,
                },
                approval,
            ),
        )
        .await
        .map_err(|e| anyhow!("arm: {e}"))?;
    manager
        .handle_signal(DetectorSignal {
            signal_id: Uuid::now_v7(),
            position_id: position.id,
            symbol: btc(),
            side: Side::Long,
            entry_price: Price::new(dec!(95000)).unwrap(),
            stop_loss: Price::new(dec!(85500)).unwrap(),
            technical_stop_analysis: None,
            timestamp: Utc::now(),
        })
        .await
        .map_err(|e| anyhow!("signal: {e} {:?}", transitions()))?;
    Ok(position.id)
}

/// The one pending approval's query id.
pub(crate) async fn pending_query(manager: &Manager) -> Result<Uuid> {
    let pending = manager.pending_approvals.read().await;
    ensure!(
        pending.len() == 1,
        "one pending approval, found {}: {:?}",
        pending.len(),
        transitions()
    );
    Ok(*pending.keys().next().unwrap())
}

/// The pending approval `query`'s exact reservation term.
pub(crate) async fn pending_term(manager: &Manager, query: Uuid) -> Result<PendingTerm> {
    let pending = manager.pending_approvals.read().await;
    let record = pending.get(&query).ok_or_else(|| anyhow!("no pending {query}"))?;
    Ok(Manager::balance_pending_reservation(&record.position, &record.proposed)
        .map_err(|e| anyhow!("{e}"))?
        .1)
}

/// The pending approval `query` loses its stop (its reservation unknown).
pub(crate) async fn strip_pending_stop(manager: &Manager, query: Uuid) -> Result<()> {
    let mut pending = manager.pending_approvals.write().await;
    let record = pending.get_mut(&query).ok_or_else(|| anyhow!("no pending {query}"))?;
    record.position.tech_stop_distance = None;
    Ok(())
}

/// The position-account budget readers' own December sources poisoned:
/// closed positions with losses this month, and the monthly row's loss and
/// peak (9999).
pub(crate) async fn poison_legacy_budget(rig: &Rig, manager: &Manager) -> Result<()> {
    for loss in [dec!(-400), dec!(-1000)] {
        super::super::tests::save_closed_position_with_pnl(manager, loss).await;
    }
    rig.script(
        "UPDATE monthly_state SET realized_loss = 5000, month_peak_net = 9999 \
         WHERE (year, month) = (2026, 12)",
        rig.tenant,
    )
    .await
}

/// `n` armed ETHUSDT positions in the manager's store (presentation only:
/// no leg, no audit cached); their ids.
pub(crate) async fn store_armed_positions(manager: &Manager, n: usize) -> Result<Vec<Uuid>> {
    use robson_store::Store as _;
    let mut ids = Vec::with_capacity(n);
    for _ in 0..n {
        let position =
            Position::new(Uuid::now_v7(), Symbol::from_pair("ETHUSDT").unwrap(), Side::Long);
        manager.store.positions().save(&position).await.map_err(|e| anyhow!("{e}"))?;
        ids.push(position.id);
    }
    Ok(ids)
}

/// DESIGN-r6 §6 8l-8b test 5: the context is the snapshot's: capital at the
/// effective basis, the reservation the legs' latents summed exactly and
/// rounded up once (21 latents of 2.7000000000000000000000000001, whose
/// decimal sum rounds below the exact one: a trade sized to fit the decimal
/// sum's room is refused), duplicates on (symbol, long), a leg that holds
/// nothing neither reserved nor counted, leg summaries with the leg's own
/// stop (an in-flight leg has no entry price yet).
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_admission_reads_the_balance_snapshot(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let part = dec!(2.7000000000000000000000000001);
    for _ in 0..21 {
        leg(&rig, part).await?;
    }
    let released = leg(&rig, dec!(500)).await?;
    release(&rig, released).await?;

    let manager = manager(&rig, in_december()).await?;
    let (context, admission) =
        manager.build_admission_context().await.map_err(|e| anyhow!("{e}"))?;
    let admission = admission.ok_or_else(|| anyhow!("a balance admission"))?;
    ensure!(admission.month == december(), "{admission:?}");
    ensure!(context.capital == dec!(1805), "{context:?}");
    ensure!(context.open_positions.len() == 21, "the released leg holds nothing");
    ensure!(context
        .open_positions
        .iter()
        .all(|p| p.current_stop == dec!(65955.60) && p.entry_price.is_zero()));
    let mut exact = ExactSum::new();
    for _ in 0..21 {
        exact.add(part);
    }
    let exact = exact.round_up().unwrap();
    let decimal: Decimal = [part; 21].iter().copied().sum();
    ensure!(context.latent_risk_sum() == exact && exact > decimal, "{exact} vs {decimal}");
    ensure!(context.has_duplicate_position("ETHUSDT", "long"));
    ensure!(context.monthly_realized_pnl.is_zero() && context.month_peak_net.is_zero());

    let room = budget(dec!(1805)) - decimal;
    ensure!(room > Decimal::ZERO && room <= dec!(18.05), "inside the per-trade cap: {room}");
    let fitting = ProposedTrade {
        symbol: "SOLUSDT".into(),
        side: "long".into(),
        quantity: dec!(0.001),
        entry_price: dec!(3000),
        notional_value: dec!(3),
        initial_margin: dec!(3),
        planned_risk: room,
    };
    let mut decimal_context = context.clone();
    decimal_context.reservation_override = Some(decimal);
    ensure!(
        matches!(RiskGate::new().evaluate(&fitting, &decimal_context), RiskVerdict::Approved),
        "the trade fits the decimal sum's room exactly"
    );
    ensure!(
        matches!(RiskGate::new().evaluate(&fitting, &context), RiskVerdict::Rejected { .. }),
        "and not the exact sum's"
    );
    Ok(())
}

/// DESIGN-r6 §6 8l-8b test 5: a pending approval queued through
/// `handle_signal` joins the same exact reservation with its own term.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_pending_approval_joins_the_exact_reservation(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let latent = dec!(3.3332334333333333333333333334);
    leg(&rig, latent).await?;
    let manager = manager(&rig, in_december()).await?;
    arm_and_signal(&manager, DomainApprovalPolicy::HumanConfirmation).await?;
    let query = pending_query(&manager).await?;
    let term = pending_term(&manager, query).await?;
    let (context, _) = manager.build_admission_context().await.map_err(|e| anyhow!("{e}"))?;
    let mut expected = ExactSum::new();
    expected.add(latent);
    term.add_to(&mut expected);
    ensure!(
        context.latent_risk_sum() == expected.round_up().unwrap(),
        "{term:?} {context:?}"
    );
    ensure!(context.open_positions.len() == 2);
    Ok(())
}

/// DESIGN-r6 §6 8l-8b tests 3 and 4: genuine exhaustion of the halt basis
/// halts through `handle_signal` and through the automatic evaluation, the
/// halt's reason carrying the final snapshot's evidence; the withdrawal
/// fence refuses the admission before the gate, never halts, and does not
/// stop a genuine halt.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn exhaustion_halts_and_the_fence_refuses(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    leg(&rig, dec!(80)).await?;
    let manager = manager(&rig, in_december()).await?;
    let mut events = manager.event_bus.subscribe();

    // Once halted, the signal's own flow reports the halt; the latch is what
    // is asserted.
    let _ = arm_and_signal(&manager, DomainApprovalPolicy::Automatic).await;
    ensure!(
        manager.circuit_breaker.blocks_new_entries().await,
        "handle_signal's latch: {:?}",
        transitions()
    );
    let reason = manager.circuit_breaker.snapshot().await.reason.unwrap_or_default();
    ensure!(reason.contains("confirmed by the final snapshot of 2026-12-01"), "{reason}");
    ensure!(reason.contains("halt basis 1805") && reason.contains("reserved 80"), "{reason}");
    while let Some(Ok(event)) = events.try_recv() {
        let _ = event;
    }
    manager.circuit_breaker.reset().await;
    ensure!(manager.evaluate_monthly_halt().await, "the automatic path halts too");
    ensure!(manager.circuit_breaker.blocks_new_entries().await);
    let mut halts = 0;
    while let Some(Ok(event)) = events.try_recv() {
        if let DaemonEvent::MonthlyHaltTriggered { reason, .. } = event {
            ensure!(reason.contains("confirmed by the final snapshot"), "{reason}");
            halts += 1;
        }
    }
    ensure!(halts == 1, "{halts} halt events");
    manager.circuit_breaker.reset().await;

    rig.script(
        &format!(
            "INSERT INTO cash_attested_flows (tenant_id, venue_id, economic_date, flow_id, reanchor_id, \
             direction, amount, date_rule, attributed_month, reanchor_mode) VALUES ($1, '{}', \
             '2026-12-18T00:00:00Z', '{}', '{}', 'withdrawal', 100, 'checkpoint_cut', '2026-12-01', \
             'attested')",
            VenueId::BINANCE_SPOT,
            Uuid::now_v7(),
            Uuid::now_v7()
        ),
        rig.tenant,
    )
    .await?;
    match manager.build_admission_context().await {
        Err(DaemonError::AdmissionsClosed { reason }) if reason.starts_with("withdrawal_fence") => {
        },
        other => return Err(anyhow!("the fence refuses before the gate: {other:?}")),
    }
    ensure!(!manager.circuit_breaker.blocks_new_entries().await, "the fence never halts");
    ensure!(manager.evaluate_monthly_halt().await, "the fence does not stop a genuine halt");
    Ok(())
}

/// DESIGN-r6 §6 8l-8b test 5 and r1 finding 3: a pending approval queued
/// before a fence or a correction closure appears is refused at approval,
/// recorded as failed and its detector re-armed (never lost); through
/// `approve_query`, genuine exhaustion appearing after queueing halts.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_approval_site_refuses_or_halts(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let manager = manager(&rig, in_december()).await?;
    let position = arm_and_signal(&manager, DomainApprovalPolicy::HumanConfirmation).await?;
    let query = pending_query(&manager).await?;
    rig.script(
        &format!(
            "INSERT INTO cash_attested_flows (tenant_id, venue_id, economic_date, flow_id, reanchor_id, \
             direction, amount, date_rule, attributed_month, reanchor_mode) VALUES ($1, '{}', \
             '2026-12-18T00:00:00Z', '{}', '{}', 'withdrawal', 100, 'checkpoint_cut', '2026-12-01', \
             'attested')",
            VenueId::BINANCE_SPOT,
            Uuid::now_v7(),
            Uuid::now_v7()
        ),
        rig.tenant,
    )
    .await?;
    match manager.approve_query(query).await {
        Err(DaemonError::AdmissionsClosed { reason }) if reason.starts_with("withdrawal_fence") => {
        },
        other => return Err(anyhow!("refused at approval: {other:?}")),
    }
    ensure!(manager.pending_approvals.read().await.is_empty());
    ensure!(manager.detectors.read().await.contains_key(&position), "re-armed, not lost");
    ensure!(
        transitions().iter().any(|(cause, state)| cause == "failed"
            && state.contains("withdrawal_fence")
            && state.contains("awaiting_approval")),
        "the refusal is recorded on its query: {:?}",
        transitions()
    );
    rig.script("DELETE FROM cash_attested_flows WHERE tenant_id = $1", rig.tenant)
        .await?;

    manager.kill_detector(position).await;
    manager
        .handle_signal(DetectorSignal {
            signal_id: Uuid::now_v7(),
            position_id: position,
            symbol: btc(),
            side: Side::Long,
            entry_price: Price::new(dec!(95000)).unwrap(),
            stop_loss: Price::new(dec!(85500)).unwrap(),
            technical_stop_analysis: None,
            timestamp: Utc::now(),
        })
        .await
        .map_err(|e| anyhow!("{e}"))?;
    let query = pending_query(&manager).await?;
    leg(&rig, dec!(80)).await?;
    match manager.approve_query(query).await {
        Err(DaemonError::ApprovalDenied { .. }) => {},
        other => return Err(anyhow!("denied at approval: {other:?}")),
    }
    ensure!(manager.circuit_breaker.blocks_new_entries().await, "approve_query's latch");
    Ok(())
}

/// r2 finding 4: a correction closure latched after an approval was queued
/// refuses it at approval, recorded on its query and re-armed.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_correction_after_queueing_is_recorded_at_approval(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let manager = corrected_january(&rig, dec!(1)).await?;
    let position = arm_and_signal(&manager, DomainApprovalPolicy::HumanConfirmation).await?;
    let query = pending_query(&manager).await?;
    rig.script(
        "UPDATE boundary_snapshots SET closed_by_correction_at = now() WHERE tenant_id = $1",
        rig.tenant,
    )
    .await?;
    match manager.approve_query(query).await {
        Err(DaemonError::AdmissionsClosed { reason })
            if reason.starts_with("budget_closed_by_correction") => {},
        other => return Err(anyhow!("refused at approval: {other:?}")),
    }
    ensure!(manager.detectors.read().await.contains_key(&position), "re-armed, not lost");
    ensure!(
        transitions().iter().any(
            |(cause, state)| cause == "failed" && state.contains("budget_closed_by_correction")
        ),
        "recorded: {:?}",
        transitions()
    );
    Ok(())
}

/// January after its first reset, then a downward correction to 1,700 (the
/// halt basis stays the reset's 1,805), with `charge` reserved.
async fn corrected_january(rig: &Rig, charge: Decimal) -> Result<Arc<Manager>> {
    rig.complete_january().await?;
    let manager = manager(rig, in_january()).await?;
    january_reset(rig, &manager).await?;
    rig.script(
        "UPDATE boundary_snapshots SET effective_basis = 1700, published_basis = 1700, \
         corrected_at = now() WHERE tenant_id = $1; \
         UPDATE monthly_state SET capital_base = 1700 WHERE (year, month) = (2027, 1)",
        rig.tenant,
    )
    .await?;
    leg(rig, charge).await?;
    Ok(manager)
}

pub(crate) async fn january_reset(rig: &Rig, manager: &Manager) -> Result<()> {
    let journal = manager.executor.order_journal();
    let reset = crate::boundary::first_reset::first_reset(
        &rig.pool,
        &rig.accounting,
        &manager.event_streams,
        &journal,
        NaiveDate::from_ymd_opt(2027, 1, 1).unwrap(),
        in_january(),
        &[crate::venue_ledger_store::settlement::CommissionAssets {
            symbol: "BTCUSDT",
            base: "BTC",
            quote: "USDT",
        }],
    )
    .await
    .map_err(|e| anyhow!("{e}"))?;
    ensure!(reset.applied(), "{reset:?}");
    Ok(())
}

/// DESIGN-r6 §6 8l-8b tests 1 and 2 (v16:620-626): consumption and latent
/// at 70 exhaust the corrected budget (68) and not the halt basis's
/// (72.20). Through `handle_signal` the gate's MonthlyDrawdown is not
/// confirmed and its denial is reclassified `budget_closed_by_correction`;
/// once latched, the closure refuses before the gate; the automatic
/// evaluation never halts on a correction alone.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_correction_alone_never_halts(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let manager = corrected_january(&rig, dec!(70)).await?;
    let (context, admission) =
        manager.build_admission_context().await.map_err(|e| anyhow!("{e}"))?;
    ensure!(
        context.capital == dec!(1700) && context.latent_risk_sum() == dec!(70),
        "{context:?}"
    );
    ensure!(budget(context.capital) - context.latent_risk_sum() <= Decimal::ZERO);
    ensure!(budget(dec!(1805)) - dec!(70) > Decimal::ZERO);
    match manager.latch_monthly_drawdown(admission, "effective exhausted".into()).await {
        LatchOutcome::NotConfirmed { check, .. } if check == "budget_closed_by_correction" => {},
        other => return Err(anyhow!("classified: {other:?}")),
    }
    arm_and_signal(&manager, DomainApprovalPolicy::Automatic).await?;
    ensure!(
        !manager.circuit_breaker.blocks_new_entries().await,
        "handle_signal does not halt"
    );
    ensure!(
        transitions().iter().any(|(cause, state)| cause == "denial_reclassified"
            && state.contains("budget_closed_by_correction")),
        "the denial is reclassified: {:?}",
        transitions()
    );
    ensure!(!manager.evaluate_monthly_halt().await);

    rig.script(
        "UPDATE boundary_snapshots SET closed_by_correction_at = now() WHERE tenant_id = $1",
        rig.tenant,
    )
    .await?;
    match manager.build_admission_context().await {
        Err(DaemonError::AdmissionsClosed { reason })
            if reason.starts_with("budget_closed_by_correction") => {},
        other => return Err(anyhow!("refused before the gate: {other:?}")),
    }
    ensure!(!manager.evaluate_monthly_halt().await);
    ensure!(!manager.circuit_breaker.blocks_new_entries().await);
    Ok(())
}

/// Waits for the halt seam at `point`, answering any other point at once.
async fn reach(
    paused: &mut mpsc::UnboundedReceiver<(HaltPoint, oneshot::Sender<()>)>,
    point: HaltPoint,
) -> Result<oneshot::Sender<()>> {
    loop {
        let (reached, resume) =
            paused.recv().await.ok_or_else(|| anyhow!("{point:?} never reached"))?;
        if reached == point {
            return Ok(resume);
        }
        let _ = resume.send(());
    }
}

/// With a consumer paused before its latch (its S₂ confirmed), hold the
/// breaker's write lock, resume it so it waits there, move the clock to
/// January, and release the lock.
async fn across_the_boundary_at_the_lock(manager: &Manager, resume: oneshot::Sender<()>) {
    let held = manager.circuit_breaker.hold_for_test().await;
    let _ = resume.send(());
    tokio::task::yield_now().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    manager.set_balance_clock(Some(Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 1).unwrap()));
    drop(held);
}

/// DESIGN-r6 §6 8l-8b test 8, both consumers at the boundary: (a) S₂
/// confirmed in December, the latch waiting on the breaker while the clock
/// enters January latches nothing; (b) S₂ read in a valid January never
/// confirms December; (c) risk released before S₂ is not confirmed; (d) a
/// stale month is never confirmed.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_halt_binds_to_its_month_at_every_consumer(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let intent = leg(&rig, dec!(80)).await?;
    let manager = manager(&rig, in_december()).await?;
    let (seam, mut paused) = mpsc::unbounded_channel::<(HaltPoint, oneshot::Sender<()>)>();
    manager.set_halt_seam(Some(seam));

    // (a) The admission latch, then the automatic evaluation, each confirmed
    // in December and waiting on the breaker across the boundary.
    let (_, admission) = manager.build_admission_context().await.map_err(|e| anyhow!("{e}"))?;
    let latch = {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move { manager.latch_monthly_drawdown(admission, "K".into()).await })
    };
    let resume = reach(&mut paused, HaltPoint::BeforeLatch).await?;
    across_the_boundary_at_the_lock(&manager, resume).await;
    match latch.await? {
        LatchOutcome::NotConfirmed { check, .. } if check == "halt_not_confirmed" => {},
        other => return Err(anyhow!("(a) admission: {other:?}")),
    }
    ensure!(!manager.circuit_breaker.blocks_new_entries().await, "(a) admission");
    manager.set_balance_clock(Some(in_december()));

    let evaluation = {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move { manager.evaluate_monthly_halt().await })
    };
    let resume = reach(&mut paused, HaltPoint::BeforeLatch).await?;
    across_the_boundary_at_the_lock(&manager, resume).await;
    ensure!(!evaluation.await?, "(a) automatic");
    ensure!(!manager.circuit_breaker.blocks_new_entries().await, "(a) automatic");
    manager.set_balance_clock(Some(in_december()));

    // (d) A stale month.
    let november = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
    match manager.confirm_balance_halt(&rig.accounting, november).await {
        Err(HaltNotConfirmed::OtherMonth) => {},
        other => return Err(anyhow!("(d) {other:?}")),
    }

    // (b) S₂ in a valid January (exhausted too): neither consumer's
    // December decision is confirmed there.
    rig.complete_january().await?;
    january_reset(&rig, &manager).await?;
    let (_, admission) = manager.build_admission_context().await.map_err(|e| anyhow!("{e}"))?;
    manager.set_balance_clock(Some(in_january()));
    match manager.latch_monthly_drawdown(admission, "K".into()).await {
        LatchOutcome::NotConfirmed { check, .. } if check == "halt_not_confirmed" => {},
        other => return Err(anyhow!("(b) admission: {other:?}")),
    }
    manager.set_balance_clock(Some(in_december()));
    let evaluation = {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move { manager.evaluate_monthly_halt().await })
    };
    let resume = reach(&mut paused, HaltPoint::BetweenSnapshots).await?;
    manager.set_balance_clock(Some(in_january()));
    let _ = resume.send(());
    ensure!(!evaluation.await?, "(b) automatic");
    ensure!(!manager.circuit_breaker.blocks_new_entries().await, "(b)");

    // (c) Risk released between S₁ and S₂, for both consumers.
    manager.set_balance_clock(Some(in_december()));
    let evaluation = {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move { manager.evaluate_monthly_halt().await })
    };
    let resume = reach(&mut paused, HaltPoint::BetweenSnapshots).await?;
    release(&rig, intent).await?;
    let _ = resume.send(());
    ensure!(!evaluation.await?, "(c) automatic");
    let second = leg(&rig, dec!(80)).await?;
    let (_, admission) = manager.build_admission_context().await.map_err(|e| anyhow!("{e}"))?;
    release(&rig, second).await?;
    match manager.latch_monthly_drawdown(admission, "K".into()).await {
        LatchOutcome::NotConfirmed { check, .. } if check == "halt_not_confirmed" => {},
        other => return Err(anyhow!("(c) admission: {other:?}")),
    }
    ensure!(!manager.circuit_breaker.blocks_new_entries().await, "(c)");
    Ok(())
}

/// r2 finding 2: in a corrected month, a genuine exhaustion of both bases at
/// the decision (S₁) whose risk is released before S₂ is
/// `halt_not_confirmed`, never `budget_closed_by_correction`.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn released_risk_is_not_a_correction_closure(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let manager = corrected_january(&rig, dec!(10)).await?;
    let big = leg(&rig, dec!(70)).await?;
    let (context, admission) =
        manager.build_admission_context().await.map_err(|e| anyhow!("{e}"))?;
    ensure!(context.latent_risk_sum() == dec!(80), "{context:?}");
    ensure!(
        admission.as_ref().is_some_and(|a| a.halt_exhausted && a.corrected),
        "{admission:?}"
    );
    release(&rig, big).await?;
    match manager.latch_monthly_drawdown(admission, "both exhausted".into()).await {
        LatchOutcome::NotConfirmed { check, .. } if check == "halt_not_confirmed" => {},
        other => return Err(anyhow!("{other:?}")),
    }
    ensure!(!manager.circuit_breaker.blocks_new_entries().await);
    Ok(())
}

/// DESIGN-r6 §6 8l-8b test 6: an unanswered snapshot (no ledger) and an
/// invalid one (the model switched) give no capital, never an exhausted
/// budget, and MonthlyHalt is not evaluated.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn no_answer_is_never_a_budget(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    leg(&rig, dec!(80)).await?;
    let unanswered = manager_on(&rig, in_december(), None).await?;
    let (context, admission) =
        unanswered.build_admission_context().await.map_err(|e| anyhow!("{e}"))?;
    ensure!(context.capital.is_zero() && admission.is_none(), "{context:?}");
    ensure!(!unanswered.evaluate_monthly_halt().await);

    rig.script(
        "UPDATE accounting_state SET budget_model = 'hwm_v1', version = version + 1 WHERE tenant_id = $1",
        rig.tenant,
    )
    .await?;
    let invalid = manager(&rig, in_december()).await?;
    let (context, admission) =
        invalid.build_admission_context().await.map_err(|e| anyhow!("{e}"))?;
    ensure!(context.capital.is_zero() && admission.is_none(), "{context:?}");
    ensure!(!invalid.evaluate_monthly_halt().await);
    ensure!(!invalid.circuit_breaker.blocks_new_entries().await);
    Ok(())
}

/// DESIGN-r6 §6 8l-8b test 7: legacy budget rows poisoned (the month's
/// realized loss, its peak) change nothing the balance branch reads, and it
/// writes no peak.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn poisoned_legacy_rows_are_never_read(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    leg(&rig, dec!(10)).await?;
    let manager = manager(&rig, in_december()).await?;
    let clean = manager.build_admission_context().await.map_err(|e| anyhow!("{e}"))?.0;
    poison_legacy_budget(&rig, &manager).await?;
    let poisoned = manager.build_admission_context().await.map_err(|e| anyhow!("{e}"))?.0;
    ensure!(poisoned == clean, "{poisoned:?} vs {clean:?}");
    ensure!(!manager.evaluate_monthly_halt().await);
    let peak: Option<Decimal> = sqlx::query_scalar(
        "SELECT month_peak_net FROM monthly_state WHERE (year, month) = (2026, 12)",
    )
    .fetch_one(&rig.pool)
    .await?;
    ensure!(peak == Some(dec!(9999)), "no peak write: {peak:?}");
    Ok(())
}

/// Guardrails §1.1 for the consumers: the admission context is the ledger's
/// symbols and one snapshot, ten statements at 1 and at 64 legs.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_admission_context_is_bounded(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool.clone()).await?;
    leg(&rig, dec!(1)).await?;
    let (proxy, proxied) = crate::balance_snapshot::pg_tests::through_proxy(&pool).await?;
    let manager = manager_on(&rig, in_december(), Some(proxied)).await?;
    let mut counts = Vec::new();
    for extra in [0, 63] {
        for _ in 0..extra {
            leg(&rig, dec!(1)).await?;
        }
        proxy.enable_exact_query_trace(64);
        let (context, _) = manager.build_admission_context().await.map_err(|e| anyhow!("{e}"))?;
        counts.push((context.open_positions.len(), proxy.query_trace().len()));
        proxy.disable_query_trace();
    }
    ensure!(counts == [(1, 10), (64, 10)], "{counts:?}");

    // r2 finding 1: a blackholed symbol lookup (the first statement) ends at
    // the client deadline, gives no capital and retires its connection.
    let size = crate::balance_snapshot::pg_tests::settled(manager.event_log_pool.as_ref().unwrap())
        .await?;
    proxy.set_mode(robson_testkit::db_proxy::ProxyMode::Blackhole);
    let started = std::time::Instant::now();
    let stalled = manager.build_admission_context().await;
    let elapsed = started.elapsed();
    proxy.set_mode(robson_testkit::db_proxy::ProxyMode::Pass);
    let (context, admission) = stalled.map_err(|e| anyhow!("{e}"))?;
    ensure!(context.capital.is_zero() && admission.is_none(), "{context:?}");
    ensure!(
        elapsed >= crate::balance_snapshot::CLIENT_DEADLINE
            && elapsed
                < crate::balance_snapshot::CLIENT_DEADLINE + std::time::Duration::from_millis(900),
        "{elapsed:?}"
    );
    ensure!(manager.event_log_pool.as_ref().unwrap().size() + 1 == size, "retired");

    Ok(())
}

/// Guardrails §1.2: concurrent automatic evaluations of an exhausted
/// month latch MonthlyHalt once and announce it once.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn concurrent_evaluations_latch_once(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let manager = manager(&rig, in_december()).await?;
    leg(&rig, dec!(80)).await?;
    let mut events = manager.event_bus.subscribe();
    let evaluations: Vec<_> = (0..6)
        .map(|_| {
            let manager = Arc::clone(&manager);
            tokio::spawn(async move { manager.evaluate_monthly_halt().await })
        })
        .collect();
    let mut latched = 0;
    for evaluation in evaluations {
        latched += usize::from(evaluation.await?);
    }
    let mut halts = 0;
    while let Some(Ok(event)) = events.try_recv() {
        halts += usize::from(matches!(event, DaemonEvent::MonthlyHaltTriggered { .. }));
    }
    ensure!(latched == 1 && halts == 1, "{latched} latched, {halts} events");
    Ok(())
}

/// DESIGN-r6 §6 8l-8b test 5, pending approvals: one without a stop
/// refuses; with a stop, its distance times its quantity (kept exact); a
/// cost-priced one, its planned risk.
#[test]
fn a_pending_approval_reserves_or_refuses() {
    let mut position = Position::new(Uuid::now_v7(), btc(), Side::Long);
    let mut proposed = ProposedTrade {
        symbol: "BTCUSDT".into(),
        side: "long".into(),
        quantity: dec!(3),
        entry_price: dec!(33.332334333333333333333333335),
        notional_value: dec!(800),
        initial_margin: dec!(800),
        planned_risk: Decimal::ZERO,
    };
    assert!(Manager::balance_pending_reservation(&position, &proposed).is_err());
    position.tech_stop_distance = Some(TechnicalStopDistance::from_entry_and_stop(
        Price::new(dec!(33.332334333333333333333333335)).unwrap(),
        Price::new(dec!(0.000000000000000000000000001)).unwrap(),
    ));
    let (_, term) = Manager::balance_pending_reservation(&position, &proposed).unwrap();
    assert_eq!(term, PendingTerm::Distance {
        distance: dec!(33.332334333333333333333333334),
        quantity: dec!(3)
    });
    let mut sum = ExactSum::new();
    term.add_to(&mut sum);
    assert_eq!(sum.round_up(), Some(dec!(99.99700300000000000000000001)));

    position.stop_policy = StopPolicy::ExecutableSpan;
    proposed.planned_risk = dec!(18.5);
    let (summary, term) = Manager::balance_pending_reservation(&position, &proposed).unwrap();
    assert_eq!(term, PendingTerm::Planned(dec!(18.5)));
    assert_eq!(summary.cost_priced_latent_risk, Some(dec!(18.5)));
}

/// DESIGN-r6 §6 8l-8b test 7: the balance branch's production code names no
/// position-account budget reader and writes no peak.
#[test]
fn the_balance_branch_reads_no_legacy_budget_source() {
    let source = include_str!("balance_budget.rs");
    let end = source
        .find("#[cfg(test)]\n#[path = \"balance_budget_pg_tests.rs\"]")
        .expect("the test module's marker");
    let code = &source[..end];
    assert!(code.contains("fn evaluate_balance_halt") && code.contains("fn balance_risk_context"));
    for forbidden in [
        "canonical_budget_snapshot",
        "closed_positions_in_month",
        "robson_month_net",
        "find_risk_open",
        "resolve_latent_risk_for_positions",
        "refresh_month_peak_net",
        "governed_monthly_realized_loss",
        "load_monthly_state",
        "budget_basis_is_invalid_now",
        "month_peak_net",
    ] {
        assert!(!code.contains(forbidden), "{forbidden}");
    }
    let manager = include_str!("../position_manager.rs");
    assert_eq!(
        manager
            .matches("self.latch_monthly_drawdown(admission, reason_str).await")
            .count(),
        2
    );
}

/// r1 finding 2: a symbol the ledger traded keeps its commission assets
/// with no tick of it (after a restart, say). A closed ETHUSDT leg whose
/// fills carry ETH and USDT leaves the month settled and the admission its
/// capital; assets from ticks alone would read its fills as unexpected.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_traded_symbol_without_a_tick_keeps_its_assets(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let (position, admission) = (Uuid::now_v7(), Uuid::now_v7());
    let scope = rig.accounting.account_scope.clone();
    let spot = VenueId::BINANCE_SPOT;
    rig.script(
        &format!(
            "INSERT INTO balance_leg_admissions (entry_intent_id,position_id,tenant_id,venue_id,account_scope,\
             symbol,decided_month,taker_bps,gap_bps,notional_margin_bps,min_notional,lot_step,fee_asset_policy,\
             envelope_source,envelope_as_of,envelope_hash,planned_qty,requested_qty,reference_price,\
             remainder_reserve,admission_charge,initial_trigger,created_at) VALUES ('{admission}','{position}',\
             $1,'{spot}','{scope}','ETHUSDT','2026-12-01',10,10,200,5,0.00001,'base','fixture rules',\
             '2026-12-01T12:00:00Z','fixture-hash',10,10,100,0.5,6.7521,90,'2026-12-01T12:00:00Z'); \
             INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,\
             decided_month,cohort_month,target_trigger,gross_qty,acquisition_cost,base_commission,\
             base_commission_final,executable_qty,consumed_cum,created_at,closed_at) VALUES ('{position}',$1,\
             '{spot}','{scope}','ETHUSDT','{admission}','2026-12-01','2026-12-01',90,10,1000,0.1,true,9,9,\
             '2026-12-01T12:00:00Z','2026-12-06T12:00:00Z'); \
             INSERT INTO dust_ledger (position_id,tenant_id,venue_id,account_scope,symbol,entry_dust,write_off,\
             pooled,close_at,close_clock_sample_id,close_clock_wall_delta_ms,close_clock_mono_delta_ms,\
             close_clock_verdict,last_fill_at) VALUES ('{position}',$1,'{spot}','{scope}','ETHUSDT',0.9,0,0.9,\
             '2026-12-06T12:00:00Z','{sample}',0,0,'valid','2026-12-05T12:00:00Z'); \
             INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,\
             last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,status,phase,\
             executed_cum,fills_qty,last_checked_at,venue_time_ms,venue_update_time_ms,venue_transact_time_ms,\
             venue_working_time_ms,live_seen_at,terminal_seen_at) VALUES ('{spot}','{scope}','ETHUSDT','6600001',\
             $1,'6600001','6600001','leg','{admission}','{position}','entry','BUY','LIMIT',10,'FILLED','terminal',\
             10,10,'2026-12-02T12:00:00Z',0,0,0,0,'2026-12-02T12:00:00Z','2026-12-02T12:00:00Z'); \
             INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,\
             last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,status,phase,\
             executed_cum,fills_qty,last_checked_at,venue_time_ms,venue_update_time_ms,venue_transact_time_ms,\
             venue_working_time_ms,live_seen_at,terminal_seen_at) VALUES ('{spot}','{scope}','ETHUSDT','6600002',\
             $1,'6600002','6600002','leg','{sell}','{position}','sell','SELL','LIMIT',9,'FILLED','terminal',9,9,\
             '2026-12-05T12:00:00Z',0,0,0,0,'2026-12-05T12:00:00Z','2026-12-05T12:00:00Z'); \
             INSERT INTO order_fills VALUES ('{spot}','{scope}','ETHUSDT','66000010','6600001',$1,100,10,1000,\
             0.1,'ETH','2026-12-02T12:00:00Z','2026-12-02T12:00:00Z'); \
             INSERT INTO order_fills VALUES ('{spot}','{scope}','ETHUSDT','66000020','6600002',$1,120,9,1080,1,\
             'USDT','2026-12-05T12:00:00Z','2026-12-05T12:00:00Z')",
            sell = Uuid::now_v7(),
            sample = Uuid::now_v7()
        ),
        rig.tenant,
    )
    .await?;
    let manager = manager(&rig, in_december()).await?;
    ensure!(
        manager
            .last_market_price
            .read()
            .await
            .keys()
            .all(|k| k.symbol.as_pair() != "ETHUSDT"),
        "no ETHUSDT tick"
    );
    let read = manager.read_balance_snapshot(&rig.accounting, in_december(), None).await;
    let (context, admission) =
        manager.build_admission_context().await.map_err(|e| anyhow!("{e}"))?;
    ensure!(
        context.capital == dec!(1805) && admission.is_some(),
        "settled: {:?}",
        read.map(|snapshot| snapshot.invalid)
    );
    Ok(())
}
