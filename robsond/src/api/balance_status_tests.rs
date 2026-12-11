//! 8l-8b2 proofs (DESIGN-r6 §4.2, §6 8l-8b test 10): `/status` over HTTP on
//! a balance-account daemon answers from its balance snapshot only, field by
//! field; the venue's futures balance and futures positions are never read
//! (the stub's read counters and the wallet cache stay untouched); a
//! position-account daemon's response keeps today's shape. Fixture rows are
//! 8l-8a2's `Rig`; the manager is 8l-8b1's.
use std::sync::Arc;

use anyhow::{anyhow, ensure, Result};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use http_body_util::BodyExt;
use robson_domain::{ApprovalPolicy as DomainApprovalPolicy, RiskConfig, TradingPolicy};
use robson_engine::Engine;
use robson_exec::{balance_valuation::ExactSum, Executor, IntentJournal, StubExchange};
use robson_store::MemoryStore;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sqlx::PgPool;
use tokio::sync::{Mutex, RwLock};
use tower::ServiceExt;
use uuid::Uuid;

use super::super::{create_router, ApiState, FundingRouteMode, StatusResponse, VenueFeedView};
use crate::{
    balance_snapshot::pg_tests::Rig,
    config::FundingConfig,
    event_bus::EventBus,
    position_manager::{
        balance_budget::pg_tests::{
            arm_and_signal, balance_manager, budget, in_december, january_reset, leg,
            pending_query, pending_term, poison_legacy_budget, release, store_armed_positions,
            strip_pending_stop,
        },
        PositionManager,
    },
    query_engine::TracingQueryRecorder,
};

type Manager = PositionManager<StubExchange, MemoryStore>;
type State = ApiState<StubExchange, MemoryStore>;

/// What the venue would answer if the handler asked it: a futures balance
/// no ledger figure can equal.
const FUTURES_BALANCE: Decimal = dec!(777777);

/// The daemon's router over `manager`, the venue `exchange` (the manager's
/// own), the ledger `pool` when given.
fn router(
    manager: Manager,
    exchange: Arc<StubExchange>,
    pool: Option<PgPool>,
) -> (Router, Arc<State>) {
    router_on(manager, exchange, pool, Uuid::now_v7())
}

/// `router` for the projection rows of `tenant`.
fn router_on(
    manager: Manager,
    exchange: Arc<StubExchange>,
    pool: Option<PgPool>,
    tenant: Uuid,
) -> (Router, Arc<State>) {
    exchange.set_futures_balance(FUTURES_BALANCE);
    let (circuit_breaker, order_journal) = (manager.circuit_breaker(), manager.order_journal());
    let state = Arc::new(ApiState {
        exchange,
        position_manager: Arc::new(RwLock::new(manager)),
        event_bus: Arc::new(EventBus::new(8)),
        circuit_breaker,
        wallet_balance_cache: Mutex::new(None),
        pg_pool: pool.map(Arc::new),
        tenant_id: Some(tenant),
        google_auth: None,
        legacy_api_token: None,
        funding: FundingConfig::default(),
        funding_route_mode: FundingRouteMode::Selected,
        venue_feed: VenueFeedView::default(),
        order_journal,
    });
    (create_router(Arc::clone(&state)), state)
}

/// `GET /status`: its body, typed and as JSON, with proof that neither the
/// futures balance nor the futures positions were read for it.
async fn get_status(app: &Router, state: &State) -> Result<(StatusResponse, serde_json::Value)> {
    let before = state.exchange.fixture_read_counts();
    let response = app
        .clone()
        .oneshot(Request::builder().uri("/status").body(Body::empty())?)
        .await?;
    ensure!(response.status() == StatusCode::OK, "{}", response.status());
    let body = response.into_body().collect().await?.to_bytes();
    let after = state.exchange.fixture_read_counts();
    ensure!(
        after[0] == before[0] && after[1] == before[1],
        "no futures positions or balance read: {before:?} -> {after:?}"
    );
    ensure!(
        state.wallet_balance_cache.lock().await.is_none(),
        "wallet_balance() never called"
    );
    Ok((serde_json::from_slice(&body)?, serde_json::from_slice(&body)?))
}

/// The fields no balance account fills from a futures source.
fn ensure_not_futures(status: &StatusResponse) -> Result<()> {
    ensure!(status.monthly_realized_loss.is_zero() && status.monthly_realized_loss_pct.is_zero());
    ensure!(status.monthly_budget_model == "net_from_start_non_expanding_v1");
    ensure!(status.month_peak_net.is_none() && status.monthly_giveback_pct.is_none());
    ensure!(status.stale_active_count == 0 && status.reconciliation_blockers.is_empty());
    ensure!(status.wallet_balance != FUTURES_BALANCE);
    ensure!(status.positions.iter().all(|p| p.exchange_sync_state.is_none()));
    let balance = status.balance_account.as_ref().ok_or_else(|| anyhow!("balance fields"))?;
    ensure!(balance.account_kind == "balance" && balance.exchange_sync == "not_applicable");
    ensure!(balance.realized_loss_source == "not_used_on_balance_account");
    Ok(())
}

/// Every budget figure zero, no slots, the basis invalid, with reasons.
fn ensure_invalid(status: &StatusResponse) -> Result<()> {
    ensure_not_futures(status)?;
    ensure!(
        status.monthly_budget_basis_invalid && status.new_slots_available == 0,
        "{status:?}"
    );
    for figure in [
        status.month_governed_realized_net,
        status.monthly_net_loss_consumed,
        status.monthly_open_risk_reserved,
        status.monthly_budget_amount,
        status.month_equity_net,
        status.monthly_budget_utilization_pct,
        status.monthly_budget_remaining,
        status.capital_base,
    ] {
        ensure!(figure.is_zero(), "{status:?}");
    }
    let balance = status.balance_account.as_ref().unwrap();
    ensure!(!balance.snapshot_invalid_reasons.is_empty(), "{balance:?}");
    Ok(())
}

/// DESIGN-r6 §6 8l-8b test 10, valid snapshot: a leg that traded after B
/// (its fills move `E(now)` away from `E(B)` = 1805) and an in-flight leg;
/// every figure is the snapshot's, `wallet_balance` is `E(now)`.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_balance_status_is_its_snapshot(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    rig.add_traded_leg().await?;
    // Its trades moved after the activation's anchor (15 December, `E(B)` =
    // 1805), so `E(now)` counts them.
    rig.script(
        "UPDATE order_fills SET trade_time = trade_time + interval '14 days', \
         recorded_at = recorded_at + interval '14 days' WHERE tenant_id = $1; \
         UPDATE venue_orders SET last_checked_at = last_checked_at + interval '14 days', \
         live_seen_at = live_seen_at + interval '14 days', \
         terminal_seen_at = terminal_seen_at + interval '14 days' WHERE tenant_id = $1",
        rig.tenant,
    )
    .await?;
    leg(&rig, dec!(80)).await?;
    let (manager, exchange) = balance_manager(&rig, in_december(), Some(rig.pool.clone())).await?;
    let snapshot = manager
        .read_balance_snapshot(&rig.accounting, in_december(), None)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    ensure!(snapshot.valid(), "{snapshot:?}");
    let (app, state) = router(manager, exchange, Some(rig.pool.clone()));
    let (status, json) = get_status(&app, &state).await?;
    ensure_not_futures(&status)?;
    // The position-account budget sources poisoned change nothing, and no
    // peak is written.
    poison_legacy_budget(&rig, &*state.position_manager.read().await).await?;
    let (_, poisoned) = get_status(&app, &state).await?;
    ensure!(poisoned == json, "{poisoned} vs {json}");
    let peak: Option<Decimal> = sqlx::query_scalar(
        "SELECT month_peak_net FROM monthly_state WHERE (year, month) = (2026, 12)",
    )
    .fetch_one(&rig.pool)
    .await?;
    ensure!(peak == Some(dec!(9999)), "no peak write: {peak:?}");

    let basis = snapshot.effective_basis.unwrap();
    let realized = snapshot.realized_net.unwrap();
    let unrealized = snapshot.unrealized.unwrap();
    let mut exact = ExactSum::new();
    for held in snapshot.legs.iter().filter(|l| !l.holds_nothing) {
        exact.add(held.latent.unwrap());
    }
    let reserved = exact.round_up().unwrap();
    let consumed = (-realized).max(Decimal::ZERO);
    let budget = budget(basis);
    ensure!(basis == dec!(1805) && snapshot.legs.len() == 2, "{snapshot:?}");
    ensure!(
        reserved > dec!(80) && !realized.is_zero(),
        "both legs reserve; the sale realized"
    );
    ensure!(status.capital_base == basis && status.monthly_budget_amount == budget);
    ensure!(status.month_governed_realized_net == realized);
    ensure!(status.monthly_net_loss_consumed == consumed);
    ensure!(status.monthly_open_risk_reserved == reserved, "{status:?}");
    ensure!(status.month_equity_net == realized + unrealized);
    ensure!(status.monthly_budget_remaining == budget - consumed - reserved);
    ensure!(status.monthly_budget_utilization_pct == consumed / budget * Decimal::from(100u32));
    ensure!(
        status.new_slots_available
            == TradingPolicy::default().slots_available(basis, consumed, reserved)
    );
    ensure!(!status.monthly_budget_basis_invalid);
    // E(B) is 1805; the entry bought 10 at 100 and the sale gave 2 × 120 − 1.
    ensure!(snapshot.expected_now == Some(dec!(1044)), "{snapshot:?}");
    ensure!(status.wallet_balance == dec!(1044));
    let balance = status.balance_account.as_ref().unwrap();
    ensure!(balance.wallet_balance_available && balance.halt_basis == Some(dec!(1805)));
    ensure!(!balance.withdrawal_fence && !balance.budget_closed_by_correction);
    ensure!(balance.snapshot_invalid_reasons.is_empty());
    ensure!(json["balance_account"]["account_kind"] == "balance", "{json}");
    Ok(())
}

/// A pending approval is presented as today and joins the reservation with
/// its exact term; the armed position is presented with no sync state.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_pending_approval_is_presented_and_reserved(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let latent = dec!(3.3332334333333333333333333334);
    leg(&rig, latent).await?;
    let (manager, exchange) = balance_manager(&rig, in_december(), Some(rig.pool.clone())).await?;
    let position = arm_and_signal(&manager, DomainApprovalPolicy::HumanConfirmation).await?;
    let query = pending_query(&manager).await?;
    let term = pending_term(&manager, query).await?;
    let (app, state) = router(manager, exchange, Some(rig.pool.clone()));
    let (status, _) = get_status(&app, &state).await?;
    ensure_not_futures(&status)?;
    let mut exact = ExactSum::new();
    exact.add(latent);
    term.add_to(&mut exact);
    let reserved = exact.round_up().unwrap();
    ensure!(status.monthly_open_risk_reserved == reserved, "{status:?}");
    ensure!(status.pending_approvals.len() == 1);
    ensure!(status.pending_approvals[0].query_id == query);
    ensure!(status.pending_approvals[0].position_id == Some(position));
    ensure!(status.active_positions == status.positions.len() && status.occupied_slots == 1);
    ensure!(status.slot_cells_total == 1 + status.new_slots_available as usize);
    ensure!(
        status.new_slots_available
            == TradingPolicy::default().slots_available(dec!(1805), Decimal::ZERO, reserved)
    );

    // Without its stop the pending approval's reservation is unknown: no
    // budget, never a zero term.
    strip_pending_stop(&*state.position_manager.read().await, query).await?;
    let (status, _) = get_status(&app, &state).await?;
    ensure_invalid(&status)?;
    let balance = status.balance_account.as_ref().unwrap();
    ensure!(balance.snapshot_invalid_reasons[0].contains("has no stop"), "{balance:?}");
    // What the snapshot itself knows stays shown.
    ensure!(balance.wallet_balance_available && status.wallet_balance == dec!(1805));
    ensure!(balance.halt_basis == Some(dec!(1805)), "{balance:?}");
    Ok(())
}

/// An unanswered snapshot (no ledger: `E(now)` undefined) and an invalid one
/// (the model switched) show every budget figure zero, no slots, the basis
/// invalid with its reasons, never an exhausted or a futures figure.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn an_invalid_or_unanswered_snapshot_is_no_budget(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    leg(&rig, dec!(80)).await?;
    let (manager, exchange) = balance_manager(&rig, in_december(), None).await?;
    let (app, state) = router(manager, exchange, None);
    let (status, _) = get_status(&app, &state).await?;
    ensure_invalid(&status)?;
    let balance = status.balance_account.as_ref().unwrap();
    ensure!(
        status.wallet_balance.is_zero() && !balance.wallet_balance_available,
        "{status:?}"
    );
    ensure!(balance.halt_basis.is_none());
    ensure!(balance.snapshot_invalid_reasons[0].starts_with("unanswered"), "{balance:?}");

    rig.script(
        "UPDATE accounting_state SET budget_model = 'hwm_v1', version = version + 1 WHERE tenant_id = $1",
        rig.tenant,
    )
    .await?;
    let (manager, exchange) = balance_manager(&rig, in_december(), Some(rig.pool.clone())).await?;
    let (app, state) = router(manager, exchange, Some(rig.pool.clone()));
    let (status, _) = get_status(&app, &state).await?;
    ensure_invalid(&status)?;
    Ok(())
}

/// The withdrawal fence closes the slots on a valid snapshot whose figures
/// stay shown; `wallet_balance` carries the withdrawal.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_fence_closes_the_slots_only(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    leg(&rig, dec!(10)).await?;
    // A leg proven never sent holds nothing: neither reserved nor counted.
    let released = leg(&rig, dec!(500)).await?;
    release(&rig, released).await?;
    rig.script(
        &format!(
            "INSERT INTO cash_attested_flows (tenant_id, venue_id, economic_date, flow_id, reanchor_id, direction, \
             amount, date_rule, attributed_month, reanchor_mode) VALUES ($1, 'binance:spot', '2026-12-18T00:00:00Z', \
             '{}', '{}', 'withdrawal', 100, 'checkpoint_cut', '2026-12-01', 'attested')",
            Uuid::now_v7(),
            Uuid::now_v7()
        ),
        rig.tenant,
    )
    .await?;
    let (manager, exchange) = balance_manager(&rig, in_december(), Some(rig.pool.clone())).await?;
    let (app, state) = router(manager, exchange, Some(rig.pool.clone()));
    let (status, _) = get_status(&app, &state).await?;
    ensure_not_futures(&status)?;
    let balance = status.balance_account.as_ref().unwrap();
    ensure!(balance.withdrawal_fence && !balance.budget_closed_by_correction, "{balance:?}");
    ensure!(!status.monthly_budget_basis_invalid && status.new_slots_available == 0);
    ensure!(status.capital_base == dec!(1805) && status.monthly_open_risk_reserved == dec!(10));
    ensure!(status.monthly_budget_remaining == budget(dec!(1805)) - dec!(10));
    ensure!(status.wallet_balance == dec!(1705) && balance.wallet_balance_available);
    Ok(())
}

/// A correction below the reset basis shows the effective basis and keeps
/// the halt basis apart; its closure then closes the slots on a valid
/// snapshot.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_correction_shows_the_effective_basis_and_its_closure(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    rig.complete_january().await?;
    let at = chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2027, 1, 1, 0, 5, 0).unwrap();
    let (manager, exchange) = balance_manager(&rig, at, Some(rig.pool.clone())).await?;
    january_reset(&rig, &manager).await?;
    rig.script(
        "UPDATE boundary_snapshots SET effective_basis = 1700, published_basis = 1700, \
         corrected_at = now() WHERE tenant_id = $1; \
         UPDATE monthly_state SET capital_base = 1700 WHERE (year, month) = (2027, 1)",
        rig.tenant,
    )
    .await?;
    // 35 reserved: one slot on 1,700, two on 1,805.
    leg(&rig, dec!(35)).await?;
    let (app, state) = router(manager, exchange, Some(rig.pool.clone()));
    let (status, _) = get_status(&app, &state).await?;
    ensure_not_futures(&status)?;
    let balance = status.balance_account.as_ref().unwrap();
    ensure!(!balance.budget_closed_by_correction && !balance.withdrawal_fence, "{balance:?}");
    ensure!(balance.halt_basis == Some(dec!(1805)), "{balance:?}");
    ensure!(
        status.capital_base == dec!(1700) && status.monthly_budget_amount == budget(dec!(1700))
    );
    ensure!(
        status.new_slots_available
            == TradingPolicy::default().slots_available(dec!(1700), Decimal::ZERO, dec!(35)),
        "{status:?}"
    );
    ensure!(
        TradingPolicy::default().slots_available(dec!(1700), Decimal::ZERO, dec!(35))
            < TradingPolicy::default().slots_available(dec!(1805), Decimal::ZERO, dec!(35)),
        "the fixture distinguishes the slots' basis"
    );

    rig.script(
        "UPDATE boundary_snapshots SET closed_by_correction_at = now() WHERE tenant_id = $1",
        rig.tenant,
    )
    .await?;
    let (status, _) = get_status(&app, &state).await?;
    ensure_not_futures(&status)?;
    let balance = status.balance_account.as_ref().unwrap();
    ensure!(balance.budget_closed_by_correction, "{balance:?}");
    ensure!(!status.monthly_budget_basis_invalid && status.new_slots_available == 0);
    ensure!(status.capital_base == dec!(1700) && status.monthly_open_risk_reserved == dec!(35));
    Ok(())
}

/// Guardrails §1.1 for `/status` (DESIGN-r6 §7): the same statements at 1
/// and at 64 positions whose audits are not cached (the snapshot's ten, one
/// batched audit read, the income count); an audit on record is read by the
/// batch and shown.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_status_is_bounded_in_positions(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool.clone()).await?;
    leg(&rig, dec!(1)).await?;
    let (proxy, proxied) = crate::balance_snapshot::pg_tests::through_proxy(&pool).await?;
    let (manager, exchange) = balance_manager(&rig, in_december(), Some(proxied.clone())).await?;
    let first = store_armed_positions(&manager, 1).await?;
    sqlx::query(
        "INSERT INTO event_log (tenant_id, stream_key, seq, event_type, payload, occurred_at, ingested_at, \
         idempotency_key) VALUES ($1, $2, 1, 'technical_stop_analyzed', $3::jsonb, now(), now(), \
         gen_random_uuid()::TEXT)",
    )
    .bind(rig.tenant)
    .bind(format!("position:{}", first[0]))
    .bind(r#"{"type":"technical_stop_analyzed","analysis":{"method":{"type":"swing_point","level_n":2},"confidence":"high"}}"#)
    .execute(&pool)
    .await?;
    let (app, state) = router(manager, exchange, Some(proxied));
    let mut counts = Vec::new();
    for extra in [0, 63] {
        store_armed_positions(&*state.position_manager.read().await, extra).await?;
        proxy.enable_exact_query_trace(256);
        let (status, _) = get_status(&app, &state).await?;
        counts.push((status.positions.len(), proxy.query_trace().len()));
        proxy.disable_query_trace();
        let shown = status.positions.iter().find(|p| p.id == first[0]).unwrap();
        ensure!(
            shown.tech_stop_method.as_deref() == Some("swing_point")
                && shown.tech_stop_level_n == Some(2)
                && shown.tech_stop_confidence.as_deref() == Some("high"),
            "{shown:?}"
        );
    }
    ensure!(counts == [(1, STATUS_STATEMENTS), (64, STATUS_STATEMENTS)], "{counts:?}");
    Ok(())
}

/// The snapshot's ten statements (DESIGN-r6 §7), one batched audit read,
/// one income count.
const STATUS_STATEMENTS: usize = 12;

/// ADR-0056 step 8l-8c1: `/capital/refresh` on a balance account is a
/// fresh snapshot and its sync (200 with the effective basis), 503 with the
/// capital unchanged when the snapshot gives none; the futures balance is
/// never read.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_capital_refresh_reads_the_snapshot(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let (manager, exchange) = balance_manager(&rig, in_december(), Some(rig.pool.clone())).await?;
    manager.update_engine_capital(dec!(1));
    let (app, state) = router(manager, exchange, Some(rig.pool.clone()));
    let refresh = || async {
        let before = state.exchange.fixture_read_counts();
        let response = app
            .clone()
            .oneshot(Request::builder().method("POST").uri("/capital/refresh").body(Body::empty())?)
            .await?;
        ensure!(state.exchange.fixture_read_counts()[1] == before[1], "no futures balance read");
        let status = response.status();
        let body = response.into_body().collect().await?.to_bytes();
        Ok::<_, anyhow::Error>((status, serde_json::from_slice::<serde_json::Value>(&body)?))
    };
    let (status, body) = refresh().await?;
    ensure!(status == StatusCode::OK && body["capital"] == "1805", "{status} {body}");
    ensure!(state.position_manager.read().await.engine_capital() == dec!(1805));

    rig.script(
        "UPDATE accounting_state SET budget_model = 'hwm_v1', version = version + 1 WHERE tenant_id = $1",
        rig.tenant,
    )
    .await?;
    state.position_manager.read().await.update_engine_capital(dec!(1777));
    let (status, body) = refresh().await?;
    ensure!(status == StatusCode::SERVICE_UNAVAILABLE, "{status} {body}");
    ensure!(state.position_manager.read().await.engine_capital() == dec!(1777));
    Ok(())
}

/// ADR-0056 step 8l-8c2 over HTTP: a balance account's month before its
/// certified activation says `uncertified: true` with no capacity; its
/// current month carries no such key.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_month_view_marks_an_uncertified_month(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let (manager, exchange) = balance_manager(&rig, in_december(), Some(rig.pool.clone())).await?;
    let (app, _) = router(manager, exchange, Some(rig.pool.clone()));
    let month = |month: &'static str| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(
                    Request::builder()
                        .uri(format!("/positions?month={month}"))
                        .body(Body::empty())?,
                )
                .await?;
            ensure!(response.status() == StatusCode::OK, "{}", response.status());
            let body = response.into_body().collect().await?.to_bytes();
            Ok::<_, anyhow::Error>(serde_json::from_slice::<serde_json::Value>(&body)?)
        }
    };
    let november = month("2026-11").await?;
    ensure!(
        november["uncertified"] == true && november["capacity_invalid"] == true,
        "{november}"
    );
    let december = month("2026-12").await?;
    ensure!(
        december.get("uncertified").is_none() && december["capacity_invalid"] == false,
        "{december}"
    );
    Ok(())
}

/// A projection row of `tenant`, armed, created at `created`.
async fn projected(pool: &PgPool, tenant: Uuid, created: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO positions_current (position_id, tenant_id, account_id, symbol, side, state, \
         current_quantity, last_event_id, last_seq, created_at, updated_at) \
         VALUES ($1, $2, $3, 'ETHUSDT', 'long', 'armed', 1, $4, 1, $5::timestamptz, $5::timestamptz)",
    )
    .bind(Uuid::now_v7())
    .bind(tenant)
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind(created)
    .execute(pool)
    .await?;
    Ok(())
}

/// ADR-0056 step 8l-8c2, the whole month-view request (DESIGN-r6 §7,
/// guardrails §1.1): every presented position occupies a cell and the empty
/// cells are the snapshot's new slots; the statements are the same at 2 and
/// at 64 positions whose audits are not cached (the certified lookup, the
/// snapshot's ten, the projection, one batched audit read), and an
/// uncertified month reads no snapshot.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_month_view_request_is_bounded(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool.clone()).await?;
    let (proxy, proxied) = crate::balance_snapshot::pg_tests::through_proxy(&pool).await?;
    let (manager, exchange) = balance_manager(&rig, in_december(), Some(proxied.clone())).await?;
    let (app, _) = router_on(manager, exchange, Some(proxied), rig.tenant);
    let request = |month: &'static str| {
        let (app, proxy) = (app.clone(), &proxy);
        async move {
            proxy.enable_exact_query_trace(256);
            let response = app
                .oneshot(
                    Request::builder()
                        .uri(format!("/positions?month={month}"))
                        .body(Body::empty())?,
                )
                .await?;
            let statements = proxy.query_trace().len();
            proxy.disable_query_trace();
            ensure!(response.status() == StatusCode::OK, "{}", response.status());
            let body = response.into_body().collect().await?.to_bytes();
            Ok::<_, anyhow::Error>((
                serde_json::from_slice::<serde_json::Value>(&body)?,
                statements,
            ))
        }
    };
    projected(&pool, rig.tenant, "2026-12-10T00:00:00Z").await?;
    projected(&pool, rig.tenant, "2026-11-20T00:00:00Z").await?;
    let slots = TradingPolicy::default().slots_available(dec!(1805), Decimal::ZERO, Decimal::ZERO);
    let (view, statements) = request("2026-12").await?;
    ensure!(
        view["occupied_slots"] == 2 && view["slot_cells_total"] == 2 + slots as u64,
        "{view}"
    );
    ensure!(view["capacity_invalid"] == false && statements == 13, "{statements} {view}");
    for _ in 0..62 {
        projected(&pool, rig.tenant, "2026-12-11T00:00:00Z").await?;
    }
    let (view, statements) = request("2026-12").await?;
    ensure!(view["occupied_slots"] == 64 && statements == 13, "{statements}");
    let (view, statements) = request("2026-11").await?;
    ensure!(view["uncertified"] == true && view["slot_cells_total"] == 1, "{view}");
    ensure!(
        statements == 3,
        "the certified lookup, the projection, the audits: {statements}"
    );
    Ok(())
}

/// A position-account daemon's `/status` keeps today's response: the same
/// keys in the same order, no `balance_account`, its futures balance read.
#[tokio::test]
async fn a_position_account_status_is_unchanged() {
    let exchange = Arc::new(StubExchange::new(dec!(95000)));
    let store = Arc::new(MemoryStore::new());
    let executor = Arc::new(Executor::new(
        Arc::clone(&exchange),
        Arc::new(IntentJournal::new()),
        store.clone(),
    ));
    let manager = PositionManager::new(
        Engine::new(RiskConfig::new(dec!(10000)).unwrap()),
        executor,
        store,
        Arc::new(EventBus::new(8)),
        Arc::new(TracingQueryRecorder),
        TradingPolicy::default(),
    );
    let (app, _) = router(manager, exchange, None);
    let response = app
        .oneshot(Request::builder().uri("/status").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(std::str::from_utf8(&body).unwrap(), POSITION_ACCOUNT_STATUS);
}

/// A position account's month view carries no `uncertified` key (8l-8c2).
#[tokio::test]
async fn a_position_account_month_view_has_no_uncertified_key() {
    let exchange = Arc::new(StubExchange::new(dec!(95000)));
    let store = Arc::new(MemoryStore::new());
    let executor = Arc::new(Executor::new(
        Arc::clone(&exchange),
        Arc::new(IntentJournal::new()),
        store.clone(),
    ));
    let manager = PositionManager::new(
        Engine::new(RiskConfig::new(dec!(10000)).unwrap()),
        executor,
        store,
        Arc::new(EventBus::new(8)),
        Arc::new(TracingQueryRecorder),
        TradingPolicy::default(),
    );
    let (app, _) = router(manager, exchange, None);
    let response = app
        .oneshot(Request::builder().uri("/positions?month=2026-12").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        json.get("uncertified").is_none() && json.get("capacity_invalid").is_some(),
        "{json}"
    );
}

/// The position account's summaries keep their technical-stop audit, read
/// per position from the event log as before (the summary helper split for
/// 8l-8b2's batched read).
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_position_account_summary_keeps_its_audit(pool: PgPool) -> Result<()> {
    use robson_store::Store as _;
    let tenant = Uuid::now_v7();
    let exchange = Arc::new(StubExchange::new(dec!(95000)));
    let store = Arc::new(MemoryStore::new());
    let position = robson_domain::Position::new(
        Uuid::now_v7(),
        robson_domain::Symbol::from_pair("BTCUSDT").unwrap(),
        robson_domain::Side::Long,
    );
    store.positions().save(&position).await.map_err(|e| anyhow!("{e}"))?;
    sqlx::query(
        "INSERT INTO event_log (tenant_id, stream_key, seq, event_type, payload, occurred_at, ingested_at, \
         idempotency_key) VALUES ($1, $2, 1, 'technical_stop_analyzed', $3::jsonb, now(), now(), \
         gen_random_uuid()::TEXT)",
    )
    .bind(tenant)
    .bind(format!("position:{}", position.id))
    .bind(r#"{"type":"technical_stop_analyzed","analysis":{"method":{"type":"atr_fallback"},"confidence":"low"}}"#)
    .execute(&pool)
    .await?;
    let executor = Arc::new(Executor::new(
        Arc::clone(&exchange),
        Arc::new(IntentJournal::new()),
        store.clone(),
    ));
    let manager = PositionManager::new(
        Engine::new(RiskConfig::new(dec!(10000)).map_err(|e| anyhow!("{e:?}"))?),
        executor,
        store,
        Arc::new(EventBus::new(8)),
        Arc::new(TracingQueryRecorder),
        TradingPolicy::default(),
    )
    .with_event_log(pool.clone(), tenant);
    let (app, _) = router(manager, exchange, Some(pool));
    let response = app.oneshot(Request::builder().uri("/status").body(Body::empty())?).await?;
    ensure!(response.status() == StatusCode::OK);
    let body = response.into_body().collect().await?.to_bytes();
    let status: StatusResponse = serde_json::from_slice(&body)?;
    ensure!(status.balance_account.is_none());
    let shown = status.positions.iter().find(|p| p.id == position.id).unwrap();
    ensure!(
        shown.tech_stop_method.as_deref() == Some("atr_fallback")
            && shown.tech_stop_level_n.is_none()
            && shown.tech_stop_confidence.as_deref() == Some("low"),
        "{shown:?}"
    );
    Ok(())
}

/// The position-account fixture: 6f13eecd's (8l-8b1) response to the same
/// daemon, byte for byte.
const POSITION_ACCOUNT_STATUS: &str = concat!(
    r#"{"active_positions":0,"positions":[],"pending_approvals":[],"stale_active_count":0,"#,
    r#""reconciliation_blockers":[],"new_slots_available":4,"occupied_slots":0,"slot_cells_total":4,"#,
    r#""monthly_realized_loss":"0","monthly_realized_loss_pct":"0","monthly_budget_model":"hwm_v1","#,
    r#""month_governed_realized_net":"0","monthly_net_loss_consumed":"-0","#,
    r#""monthly_open_risk_reserved":"0","monthly_budget_amount":"400","month_equity_net":"0","#,
    r#""month_peak_net":"0","monthly_giveback_pct":"0","monthly_budget_utilization_pct":"0","#,
    r#""monthly_budget_remaining":"400","capital_base":"10000","monthly_budget_basis_invalid":false,"#,
    r#""wallet_balance":"777777","unmatched_income_count":0}"#,
);

/// DESIGN-r6 §4.2's source fence: the balance branch dispatches before any
/// position-account read and names none of the futures or legacy sources;
/// its figures come from one snapshot read.
#[test]
fn the_balance_status_reads_no_futures_or_legacy_source() {
    let handler = include_str!("balance_status.rs");
    let handler = &handler[..handler.find("#[cfg(test)]").unwrap()];
    let budget = include_str!("../position_manager/balance_budget.rs");
    let start = budget.find("async fn balance_status_figures_at").unwrap();
    let figures = &budget[start..start + budget[start..].find("\n    }\n").unwrap()];
    for code in [handler, figures] {
        for forbidden in [
            "canonical_budget_snapshot",
            "governed_monthly_realized_loss",
            "wallet_balance()",
            "exchange_open_positions",
            "get_futures_balance",
            "get_all_open_positions",
            "budget_basis_is_invalid_now",
            "monthly_state",
        ] {
            assert!(!code.contains(forbidden), "{forbidden}");
        }
    }
    assert!(!handler.contains("_and_sync(") && !handler.contains("tech_stop_audit_for_position"));
    assert_eq!(handler.matches("tech_stop_audits_for(").count(), 1);
    assert_eq!(figures.matches("read_balance_snapshot(").count(), 1);
    assert_eq!(handler.matches("balance_status_figures(").count(), 1);

    let api = include_str!("../api.rs");
    let start = api.find("async fn status_handler<").unwrap();
    let status_handler = &api[start..start + api[start..].find("\n}\n").unwrap()];
    let dispatch = status_handler.find("manager.balance_accounting()").unwrap();
    for later in [
        "get_open_positions",
        "wallet_balance()",
        "exchange_open_positions",
        "canonical_budget_snapshot",
    ] {
        assert!(status_handler.find(later).is_some_and(|at| at > dispatch), "{later}");
    }
}
