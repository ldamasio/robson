//! Daemon: Main runtime orchestrator.
//!
//! The Daemon ties together all components:
//! - Position Manager (position lifecycle)
//! - Event Bus (internal communication)
//! - API Server (HTTP endpoints)
//! - Market Data (price updates)
//! - Projection Worker (event log → projections)
//!
//! # Lifecycle
//!
//! 1. Load configuration
//! 2. Initialize components
//! 3. Restore active positions from store/projection
//! 4. Start API server
//! 5. Spawn WebSocket clients (market data)
//! 6. Spawn projection worker (if database configured)
//! 7. Main event loop (process events, market data)
//! 8. Two-phase stop on SIGTERM/SIGINT (ADR-0056 step 7): drain, close, mark
//!    the epoch clean only on a clean pass (`stop`)

use std::{net::SocketAddr, sync::Arc, time::Duration};

use chrono::{DateTime, Datelike, Utc};
#[cfg(feature = "postgres")]
use robson_domain::{ApprovalPolicy, EntryPolicy, EntryPolicyConfig};
use robson_domain::{Position, PositionState, Price, Symbol, TradingPolicy};
use robson_engine::Engine;
#[cfg(feature = "postgres")]
use robson_eventlog::{query_events, query_stream_in_seq_order, EventEnvelope, QueryOptions};
use robson_exec::{
    gate::{OperationKind, PermitRefusal},
    order_journal::OrderJournal,
    venue::Venue,
    ExchangePort, Executor, IntentJournal, OhlcvPort, StubExchange, StubTradeFeed, TradeFeedPort,
};
// Optional projection recovery for crash recovery
#[cfg(feature = "postgres")]
use robson_store::ProjectionRecovery;
use robson_store::{MemoryStore, Store};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
#[cfg(feature = "postgres")]
use sqlx::Row;
use tokio::{net::TcpListener, sync::RwLock};
use tracing::{debug, error, info, warn};

#[cfg(feature = "postgres")]
use crate::budget_basis_alarm::BudgetBasisAlarm;
#[cfg(feature = "postgres")]
use crate::funding::{worker::FundingWorker, FundingService};
#[cfg(feature = "postgres")]
use crate::income_ledger::IncomeLedgerWorker;
#[cfg(feature = "postgres")]
use crate::projection_worker::ProjectionWorker;
#[cfg(feature = "postgres")]
use crate::query::ExecutionQuery;
#[cfg(feature = "postgres")]
use crate::query_engine::{append_query_state_changed_event, EventLogQueryRecorder};
use crate::{
    api::{create_router, ApiState, VenueFeedView},
    auth::GoogleAuthConfig,
    config::{Config, StartupStaleActivePolicy},
    error::{DaemonError, DaemonResult, StartupStaleActiveInfo},
    event_bus::{DaemonEvent, EventBus},
    funding::FundingRouteMode,
    google_jwks::GoogleJwksCache,
    market_data::{FallbackSupport, FeedHealth, MarketDataManager, RestFallbackConfig},
    position_manager::{PositionManager, ReconcileCloseOutcome, ReconciledCloseInput},
    query_engine::{QueryRecorder, TracingQueryRecorder},
    reconciliation_worker::{gather_real_evidence, ReconciliationWorker},
    stop::{StopMarker, StopReport, StopRequest, StopTimings},
};

// =============================================================================
// Daemon
// =============================================================================

/// REST-fallback support wired to the exchange port and position store
/// (ADR-0044): a snapshot price for the degraded market-data mode, and the
/// risk-open gate that limits polling to symbols carrying positions.
struct DaemonFallbackSupport<E: ExchangePort + 'static, S: Store + 'static> {
    exchange: Arc<E>,
    position_manager: Arc<RwLock<PositionManager<E, S>>>,
}

#[async_trait::async_trait]
impl<E: ExchangePort + 'static, S: Store + 'static> FallbackSupport
    for DaemonFallbackSupport<E, S>
{
    async fn rest_price(&self, symbol: &Symbol) -> Result<Price, String> {
        self.exchange.get_price(symbol).await.map_err(|e| e.to_string())
    }

    async fn has_risk_open(&self, symbol: &Symbol) -> bool {
        let manager = self.position_manager.read().await;
        manager.has_risk_open_on_symbol(symbol).await
    }
}

/// The main Robson daemon.
pub struct Daemon<E: Venue + 'static, S: Store + 'static> {
    /// Configuration
    config: Config,
    /// Exchange adapter shared with execution and reconciliation flows.
    exchange: Arc<E>,
    /// The venue's live trade feed.
    market_data: Arc<dyn TradeFeedPort>,
    /// Where older unfinished funding sagas are recovered when the venue has no
    /// funding surface (ADR-0056 §3).
    funding_recovery_route: Option<Arc<E>>,
    /// Position manager
    position_manager: Arc<RwLock<PositionManager<E, S>>>,
    /// Event bus
    event_bus: Arc<EventBus>,
    /// Store
    store: Arc<S>,
    /// Optional projection recovery for crash recovery (injected trait object)
    #[cfg(feature = "postgres")]
    projection_recovery: Option<Arc<dyn ProjectionRecovery>>,
    /// Shared PostgreSQL connection pool for projection worker (injected)
    #[cfg(feature = "postgres")]
    pg_pool: Option<Arc<sqlx::PgPool>>,
    /// Last month processed by the month-boundary poller.
    last_month_check: Arc<RwLock<(i32, u32)>>,
    /// `robsond_month_boundary_pending`, which that poller sets. A field so a
    /// test can watch its own.
    month_boundary_pending: prometheus::Gauge,
    /// The executor's journal, whose gate gives every operation its permit
    /// (ADR-0056 step 7). Held here so nothing reaches it through the manager
    /// lock.
    order_journal: Arc<OrderJournal>,
    /// How a `binance:spot` daemon starts; `None` on every other daemon.
    #[cfg(feature = "postgres")]
    spot_start: SpotStart,
    /// A non-trading start's budgeted reads, published once its start has
    /// composed them and withdrawn once its stop has its result (PS-6);
    /// `None` on every other daemon and outside that window.
    #[cfg(feature = "postgres")]
    spot_reads: tokio::sync::watch::Sender<Option<crate::venue_clock_owner::reads::SpotReads>>,
    /// The cutover certificate's venue evidence on a cutover-mode start's
    /// reads (8m-7, PLAN §6.1; C-1b): the sealed Spot selection's production
    /// builder, or a fixture's in tests; `None` keeps the cutover API absent.
    #[cfg(feature = "postgres")]
    cutover_evidence: Option<CutoverEvidenceBuilder>,
    #[cfg(all(test, feature = "postgres"))]
    cutover_test_api: Option<(GoogleAuthConfig, tokio::sync::watch::Sender<Option<SocketAddr>>)>,
    /// C-3a's test seams on a non-trading start's boundary poll.
    #[cfg(all(test, feature = "postgres"))]
    poll_seams: PollSeams,
    /// Bounds of the two-phase stop.
    stop_timings: StopTimings,
}

/// Parse entry_mode and approval_mode strings from DB into EntryPolicyConfig.
/// Returns None for unknown variants so callers can log and skip.
#[cfg(feature = "postgres")]
fn parse_entry_policy_config(entry_mode: &str, approval_mode: &str) -> Option<EntryPolicyConfig> {
    let mode = match entry_mode {
        "immediate" => EntryPolicy::Immediate,
        "confirmed_trend" => EntryPolicy::ConfirmedTrend,
        "confirmed_reversal" => EntryPolicy::ConfirmedReversal,
        "confirmed_key_level" => EntryPolicy::ConfirmedKeyLevel,
        _ => return None,
    };
    let approval = match approval_mode {
        "automatic" => ApprovalPolicy::Automatic,
        "human_confirmation" => ApprovalPolicy::HumanConfirmation,
        _ => return None,
    };
    Some(EntryPolicyConfig::new(mode, approval))
}

/// Default query recorder (tracing only, no persistence).
fn default_query_recorder() -> Arc<dyn QueryRecorder> {
    Arc::new(TracingQueryRecorder)
}

fn initial_month_check() -> Arc<RwLock<(i32, u32)>> {
    // Sentinel, never the wall-clock month: seeding with the current month
    // made a restart landing after a month boundary skip that month's
    // MonthBoundaryReset forever (2026-07 incident). With the sentinel, the
    // first poll always runs handle_month_boundary, which consults persisted
    // MonthBoundaryReset evidence and no-ops when the reset already exists.
    Arc::new(RwLock::new((0, 0)))
}

/// Pass every venue mutation through the gate of the executor's journal
/// (ADR-0056 step 7), and return that journal.
fn gated<E: Venue + 'static, S: Store + 'static>(
    venue: &Arc<E>,
    executor: &Executor<E, S>,
) -> Arc<OrderJournal> {
    let journal = executor.order_journal();
    venue.attach_gate(Arc::clone(journal.gate()));
    journal
}

/// Give the executor the durable order journal, when there is a database for
/// it, on its own small pool (ADR-0056 step 7).
#[cfg(feature = "postgres")]
fn with_durable_order_journal<E: Venue + 'static, S: Store + 'static>(
    executor: Executor<E, S>,
    venue: &Arc<E>,
    pool: &Option<Arc<sqlx::PgPool>>,
    config: &Config,
    generation: &crate::balance_accounting::GenerationCell,
) -> Executor<E, S> {
    // The supervised startup owns the Spot backend. Even warm-up of a
    // legacy pool would authenticate with the wrong login during closure.
    if venue.id().as_str() == robson_exec::venue::VenueId::BINANCE_SPOT {
        return executor;
    }
    let (Some(pool), Some(tenant_id)) = (pool, config.projection.tenant_id) else {
        return executor;
    };
    let backend = crate::order_journal_store::PgJournalBackend::new(pool, tenant_id)
        .with_accounting_generation(generation);
    with_order_journal_backend(executor, venue, backend, false)
}

/// The executor's journal on `backend`, attached to the venue before it is
/// shared. A `non_trading` journal's gate refuses every mutation from before
/// it is attached or shared, and before any epoch (PS-1).
#[cfg(feature = "postgres")]
fn with_order_journal_backend<E: Venue + 'static, S: Store + 'static>(
    executor: Executor<E, S>,
    venue: &Arc<E>,
    backend: crate::order_journal_store::PgJournalBackend,
    non_trading: bool,
) -> Executor<E, S> {
    // ADR-0056 step 8: the capability is fixed before the journal is shared,
    // and its backend bounds the same account's transactions.
    let one_attempt = venue.capabilities().one_attempt_per_client_id;
    let balance =
        venue.capabilities().account_kind == robson_exec::venue::AccountKind::BalanceAccount;
    let backend = Arc::new(backend.with_balance_account(balance));
    let journal = Arc::new(
        OrderJournal::new(backend, venue.id())
            .with_one_attempt_per_client_id(one_attempt)
            .with_balance_account(balance),
    );
    if non_trading {
        // A fresh gate always takes it; the constructor checks that it did.
        let _ = journal.gate().refuse_mutations(robson_exec::gate::ReadOnlyReason::NonTrading);
    }
    venue.attach_order_journal(Arc::clone(&journal));
    executor.with_order_journal(journal)
}

/// `work`, unless the stop has its result first: then that result, and `work`
/// is dropped. A stop has a result before its deadline only when no permit is
/// held, so this never cuts short an operation the stop is waiting for.
async fn unless_stopped<T>(
    work: impl std::future::Future<Output = T>,
    stopping: &mut tokio::task::JoinHandle<StopReport>,
) -> Result<T, Result<StopReport, tokio::task::JoinError>> {
    tokio::select! {
        done = work => Ok(done),
        stopped = stopping => Err(stopped),
    }
}

#[cfg(feature = "postgres")]
const UNSUPERVISED_SPOT: &str = "Spot startup requires a supervised journal";

/// How a `binance:spot` daemon starts, fixed at construction (PS-1).
#[cfg(feature = "postgres")]
enum SpotStart {
    /// Refused: a Spot daemon needs a start kind.
    None,
    /// The epoch package 4's supervised startup already recorded (test-only).
    Supervised(crate::process_epoch::EpochStart),
    /// A balance account's epoch with every venue mutation refused; the
    /// closed client its TIME owner and its budgeted reads use, and the
    /// native clock initialized at construction, before any epoch (PS-6).
    NonTrading {
        client: Arc<robson_connectors::BinanceRestClient>,
        clock: Arc<robson_exec::venue_clock::NativeClock>,
    },
}

struct PreparedStart {
    marker: Option<Box<dyn StopMarker>>,
    #[cfg(feature = "postgres")]
    clock: Option<Arc<crate::venue_clock_owner::ClockClosing>>,
    /// A non-trading start's budgeted reads, on its TIME owner's handle
    /// (PS-6); `None` on every other start.
    #[cfg(feature = "postgres")]
    reads: Option<crate::venue_clock_owner::reads::SpotReads>,
    /// A cutover-mode start's certificate service (8m-7), only when the
    /// daemon has an evidence builder (C-1b: the sealed Spot selection's);
    /// `None` on every other start.
    #[cfg(feature = "postgres")]
    certificate: Option<Arc<crate::cutover_certificate::CutoverCertificate>>,
    /// A non-trading start's boundary poll by its mode (C-3a §1.1); `None`
    /// on every other start.
    #[cfg(feature = "postgres")]
    poll: Option<BoundaryPoll>,
}

/// A non-trading start's boundary poll by its mode (C-3a §1.1, §1.3, §1.4).
#[cfg(feature = "postgres")]
enum BoundaryPoll {
    /// No certified run: 8p-2's tick, the uncertified month's zero reset.
    Cutover,
    /// A certified run: month K's completion, its publication, the breaker
    /// reconciliation and engine capital, on the start's reads.
    Ordinary(OrdinaryPoll<crate::venue_clock_owner::reads::SpotReads>),
}

/// An ordinary poll's process state: its reads, the operated pair as the
/// commission assets of completion and publication (Root's §7.5), and the
/// breaker reconciliation, once per process.
#[cfg(feature = "postgres")]
pub(crate) struct OrdinaryPoll<R> {
    reads: R,
    assets: (String, String, String),
    reconciliation: crate::boundary::publication::Reconciliation,
}

#[cfg(feature = "postgres")]
impl<R> OrdinaryPoll<R> {
    pub(crate) fn new(reads: R, pair: &Symbol) -> Self {
        Self {
            reads,
            assets: (pair.as_pair(), pair.base().to_string(), pair.quote().to_string()),
            reconciliation: crate::boundary::publication::Reconciliation::default(),
        }
    }
}

/// C-3a's test seams on a non-trading start's poll: a shorter interval, and
/// a hook run after its loop exits and before its retirement.
#[cfg(all(test, feature = "postgres"))]
#[derive(Default)]
pub(crate) struct PollSeams {
    pub(crate) interval: Option<Duration>,
    #[allow(clippy::type_complexity)]
    pub(crate) after_loop: Option<
        Box<
            dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
                + Send
                + Sync,
        >,
    >,
}

/// The cutover certificate's venue evidence, built on a cutover-mode start's
/// budgeted reads, its epoch, and the accounting context and operated pair
/// its certificate runs on (8m-7; C-1b §2). Production's is the sealed Spot
/// selection's; a fixture may supply one in tests.
#[cfg(feature = "postgres")]
pub(crate) type CutoverEvidenceBuilder = Arc<
    dyn Fn(
            crate::venue_clock_owner::reads::SpotReads,
            uuid::Uuid,
            &crate::balance_accounting::BalanceAccounting,
            &Symbol,
        ) -> Arc<dyn crate::cutover_certificate::CutoverEvidence>
        + Send
        + Sync,
>;

/// Writes the clean-stop marker on this process's epoch.
#[cfg(feature = "postgres")]
struct EpochMarker {
    pool: Arc<sqlx::PgPool>,
    epoch: crate::process_epoch::Epoch,
}

#[cfg(feature = "postgres")]
#[async_trait::async_trait]
impl StopMarker for EpochMarker {
    async fn mark_clean(&self) -> Result<(), String> {
        crate::process_epoch::mark_clean_stop(&self.pool, self.epoch).await
    }
}

/// A non-trading start's TIME owner and budgeted reads on its committed epoch
/// (PS-6), in order, on the native clock its construction initialized: the
/// budget's bootstrap, which writes this epoch's `budget_epochs` row and
/// restores a stored pause (5 s at most); the owner, its store bound to the
/// epoch; the reads on its handle, its client and its budget. The owner is
/// spawned last, once nothing more can fail, and the stop that joins it (and
/// the reads' slots) is its only owner; its first request is at start + 61 s
/// (+ 121 s after an unclean start). A refusal on the way spawns nothing.
#[cfg(feature = "postgres")]
async fn non_trading_owner(
    pool: &sqlx::PgPool,
    tenant_id: uuid::Uuid,
    start: &crate::process_epoch::EpochStart,
    client: &Arc<robson_connectors::BinanceRestClient>,
    clock: &Arc<robson_exec::venue_clock::NativeClock>,
) -> DaemonResult<(
    Arc<crate::venue_clock_owner::ClockClosing>,
    crate::venue_clock_owner::reads::SpotReads,
)> {
    use crate::{
        venue_budget::{bootstrap, Trace},
        venue_clock_owner::{reads::SpotReads, ClockOwner},
    };
    let refused = |what: &str, reason: String| {
        DaemonError::Config(format!("Spot non-trading {what} refused: {reason}"))
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let budget = bootstrap::non_trading(pool, tenant_id, start, clock, deadline, &Trace::default())
        .await
        .map_err(|error| refused("budget", format!("{error:?}")))?;
    let owner = ClockOwner::non_trading(
        Arc::clone(clock),
        Arc::clone(client),
        pool,
        tenant_id,
        start,
        &budget,
    )
    .map_err(|error| refused("TIME owner", format!("{error:?}")))?;
    let reads = SpotReads::new(owner.handle(), Arc::clone(client), budget);
    Ok((owner.spawn(), reads))
}

/// A non-trading start's mode on its committed epoch (8m-6, 8m PLAN-r4 §6.9
/// step 1), read while its gate refuses every mutation and before its TIME
/// owner exists, so before its first venue request. The label replaces
/// `NonTrading` on that refusal and lifts nothing: no run or a pending one
/// labels cutover, a complete run bound to its account pre-activation until
/// step 5 qualifies it. A read that fails or binds no mode refuses the start:
/// nothing spawned, nothing sent, the epoch unmarked.
#[cfg(feature = "postgres")]
async fn select_mode(
    gate: &robson_exec::gate::OperationGate,
    pool: &sqlx::PgPool,
    kind: robson_exec::venue::AccountKind,
    tenant_id: uuid::Uuid,
    venue: &str,
    epoch_id: uuid::Uuid,
) -> DaemonResult<crate::cutover_mode::ModeRead> {
    let refused = |reason: String| DaemonError::Config(format!("Spot mode refused: {reason}"));
    let scope = robson_exec::order_journal::DEFAULT_ACCOUNT_SCOPE;
    let read = crate::cutover_mode::read(pool, kind, tenant_id, venue, scope, epoch_id)
        .await
        .map_err(|error| refused(error.to_string()))?
        .ok_or_else(|| refused("not a balance account".into()))?;
    if !gate.label_read_only(read.gate_reason()) {
        return Err(refused("no read-only refusal to label".into()));
    }
    Ok(read)
}

/// The head of a balance account's tick (C-3a §1.3, §1.4 a to c): the
/// partitions at a new month, the pending rows, then the month's view:
/// whether 8p's zero reset is due, whether the month's reset landed, and
/// whether its snapshot is owed.
#[cfg(feature = "postgres")]
async fn tick_head(
    pool: &sqlx::PgPool,
    accounting: &crate::balance_accounting::BalanceAccounting,
    now: DateTime<Utc>,
    new_month: bool,
) -> Result<(bool, bool, bool), crate::boundary::Failure> {
    use tracing::Instrument as _;

    use crate::boundary::io;
    if new_month {
        let events = sqlx::query("SELECT create_event_log_partitions(3)").execute(pool);
        events.instrument(io(1)).await?;
        let snapshots = sqlx::query("SELECT create_snapshot_partitions(3)").execute(pool);
        snapshots.instrument(io(1)).await?;
    }
    crate::boundary::write_pending(pool, accounting, now).await?;
    crate::boundary::read_month(pool, accounting, now).await
}

/// Keep writing what did not land, and publish the journal's gauges.
async fn run_order_journal_retry(
    journal: Arc<OrderJournal>,
    shutdown: tokio_util::sync::CancellationToken,
) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = tick.tick() => {},
        }
        journal.flush_pending().await;
        crate::metrics::observe_order_journal(&journal);
        crate::metrics::observe_fence(&journal);
    }
    // One last pass; the stop's own flush makes it complete.
    journal.flush_pending().await;
    crate::metrics::observe_order_journal(&journal);
}

/// A venue that can mutate starts only on a process epoch (ADR-0056 step 7):
/// without one, the fence PR's generation has no high half and a later start
/// cannot tell how this one ended. The stub, the simulator, may start without.
fn refuse_an_epochless_venue(venue: &robson_exec::venue::VenueId) -> DaemonResult<()> {
    if venue.as_str() == robson_exec::stub::STUB_VENUE_ID {
        return Ok(());
    }
    Err(DaemonError::Config(format!(
        "Venue {venue} starts only on a process epoch, which needs DATABASE_URL and a build with \
         PostgreSQL; refusing to start. Only ROBSON_VENUE=stub runs without one"
    )))
}

impl Daemon<StubExchange, MemoryStore> {
    /// Create a new daemon with stub components (for testing/development).
    pub fn new_stub(config: Config) -> Self {
        use robson_domain::RiskConfig;

        let exchange = Arc::new(StubExchange::new(dec!(95000)));
        let journal = Arc::new(IntentJournal::new());
        let store = Arc::new(MemoryStore::new());
        let executor = Arc::new(Executor::new(Arc::clone(&exchange), journal, store.clone()));
        let order_journal = gated(&exchange, &executor);
        let event_bus = Arc::new(EventBus::new(1000));
        let query_recorder = default_query_recorder();
        // Execution-cost buffer parameters are operator-configured and must
        // apply in stub mode too, or ADR-0040/0041 behavior silently diverges
        // from the Binance constructors.
        let risk_config = RiskConfig::new(dec!(10000))
            .unwrap()
            .with_execution_costs(config.engine.taker_fee_rate, config.engine.stop_gap_bps)
            .expect("invalid ROBSON_TAKER_FEE_RATE / ROBSON_STOP_GAP_BPS configuration")
            .with_stop_buffer(config.engine.stop_buffer_bps)
            .expect("invalid ROBSON_STOP_BUFFER_BPS configuration")
            .with_margin_headroom(config.engine.margin_headroom_bps)
            .expect("invalid ROBSON_MARGIN_HEADROOM_BPS configuration")
            .with_stop_distance_bounds(
                config
                    .engine
                    .stop_distance_bounds()
                    .expect("invalid ROBSON_MIN/MAX_TECH_STOP_PERCENT configuration"),
            );
        let engine = Engine::new(risk_config);
        let trading_policy = TradingPolicy::default();

        let position_manager = Arc::new(RwLock::new(
            PositionManager::new(
                engine,
                executor,
                store.clone(),
                event_bus.clone(),
                query_recorder,
                trading_policy,
            )
            .with_venue_id(exchange.id().clone())
            .with_invalidation_guard(
                config.engine.stop_invalidation_guard_enabled,
                config.engine.stop_invalidation_lookback_candles,
            )
            .with_monitor_tick_interval(std::time::Duration::from_secs(
                config.engine.position_monitor_tick_interval_secs,
            )),
        ));

        Self {
            config,
            exchange,
            market_data: Arc::new(StubTradeFeed::new()),
            funding_recovery_route: None,
            position_manager,
            event_bus,
            store,
            #[cfg(feature = "postgres")]
            projection_recovery: None,
            #[cfg(feature = "postgres")]
            pg_pool: None,
            last_month_check: initial_month_check(),
            month_boundary_pending: crate::metrics::MONTH_BOUNDARY_PENDING.clone(),
            order_journal,
            #[cfg(feature = "postgres")]
            spot_start: SpotStart::None,
            #[cfg(feature = "postgres")]
            spot_reads: tokio::sync::watch::channel(None).0,
            #[cfg(feature = "postgres")]
            cutover_evidence: None,
            #[cfg(all(test, feature = "postgres"))]
            cutover_test_api: None,
            #[cfg(all(test, feature = "postgres"))]
            poll_seams: PollSeams::default(),
            stop_timings: StopTimings::default(),
        }
    }

    /// Create a stub daemon with a specific capital for position sizing tests.
    ///
    /// # Errors
    /// Returns a domain validation error when the supplied capital, engine
    /// risk configuration, or deterministic stub trading rules are invalid.
    pub fn new_stub_with_capital(
        config: Config,
        capital: Decimal,
    ) -> Result<Self, robson_domain::DomainError> {
        use robson_domain::{RiskConfig, SymbolTradingRules};

        let exchange = Arc::new(StubExchange::with_balance(dec!(95000), capital));
        // ExecutableSpan admission consumes exchange metadata before it can
        // size an order. Keep the HTTP test daemon representative of a live
        // adapter by installing explicit rules for its configured example
        // symbol instead of relying on the retired metadata-free path.
        exchange.set_trading_rules(SymbolTradingRules::new(
            Symbol::from_pair("BTCUSDT")?,
            dec!(0.01),
            Decimal::ZERO,
            dec!(0.001),
            dec!(0.001),
            dec!(1000000),
            Decimal::ZERO,
            2,
            3,
        )?);
        let journal = Arc::new(IntentJournal::new());
        let store = Arc::new(MemoryStore::new());
        let executor = Arc::new(Executor::new(Arc::clone(&exchange), journal, store.clone()));
        let order_journal = gated(&exchange, &executor);
        let event_bus = Arc::new(EventBus::new(1000));
        let query_recorder = default_query_recorder();
        let risk_config = RiskConfig::new(capital)?
            .with_execution_costs(config.engine.taker_fee_rate, config.engine.stop_gap_bps)?
            .with_stop_buffer(config.engine.stop_buffer_bps)?
            .with_margin_headroom(config.engine.margin_headroom_bps)?
            .with_stop_distance_bounds(config.engine.stop_distance_bounds()?);
        let engine = Engine::new(risk_config);
        let trading_policy = TradingPolicy::default();

        let position_manager = Arc::new(RwLock::new(
            PositionManager::new(
                engine,
                executor,
                store.clone(),
                event_bus.clone(),
                query_recorder,
                trading_policy,
            )
            .with_venue_id(exchange.id().clone())
            .with_invalidation_guard(
                config.engine.stop_invalidation_guard_enabled,
                config.engine.stop_invalidation_lookback_candles,
            )
            .with_monitor_tick_interval(std::time::Duration::from_secs(
                config.engine.position_monitor_tick_interval_secs,
            )),
        ));

        Ok(Self {
            config,
            exchange,
            market_data: Arc::new(StubTradeFeed::new()),
            funding_recovery_route: None,
            position_manager,
            event_bus,
            store,
            #[cfg(feature = "postgres")]
            projection_recovery: None,
            #[cfg(feature = "postgres")]
            pg_pool: None,
            last_month_check: initial_month_check(),
            month_boundary_pending: crate::metrics::MONTH_BOUNDARY_PENDING.clone(),
            order_journal,
            #[cfg(feature = "postgres")]
            spot_start: SpotStart::None,
            #[cfg(feature = "postgres")]
            spot_reads: tokio::sync::watch::channel(None).0,
            #[cfg(feature = "postgres")]
            cutover_evidence: None,
            #[cfg(all(test, feature = "postgres"))]
            cutover_test_api: None,
            #[cfg(all(test, feature = "postgres"))]
            poll_seams: PollSeams::default(),
            stop_timings: StopTimings::default(),
        })
    }

    /// Create a new stub daemon with optional projection recovery and shared
    /// pool. Test fixture: this stub exposes funding, which a runtime stub on a
    /// real database must not (`VenueFactory`).
    #[cfg(all(test, feature = "postgres"))]
    pub fn new_stub_with_recovery(
        config: Config,
        projection_recovery: Option<Arc<dyn ProjectionRecovery>>,
        pg_pool: Option<Arc<sqlx::PgPool>>,
    ) -> Self {
        Self::stub_with_recovery(config, projection_recovery, pg_pool, false)
    }

    /// The same, with the durable order journal production wires: its
    /// incidents land, and a release is possible.
    #[cfg(all(test, feature = "postgres"))]
    pub fn new_stub_with_durable_journal(config: Config, pg_pool: Arc<sqlx::PgPool>) -> Self {
        Self::stub_with_recovery(config, None, Some(pg_pool), true)
    }

    #[cfg(all(test, feature = "postgres"))]
    fn stub_with_recovery(
        config: Config,
        projection_recovery: Option<Arc<dyn ProjectionRecovery>>,
        pg_pool: Option<Arc<sqlx::PgPool>>,
        durable_journal: bool,
    ) -> Self {
        use robson_domain::RiskConfig;

        let exchange = Arc::new(StubExchange::new(dec!(95000)));
        let journal = Arc::new(IntentJournal::new());
        let store = Arc::new(MemoryStore::new());
        let executor = Executor::new(Arc::clone(&exchange), journal, store.clone());
        let executor = Arc::new(if durable_journal {
            with_durable_order_journal(executor, &exchange, &pg_pool, &config, &Default::default())
        } else {
            executor
        });
        let order_journal = gated(&exchange, &executor);
        let event_bus = Arc::new(EventBus::new(1000));
        let query_recorder: Arc<dyn QueryRecorder> =
            if let (Some(pool), Some(tenant_id)) = (&pg_pool, config.projection.tenant_id) {
                Arc::new(EventLogQueryRecorder::new(
                    (**pool).clone(),
                    tenant_id,
                    config.projection.stream_key.clone(),
                ))
            } else {
                default_query_recorder()
            };
        let risk_config = RiskConfig::new(dec!(10000))
            .unwrap()
            .with_execution_costs(config.engine.taker_fee_rate, config.engine.stop_gap_bps)
            .expect("invalid ROBSON_TAKER_FEE_RATE / ROBSON_STOP_GAP_BPS configuration")
            .with_stop_buffer(config.engine.stop_buffer_bps)
            .expect("invalid ROBSON_STOP_BUFFER_BPS configuration")
            .with_margin_headroom(config.engine.margin_headroom_bps)
            .expect("invalid ROBSON_MARGIN_HEADROOM_BPS configuration")
            .with_stop_distance_bounds(
                config
                    .engine
                    .stop_distance_bounds()
                    .expect("invalid ROBSON_MIN/MAX_TECH_STOP_PERCENT configuration"),
            );
        let engine = Engine::new(risk_config);
        let trading_policy = TradingPolicy::default();

        let mut pm = PositionManager::new(
            engine,
            executor,
            store.clone(),
            event_bus.clone(),
            query_recorder,
            trading_policy,
        )
        .with_venue_id(exchange.id().clone())
        .with_invalidation_guard(
            config.engine.stop_invalidation_guard_enabled,
            config.engine.stop_invalidation_lookback_candles,
        )
        .with_monitor_tick_interval(std::time::Duration::from_secs(
            config.engine.position_monitor_tick_interval_secs,
        ));
        if let (Some(pool), Some(tenant_id)) = (&pg_pool, config.projection.tenant_id) {
            pm = pm.with_event_log((**pool).clone(), tenant_id);
        }
        let position_manager = Arc::new(RwLock::new(pm));

        Self {
            config,
            exchange,
            market_data: Arc::new(StubTradeFeed::new()),
            funding_recovery_route: None,
            position_manager,
            event_bus,
            store,
            projection_recovery,
            pg_pool,
            last_month_check: initial_month_check(),
            month_boundary_pending: crate::metrics::MONTH_BOUNDARY_PENDING.clone(),
            order_journal,
            #[cfg(feature = "postgres")]
            spot_start: SpotStart::None,
            #[cfg(feature = "postgres")]
            spot_reads: tokio::sync::watch::channel(None).0,
            #[cfg(feature = "postgres")]
            cutover_evidence: None,
            #[cfg(all(test, feature = "postgres"))]
            cutover_test_api: None,
            #[cfg(all(test, feature = "postgres"))]
            poll_seams: PollSeams::default(),
            stop_timings: StopTimings::default(),
        }
    }
}

impl<E: Venue + 'static> Daemon<E, MemoryStore> {
    /// Create a daemon on `venue`, with the feed and chart history built for it
    /// (ADR-0056 §3).
    pub fn with_venue(
        config: Config,
        venue: Arc<E>,
        market_data: Arc<dyn TradeFeedPort>,
        ohlcv_port: Arc<dyn OhlcvPort>,
    ) -> Self {
        use robson_domain::RiskConfig;

        let journal = Arc::new(IntentJournal::new());
        let store = Arc::new(MemoryStore::new());
        let executor = Arc::new(Executor::new(Arc::clone(&venue), journal, store.clone()));
        let order_journal = gated(&venue, &executor);
        let event_bus = Arc::new(EventBus::new(1000));
        let query_recorder = default_query_recorder();
        // Placeholder capital; will be updated from exchange in run().
        // Execution-cost buffer parameters are operator-configured and are
        // preserved across capital rebuilds (ADR-0039). Invalid values are a
        // config error: fail fast at boot.
        let risk_config = RiskConfig::new(dec!(1))
            .unwrap()
            .with_execution_costs(config.engine.taker_fee_rate, config.engine.stop_gap_bps)
            .expect("invalid ROBSON_TAKER_FEE_RATE / ROBSON_STOP_GAP_BPS configuration")
            .with_stop_buffer(config.engine.stop_buffer_bps)
            .expect("invalid ROBSON_STOP_BUFFER_BPS configuration")
            .with_margin_headroom(config.engine.margin_headroom_bps)
            .expect("invalid ROBSON_MARGIN_HEADROOM_BPS configuration")
            .with_stop_distance_bounds(
                config
                    .engine
                    .stop_distance_bounds()
                    .expect("invalid ROBSON_MIN/MAX_TECH_STOP_PERCENT configuration"),
            );
        let engine = Engine::new(risk_config);
        let trading_policy = TradingPolicy::default();

        let position_manager = Arc::new(RwLock::new(
            PositionManager::new(
                engine,
                executor,
                store.clone(),
                event_bus.clone(),
                query_recorder,
                trading_policy,
            )
            .with_venue_id(venue.id().clone())
            .with_ohlcv_port(ohlcv_port)
            .with_invalidation_guard(
                config.engine.stop_invalidation_guard_enabled,
                config.engine.stop_invalidation_lookback_candles,
            )
            .with_monitor_tick_interval(std::time::Duration::from_secs(
                config.engine.position_monitor_tick_interval_secs,
            )),
        ));

        Self {
            config,
            exchange: venue,
            market_data,
            funding_recovery_route: None,
            position_manager,
            event_bus,
            store,
            #[cfg(feature = "postgres")]
            projection_recovery: None,
            #[cfg(feature = "postgres")]
            pg_pool: None,
            last_month_check: initial_month_check(),
            month_boundary_pending: crate::metrics::MONTH_BOUNDARY_PENDING.clone(),
            order_journal,
            #[cfg(feature = "postgres")]
            spot_start: SpotStart::None,
            #[cfg(feature = "postgres")]
            spot_reads: tokio::sync::watch::channel(None).0,
            #[cfg(feature = "postgres")]
            cutover_evidence: None,
            #[cfg(all(test, feature = "postgres"))]
            cutover_test_api: None,
            #[cfg(all(test, feature = "postgres"))]
            poll_seams: PollSeams::default(),
            stop_timings: StopTimings::default(),
        }
    }

    /// [`Self::with_venue`] with optional projection recovery and shared pool.
    #[cfg(feature = "postgres")]
    pub fn with_venue_and_recovery(
        config: Config,
        venue: Arc<E>,
        market_data: Arc<dyn TradeFeedPort>,
        ohlcv_port: Arc<dyn OhlcvPort>,
        projection_recovery: Option<Arc<dyn ProjectionRecovery>>,
        pg_pool: Option<Arc<sqlx::PgPool>>,
    ) -> Self {
        Self::assemble_with_recovery(
            config,
            venue,
            market_data,
            ohlcv_port,
            projection_recovery,
            pg_pool,
            None,
            None,
        )
    }

    /// A Spot daemon that can never trade (PS, production non-trading start):
    /// refused unless `venue` is `binance:spot` on a balance account, a tenant
    /// is set and `client` (the venue's own, from the Spot adapter's
    /// non-trading constructor) is closed to unbudgeted requests, and refused
    /// when the host's native clock cannot be initialized: nothing written,
    /// no epoch left unmarked (PLAN §6.9, §6.12.9).
    /// Its journal refuses every batch and its gate every mutation, from
    /// before the journal is shared. Its start inserts a balance account's
    /// epoch, then composes its budget, its TIME owner and its budgeted reads
    /// (PS-6), and runs neither the trading startup nor its workers. A
    /// cutover-mode start builds its certificate's evidence with `evidence`
    /// (C-1b: the sealed selection's production builder); without one the
    /// cutover API answers 503.
    #[cfg(feature = "postgres")]
    #[allow(
        private_interfaces,
        clippy::too_many_arguments,
        reason = "called only by the crate's sealed Spot selection"
    )]
    pub fn non_trading_spot(
        config: Config,
        venue: Arc<E>,
        market_data: Arc<dyn TradeFeedPort>,
        ohlcv_port: Arc<dyn OhlcvPort>,
        projection_recovery: Option<Arc<dyn ProjectionRecovery>>,
        pg_pool: Arc<sqlx::PgPool>,
        client: Arc<robson_connectors::BinanceRestClient>,
        evidence: Option<CutoverEvidenceBuilder>,
    ) -> DaemonResult<Self> {
        if venue.id().as_str() != robson_exec::venue::VenueId::BINANCE_SPOT
            || venue.capabilities().account_kind != robson_exec::venue::AccountKind::BalanceAccount
            || config.projection.tenant_id.is_none()
            || !client.is_closed()
        {
            let needs = "binance:spot, a balance account, a tenant and a closed client";
            return Err(DaemonError::Config(format!("A non-trading start needs {needs}")));
        }
        let clock = robson_exec::venue_clock::NativeClock::initialize().map_err(|error| {
            DaemonError::Config(format!("Spot non-trading clock refused: {error:?}"))
        })?;
        let mut daemon = Self::assemble_with_recovery(
            config,
            venue,
            market_data,
            ohlcv_port,
            projection_recovery,
            Some(pg_pool),
            None,
            Some((client, Arc::new(clock))),
        );
        daemon.cutover_evidence = evidence;
        match daemon.order_journal.gate().read_only() {
            Some(robson_exec::gate::ReadOnlyReason::NonTrading) => Ok(daemon),
            _ => Err(DaemonError::Config("Non-trading refusal not set".into())),
        }
    }

    /// Build the Spot daemon only from the supervised startup handoff. The
    /// installed generation and restricted pool both come from that operation.
    /// Test-only in package 4, like the supervised startup itself: production
    /// assembles every daemon without a handoff.
    #[cfg(all(test, feature = "postgres"))]
    pub(crate) fn with_supervised_spot(
        config: Config,
        venue: Arc<E>,
        market_data: Arc<dyn TradeFeedPort>,
        ohlcv_port: Arc<dyn OhlcvPort>,
        ready: crate::spot_order_set_store::spot_startup::SpotReady,
    ) -> DaemonResult<Self> {
        let generation = ready.generation();
        if venue.id().as_str() != robson_exec::venue::VenueId::BINANCE_SPOT
            || !generation.is_valid()
            || config.projection.tenant_id != Some(generation.tenant_id)
            || ready.epoch().epoch.epoch_id != generation.process_epoch
            || generation.account_scope != robson_exec::order_journal::DEFAULT_ACCOUNT_SCOPE
        {
            return Err(DaemonError::Config(
                "Spot journal authority does not match configured venue, tenant and scope".into(),
            ));
        }
        let pool = Some(Arc::new(ready.writer().clone()));
        Ok(Self::assemble_with_recovery(
            config,
            venue,
            market_data,
            ohlcv_port,
            None,
            pool,
            Some(ready),
            None,
        ))
    }

    #[cfg(feature = "postgres")]
    fn assemble_with_recovery(
        config: Config,
        venue: Arc<E>,
        market_data: Arc<dyn TradeFeedPort>,
        ohlcv_port: Arc<dyn OhlcvPort>,
        projection_recovery: Option<Arc<dyn ProjectionRecovery>>,
        pg_pool: Option<Arc<sqlx::PgPool>>,
        ready: Option<crate::spot_order_set_store::spot_startup::SpotReady>,
        non_trading: Option<(
            Arc<robson_connectors::BinanceRestClient>,
            Arc<robson_exec::venue_clock::NativeClock>,
        )>,
    ) -> Self {
        use robson_domain::RiskConfig;

        let journal = Arc::new(IntentJournal::new());
        let store = Arc::new(MemoryStore::new());
        let executor = Executor::new(Arc::clone(&venue), journal, store.clone());
        // ADR-0056 step 8l-4: one order-set generation cell for the journal and
        // the accounting context. A supervised start publishes the generation
        // it installed and admitted into it before the journal is built, so
        // the journal and the manager's context read that generation (5a).
        let generation = crate::balance_accounting::GenerationCell::default();
        let executor = Arc::new(match &ready {
            Some(ready) => {
                generation.publish(ready.generation().clone());
                with_order_journal_backend(
                    executor,
                    &venue,
                    crate::order_journal_store::PgJournalBackend::supervised(ready, &generation),
                    false,
                )
            },
            None => match (&non_trading, &pg_pool, config.projection.tenant_id) {
                (Some(_), Some(pool), Some(tenant_id)) => with_order_journal_backend(
                    executor,
                    &venue,
                    crate::order_journal_store::PgJournalBackend::new(pool, tenant_id)
                        .with_accounting_generation(&generation)
                        .non_trading(),
                    true,
                ),
                _ => with_durable_order_journal(executor, &venue, &pg_pool, &config, &generation),
            },
        });
        let order_journal = gated(&venue, &executor);
        let event_bus = Arc::new(EventBus::new(1000));

        let query_recorder: Arc<dyn QueryRecorder> =
            if let (Some(pool), Some(tenant_id)) = (&pg_pool, config.projection.tenant_id) {
                Arc::new(EventLogQueryRecorder::new(
                    (**pool).clone(),
                    tenant_id,
                    config.projection.stream_key.clone(),
                ))
            } else {
                default_query_recorder()
            };
        // Placeholder capital; will be updated from exchange in run().
        // Execution-cost buffer parameters are operator-configured and are
        // preserved across capital rebuilds (ADR-0039). Invalid values are a
        // config error: fail fast at boot.
        let risk_config = RiskConfig::new(dec!(1))
            .unwrap()
            .with_execution_costs(config.engine.taker_fee_rate, config.engine.stop_gap_bps)
            .expect("invalid ROBSON_TAKER_FEE_RATE / ROBSON_STOP_GAP_BPS configuration")
            .with_stop_buffer(config.engine.stop_buffer_bps)
            .expect("invalid ROBSON_STOP_BUFFER_BPS configuration")
            .with_margin_headroom(config.engine.margin_headroom_bps)
            .expect("invalid ROBSON_MARGIN_HEADROOM_BPS configuration")
            .with_stop_distance_bounds(
                config
                    .engine
                    .stop_distance_bounds()
                    .expect("invalid ROBSON_MIN/MAX_TECH_STOP_PERCENT configuration"),
            );
        let engine = Engine::new(risk_config);
        let trading_policy = TradingPolicy::default();

        let mut pm = PositionManager::new(
            engine,
            executor,
            store.clone(),
            event_bus.clone(),
            query_recorder,
            trading_policy,
        )
        .with_venue_id(venue.id().clone())
        .with_ohlcv_port(ohlcv_port)
        .with_invalidation_guard(
            config.engine.stop_invalidation_guard_enabled,
            config.engine.stop_invalidation_lookback_candles,
        )
        .with_monitor_tick_interval(std::time::Duration::from_secs(
            config.engine.position_monitor_tick_interval_secs,
        ));
        if let (Some(pool), Some(tenant_id)) = (&pg_pool, config.projection.tenant_id) {
            // ADR-0056 step 8l-4: on a balance account, the append path and
            // the stream repair bump the accounting version.
            let accounting = crate::balance_accounting::BalanceAccounting::for_daemon(
                venue.capabilities().account_kind,
                tenant_id,
                venue.id(),
                &generation,
            );
            pm = pm
                .with_event_log((**pool).clone(), tenant_id)
                .with_balance_accounting(accounting);
        }
        let position_manager = Arc::new(RwLock::new(pm));

        Self {
            config,
            exchange: venue,
            market_data,
            funding_recovery_route: None,
            position_manager,
            event_bus,
            store,
            projection_recovery,
            pg_pool,
            last_month_check: initial_month_check(),
            month_boundary_pending: crate::metrics::MONTH_BOUNDARY_PENDING.clone(),
            order_journal,
            #[cfg(feature = "postgres")]
            spot_start: match (ready, non_trading) {
                (Some(ready), _) => SpotStart::Supervised(ready.epoch().clone()),
                (None, Some((client, clock))) => SpotStart::NonTrading { client, clock },
                (None, None) => SpotStart::None,
            },
            #[cfg(feature = "postgres")]
            spot_reads: tokio::sync::watch::channel(None).0,
            #[cfg(feature = "postgres")]
            cutover_evidence: None,
            #[cfg(all(test, feature = "postgres"))]
            cutover_test_api: None,
            #[cfg(all(test, feature = "postgres"))]
            poll_seams: PollSeams::default(),
            stop_timings: StopTimings::default(),
        }
    }
}

impl<E: Venue + 'static, S: Store + 'static> Daemon<E, S> {
    #[cfg(all(test, feature = "postgres"))]
    pub(crate) fn journal_for_startup_witness(&self) -> Arc<OrderJournal> {
        Arc::clone(&self.order_journal)
    }

    /// The budgeted reads of a non-trading start while it runs (PS-6), the
    /// only Spot venue reads such a daemon has: 8m-6's startup order, uid
    /// check and routes, and 8m-3/8m-5, read through them. `None` on every
    /// other daemon, before its start has composed them and once its stop
    /// has its result; a read after the stop's join is refused as closing.
    #[cfg(feature = "postgres")]
    #[allow(dead_code, reason = "8m-6 adds its first production caller")]
    pub(crate) fn spot_reads(&self) -> Option<crate::venue_clock_owner::reads::SpotReads> {
        self.spot_reads.borrow().clone()
    }

    /// The daemon's order journal, for tests outside this module (its gate's
    /// refusal, its fence).
    #[cfg(test)]
    pub(crate) fn order_journal_for_test(&self) -> &Arc<OrderJournal> {
        &self.order_journal
    }

    /// Where a test sees [`Self::spot_reads`] published and withdrawn: an
    /// event, never a poll.
    #[cfg(all(test, feature = "postgres"))]
    pub(crate) fn spot_reads_published(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<crate::venue_clock_owner::reads::SpotReads>> {
        self.spot_reads.subscribe()
    }

    /// Serve the cutover certificate on a cutover-mode non-trading start, its
    /// venue evidence built by `build` on that start's reads (8m-7): a test
    /// fixture's, in place of the sealed selection's production builder.
    #[cfg(all(test, feature = "postgres"))]
    pub(crate) fn with_cutover_evidence(mut self, build: CutoverEvidenceBuilder) -> Self {
        self.cutover_evidence = Some(build);
        self
    }

    /// Set where older unfinished funding sagas are recovered when the venue
    /// has no funding surface.
    pub fn with_funding_recovery_route(mut self, route: Option<Arc<E>>) -> Self {
        if let Some(route) = &route {
            route.attach_gate(Arc::clone(self.order_journal.gate()));
        }
        self.funding_recovery_route = route;
        self
    }

    /// Change the stop's bounds, for tests that wait them out. Exists only in
    /// tests and crash-points builds.
    #[cfg(any(test, feature = "crash-points"))]
    pub fn with_stop_timings(mut self, timings: StopTimings) -> Self {
        self.stop_timings = timings;
        self
    }

    /// The route the funding worker runs on and how it treats unfinished sagas
    /// there (ADR-0056 §3). The worker exists whatever the selected venue
    /// exposes: an older saga is never left without one.
    fn funding_worker_route(&self) -> (Arc<E>, FundingRouteMode) {
        if self.exchange.capabilities().account_kind
            == robson_exec::venue::AccountKind::BalanceAccount
        {
            return (Arc::clone(&self.exchange), FundingRouteMode::Blocked);
        }
        if self.exchange.funding().is_some() {
            return (Arc::clone(&self.exchange), FundingRouteMode::Selected);
        }
        match &self.funding_recovery_route {
            Some(route) if route.funding().is_some() => {
                (Arc::clone(route), FundingRouteMode::Recovery)
            },
            _ => (Arc::clone(&self.exchange), FundingRouteMode::Blocked),
        }
    }

    /// Income observations belong to position accounts. A balance account
    /// creates neither this worker nor its timer; its accounting owner is
    /// separate.
    #[cfg(feature = "postgres")]
    fn income_ledger_worker(
        &self,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> Option<IncomeLedgerWorker<E, S>> {
        if self.exchange.capabilities().account_kind
            == robson_exec::venue::AccountKind::BalanceAccount
        {
            return None;
        }
        let pool = self.pg_pool.as_ref()?;
        Some(IncomeLedgerWorker::new(
            Arc::clone(&self.exchange),
            Arc::clone(&self.position_manager),
            Arc::clone(&self.store),
            (**pool).clone(),
            Arc::clone(&self.event_bus),
            std::time::Duration::from_secs(60),
            shutdown,
        ))
    }

    /// The funding worker's service, whenever a funding store is configured.
    #[cfg(feature = "postgres")]
    pub(crate) fn funding_worker_service(&self) -> Option<FundingService<E, S>> {
        let (Some(pool), Some(tenant_id)) = (&self.pg_pool, self.config.projection.tenant_id)
        else {
            return None;
        };
        let (route, route_mode) = self.funding_worker_route();
        info!(venue = %route.id(), ?route_mode, "Starting funding worker");
        Some(
            FundingService::new(
                pool.clone(),
                tenant_id,
                route,
                Arc::clone(&self.position_manager),
                self.config.funding.clone(),
            )
            .with_route_mode(route_mode),
        )
    }

    /// Get a reference to the store (for testing).
    pub fn store(&self) -> &Arc<S> {
        &self.store
    }

    /// Initialize engine capital from the exchange balance.
    ///
    /// Queries the exchange for the USDT-M futures wallet balance and updates
    /// the engine's risk config. This ensures the engine uses real capital for
    /// position sizing rather than the constructor placeholder.
    ///
    /// Best-effort: logs a warning on failure and continues with the
    /// placeholder so the daemon can still start during exchange outages.
    async fn initialize_capital(&self) {
        // ADR-0056 step 8l-8c1: a balance account's capital is its balance
        // snapshot's effective basis, never an exchange read; it is read
        // after the stream repair (`initialize_balance_capital`).
        #[cfg(feature = "postgres")]
        if self.position_manager.read().await.balance_accounting().is_some() {
            return;
        }
        match crate::api::refresh_capital_from_exchange(&self.exchange, &self.position_manager)
            .await
        {
            Ok(capital) => {
                info!(%capital, "Engine capital initialized from exchange balance");
            },
            Err(e) => {
                warn!(
                    error = %e,
                    "Failed to query exchange balance — keeping placeholder capital. \
                     Position sizing may be incorrect until the first arm request."
                );
            },
        }
    }

    /// A balance account's engine capital at startup (ADR-0056 step 8l-8c1):
    /// one snapshot and its sync, once the streams earlier processes left
    /// suspended are loaded and repaired. Best-effort: an invalid or
    /// unanswered snapshot leaves the placeholder until the first capital
    /// observation.
    #[cfg(feature = "postgres")]
    async fn initialize_balance_capital(&self) {
        let manager = self.position_manager.read().await;
        if let Some(Ok(result)) = manager.observe_balance_capital().await {
            info!(
                result = result.label(),
                capital = %manager.engine_capital(),
                "Engine capital from the balance snapshot at startup"
            );
        }
    }

    /// Run the daemon.
    ///
    /// This method blocks until shutdown is requested (SIGINT/SIGTERM).
    pub async fn run(self) -> DaemonResult<()> {
        let stop = StopRequest::default();
        let _signals = crate::stop::listen_for_signals(&stop).map_err(DaemonError::Config)?;
        self.run_until(stop).await
    }

    /// Run the daemon until `stop` is asked for, for a caller that listens for
    /// the stop signals itself, as `main` does from its start (ADR-0056 step
    /// 7). A stop already asked for starts nothing.
    pub async fn run_until(self, stop: StopRequest) -> DaemonResult<()> {
        info!(
            version = env!("CARGO_PKG_VERSION"),
            environment = %self.config.environment,
            "Starting Robson daemon"
        );

        let journal = Arc::clone(&self.order_journal);
        crate::metrics::init_operation_gate_metrics();
        crate::metrics::observe_streams_suspended(0, 0);
        crate::metrics::observe_fence(&journal);
        self.month_boundary_pending.set(0.0);
        journal.gate().set_observer(Arc::new(crate::metrics::GateMetrics));

        // Cancelled when the stop enters Closing: the main loop, the workers,
        // the detectors and the API listener.
        let shutdown = tokio_util::sync::CancellationToken::new();

        // The journal's readiness and this process's epoch. A stop asked for
        // meanwhile ends the start here: nothing has been sent, and an epoch
        // that landed stays unmarked.
        let prepared_start = tokio::select! {
            biased;
            _ = stop.asked() => {
                warn!(
                    cause = stop.cause(),
                    "Stop requested before the start completed: nothing started, no marker written"
                );
                return Ok(());
            },
            prepared = Box::pin(self.prepare_start(&journal, &stop)) => prepared?,
        };

        // A non-trading start's API asks the stop itself when it cannot serve.
        #[cfg(feature = "postgres")]
        let stop_asker = stop.clone();
        // The stop runs beside everything below from here on. It cancels the
        // detectors through their token, never through the manager lock.
        // C-3a §1.2: a non-trading start's boundary poll joins the stop as a
        // participant; it never registers on any other start.
        #[cfg(feature = "postgres")]
        let poll_participant = Arc::new(crate::stop::PollParticipant::new(stop.clone()));
        let mut stopping = {
            let detectors = self.position_manager.read().await.detector_shutdown_token();
            let closing = shutdown.clone();
            let close = move || {
                closing.cancel();
                detectors.cancel();
            };
            #[cfg(feature = "postgres")]
            let stopping = tokio::spawn(crate::stop::stop_when_asked_with_clock(
                stop,
                Arc::clone(&journal),
                close,
                prepared_start.marker,
                prepared_start.clock,
                prepared_start.certificate.clone(),
                Some(Arc::clone(&poll_participant)),
                self.stop_timings,
            ));
            #[cfg(not(feature = "postgres"))]
            let stopping = tokio::spawn(crate::stop::stop_when_asked(
                stop,
                Arc::clone(&journal),
                close,
                prepared_start.marker,
                self.stop_timings,
            ));
            stopping
        };

        // PS-6: a non-trading start runs neither the trading startup nor its
        // workers (8m-6's balance startup order replaces them); its gate
        // refuses every mutation and its client every unbudgeted request. Its
        // reads are published until the stop, which owns its TIME owner and
        // joins the reads' slots, has its result.
        // 8m-6: it serves the API in every mode, so the health probes, the
        // GETs and F's recovery answer; the route policy refuses the rest by
        // the gate's read-only reason. 8m-7: a cutover-mode start given its
        // evidence also serves its certificate until the stop's Closing (the
        // stop joins that worker before the final journal flush); without it
        // the certificate routes answer 503.
        #[cfg(feature = "postgres")]
        if let Some(reads) = prepared_start.reads {
            self.spot_reads.send_replace(Some(reads));
            let asked = stop_asker.clone();
            let certificate = prepared_start.certificate;
            let serving =
                self.start_api_server_until(shutdown.clone(), move |router| match certificate {
                    Some(certificate) => router.layer(axum::Extension(certificate)),
                    None => router,
                });
            match unless_stopped(serving, &mut stopping).await {
                Ok(Ok(addr)) => info!(%addr, "Non-trading API listening"),
                // Nothing serves: the stop alone ends the start.
                Ok(Err(error)) => {
                    error!(%error, "Non-trading API not served; stopping");
                    asked.ask_by(tokio::time::Instant::now(), "api_unavailable");
                },
                Err(stopped) => {
                    self.spot_reads.send_replace(None);
                    let report = stopped.map_err(|error| {
                        DaemonError::Config(format!("The stop task ended abnormally: {error}"))
                    })?;
                    let _ = tokio::time::timeout_at(report.deadline, self.shutdown()).await;
                    return Ok(());
                },
            }
            // C-3a §1.2: the boundary poll, inline, only once registered
            // before the stop is asked; the stop joins its retirement before
            // its final flush and marker.
            let polled = match (prepared_start.poll, poll_participant.register()) {
                (Some(poll), Some(retiring)) => {
                    unless_stopped(self.non_trading_poll(&shutdown, poll, retiring), &mut stopping)
                        .await
                },
                _ => Ok(()),
            };
            let stopped = match polled {
                Ok(()) => stopping.await,
                Err(stopped) => stopped,
            };
            self.spot_reads.send_replace(None);
            let report = stopped.map_err(|error| {
                DaemonError::Config(format!("The stop task ended abnormally: {error}"))
            })?;
            let _ = tokio::time::timeout_at(report.deadline, self.shutdown()).await;
            return Ok(());
        }

        // The startup phase holds the startup slot's permit throughout; the
        // startup scan and startup recovery run under it. Then the API, the
        // workers and the main loop. Neither is waited for once the stop has
        // its result. Both halves are boxed, their futures being large: the
        // startup half by its permit's `run`, the serving half here.
        let mut workers = Vec::new();
        let started = match journal.acquire(OperationKind::Startup) {
            Ok(permit) => unless_stopped(permit.run(self.start_up(&shutdown)), &mut stopping).await,
            // The stop is already closing: nothing starts.
            Err(PermitRefusal::Stopping(_)) => Ok(Ok(())),
            Err(refusal) => return Err(refusal.into()),
        };
        let stopped = match started {
            Ok(started) => {
                started?;
                // A stop that reached Closing during startup starts nothing more.
                if shutdown.is_cancelled() {
                    None
                } else {
                    let serving = Box::pin(self.serve(&journal, &shutdown, &mut workers));
                    match unless_stopped(serving, &mut stopping).await {
                        Ok(served) => {
                            served?;
                            None
                        },
                        Err(stopped) => Some(stopped),
                    }
                }
            },
            Err(stopped) => Some(stopped),
        };
        let report = match stopped {
            Some(stopped) => stopped,
            None => stopping.await,
        }
        .map_err(|error| DaemonError::Config(format!("The stop task ended abnormally: {error}")))?;

        // What holds no permit is given what is left of the deadline; the
        // runtime's teardown gets the rest, if any.
        info!(count = workers.len(), "Waiting for workers to finish...");
        for handle in workers {
            let _ = tokio::time::timeout_at(report.deadline, handle).await;
        }
        let _ = tokio::time::timeout_at(report.deadline, self.shutdown()).await;

        Ok(())
    }

    /// Before anything can be sent: the journal's readiness, which warms its
    /// pool and refuses a schema without its tables, then this process's
    /// epoch, with a strict commit (ADR-0056 step 7). Only the stub starts
    /// without one. The marker a clean stop writes on it.
    async fn prepare_start(
        &self,
        journal: &OrderJournal,
        stop: &StopRequest,
    ) -> DaemonResult<PreparedStart> {
        #[cfg(feature = "postgres")]
        if self.exchange.id().as_str() == robson_exec::venue::VenueId::BINANCE_SPOT
            && matches!(self.spot_start, SpotStart::None)
        {
            return Err(DaemonError::Config(UNSUPERVISED_SPOT.into()));
        }
        journal
            .check_ready()
            .await
            .map_err(|error| DaemonError::Config(format!("Order journal not ready: {error}")))?;
        self.start_epoch(stop).await
    }

    /// The startup phase, under the startup permit: capital, recovery from the
    /// event log, the stale-active gate, the startup scan and startup recovery.
    async fn start_up(&self, shutdown: &tokio_util::sync::CancellationToken) -> DaemonResult<()> {
        // ADR-0056 step 8p-2: a balance account first writes the pending rows
        // of every boundary it crossed, before capital, stream repair, the
        // store and any recovery (8p PLAN-r3 §6.2). Without them it does not
        // start.
        #[cfg(feature = "postgres")]
        if let Some((pool, accounting)) = self.boundary_owner().await {
            let pending = crate::boundary::write_pending(&pool, &accounting, Utc::now());
            crate::operation_observation::job(
                crate::operation_observation::Job::BoundaryTick,
                pending,
            )
            .await
            .map_err(|error| DaemonError::MonthBoundaryDeferred { reason: error.to_string() })?;
        }

        // 0. Initialize capital from exchange (best-effort)
        self.initialize_capital().await;

        // 0a. The streams earlier processes left suspended (ADR-0056 step 7):
        // position streams are repaired, validated then applied in pages; what
        // stays suspended takes no appends, and a suspended system stream of
        // this month keeps admissions closed.
        #[cfg(feature = "postgres")]
        {
            let manager = self.position_manager.read().await;
            let loaded = manager.load_stream_suspensions().await?;
            if loaded > 0 {
                let (cleared, suspended) = manager.repair_suspended_position_streams().await;
                warn!(
                    loaded,
                    cleared,
                    suspended,
                    "Event streams suspended by an earlier process; position streams repaired"
                );
            }
        }
        // 0b. A balance account's capital from its snapshot (ADR-0056 step
        // 8l-8c1), on the repaired streams.
        #[cfg(feature = "postgres")]
        self.initialize_balance_capital().await;

        // 1. Rebuild store from event log (crash recovery)
        self.rebuild_store().await?;

        // 2. Invalidate durable query approvals that cannot be rehydrated safely.
        #[cfg(feature = "postgres")]
        self.invalidate_restart_pending_queries().await?;

        // 3. Restore active positions
        self.restore_positions().await?;

        // 3b. Re-spawn detector tasks for Armed positions (entry policy recovery).
        // entry_policies is in-memory only; restore it from the projection so
        // Armed positions don't silently stall after a restart.
        #[cfg(feature = "postgres")]
        self.restore_armed_detectors().await;

        // 3a. Startup stale-active gate (fail-closed; exit code 78 on abort).
        // Runs immediately — no grace period. Must precede the UNTRACKED scan.
        info!("Running startup stale-active gate");
        self.run_startup_stale_active_gate().await?;
        info!("Startup stale-active gate: passed");

        let reconciliation_interval = Duration::from_secs(self.config.reconciliation.interval_secs);
        let missing_grace = Duration::from_secs(self.config.reconciliation.missing_grace_secs);
        let startup_reconciliation = ReconciliationWorker::new_with_missing_grace(
            Arc::clone(&self.exchange),
            Arc::clone(&self.position_manager),
            Arc::clone(&self.store),
            Arc::clone(&self.event_bus),
            reconciliation_interval,
            missing_grace,
            shutdown.clone(),
        )
        .with_order_journal(Arc::clone(&self.order_journal));
        info!("Running startup reconciliation scan");
        robson_exec::crash_point!(STARTUP_BEFORE_SCAN);
        let untracked_count = startup_reconciliation.scan_and_reconcile_blocking().await?;
        if untracked_count > 0 {
            return Err(DaemonError::Config(format!(
                "Startup aborted: {} UNTRACKED positions detected and closed. Review exchange account before restarting.",
                untracked_count
            )));
        }
        info!("Startup reconciliation clean (0 UNTRACKED)");

        // 3b. Startup recovery: catch-up missed stop hits during downtime.
        {
            let pm = self.position_manager.read().await;
            let ohlcv_port = pm.ohlcv_port();
            match crate::startup_recovery::run_startup_recovery(&pm, &ohlcv_port).await {
                Ok(report) => {
                    if report.positions_closed > 0 || report.stops_updated > 0 {
                        info!(%report, "Startup recovery applied catch-up actions");
                    } else {
                        info!("Startup recovery: no catch-up needed");
                    }
                },
                Err(e) => {
                    warn!(
                        error = %e,
                        "Startup recovery failed — continuing with live ticks only. \
                         Positions that crossed their stop during downtime will NOT be \
                         retroactively closed."
                    );
                },
            }
        }
        Ok(())
    }

    /// Start the API and the workers, then run the main loop until the stop
    /// enters Closing. The workers' handles go to `workers` as they start.
    async fn serve(
        &self,
        journal: &Arc<OrderJournal>,
        shutdown: &tokio_util::sync::CancellationToken,
        workers: &mut Vec<tokio::task::JoinHandle<()>>,
    ) -> DaemonResult<()> {
        // 4. Start API server
        let api_addr = self.start_api_server_until(shutdown.clone(), |router| router).await?;
        info!(%api_addr, "API server started");

        // 5. Spawn reconciliation worker (uses explicit missing_grace from config)
        let reconciliation_interval = Duration::from_secs(self.config.reconciliation.interval_secs);
        let missing_grace = Duration::from_secs(self.config.reconciliation.missing_grace_secs);
        let reconciliation_worker = ReconciliationWorker::new_with_missing_grace(
            Arc::clone(&self.exchange),
            Arc::clone(&self.position_manager),
            Arc::clone(&self.store),
            Arc::clone(&self.event_bus),
            reconciliation_interval,
            missing_grace,
            shutdown.clone(),
        )
        .with_order_journal(Arc::clone(journal));
        workers.push(tokio::spawn(async move {
            if let Err(e) = reconciliation_worker.run().await {
                error!(error = %e, "Reconciliation worker failed");
            }
        }));

        // 6. Spawn WebSocket clients (Phase 6: Market Data) plus the REST fallback
        //    companion per symbol (ADR-0044): if the WS feed goes silent past the
        //    watchdog while a risk-open position exists, the fallback polls the
        //    exchange REST price into the same pipeline so the trailing engine never
        //    starves.
        let market_data_manager = MarketDataManager::for_venue(
            self.event_bus.clone(),
            shutdown.clone(),
            self.exchange.id().clone(),
            Arc::clone(&self.market_data),
        );
        let fallback_cfg = RestFallbackConfig::from_env();
        let fallback_support: Arc<dyn FallbackSupport> = Arc::new(DaemonFallbackSupport {
            exchange: Arc::clone(&self.exchange),
            position_manager: Arc::clone(&self.position_manager),
        });
        for symbol_str in &self.config.market_data.symbols {
            let symbol = Symbol::from_pair(symbol_str).map_err(|e| {
                DaemonError::Config(format!("Invalid symbol {}: {}", symbol_str, e))
            })?;
            let health = Arc::new(FeedHealth::new());
            let handle =
                market_data_manager.spawn_ws_client(symbol.clone(), Arc::clone(&health))?;
            workers.push(handle);
            let fallback_handle = market_data_manager.spawn_rest_fallback(
                symbol,
                health,
                Arc::clone(&fallback_support),
                fallback_cfg,
            );
            workers.push(fallback_handle);
            info!(symbol = %symbol_str, "WebSocket client + REST fallback spawned");
        }

        // 7. Spawn projection worker (if pg_pool configured)
        #[cfg(feature = "postgres")]
        if let (Some(pool), Some(tenant_id)) = (&self.pg_pool, self.config.projection.tenant_id) {
            info!(
                stream_key = %self.config.projection.stream_key,
                %tenant_id,
                "Starting projection worker with shared pool"
            );

            // ADR-0056 step 8l-4: a balance account's projector bumps its
            // accounting version in every `monthly_state` write, on the
            // manager's context and so on the journal's generation cell.
            let accounting = self.position_manager.read().await.balance_accounting();
            let worker =
                ProjectionWorker::new((**pool).clone(), self.config.projection.clone(), tenant_id)
                    .with_balance_accounting(accounting);

            let worker_shutdown = shutdown.clone();
            workers.push(tokio::spawn(async move {
                if let Err(e) = worker.run(worker_shutdown).await {
                    error!(error = %e, "Projection worker failed");
                }
            }));
        } else {
            info!("No projection worker configured");
        }

        #[cfg(feature = "postgres")]
        if let Some(service) = self.funding_worker_service() {
            let worker = FundingWorker::new(service).with_order_journal(Arc::clone(journal));
            let worker_shutdown = shutdown.clone();
            workers.push(tokio::spawn(async move {
                if let Err(e) = worker.run(worker_shutdown).await {
                    error!(error = %e, "Funding worker failed");
                }
            }));
        }

        // 8a. Spawn the invalid-basis alarm (ADR-0051 §1 — if pg_pool configured).
        #[cfg(feature = "postgres")]
        if let Some(pool) = &self.pg_pool {
            workers.push(tokio::spawn(BudgetBasisAlarm::new(pool).run(shutdown.clone())));
        }

        // 8b. Spawn income ledger worker (ADR-0045 §1 — if pg_pool configured).
        #[cfg(feature = "postgres")]
        if let Some(worker) = self.income_ledger_worker(shutdown.clone()) {
            info!("Starting income ledger worker (ADR-0045)");
            workers.push(tokio::spawn(async move {
                if let Err(e) = worker.run().await {
                    error!(error = %e, "Income ledger worker failed");
                }
            }));
        } else if self.exchange.capabilities().account_kind
            == robson_exec::venue::AccountKind::BalanceAccount
        {
            info!("Income ledger worker disabled for balance account");
        } else {
            info!("No income ledger worker configured (no pg_pool)");
        }

        // 7a. Keep the order journal's retry set moving (ADR-0056 step 7).
        crate::metrics::observe_order_journal(journal);
        workers.push(tokio::spawn(run_order_journal_retry(Arc::clone(journal), shutdown.clone())));

        // 8. Subscribe to event bus
        let mut event_receiver = self.event_bus.subscribe();

        let mut month_boundary_interval =
            tokio::time::interval(tokio::time::Duration::from_secs(60));
        month_boundary_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // 10. Main event loop, until the stop enters Closing. An event being
        // handled finishes first: the select only chooses the next one.
        info!("Entering main event loop");
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    info!("Main loop closing");
                    break;
                }

                // Process events from event bus
                Some(event_result) = event_receiver.recv() => {
                    match event_result {
                        Ok(event) => self.handle_event_permitted(journal, event).await,
                        Err(lag_msg) => {
                            warn!(%lag_msg, "Event receiver lagged");
                        }
                    }
                }

                _ = month_boundary_interval.tick() => {
                    let now = Utc::now();
                    if let Err(e) = self.poll_month_boundary(now).await {
                        error!(error = %e, "Month boundary check failed");
                    }
                }
            }
        }

        Ok(())
    }

    /// One main-loop event, under the main loop's permit (ADR-0056 step 7).
    async fn handle_event_permitted(&self, journal: &Arc<OrderJournal>, event: DaemonEvent) {
        let handled = match journal.acquire(OperationKind::MainLoop) {
            Ok(permit) => permit.run(self.handle_event(event)).await,
            Err(refusal) => {
                warn!(%refusal, "Main loop event not handled");
                return;
            },
        };
        if let Err(e) = handled {
            error!(error = %e, "Error handling event");
        }
    }

    /// Insert this process's epoch, strictly, and record whether its start is
    /// unclean (ADR-0056 step 7). The fence is seeded from it before any venue
    /// request: the generation's high half, the `unclean_start` occurrence,
    /// and every incident no release covered, any of which closes it. The
    /// marker a clean stop writes on it. Without a database there is none, and
    /// only the stub may start.
    #[cfg(feature = "postgres")]
    async fn start_epoch(&self, stop: &StopRequest) -> DaemonResult<PreparedStart> {
        let (Some(pool), Some(tenant_id)) = (&self.pg_pool, self.config.projection.tenant_id)
        else {
            refuse_an_epochless_venue(self.exchange.id())?;
            return Ok(PreparedStart {
                marker: None,
                clock: None,
                reads: None,
                certificate: None,
                poll: None,
            });
        };
        let spot = self.exchange.id().as_str() == robson_exec::venue::VenueId::BINANCE_SPOT;
        let ordinary =
            || crate::process_epoch::start_epoch(pool, tenant_id, env!("CARGO_PKG_VERSION"));
        let start = match &self.spot_start {
            SpotStart::Supervised(start) => start.clone(),
            // A non-trading start is a balance account's: its epoch takes the
            // tenant's accounting rows first (8l-3b; PS-1's seam, 5a).
            SpotStart::NonTrading { .. } => {
                let version = env!("CARGO_PKG_VERSION");
                crate::process_epoch::start_balance_epoch(pool, tenant_id, version).await?
            },
            SpotStart::None if !spot => ordinary().await?,
            SpotStart::None => return Err(DaemonError::Config(UNSUPERVISED_SPOT.into())),
        };
        crate::process_epoch::record_start(&start);
        let view = robson_exec::gate::EpochView {
            epoch_seq: start.epoch.epoch_seq,
            unclean_reason: start.predecessor.unclean_reason(),
        };
        self.order_journal.gate().begin_epoch(
            view,
            start.unclean_generation,
            start.open_incidents.clone(),
        );
        crate::metrics::observe_fence(&self.order_journal);
        self.position_manager
            .read()
            .await
            .event_streams()
            .set_epoch(start.epoch.epoch_id);
        let epoch_marker = EpochMarker {
            pool: Arc::clone(pool),
            epoch: start.epoch,
        };
        // PS-6: a non-trading start's owner and reads on the epoch just
        // committed, after 8m-6's mode labels its refusal. A refusal on the
        // way spawns nothing, sends nothing and leaves the epoch unmarked.
        if let SpotStart::NonTrading { client, clock } = &self.spot_start {
            let mode = select_mode(
                self.order_journal.gate(),
                pool,
                self.exchange.capabilities().account_kind,
                tenant_id,
                self.exchange.id().as_str(),
                start.epoch.epoch_id,
            )
            .await?;
            let label = mode.gate_reason().as_str();
            crate::metrics::REFUSED_MUTATIONS.with_label_values(&[label]);
            // C-3a §1.1 (8m §6.9 step 3): the pending rows of every crossed
            // boundary, then the durable suspensions into memory, before any
            // publication, the certificate and the owner's first venue
            // request. Either failing refuses the start, as `start_up`'s.
            if let Some((pool, accounting)) = self.boundary_owner().await {
                let pending =
                    crate::boundary::write_pending(&pool, &accounting, crate::wall::now());
                crate::operation_observation::job(
                    crate::operation_observation::Job::BoundaryTick,
                    pending,
                )
                .await
                .map_err(|error| DaemonError::MonthBoundaryDeferred {
                    reason: error.to_string(),
                })?;
            }
            self.position_manager.read().await.load_stream_suspensions().await?;
            // 8m-7: the certificate's context, checked before the owner
            // spawns, so its refusal spawns nothing either.
            let cutover = match &self.cutover_evidence {
                Some(build) if mode.gate_reason() == robson_exec::gate::ReadOnlyReason::Cutover => {
                    Some((build, self.certificate_context(tenant_id).await?))
                },
                _ => None,
            };
            // C-3a §1.1: an ordinary poll's operated pair, refused before the
            // owner as the certificate's context is.
            let ordinary = match &mode {
                crate::cutover_mode::ModeRead::Certified { .. } => {
                    let refused = |reason: &str| {
                        DaemonError::Config(format!("Spot boundary poll refused: {reason}"))
                    };
                    Some(self.operated_pair().map_err(refused)?)
                },
                crate::cutover_mode::ModeRead::Cutover { .. } => None,
            };
            let (clock, reads) = non_trading_owner(pool, tenant_id, &start, client, clock).await?;
            let poll = match ordinary {
                Some(pair) => BoundaryPoll::Ordinary(OrdinaryPoll::new(reads.clone(), &pair)),
                None => BoundaryPoll::Cutover,
            };
            // Nothing below can fail: the service is built on the same
            // streams, journal, gate and epoch the daemon runs on, its
            // evidence on the same reads, accounting context and pair.
            let certificate = match cutover {
                Some((build, (accounting, symbol, streams))) => {
                    let evidence = build(reads.clone(), start.epoch.epoch_id, &accounting, &symbol);
                    let certificate =
                        Arc::new(crate::cutover_certificate::CutoverCertificate::new(
                            (**pool).clone(),
                            accounting,
                            start.epoch.epoch_id,
                            symbol,
                            Arc::clone(&self.order_journal),
                            streams,
                            evidence,
                            stop.clone(),
                        ));
                    Some(certificate)
                },
                None => None,
            };
            return Ok(PreparedStart {
                marker: Some(Box::new(epoch_marker)),
                clock: Some(clock),
                reads: Some(reads),
                certificate,
                poll: Some(poll),
            });
        }
        let marker: Box<dyn StopMarker> = Box::new(epoch_marker);
        // I1's real component is exercised only from an isolated controlled
        // source. Production C2/2b/final audit is still unavailable: refuse
        // BEFORE constructing a TIME client/task or sending any request.
        if self.exchange.id().as_str() == robson_exec::venue::VenueId::BINANCE_SPOT {
            crate::venue_budget::bootstrap::production_input().map_err(|reason| {
                DaemonError::Config(format!("Spot TIME prerequisites unavailable: {reason:?}"))
            })?;
        }
        Ok(PreparedStart {
            marker: Some(marker),
            clock: None,
            reads: None,
            certificate: None,
            poll: None,
        })
    }

    /// A build without PostgreSQL has no epochs: only the stub may start.
    #[cfg(not(feature = "postgres"))]
    async fn start_epoch(&self, _stop: &StopRequest) -> DaemonResult<PreparedStart> {
        refuse_an_epochless_venue(self.exchange.id())?;
        Ok(PreparedStart { marker: None })
    }

    /// The pool and accounting context a balance account's boundary is owned
    /// on: `None` on a position account, which has no context, or without a
    /// database.
    #[cfg(feature = "postgres")]
    async fn boundary_owner(
        &self,
    ) -> Option<(Arc<sqlx::PgPool>, crate::balance_accounting::BalanceAccounting)> {
        let accounting = self.position_manager.read().await.balance_accounting()?;
        Some((Arc::clone(self.pg_pool.as_ref()?), accounting))
    }

    /// A cutover-mode start's certificate context (8m-7): this tenant's
    /// accounting on this venue and the default scope, the one operated pair,
    /// and the manager's own streams. Anything missing refuses the start.
    #[cfg(feature = "postgres")]
    async fn certificate_context(
        &self,
        tenant_id: uuid::Uuid,
    ) -> DaemonResult<(
        crate::balance_accounting::BalanceAccounting,
        Symbol,
        Arc<crate::event_streams::EventStreams>,
    )> {
        let refused = |reason: &str| {
            DaemonError::Config(format!("Spot cutover certificate refused: {reason}"))
        };
        let (accounting, streams) = {
            let manager = self.position_manager.read().await;
            (manager.balance_accounting(), manager.shared_event_streams())
        };
        let accounting = accounting.ok_or_else(|| refused("no accounting context"))?;
        if accounting.tenant_id != tenant_id
            || accounting.venue.as_str() != self.exchange.id().as_str()
            || accounting.account_scope != robson_exec::order_journal::DEFAULT_ACCOUNT_SCOPE
        {
            return Err(refused("accounting context out of scope"));
        }
        let symbol = self.operated_pair().map_err(refused)?;
        Ok((accounting, symbol, streams))
    }

    /// The one operated pair (8m-7's rule, C-3a §1.1): exactly one configured
    /// symbol, parsed.
    #[cfg(feature = "postgres")]
    fn operated_pair(&self) -> Result<Symbol, &'static str> {
        let [symbol] = self.config.market_data.symbols.as_slice() else {
            return Err("not exactly one configured symbol");
        };
        Symbol::from_pair(symbol).map_err(|_| "unparsable symbol")
    }

    /// ADR-0056 step 8p-2: a balance account's boundary poll (8p PLAN-r3
    /// §6.2). The partitions once per new month, the pending rows, and before
    /// any certificate 8p's zero reset of a month nobody reset, which resets
    /// the breaker and is broadcast as the legacy reset is; then both pending
    /// gauges. A failure at a new month leaves `robsond_month_boundary_pending`
    /// at 1, as the legacy poll does; the next poll retries.
    #[cfg(feature = "postgres")]
    async fn boundary_tick(&self, now: DateTime<Utc>) -> DaemonResult<bool> {
        let Some((pool, accounting)) = self.boundary_owner().await else {
            return Ok(false);
        };
        use crate::operation_observation::Job;
        let current_month = (now.year(), now.month());
        let new_month = *self.last_month_check.read().await != current_month;
        // 8p-O: every statement of the tick but the zero reset's (its own
        // operations) counts under the tick's root.
        let ticked = crate::operation_observation::job(Job::BoundaryTick, async {
            let (zero_due, mut landed, owed) =
                tick_head(&pool, &accounting, now, new_month).await?;
            if zero_due {
                let manager = self.position_manager.read().await;
                let (streams, journal) = (manager.event_streams(), &self.order_journal);
                if crate::boundary::zero_reset(&pool, &accounting, streams, journal, now).await? {
                    let _ = manager.circuit_breaker().reset().await;
                    info!(year = now.year(), month = now.month(), "Month boundary reset at 0");
                    self.event_bus.send(DaemonEvent::MonthBoundaryProcessed {
                        year: now.year(),
                        month: now.month(),
                        capital_base: Decimal::ZERO,
                    });
                    landed = true;
                }
            }
            Ok::<_, crate::boundary::Failure>((landed, owed))
        });
        let (landed, owed) = ticked.await.map_err(|error| {
            if new_month {
                self.month_boundary_pending.set(1.0);
            }
            DaemonError::MonthBoundaryDeferred { reason: error.to_string() }
        })?;
        self.month_boundary_pending.set(if landed { 0.0 } else { 1.0 });
        crate::metrics::BOUNDARY_SNAPSHOT_PENDING
            .with_label_values(&[accounting.venue.as_str()])
            .set(if owed { 1.0 } else { 0.0 });
        *self.last_month_check.write().await = current_month;
        Ok(new_month)
    }

    /// Without PostgreSQL a balance account has no boundary to own.
    #[cfg(not(feature = "postgres"))]
    async fn boundary_tick(&self, _now: DateTime<Utc>) -> DaemonResult<bool> {
        Ok(false)
    }

    /// C-3a §1.4: a certified balance account's ordinary tick, one
    /// `boundary_tick` root. Month K is `now`'s, B its first instant: (a)
    /// the partitions at a new month, (b) the pending rows, (c) the month's
    /// view, whose zero reset is never due here; (d) when K is owed and
    /// `now` ≥ B + 60 s, K's completion on the poll's reads (its own root);
    /// (e) K's publication (its own root: the reset or recalibration append
    /// and apply, and their confirmation views); (f) the breaker
    /// reconciliation and its one broadcast; (g) engine capital, on every
    /// tick, whatever (a) to (f) returned; (h) the gauges. A refusal or error
    /// at (a) to (c) skips to (g); at (d) it is kept and (e) still runs; at
    /// (e) it skips (f). The first kept error is the tick's, after (g).
    #[cfg(feature = "postgres")]
    async fn ordinary_tick<R: crate::boundary::tick::CompleteCurrent>(
        &self,
        now: DateTime<Utc>,
        poll: &OrdinaryPoll<R>,
    ) -> DaemonResult<bool> {
        use crate::{
            boundary::publication::{publish, sync_engine_capital},
            operation_observation::{job, Job},
            venue_ledger_store::settlement::CommissionAssets,
        };
        let Some((pool, accounting)) = self.boundary_owner().await else {
            return Ok(false);
        };
        let month = now.date_naive().with_day(1).expect("every month has a first day");
        let b = month.and_time(chrono::NaiveTime::MIN).and_utc();
        let current_month = (now.year(), now.month());
        let new_month = *self.last_month_check.read().await != current_month;
        let (symbol, base, quote) = &poll.assets;
        let assets = [CommissionAssets { symbol, base, quote }];
        let gate = self.order_journal.gate();
        let ticked = job(Job::BoundaryTick, async {
            let mut kept: Option<crate::boundary::Failure> = None;
            let mut state = (false, false, false, false);
            match tick_head(&pool, &accounting, now, new_month).await {
                Err(error) => kept = Some(error),
                Ok((_, landed, owed)) => {
                    state = (landed, owed, false, false);
                    if owed && now >= b + chrono::TimeDelta::seconds(60) {
                        let completion =
                            poll.reads.complete_current(&pool, &accounting, gate, month, &assets);
                        match Box::pin(completion).await {
                            Ok(_) => state.2 = true,
                            Err(error) => kept = Some(error),
                        }
                    }
                    let streams = self.position_manager.read().await.shared_event_streams();
                    let journal = &self.order_journal;
                    let publication = Box::pin(publish(
                        &pool,
                        &accounting,
                        &streams,
                        journal,
                        month,
                        now,
                        &assets,
                    ));
                    match job(Job::BoundaryPublication, publication).await {
                        Ok(publication) => {
                            state.3 = publication.outcome.applied();
                            let breaker = self.position_manager.read().await.circuit_breaker();
                            let reconciled =
                                poll.reconciliation.reconcile(&breaker, month, now, &publication);
                            if let Some(event) = reconciled.await {
                                info!(
                                    year = now.year(),
                                    month = now.month(),
                                    "Month boundary published"
                                );
                                self.event_bus.send(event);
                            }
                        },
                        Err(error) => {
                            kept.get_or_insert(error);
                        },
                    }
                },
            }
            // (g): every tick; a failed observation is logged by its owner.
            {
                let manager = self.position_manager.read().await;
                let _ = Box::pin(sync_engine_capital(&manager)).await;
            }
            match kept {
                Some(error) => Err(error),
                None => Ok(state),
            }
        });
        let (landed, owed, completed, applied) = ticked.await.map_err(|error| {
            if new_month {
                self.month_boundary_pending.set(1.0);
            }
            DaemonError::MonthBoundaryDeferred { reason: error.to_string() }
        })?;
        self.month_boundary_pending.set(if landed || applied { 0.0 } else { 1.0 });
        crate::metrics::BOUNDARY_SNAPSHOT_PENDING
            .with_label_values(&[accounting.venue.as_str()])
            .set(if owed && !completed { 1.0 } else { 0.0 });
        *self.last_month_check.write().await = current_month;
        Ok(new_month)
    }

    /// C-3a §1.2: a non-trading start's boundary poll, inline, until the
    /// stop's Closing: its first tick at once, then every 60 s, missed ticks
    /// skipped. The stop's cancellation ends the wait or drops the tick in
    /// flight, whose connections are retired raw. Its guard drops only after
    /// the loop has exited: the stop joins that before its final flush and
    /// marker, so every suspension a tick enqueued is flushed first.
    #[cfg(feature = "postgres")]
    async fn non_trading_poll(
        &self,
        shutdown: &tokio_util::sync::CancellationToken,
        poll: BoundaryPoll,
        retiring: crate::stop::Retiring,
    ) {
        #[cfg(not(test))]
        let every = Duration::from_secs(60);
        #[cfg(test)]
        let every = self.poll_seams.interval.unwrap_or(Duration::from_secs(60));
        let mut interval = tokio::time::interval(every);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Each tick is boxed: its future is large, and the poll runs inline
        // in `run_until`'s.
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                ticked = Box::pin(async {
                    interval.tick().await;
                    let now = crate::wall::now();
                    match &poll {
                        BoundaryPoll::Cutover => self.boundary_tick(now).await,
                        BoundaryPoll::Ordinary(ordinary) => self.ordinary_tick(now, ordinary).await,
                    }
                }) => {
                    if let Err(e) = ticked {
                        error!(error = %e, "Month boundary check failed");
                    }
                },
            }
        }
        #[cfg(test)]
        if let Some(hook) = &self.poll_seams.after_loop {
            hook().await;
        }
        drop(retiring);
    }

    async fn poll_month_boundary(&self, now: DateTime<Utc>) -> DaemonResult<bool> {
        // ADR-0056 step 8p-2, R1: a balance account's boundary is 8p's, and
        // the futures-wallet reset below never runs on one.
        if self.exchange.capabilities().account_kind
            == robson_exec::venue::AccountKind::BalanceAccount
        {
            return self.boundary_tick(now).await;
        }
        let current_month = (now.year(), now.month());
        let previous_month = { *self.last_month_check.read().await };

        if previous_month == current_month {
            return Ok(false);
        }

        info!(
            previous = ?previous_month,
            current = ?current_month,
            "Month boundary detected, processing reset"
        );

        // Pending until this month's reset lands or is found. A failure leaves
        // last_month_check behind, so the next poll retries.
        let handled = self.handle_month_boundary(now).await;
        self.month_boundary_pending.set(if handled.is_ok() { 0.0 } else { 1.0 });
        handled?;

        let mut last_month_check = self.last_month_check.write().await;
        *last_month_check = current_month;

        Ok(true)
    }

    async fn handle_month_boundary(&self, now: DateTime<Utc>) -> DaemonResult<()> {
        #[cfg(feature = "postgres")]
        if let Some(pool) = &self.pg_pool {
            let exists = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM monthly_state WHERE year = $1 AND month = $2 AND boundary_reset_at IS NOT NULL)",
            )
            .bind(now.year())
            .bind(now.month() as i16)
            .fetch_one(&**pool)
            .await?;

            if exists {
                tracing::debug!(
                    year = now.year(),
                    month = now.month(),
                    "MonthBoundaryReset already projected for current month, skipping"
                );
                return Ok(());
            }

            // Keep event_log/snapshots partitions ahead before appending the
            // reset event — the 2026-07 boundary failed because event_log had
            // no partition for the new month.
            sqlx::query("SELECT create_event_log_partitions(3)").execute(&**pool).await?;
            sqlx::query("SELECT create_snapshot_partitions(3)").execute(&**pool).await?;
        }

        let open_positions = self.store.positions().find_risk_open().await?;
        let carried_risk_committed = Self::calculate_carried_risk(&open_positions);

        // Armed positions have no measurable committed risk yet, but each will
        // be sized so the stop loss stays at or below 1% of capital when triggered.
        // Use the previous month's capital_base to avoid a circular month-boundary
        // calculation.
        let (prev_year, prev_month_num) = if now.month() == 1 {
            (now.year() - 1, 12u32)
        } else {
            (now.year(), now.month() - 1)
        };
        let prev_month = chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(
            chrono::NaiveDate::from_ymd_opt(prev_year, prev_month_num, 1)
                .expect("previous month date must be valid")
                .and_hms_opt(0, 0, 0)
                .expect("midnight must be valid"),
            chrono::Utc,
        );
        let all_open_positions = self.store.positions().find_active().await?;
        let armed_count = all_open_positions
            .iter()
            .filter(|p| matches!(p.state, PositionState::Armed))
            .count() as u32;
        // Only the base the previous month's reset recorded. A failed read
        // appends no reset: counting Armed risk as zero would overstate the
        // basis for the whole month. The next poll retries.
        let prev_capital = {
            let manager = self.position_manager.read().await;
            manager.recorded_capital_base(prev_month).await
        };
        let prev_capital = prev_capital.inspect_err(|e| {
            error!(
                error = %e,
                year = now.year(),
                month = now.month(),
                "Month boundary reset deferred: the previous month's capital base could not be \
                 read; no reset appended, retrying at the next poll"
            );
        })?;
        let armed_risk = match prev_capital {
            Some(prev_capital) => prev_capital * Decimal::new(1, 2) * Decimal::from(armed_count),
            // Bootstrap: with nothing Armed the previous base reserves nothing.
            None if armed_count == 0 => Decimal::ZERO,
            None => {
                let reason = format!(
                    "{armed_count} Armed position(s) need the previous month's capital base for \
                     their reservation, and no reset recorded one; disarm them or record that \
                     base"
                );
                error!(
                    year = now.year(),
                    month = now.month(),
                    armed_count,
                    "Month boundary reset deferred: {reason}; no reset appended, retrying at the \
                     next poll"
                );
                return Err(DaemonError::MonthBoundaryDeferred { reason });
            },
        };
        let carried_risk = carried_risk_committed + armed_risk;

        // current_equity per ADR-0024 §6: wallet balance from the exchange.
        // The capital_base is pessimistic: it subtracts carried_risk (worst case
        // loss from inherited positions) from current_equity. This guarantees
        // every month starts with 4 available slots. Only the operated wallet
        // sets the basis: a failed read appends no reset, and the next poll
        // retries until the venue answers.
        let current_equity = match self.exchange.get_futures_balance().await {
            Ok(balance) => balance.wallet_balance,
            Err(e) => {
                error!(
                    error = %e,
                    year = now.year(),
                    month = now.month(),
                    "Month boundary reset deferred: the wallet balance could not be read; no \
                     reset appended, retrying at the next poll"
                );
                return Err(e.into());
            },
        };
        let capital_base = (current_equity - carried_risk).max(rust_decimal::Decimal::ZERO);

        let event = robson_domain::Event::MonthBoundaryReset {
            capital_base,
            carried_positions_risk: carried_risk,
            month: now.month(),
            year: now.year(),
            timestamp: now,
        };

        {
            let manager = self.position_manager.read().await;
            manager.emit_domain_event(event).await?;
        }

        let circuit_breaker = {
            let manager = self.position_manager.read().await;
            manager.circuit_breaker()
        };
        let _ = circuit_breaker.reset().await;

        info!(
            year = now.year(),
            month = now.month(),
            %capital_base,
            %carried_risk,
            %carried_risk_committed,
            armed_count,
            %armed_risk,
            "Month boundary processed"
        );

        // Broadcast so the SSE stream can tell open dashboard tabs the month
        // rolled over; without this the UI keeps stale prior-month state (#133).
        self.event_bus.send(DaemonEvent::MonthBoundaryProcessed {
            year: now.year(),
            month: now.month(),
            capital_base,
        });

        Ok(())
    }

    fn calculate_carried_risk(positions: &[Position]) -> rust_decimal::Decimal {
        positions
            .iter()
            .filter_map(|position| {
                let qty = position.quantity.as_decimal();
                if qty.is_zero() {
                    return None;
                }

                let (entry, stop) = match &position.state {
                    robson_domain::PositionState::Active { trailing_stop, .. } => {
                        (position.entry_price?.as_decimal(), trailing_stop.as_decimal())
                    },
                    robson_domain::PositionState::Entering { expected_entry, .. } => {
                        let entry = expected_entry.as_decimal();
                        let stop = position
                            .tech_stop_distance
                            .as_ref()
                            .map(|tech_stop| tech_stop.initial_stop.as_decimal())
                            .unwrap_or(entry);
                        (entry, stop)
                    },
                    _ => return None,
                };

                let risk = match position.side {
                    robson_domain::Side::Long => (entry - stop) * qty,
                    robson_domain::Side::Short => (stop - entry) * qty,
                };

                Some(risk.max(rust_decimal::Decimal::ZERO))
            })
            .sum()
    }

    /// Check for stale-Active positions at startup and abort if any are found.
    ///
    /// Runs immediately after `restore_positions()` and before the UNTRACKED
    /// scan. The startup gate is unconditional (no grace period). If any local
    /// `Active` position is absent from the exchange the daemon refuses to
    /// start (exit code 78). `Entering` and `Exiting` positions are ignored.
    async fn run_startup_stale_active_gate(&self) -> DaemonResult<()> {
        match self.config.reconciliation.on_startup_stale_active {
            StartupStaleActivePolicy::Abort => self.abort_if_stale_active().await,
            StartupStaleActivePolicy::AutoReconcile => self.run_startup_auto_reconcile().await,
        }
    }

    /// Two-phase startup auto-reconcile for stale-active positions.
    ///
    /// Phase 1 (read-only): gather real evidence for every stale-active
    /// position. Phase 2 (write): reconcile-close each position that passed
    /// Phase 1.
    ///
    /// Fail-closed: if Phase 1 fails for any position, no writes occur and the
    /// daemon exits with code 78.
    async fn run_startup_auto_reconcile(&self) -> DaemonResult<()> {
        // ------------------------------------------------------------------
        // Phase 0 — detect stale-active
        // ------------------------------------------------------------------
        let exchange_positions = self.exchange.get_all_open_positions().await?;
        let local_positions = self.store.positions().find_active().await?;

        let mut stale_actives: Vec<&robson_domain::Position> = Vec::new();
        for position in &local_positions {
            if !matches!(position.state, PositionState::Active { .. }) {
                continue;
            }
            let present_on_exchange = exchange_positions
                .iter()
                .any(|ep| ep.symbol == position.symbol && ep.side == position.side);
            if !present_on_exchange {
                stale_actives.push(position);
            }
        }

        if stale_actives.is_empty() {
            info!(
                count = 0,
                "Startup stale-active auto-reconcile: clean, no stale-active positions"
            );
            return Ok(());
        }

        info!(
            count = stale_actives.len(),
            "Startup stale-active auto-reconcile: detected stale-active positions"
        );

        // ------------------------------------------------------------------
        // Phase 1 — read-only evidence gathering (all-or-nothing)
        // ------------------------------------------------------------------
        let mut inputs: Vec<ReconciledCloseInput> = Vec::with_capacity(stale_actives.len());
        for position in &stale_actives {
            let observed_at_floor = position.entry_filled_at.unwrap_or(position.created_at);

            match gather_real_evidence(
                &self.exchange,
                &self.store,
                position,
                position.quantity,
                observed_at_floor,
            )
            .await?
            {
                Some(input) => {
                    let evidence_source = match &input.evidence {
                        robson_domain::ReconciliationEvidence::OrderFillRecord(_) => "order_fill",
                        robson_domain::ReconciliationEvidence::UserTradeRecord(_) => "user_trade",
                        other => {
                            let variant = match other {
                                robson_domain::ReconciliationEvidence::AccountSnapshot(_) => {
                                    "account_snapshot"
                                },
                                robson_domain::ReconciliationEvidence::Estimated(_) => "estimated",
                                _ => "unknown",
                            };
                            error!(
                                position_id = %position.id,
                                symbol = %position.symbol.as_pair(),
                                side = ?position.side,
                                evidence_source = %variant,
                                "Startup auto-reconcile: unsupported evidence type gathered in Phase 1"
                            );
                            let infos: Vec<StartupStaleActiveInfo> = stale_actives
                                .iter()
                                .map(|p| StartupStaleActiveInfo {
                                    position_id: p.id,
                                    symbol: p.symbol.as_pair(),
                                    side: format!("{:?}", p.side),
                                    quantity: p.quantity.as_decimal(),
                                    entry_price: p.entry_price.map(|pr| pr.as_decimal()),
                                })
                                .collect();
                            return Err(DaemonError::StartupStaleActiveDetected {
                                count: stale_actives.len(),
                                positions: infos,
                            });
                        },
                    };
                    info!(
                        position_id = %position.id,
                        symbol = %position.symbol.as_pair(),
                        side = ?position.side,
                        %evidence_source,
                        "Startup auto-reconcile: real evidence gathered"
                    );
                    inputs.push(input);
                },
                None => {
                    warn!(
                        position_id = %position.id,
                        symbol = %position.symbol.as_pair(),
                        side = ?position.side,
                        "Startup auto-reconcile: no unambiguous real evidence; aborting before any reconciliation close"
                    );
                    let positions = stale_actives
                        .iter()
                        .map(|p| StartupStaleActiveInfo {
                            position_id: p.id,
                            symbol: p.symbol.as_pair(),
                            side: format!("{:?}", p.side),
                            quantity: p.quantity.as_decimal(),
                            entry_price: p.entry_price.map(|price| price.as_decimal()),
                        })
                        .collect();
                    return Err(DaemonError::StartupStaleActiveDetected {
                        count: stale_actives.len(),
                        positions,
                    });
                },
            }
        }

        // ------------------------------------------------------------------
        // Phase 2 — apply reconcile-close for each validated input (fail-fast)
        // ------------------------------------------------------------------
        let stale_infos: Vec<StartupStaleActiveInfo> = stale_actives
            .iter()
            .map(|p| StartupStaleActiveInfo {
                position_id: p.id,
                symbol: p.symbol.as_pair(),
                side: format!("{:?}", p.side),
                quantity: p.quantity.as_decimal(),
                entry_price: p.entry_price.map(|pr| pr.as_decimal()),
            })
            .collect();
        self.apply_startup_auto_reconcile_batch(inputs, stale_infos).await?;

        info!(
            count = stale_actives.len(),
            "Startup stale-active auto-reconcile: all positions reconciled and closed"
        );
        Ok(())
    }

    /// Apply reconcile-close for a batch of validated inputs.
    ///
    /// Fail-fast: stops at the first rejection and does not process subsequent
    /// inputs. This reduces blast radius when an unexpected inconsistency
    /// occurs during startup reconciliation.
    async fn apply_startup_auto_reconcile_batch(
        &self,
        inputs: Vec<ReconciledCloseInput>,
        stale_infos: Vec<StartupStaleActiveInfo>,
    ) -> DaemonResult<()> {
        for input in inputs {
            let position_id = input.position_id;
            let outcome = {
                let manager = self.position_manager.read().await;
                manager.reconcile_close(input).await?
            };

            match outcome {
                ReconcileCloseOutcome::Closed | ReconcileCloseOutcome::AlreadyTerminal => {
                    info!(
                        position_id = %position_id,
                        outcome = ?outcome,
                        "Startup auto-reconcile: position closed"
                    );
                },
                ReconcileCloseOutcome::RejectedUnsupportedEvidence { source } => {
                    error!(
                        position_id = %position_id,
                        %source,
                        "Startup auto-reconcile CRITICAL: reconcile_close rejected unsupported evidence"
                    );
                    return Err(DaemonError::StartupStaleActiveDetected {
                        count: stale_infos.len(),
                        positions: stale_infos,
                    });
                },
                ReconcileCloseOutcome::RejectedInconsistentEvidence { field } => {
                    error!(
                        position_id = %position_id,
                        %field,
                        "Startup auto-reconcile CRITICAL: reconcile_close rejected inconsistent evidence"
                    );
                    return Err(DaemonError::StartupStaleActiveDetected {
                        count: stale_infos.len(),
                        positions: stale_infos,
                    });
                },
                ReconcileCloseOutcome::SkippedNonActive { state } => {
                    error!(
                        position_id = %position_id,
                        %state,
                        "Startup auto-reconcile CRITICAL: reconcile_close skipped non-active position"
                    );
                    return Err(DaemonError::StartupStaleActiveDetected {
                        count: stale_infos.len(),
                        positions: stale_infos,
                    });
                },
            }
        }
        Ok(())
    }

    async fn abort_if_stale_active(&self) -> DaemonResult<()> {
        let exchange_positions = self.exchange.get_all_open_positions().await?;
        let local_positions = self.store.positions().find_active().await?;

        let mut stale: Vec<StartupStaleActiveInfo> = Vec::new();

        for position in &local_positions {
            let present_on_exchange = exchange_positions
                .iter()
                .any(|ep| ep.symbol == position.symbol && ep.side == position.side);

            match &position.state {
                PositionState::Active { .. } if !present_on_exchange => {
                    error!(
                        position_id = %position.id,
                        symbol = %position.symbol.as_pair(),
                        side = ?position.side,
                        quantity = %position.quantity,
                        "CRITICAL: Startup gate: Robson-Active position absent from exchange"
                    );
                    stale.push(StartupStaleActiveInfo {
                        position_id: position.id,
                        symbol: position.symbol.as_pair(),
                        side: format!("{:?}", position.side),
                        quantity: position.quantity.as_decimal(),
                        entry_price: position.entry_price.map(|p| p.as_decimal()),
                    });
                },
                PositionState::Armed if present_on_exchange => {
                    error!(
                        position_id = %position.id,
                        symbol = %position.symbol.as_pair(),
                        side = ?position.side,
                        "CRITICAL: Startup gate: Armed position already appears on exchange"
                    );
                    stale.push(StartupStaleActiveInfo {
                        position_id: position.id,
                        symbol: position.symbol.as_pair(),
                        side: format!("{:?}", position.side),
                        quantity: position.quantity.as_decimal(),
                        entry_price: position.entry_price.map(|p| p.as_decimal()),
                    });
                },
                _ => {},
            }
        }

        if stale.is_empty() {
            info!("Startup stale-active gate: clean");
            return Ok(());
        }

        Err(DaemonError::StartupStaleActiveDetected { count: stale.len(), positions: stale })
    }

    /// Rebuild store from EventLog on startup (crash recovery).
    ///
    /// Reads all stored events and re-applies them to rebuild the in-memory
    /// projection. This is idempotent and safe to run on every boot.
    async fn rebuild_store(&self) -> DaemonResult<()> {
        let events = self.store.events().get_all_events().await?;
        let count = events.len();

        if count == 0 {
            info!("No events to replay, starting with empty store");
            return Ok(());
        }

        info!(count, "Replaying events to rebuild store projection");

        // Apply each event in order to rebuild the projection
        for event in &events {
            self.store.apply_event(event)?;
        }

        info!(count, "Successfully rebuilt store from event log");
        Ok(())
    }

    #[cfg(feature = "postgres")]
    async fn invalidate_restart_pending_queries(&self) -> DaemonResult<()> {
        let (Some(pool), Some(tenant_id)) = (&self.pg_pool, self.config.projection.tenant_id)
        else {
            return Ok(());
        };

        let rows = sqlx::query(
            r#"
            SELECT snapshot
            FROM queries_current
            WHERE tenant_id = $1
              AND stream_key = $2
              AND state = 'AwaitingApproval'
            ORDER BY last_seq ASC
            "#,
        )
        .bind(tenant_id)
        .bind(&self.config.projection.stream_key)
        .fetch_all(&**pool)
        .await?;

        if rows.is_empty() {
            return Ok(());
        }

        let mut invalidated = 0usize;
        for row in rows {
            let snapshot: serde_json::Value = row.try_get("snapshot")?;
            let mut query: ExecutionQuery = serde_json::from_value(snapshot).map_err(|error| {
                DaemonError::Config(format!(
                    "Failed to deserialize AwaitingApproval query snapshot during restart: {}",
                    error
                ))
            })?;

            if query.state != crate::query::QueryState::AwaitingApproval {
                continue;
            }

            query.expire_approval().map_err(|error| {
                DaemonError::Config(format!(
                    "Failed to invalidate AwaitingApproval query {} on restart: {}",
                    query.id, error
                ))
            })?;

            append_query_state_changed_event(
                &**pool,
                tenant_id,
                &self.config.projection.stream_key,
                &query,
                "restart_invalidated",
            )
            .await?;
            invalidated += 1;
        }

        if invalidated > 0 {
            info!(invalidated, "Invalidated persisted AwaitingApproval queries on restart");
        }

        Ok(())
    }

    /// Restore active positions from store or projection.
    ///
    /// First tries to restore from the in-memory store.
    /// If projection_recovery is configured and store is empty,
    /// falls back to reading from the PostgreSQL projection.
    async fn restore_positions(&self) -> DaemonResult<()> {
        // First, try to restore from the store
        let positions = self.store.positions().find_active().await?;
        let store_count = positions.len();

        if store_count > 0 {
            info!(count = store_count, "Restored active positions from store");
            return Ok(());
        }

        // Store is empty, try projection recovery if available
        #[cfg(feature = "postgres")]
        {
            if let (Some(recovery), Some(tenant_id)) =
                (&self.projection_recovery, self.config.projection.tenant_id)
            {
                info!("Store empty, attempting projection recovery");

                let restored_positions = recovery.find_active_from_projection(tenant_id).await?;
                let count = restored_positions.len();
                if count > 0 {
                    // A partial reconstruction is not a safe degraded mode:
                    // every recovered risk-bearing position must enter the
                    // canonical store before startup can continue.
                    for mut position in restored_positions {
                        self.restore_leg_evidence(tenant_id, &mut position).await?;
                        self.store.positions().save(&position).await?;
                    }

                    info!(count, "Restored active positions from projection");
                } else {
                    info!("Projection recovery: no active positions found");
                }
            } else {
                info!("No projection recovery configured, starting with empty store");
            }
        }

        #[cfg(not(feature = "postgres"))]
        {
            info!("No active positions to restore");
        }

        Ok(())
    }

    /// Read back what `positions_current` does not carry (ADR-0056 §5): the
    /// leg's rules snapshot, its latest residual and the stops it displaced,
    /// from the event log, in stream order. One query per recovered leg. The
    /// same rows rebuild a stop heal left outstanding by the last process: an
    /// `Active` leg whose latest stop event is a failure (ADR-0056 step 7).
    ///
    /// A query that fails aborts startup: the database is needed anyway, the
    /// pod restarts and retries, and exchange stops stay live meanwhile. A
    /// row that cannot be read does not abort, since it would crash-loop a
    /// daemon that still has to manage the leg: a residual row blocks
    /// admissions until the leg closes, and a rules snapshot stays
    /// degraded.
    #[cfg(feature = "postgres")]
    async fn restore_leg_evidence(
        &self,
        tenant_id: uuid::Uuid,
        position: &mut Position,
    ) -> DaemonResult<()> {
        const STOP_FAILED: &str = "insurance_stop_failed";
        const STOP_EVENTS: [&str; 4] = [
            "insurance_stop_placed",
            "insurance_stop_replaced",
            "insurance_stop_cancelled",
            STOP_FAILED,
        ];
        const LEG_EVIDENCE: [&str; 6] = [
            "entry_signal_received",
            "residual_inventory_recorded",
            STOP_EVENTS[0],
            STOP_EVENTS[1],
            STOP_EVENTS[2],
            STOP_EVENTS[3],
        ];
        let Some(pool) = &self.pg_pool else {
            return Ok(());
        };
        if matches!(position.state, PositionState::Armed) {
            return Ok(());
        }
        let stream_key = format!("position:{}", position.id);
        let envelopes = query_stream_in_seq_order(pool, tenant_id, &stream_key, &LEG_EVIDENCE)
            .await
            .map_err(|error| {
                DaemonError::EventLog(format!(
                    "Reading the leg evidence of position {}: {error}",
                    position.id
                ))
            })?;
        let heal_outstanding = matches!(position.state, PositionState::Active { .. })
            && envelopes
                .iter()
                .rev()
                .find(|envelope| STOP_EVENTS.contains(&envelope.event_type.as_str()))
                .is_some_and(|envelope| envelope.event_type == STOP_FAILED);
        for envelope in envelopes {
            if let Err(error) =
                position.restore_leg_evidence_record(&envelope.event_type, envelope.payload)
            {
                warn!(
                    position_id = %position.id,
                    event_type = %envelope.event_type,
                    seq = envelope.seq,
                    %error,
                    "Unreadable leg evidence in the event log"
                );
            }
        }
        if position.residual_unknown {
            error!(
                position_id = %position.id,
                "Residual row unreadable; admissions stay blocked until this leg closes (ADR-0056 §5)"
            );
        }
        if heal_outstanding {
            self.position_manager
                .read()
                .await
                .schedule_stop_heal_after_restart(position.id)
                .await;
        }
        Ok(())
    }

    /// Re-spawn detector tasks for Armed positions after a daemon restart.
    ///
    /// entry_policies is an in-memory HashMap lost on every restart. This
    /// method reads entry_policy_resolved events directly from the eventlog
    /// (the source of truth, always consistent) rather than the projection
    /// (which may lag behind by one or more events when the daemon was
    /// killed mid-flight).
    #[cfg(feature = "postgres")]
    async fn restore_armed_detectors(&self) {
        let (Some(pool), Some(tenant_id)) = (&self.pg_pool, self.config.projection.tenant_id)
        else {
            return;
        };

        // Collect all Armed positions from the in-memory store (already rebuilt
        // by restore_positions()).
        let armed_positions: Vec<Position> = match self.store.positions().find_active().await {
            Ok(positions) => positions
                .into_iter()
                .filter(|p| matches!(p.state, PositionState::Armed))
                .collect(),
            Err(e) => {
                warn!(error = %e, "Could not read active positions; skipping detector restore");
                return;
            },
        };

        if armed_positions.is_empty() {
            info!("No Armed positions to restore detectors for");
            return;
        }

        for position in armed_positions {
            let position_id = position.id;
            let stream_key = format!("position:{}", position_id);

            // ADR-0050 §2/§6: a position with a persisted
            // entry_attempt_exhausted event is in needs_operator_rearm.
            // Rebuild the record and do NOT restore a detector; the state is
            // durable across restarts and only an operator action resolves it.
            match query_events(
                pool,
                QueryOptions::new(tenant_id)
                    .stream(stream_key.clone())
                    .event_type("entry_attempt_exhausted")
                    .descending()
                    .limit(1),
            )
            .await
            {
                Ok(events) => {
                    if let Some(envelope) = events.first() {
                        let (reason_code, reason) = match serde_json::from_value::<
                            robson_domain::Event,
                        >(
                            envelope.payload.clone()
                        ) {
                            Ok(robson_domain::Event::EntryAttemptExhausted {
                                reason_code,
                                reason,
                                ..
                            }) => (reason_code, reason),
                            _ => {
                                ("unknown".to_string(), "unparseable historical event".to_string())
                            },
                        };
                        warn!(
                            %position_id,
                            reason_code,
                            "Skipping detector restore: position needs operator re-arm (ADR-0050)"
                        );
                        let manager = self.position_manager.read().await;
                        manager
                            .restore_entry_exhausted(
                                position_id,
                                reason_code,
                                reason,
                                envelope.occurred_at,
                            )
                            .await;
                        continue;
                    }
                },
                Err(e) => {
                    warn!(
                        %position_id,
                        error = %e,
                        "Eventlog query for entry_attempt_exhausted failed; restoring detector anyway"
                    );
                },
            }

            // Read the most recent entry_policy_resolved event for this position
            // from the eventlog. Descending order so we get the latest one first.
            let events = match query_events(
                pool,
                QueryOptions::new(tenant_id)
                    .stream(stream_key)
                    .event_type("entry_policy_resolved")
                    .descending()
                    .limit(1),
            )
            .await
            {
                Ok(e) => e,
                Err(e) => {
                    warn!(%position_id, error = %e, "Eventlog query failed; skipping detector restore");
                    continue;
                },
            };

            let envelope: &EventEnvelope = match events.first() {
                Some(e) => e,
                None => {
                    warn!(%position_id, "No entry_policy_resolved event in eventlog; skipping detector restore");
                    continue;
                },
            };

            let entry_mode = envelope.payload.get("entry_policy").and_then(|v| v.as_str());
            let approval_mode = envelope.payload.get("approval_policy").and_then(|v| v.as_str());

            let entry_policy = match (entry_mode, approval_mode) {
                (Some(e), Some(a)) => match parse_entry_policy_config(e, a) {
                    Some(p) => p,
                    None => {
                        warn!(
                            %position_id,
                            entry_mode = %e,
                            approval_mode = %a,
                            "Unknown entry/approval mode in eventlog; skipping"
                        );
                        continue;
                    },
                },
                _ => {
                    warn!(%position_id, "Malformed entry_policy_resolved payload; skipping");
                    continue;
                },
            };

            let pm = self.position_manager.read().await;
            if let Err(e) = pm.restore_armed_position(&position, entry_policy).await {
                warn!(%position_id, error = %e, "Failed to restore detector for Armed position");
            }
        }
    }

    /// Start the API server.
    ///
    /// Public to allow integration tests to start the server and get the
    /// address.
    pub async fn start_api_server(&self) -> DaemonResult<SocketAddr> {
        self.start_api_server_until(tokio_util::sync::CancellationToken::new(), |router| router)
            .await
    }

    /// Start the API server, its router passed through `extend`; it stops
    /// accepting when `shutdown` is cancelled and lets the requests in flight
    /// finish.
    async fn start_api_server_until(
        &self,
        shutdown: tokio_util::sync::CancellationToken,
        extend: impl FnOnce(axum::Router) -> axum::Router,
    ) -> DaemonResult<SocketAddr> {
        let (circuit_breaker, prices) = {
            let pm = self.position_manager.read().await;
            (pm.circuit_breaker(), pm.price_cache())
        };
        let venue_feed = VenueFeedView {
            prices,
            symbols: self
                .config
                .market_data
                .symbols
                .iter()
                .filter_map(|symbol| Symbol::from_pair(symbol).ok())
                .collect(),
        };

        // ADR-0054: Google OAuth ID token verification, replacing the
        // static ROBSON_API_TOKEN bearer token. `google_auth` is `None`
        // (auth disabled) unless at least one client id AND the operator
        // allowlist email are configured — see `Config::from_env`'s
        // production fail-fast check, which requires both in production.
        let google_auth = match &self.config.api.allowed_email {
            Some(allowed_email) => {
                let client_ids: Vec<String> = [
                    self.config.api.google_web_client_id.clone(),
                    self.config.api.google_cli_client_id.clone(),
                ]
                .into_iter()
                .flatten()
                .collect();

                if client_ids.is_empty() {
                    None
                } else {
                    let jwks = GoogleJwksCache::new();
                    jwks.spawn_refresh_loop();
                    Some(GoogleAuthConfig {
                        client_ids,
                        allowed_email: allowed_email.clone(),
                        jwks,
                    })
                }
            },
            None => None,
        };

        #[cfg(all(test, feature = "postgres"))]
        let google_auth =
            self.cutover_test_api.as_ref().map(|(auth, _)| auth.clone()).or(google_auth);
        let state = Arc::new(ApiState {
            exchange: self.exchange.clone(),
            position_manager: self.position_manager.clone(),
            event_bus: self.event_bus.clone(),
            circuit_breaker,
            wallet_balance_cache: tokio::sync::Mutex::new(None),
            #[cfg(feature = "postgres")]
            pg_pool: self.pg_pool.clone(),
            #[cfg(feature = "postgres")]
            tenant_id: self.config.projection.tenant_id,
            google_auth,
            // TEMPORARY: dual-accept bridge during ADR-0054 rollout, remove
            // after cutover — see ADR-0054 migration plan.
            legacy_api_token: self.config.api.legacy_api_token.clone(),
            funding: self.config.funding.clone(),
            funding_route_mode: self.funding_worker_route().1,
            venue_feed,
            order_journal: Arc::clone(&self.order_journal),
        });

        let router = extend(create_router(state));
        let addr = format!("{}:{}", self.config.api.host, self.config.api.port);

        let listener = TcpListener::bind(&addr)
            .await
            .map_err(|e| DaemonError::Config(format!("Failed to bind to {}: {}", addr, e)))?;

        let local_addr = listener
            .local_addr()
            .map_err(|e| DaemonError::Config(format!("Failed to get local address: {}", e)))?;

        #[cfg(all(test, feature = "postgres"))]
        if let Some((_, bound)) = &self.cutover_test_api {
            bound.send_replace(Some(local_addr));
        }

        // Spawn the server task
        tokio::spawn(async move {
            let serving =
                axum::serve(listener, router).with_graceful_shutdown(shutdown.cancelled_owned());
            if let Err(e) = serving.await {
                error!(error = %e, "API server error");
            }
        });

        Ok(local_addr)
    }

    /// Handle an event from the event bus.
    async fn handle_event(&self, event: DaemonEvent) -> DaemonResult<()> {
        match event {
            DaemonEvent::DetectorSignal(signal) => {
                info!(
                    position_id = %signal.position_id,
                    signal_id = %signal.signal_id,
                    "Received detector signal"
                );
                let manager = self.position_manager.write().await;
                manager.handle_signal(signal).await?;
            },

            DaemonEvent::MarketData(data) => {
                let manager = self.position_manager.read().await;
                let processed = manager.process_market_data(data).await;
                // ADR-0056 step 8l-8c1: the capital observation the tick's
                // throttle slot asked for, in its own task (one snapshot),
                // never inside the tick's exit work.
                #[cfg(feature = "postgres")]
                if manager.take_capital_observation_due() {
                    let position_manager = Arc::clone(&self.position_manager);
                    tokio::spawn(async move {
                        position_manager.read().await.observe_balance_capital().await;
                    });
                }
                drop(manager);
                processed?;
            },

            DaemonEvent::OrderFill(fill) => {
                info!(
                    position_id = %fill.position_id,
                    order_id = %fill.order_id,
                    fill_price = %fill.fill_price.as_decimal(),
                    "Received order fill"
                );
                // Order fills are handled internally by executor
                // This is just for logging/monitoring
            },

            DaemonEvent::DomainEvent(event) => {
                let manager = self.position_manager.read().await;
                manager.emit_domain_event(event).await?;
            },

            DaemonEvent::PositionStateChanged {
                position_id, previous_state, new_state, ..
            } => {
                info!(
                    %position_id,
                    %previous_state,
                    %new_state,
                    "Position state changed"
                );
            },

            DaemonEvent::PositionMarkAdvanced { position_id, reason, .. } => {
                debug!(%position_id, reason, "Position mark advanced");
            },

            DaemonEvent::QueryAwaitingApproval { query_id, position_id, expires_at, .. } => {
                info!(
                    %query_id,
                    ?position_id,
                    %expires_at,
                    "Query awaiting approval"
                );
            },

            DaemonEvent::QueryAuthorized { query_id, position_id, approved_at } => {
                info!(
                    %query_id,
                    ?position_id,
                    %approved_at,
                    "Query authorized"
                );
            },

            DaemonEvent::QueryExpired { query_id, position_id, expired_at } => {
                warn!(
                    %query_id,
                    ?position_id,
                    %expired_at,
                    "Query approval expired"
                );
            },

            DaemonEvent::Shutdown => {
                info!("Shutdown event received");
                return Err(DaemonError::Shutdown);
            },

            DaemonEvent::RoguePositionDetected { symbol, side, entry_price, stop_price } => {
                info!(
                    %symbol,
                    ?side,
                    %entry_price,
                    %stop_price,
                    "Rogue position detected"
                );
            },

            DaemonEvent::SafetyExitExecuted { symbol, order_id, executed_quantity } => {
                info!(
                    %symbol,
                    %order_id,
                    %executed_quantity,
                    "Safety exit executed"
                );
            },

            DaemonEvent::SafetyExitFailed { symbol, error } => {
                error!(
                    %symbol,
                    %error,
                    "Safety exit failed"
                );
            },

            DaemonEvent::ReconciliationStaleNonActiveDetected {
                position_id,
                state,
                symbol,
                side,
                observed_at,
            } => {
                warn!(
                    %position_id,
                    %state,
                    %symbol,
                    ?side,
                    %observed_at,
                    "Reverse reconciliation detected stale non-Active position, skipped"
                );
            },

            DaemonEvent::ReconciliationStaleActiveUnresolved {
                position_id,
                symbol,
                side,
                first_observed_missing_at,
                confirmed_missing_at,
                reason,
            } => {
                error!(
                    %position_id,
                    %symbol,
                    ?side,
                    %first_observed_missing_at,
                    %confirmed_missing_at,
                    %reason,
                    "Reverse reconciliation stale Active unresolved"
                );
            },

            DaemonEvent::CorePositionOpened { position_id, symbol, side, .. } => {
                info!(
                    %position_id,
                    %symbol,
                    ?side,
                    "Core position opened"
                );
            },

            DaemonEvent::CorePositionClosed { position_id, symbol, side } => {
                info!(
                    %position_id,
                    %symbol,
                    ?side,
                    "Core position closed"
                );
            },

            DaemonEvent::MonthlyHaltTriggered { reason, .. } => {
                warn!(
                    %reason,
                    "MonthlyHalt triggered"
                );
            },

            DaemonEvent::MonthlyHaltReset {} => {
                info!("MonthlyHalt reset to Active");
            },

            DaemonEvent::MonthBoundaryProcessed { year, month, capital_base } => {
                info!(year, month, %capital_base, "Month boundary broadcast to SSE consumers");
            },

            DaemonEvent::InsuranceStopOrphanCancelled {
                symbol,
                exchange_order_id,
                client_order_id,
            } => {
                warn!(
                    %symbol,
                    %exchange_order_id,
                    %client_order_id,
                    "Reconciliation cancelled an orphan insurance-stop order (ADR-0039)"
                );
            },

            DaemonEvent::IncomeLedgerAnomaliesDetected { count, detected_at } => {
                warn!(
                    count,
                    %detected_at,
                    "New income ledger items became unmatched anomalies past the evidence-lag grace period (ADR-0045)"
                );
            },

            DaemonEvent::ImmediateEntryExhausted { position_id, reason, .. } => {
                // ADR-0050 §2: an Immediate-mode detector ran out of
                // proactive fire attempts. Persist the terminal
                // needs_operator_rearm record; the manager emits the public
                // EntryRejected event.
                let manager = self.position_manager.read().await;
                if let Err(error) = manager
                    .mark_entry_exhausted(position_id, None, "no_valid_signal", &reason)
                    .await
                {
                    error!(
                        %position_id,
                        %error,
                        "Failed to persist entry_attempt_exhausted; record kept in memory only"
                    );
                }
            },

            DaemonEvent::EntryRejected { .. } => {
                // Public surfacing event (SSE); no daemon-side action.
            },
        }

        Ok(())
    }

    /// Graceful shutdown.
    async fn shutdown(&self) -> DaemonResult<()> {
        info!("Initiating graceful shutdown");

        // Shutdown position manager (cancels all detector tasks)
        // Clone the Arc to drop the read lock before calling shutdown
        let position_manager = Arc::clone(&self.position_manager);
        position_manager.read().await.shutdown().await;

        info!("Shutdown complete");
        Ok(())
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use robson_domain::{PositionState, Price, Quantity, RiskConfig, Side, TechnicalStopDistance};
    #[cfg(feature = "postgres")]
    use robson_eventlog::{
        append_event, query_events, ActorType, Event, QueryOptions, QUERY_STATE_CHANGED_EVENT_TYPE,
    };
    #[cfg(feature = "postgres")]
    use robson_projector::apply_event_to_projections;
    #[cfg(feature = "postgres")]
    use rust_decimal_macros::dec;

    use super::*;
    #[cfg(feature = "postgres")]
    use crate::query::{ActorKind, ExecutionQuery, QueryKind};
    #[cfg(feature = "postgres")]
    use crate::query_engine::QueryStateChangedEvent;

    /// A release on `journal` while `order_intents` is locked, given two
    /// seconds: `None` if it was still waiting for the lock, else its
    /// refusal text (`Ok` if it went through).
    #[cfg(feature = "postgres")]
    async fn release_under_lock(
        pool: &sqlx::PgPool,
        journal: &OrderJournal,
    ) -> Option<Result<(), String>> {
        use robson_exec::order_journal::{ReleaseRecord, ReleaseRefusal};

        let mut held = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE order_intents IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *held)
            .await
            .unwrap();
        let record = ReleaseRecord {
            decision_id: uuid::Uuid::now_v7(),
            generation: journal.gate().generation(),
            actor: "operator@example.test".to_string(),
            auth_kind: "verified",
            note: "finding-2 lock wait".to_string(),
            treatment: "unbooked_accepted",
            decided_at: Utc::now(),
        };
        let waited = tokio::time::timeout(Duration::from_secs(2), journal.release(record)).await;
        held.rollback().await.unwrap();
        waited.ok().map(|released| {
            released.map(|_| ()).map_err(|refusal| match refusal {
                ReleaseRefusal::Backend(reason) => reason,
                other => format!("{other:?}"),
            })
        })
    }

    /// `venue`'s executor with a plain backend attached as the daemon attaches
    /// one: whether its journal serves a balance account, then
    /// [`release_under_lock`] on it.
    #[cfg(feature = "postgres")]
    async fn attached_release<E: Venue + 'static>(
        pool: &sqlx::PgPool,
        venue: Arc<E>,
    ) -> (bool, Option<Result<(), String>>, std::time::Duration) {
        let executor = Executor::new(
            Arc::clone(&venue),
            Arc::new(IntentJournal::new()),
            Arc::new(MemoryStore::new()),
        );
        let backend = crate::order_journal_store::PgJournalBackend::new(pool, uuid::Uuid::now_v7());
        // No readiness check: the release runs on the daemon pool, which is
        // already connected, and readiness is not what is measured here.
        let journal = with_order_journal_backend(executor, &venue, backend, false).order_journal();
        let started = std::time::Instant::now();
        let released = release_under_lock(pool, &journal).await;
        (journal.balance_account(), released, started.elapsed())
    }

    /// D5 finding 2 through package 4's journal attachment: the daemon bounds
    /// the auxiliary transactions of whatever backend it attaches to a
    /// balance venue, from the venue's account kind, and leaves a position
    /// account's as they were. A release waiting on a lock ends at the server
    /// bound only for the balance venue.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn the_attached_backend_takes_the_balance_bounds_from_the_venue(pool: sqlx::PgPool) {
        use robson_exec::venue::AccountKind;

        use crate::capability::worker_venue::WorkerVenue;
        let venue = |kind| Arc::new(WorkerVenue::new(kind, false));
        let (balance, released, elapsed) =
            attached_release(&pool, venue(AccountKind::BalanceAccount)).await;
        assert!(balance);
        let error = released
            .expect("the server bound must end the lock wait")
            .expect_err("a lock wait past the bound must fail");
        assert!(error.contains("lock timeout") || error.contains("statement timeout"), "{error}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");

        let (balance, released, _) =
            attached_release(&pool, venue(AccountKind::PositionAccount)).await;
        assert!(!balance);
        assert!(released.is_none(), "a position account's release is bounded: {released:?}");
    }

    /// The supervised Spot backend is a bounded balance backend by itself
    /// (D5 finding 2), not only once the daemon attaches it: an incident
    /// waiting on a lock ends at the server bound.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn the_supervised_spot_backend_bounds_its_incidents(pool: sqlx::PgPool) {
        use robson_exec::{
            gate::{Incident, IncidentReason},
            order_journal::{JournalBackend as _, DEFAULT_ACCOUNT_SCOPE},
        };

        use crate::spot_order_set_store::{spot_startup::SpotReady, JournalGeneration};
        let tenant = uuid::Uuid::now_v7();
        let start = crate::process_epoch::start_epoch(&pool, tenant, "supervised-bounds")
            .await
            .unwrap();
        let generation = JournalGeneration {
            tenant_id: tenant,
            account_scope: DEFAULT_ACCOUNT_SCOPE.to_string(),
            generation_id: uuid::Uuid::now_v7(),
            process_epoch: start.epoch.epoch_id,
            source_audit_id: uuid::Uuid::now_v7(),
        };
        let ready = SpotReady::unsupervised_fixture(start, generation, pool.clone());
        let backend = crate::order_journal_store::PgJournalBackend::supervised(
            &ready,
            &crate::balance_accounting::GenerationCell::default(),
        );
        let incident = Incident {
            reason: IncidentReason::UncertainOutcome,
            first_at: Utc::now(),
            last_at: Utc::now(),
            count: 1,
            first_generation: 1,
            last_generation: 1,
        };
        let mut held = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE recovery_incidents IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *held)
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let waited =
            tokio::time::timeout(Duration::from_secs(2), backend.upsert_incident(&incident)).await;
        held.rollback().await.unwrap();
        let failure = waited
            .expect("the server bound must end the lock wait")
            .expect_err("a lock wait past the bound must fail");
        let error = format!("{failure:?}");
        assert!(error.contains("lock timeout") || error.contains("statement timeout"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// 5a composition of 8l-4's generation cell with package 4's supervised
    /// start (ROOT-decision-8l4a-generation-handoff, option A). A supervised
    /// start publishes the generation it installed and admitted into the
    /// daemon's one cell before its journal is built, and the manager's
    /// accounting context, which `Daemon::run` hands to the projection worker
    /// (8l-4b), reads that same cell. The supervised journal's durable
    /// incident and suspension writes and the worker's projector apply then
    /// bump the accounting version and CAS against the installed generation,
    /// which stays current. A restart's successor (the 8j rebuild: a rotated
    /// generation in a new epoch, as `cold_install`'s `publish.sql` writes
    /// it) reaches its own daemon the same way: its writes advance the
    /// rotated generation, and the predecessor's journal, still on the old
    /// identity, is refused and keeps its writes pending.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_supervised_start_publishes_its_generation_to_the_journal_and_the_manager(
        pool: sqlx::PgPool,
    ) {
        use robson_exec::{
            order_journal::{StreamSuspensionRow, DEFAULT_ACCOUNT_SCOPE},
            venue::AccountKind,
            StubOhlcv, StubTradeFeed,
        };

        use crate::{
            capability::worker_venue::WorkerVenue,
            spot_order_set_store::{
                observe_generation, spot_startup::SpotReady, ExpectedGeneration, JournalGeneration,
            },
        };
        let tenant = uuid::Uuid::now_v7();
        sqlx::query(
            "INSERT INTO accounting_state (tenant_id, venue_id, budget_model) \
             VALUES ($1, 'binance:spot', 'net_from_start_non_expanding_v1')",
        )
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
        let start =
            crate::process_epoch::start_epoch(&pool, tenant, "5a-supervised").await.unwrap();
        let installed = JournalGeneration {
            tenant_id: tenant,
            account_scope: DEFAULT_ACCOUNT_SCOPE.to_string(),
            generation_id: uuid::Uuid::now_v7(),
            process_epoch: start.epoch.epoch_id,
            source_audit_id: uuid::Uuid::now_v7(),
        };
        sqlx::query(
            "INSERT INTO spot_order_set_generation (tenant_id, venue_id, account_scope, \
             generation_id, process_epoch, source_audit_id, accounting_version) \
             VALUES ($1, 'binance:spot', $2, $3, $4, $5, 0)",
        )
        .bind(tenant)
        .bind(&installed.account_scope)
        .bind(installed.generation_id)
        .bind(installed.process_epoch)
        .bind(installed.source_audit_id)
        .execute(&pool)
        .await
        .unwrap();
        let versions = || {
            let pool = pool.clone();
            async move {
                sqlx::query_as::<_, (i64, i64)>(
                    "SELECT a.version, g.accounting_version FROM accounting_state a \
                     JOIN spot_order_set_generation g USING (tenant_id, venue_id) \
                     WHERE (a.tenant_id, a.venue_id) = ($1, 'binance:spot')",
                )
                .bind(tenant)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        let current = |generation: JournalGeneration| {
            let pool = pool.clone();
            async move {
                let venue =
                    robson_exec::venue::VenueId::new(robson_exec::venue::VenueId::BINANCE_SPOT);
                let mut connection = pool.acquire().await.unwrap();
                let expected = ExpectedGeneration {
                    tenant_id: generation.tenant_id,
                    venue: &venue,
                    account_scope: &generation.account_scope,
                    generation_id: generation.generation_id,
                    process_epoch: generation.process_epoch,
                    source_audit_id: generation.source_audit_id,
                };
                observe_generation(&mut connection, expected).await.unwrap().is_some()
            }
        };
        let suspension = || StreamSuspensionRow {
            suspension_id: uuid::Uuid::now_v7(),
            stream_key: format!("position:{}", uuid::Uuid::now_v7()),
            stream_kind: "position",
            failed_seq: None,
            month: None,
            error: "5a supervised start".to_string(),
            epoch_id: None,
            suspended_at: Utc::now(),
        };
        let supervised = |ready: SpotReady| {
            let mut config = Config::test();
            config.projection.tenant_id = Some(tenant);
            Daemon::assemble_with_recovery(
                config,
                Arc::new(WorkerVenue::new(AccountKind::BalanceAccount, false)),
                Arc::new(StubTradeFeed::default()),
                Arc::new(StubOhlcv::default()),
                None,
                Some(Arc::new(ready.writer().clone())),
                Some(ready),
                None,
            )
        };

        let first =
            supervised(SpotReady::unsupervised_fixture(start, installed.clone(), pool.clone()));
        // The worker's context, as Daemon::run takes it from the manager, on
        // this test venue's own identity (a balance account, not Spot).
        let context = first.position_manager.read().await.balance_accounting().unwrap();
        assert_eq!(context.generation.current(), Some(installed.clone()), "the manager's cell");
        let journal = first.journal_for_startup_witness();
        assert!(journal.balance_account());
        journal.record_suspension(suspension());
        assert_eq!(journal.flush_pending().await, 2, "the incident and the suspension land");
        assert_eq!(journal.retry_set_depth(), 0);
        assert_eq!(versions().await, (2, 2), "two bumps, each with the CAS");
        assert!(current(installed.clone()).await);
        let at = Utc.with_ymd_and_hms(2027, 4, 1, 0, 0, 10).unwrap();
        let reset = robson_eventlog::EventEnvelope {
            event_id: uuid::Uuid::now_v7(),
            tenant_id: tenant,
            stream_key: "test:5a".to_string(),
            seq: 1,
            event_type: "month_boundary_reset".to_string(),
            payload: serde_json::json!({
                "capital_base": "10000", "carried_positions_risk": "0",
                "month": 4, "year": 2027, "timestamp": at,
            }),
            payload_schema_version: 1,
            occurred_at: at,
            ingested_at: at,
            idempotency_key: uuid::Uuid::now_v7().to_string(),
            trace_id: None,
            causation_id: None,
            command_id: None,
            workflow_id: None,
            actor_type: Some(ActorType::Daemon),
            actor_id: None,
            prev_hash: None,
            hash: None,
        };
        // This balance test venue is not Binance Spot, so the worker's context
        // refuses the published generation before any write (an empty cell
        // would have bumped unopted): the worker read the published cell.
        let step = crate::balance_accounting::projector_step(Some(&context));
        let refused = robson_projector::apply_event_to_projections_with(&pool, &reset, step).await;
        assert!(
            matches!(&refused, Err(robson_projector::ProjectionError::Accounting(e))
                if e.contains("not this context's")),
            "{refused:?}"
        );
        assert_eq!(versions().await, (2, 2));
        // The same cell under the identity a Spot daemon's context carries:
        // the worker's apply bumps once, with the CAS.
        let spot = crate::balance_accounting::BalanceAccounting {
            venue: robson_exec::venue::VenueId::new(robson_exec::venue::VenueId::BINANCE_SPOT),
            ..context.clone()
        };
        let step = crate::balance_accounting::projector_step(Some(&spot));
        robson_projector::apply_event_to_projections_with(&pool, &reset, step)
            .await
            .unwrap();
        assert_eq!(versions().await, (3, 3), "the worker's apply bumps once, with the CAS");
        assert!(current(installed.clone()).await);

        // The successor installs a rotated generation in its own epoch.
        let successor =
            crate::process_epoch::start_epoch(&pool, tenant, "5a-successor").await.unwrap();
        let rotated = JournalGeneration {
            generation_id: uuid::Uuid::now_v7(),
            process_epoch: successor.epoch.epoch_id,
            source_audit_id: uuid::Uuid::now_v7(),
            ..installed.clone()
        };
        sqlx::query(
            "UPDATE public.spot_order_set_generation g SET generation_id = $3, \
             process_epoch = $4, source_audit_id = $5, accounting_version = a.version, \
             position_hints_complete = true FROM public.accounting_state a \
             WHERE (a.tenant_id, a.venue_id) = (g.tenant_id, g.venue_id) \
             AND (g.tenant_id, g.venue_id, g.account_scope) = ($1, 'binance:spot', $2) \
             AND g.generation_id = $6",
        )
        .bind(tenant)
        .bind(&rotated.account_scope)
        .bind(rotated.generation_id)
        .bind(rotated.process_epoch)
        .bind(rotated.source_audit_id)
        .bind(installed.generation_id)
        .execute(&pool)
        .await
        .unwrap();
        assert!(current(rotated.clone()).await && !current(installed.clone()).await);
        let second =
            supervised(SpotReady::unsupervised_fixture(successor, rotated.clone(), pool.clone()));
        let context = second.position_manager.read().await.balance_accounting().unwrap();
        assert_eq!(context.generation.current(), Some(rotated.clone()));
        let renewed = second.journal_for_startup_witness();
        renewed.record_suspension(suspension());
        assert_eq!(renewed.flush_pending().await, 2);
        assert_eq!(versions().await, (5, 5), "the successor's writes advance its generation");
        assert!(current(rotated.clone()).await);

        // The predecessor's journal still reads the old identity: refused, and
        // its writes stay pending with nothing moved.
        journal.record_suspension(suspension());
        assert_eq!(journal.flush_pending().await, 0);
        assert_eq!(journal.retry_set_depth(), 2);
        assert_eq!(versions().await, (5, 5));
        assert!(current(rotated).await);
    }

    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn factory_journals_are_wired_without_balance_or_one_attempt(pool: sqlx::PgPool) {
        use robson_exec::order_journal::{IntentKind, IntentSpec, WriteClass};

        use crate::{config::VenueSelection, venue::VenueFactory};
        let pool = Some(Arc::new(pool));
        for (index, selection) in [
            VenueSelection::Unset,
            VenueSelection::BinanceUsdm,
            VenueSelection::Stub,
        ]
        .into_iter()
        .enumerate()
        {
            let mut config = Config::test();
            config.venue = selection;
            config.binance.use_testnet = true;
            config.binance.api_key = Some("key-fixture".to_string());
            config.binance.api_secret = Some("secret-fixture".to_string());
            config.projection.tenant_id = Some(uuid::Uuid::now_v7());
            let venue = VenueFactory::build(&config).unwrap().venue;
            let executor = Executor::new(
                venue.clone(),
                Arc::new(IntentJournal::new()),
                Arc::new(MemoryStore::new()),
            );
            let executor =
                with_durable_order_journal(executor, &venue, &pool, &config, &Default::default());
            let journal = executor.order_journal();
            assert!(!journal.balance_account());
            assert!(!journal.one_attempt_per_client_id());
            journal.check_ready().await.unwrap();
            let op = journal.begin_operation();
            op.scope(async {
                let intent = journal.open_intent(IntentSpec {
                    position_id: None,
                    kind: IntentKind::Exit,
                    client_order_id: format!("factory-{index}"),
                    cancels_order_id: None,
                    params: serde_json::Value::Null,
                });
                journal.before_send(&intent, WriteClass::Strict).await.unwrap();
                journal.finish_success(&intent, None).await;
            })
            .await;
            assert_eq!(journal.statements_total(), 11);
        }
        let pool = pool.as_ref().unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM order_intents")
                .fetch_one(&**pool)
                .await
                .unwrap(),
            3
        );
        for table in [
            "accounting_state",
            "spot_intent_clock",
            "balance_leg_admissions",
            "balance_legs",
        ] {
            assert_eq!(
                sqlx::query_scalar::<_, i64>(&format!("SELECT count(*) FROM {table}"))
                    .fetch_one(&**pool)
                    .await
                    .unwrap(),
                0
            );
        }
    }

    #[tokio::test]
    async fn test_daemon_stub_creation() {
        let config = Config::test();
        let daemon = Daemon::new_stub(config);

        // Should be able to access position manager
        let manager = daemon.position_manager.read().await;
        let count = manager.position_count().await.unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn test_daemon_api_server_start() {
        let config = Config::test();
        let daemon = Daemon::new_stub(config);

        let addr = daemon.start_api_server().await.unwrap();

        // Server should be running on a port
        assert!(addr.port() > 0);

        // Can make a health check request
        let client = reqwest::Client::new();
        let response = client.get(format!("http://{}/health", addr)).send().await.unwrap();

        assert!(response.status().is_success());
    }

    // -------------------------------------------------------------------------
    // ADR-0056 §3: Daemon::with_venue
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn with_venue_wires_the_feed_and_chart_history_of_that_venue() {
        let venue = Arc::new(robson_exec::StubExchange::new(dec!(95000)));
        let feed: Arc<dyn TradeFeedPort> = Arc::new(StubTradeFeed::new());
        let ohlcv: Arc<dyn OhlcvPort> = Arc::new(robson_exec::StubOhlcv::default());

        let daemon = Daemon::with_venue(
            Config::test(),
            Arc::clone(&venue),
            Arc::clone(&feed),
            Arc::clone(&ohlcv),
        );

        assert!(Arc::ptr_eq(&daemon.exchange, &venue));
        assert!(Arc::ptr_eq(&daemon.market_data, &feed));
        let manager = daemon.position_manager.read().await;
        assert_eq!(manager.venue_id(), venue.id());
        assert!(Arc::ptr_eq(&manager.ohlcv_port(), &ohlcv));
    }

    #[tokio::test]
    async fn with_venue_drives_a_stub_venue_through_the_daemon_path() {
        use robson_domain::Symbol;

        let venue = Arc::new(robson_exec::StubExchange::new(dec!(100)));
        let feed = Arc::new(StubTradeFeed::new());
        let symbol = Symbol::from_pair("BTCUSDT").unwrap();

        // An Active position the venue also reports, so every startup gate
        // passes: the stop at 99 is what the feed will cross.
        let daemon = Daemon::with_venue(
            Config::test(),
            Arc::clone(&venue),
            feed.clone(),
            Arc::new(robson_exec::StubOhlcv::default()),
        );
        let store = Arc::clone(&daemon.store);
        let mut position = active_position(symbol.clone(), Side::Long);
        position.tech_stop_distance = Some(TechnicalStopDistance::from_entry_and_stop(
            Price::new(dec!(100)).unwrap(),
            Price::new(dec!(99)).unwrap(),
        ));
        let position_id = position.id;
        store.positions().save(&position).await.unwrap();
        venue.set_open_position(
            symbol.clone(),
            Side::Long,
            position.quantity,
            position.entry_price.unwrap(),
        );

        let tick = Price::new(dec!(98)).unwrap();
        let exit_reached_the_venue = async {
            for _ in 0..500 {
                feed.push(&symbol, tick);
                tokio::time::sleep(Duration::from_millis(10)).await;
                if venue.market_order_call_count() > 0 {
                    return true;
                }
            }
            false
        };

        tokio::select! {
            result = daemon.run() => panic!("the daemon stopped on its own: {result:?}"),
            reached = exit_reached_the_venue => assert!(
                reached,
                "a tick through the venue's feed must reach the position and exit on the venue"
            ),
        }

        let stored = store.positions().find_by_id(position_id).await.unwrap().unwrap();
        assert!(
            !matches!(stored.state, PositionState::Active { .. }),
            "the stop was crossed: {:?}",
            stored.state
        );
    }

    #[tokio::test]
    async fn the_funding_worker_keeps_a_route_whatever_the_selected_venue_exposes() {
        fn daemon_on(
            venue: robson_exec::StubExchange,
        ) -> Daemon<robson_exec::StubExchange, MemoryStore> {
            Daemon::with_venue(
                Config::test(),
                Arc::new(venue),
                Arc::new(StubTradeFeed::new()),
                Arc::new(robson_exec::StubOhlcv::default()),
            )
        }
        let funded = || robson_exec::StubExchange::new(dec!(95000));
        let no_funding = || funded().without_funding();

        // The selected venue has funding: today's worker, on that venue.
        let daemon = daemon_on(funded());
        let (route, mode) = daemon.funding_worker_route();
        assert_eq!(mode, FundingRouteMode::Selected);
        assert!(Arc::ptr_eq(&route, &daemon.exchange));

        // No funding: the worker recovers older sagas on the original route.
        let original = Arc::new(funded());
        let daemon =
            daemon_on(no_funding()).with_funding_recovery_route(Some(Arc::clone(&original)));
        let (route, mode) = daemon.funding_worker_route();
        assert_eq!(mode, FundingRouteMode::Recovery);
        assert!(Arc::ptr_eq(&route, &original));

        // Original credentials missing: still a worker, visibly blocked.
        let (_, mode) = daemon_on(no_funding()).funding_worker_route();
        assert_eq!(mode, FundingRouteMode::Blocked);

        // A route that cannot fund is no route.
        let daemon =
            daemon_on(no_funding()).with_funding_recovery_route(Some(Arc::new(no_funding())));
        let (_, mode) = daemon.funding_worker_route();
        assert_eq!(mode, FundingRouteMode::Blocked);
    }

    // A simulator must not execute or create a persisted funding saga: these go
    // through the factory, the only way a runtime stub is built.

    fn daemon_from_factory(config: Config) -> Daemon<crate::venue::VenueRuntime, MemoryStore> {
        let parts = match crate::venue::VenueFactory::build(&config) {
            Ok(parts) => parts,
            Err(error) => panic!("expected a venue: {error}"),
        };
        Daemon::with_venue(config, parts.venue, parts.market_data, parts.ohlcv)
            .with_funding_recovery_route(parts.funding_recovery)
    }

    fn factory_config(
        venue: crate::config::VenueSelection,
        credentials: bool,
        use_testnet: bool,
        environment: crate::config::Environment,
    ) -> Config {
        let mut config = Config::test();
        config.venue = venue;
        config.environment = environment;
        config.binance.use_testnet = use_testnet;
        if credentials {
            config.binance.api_key = Some("key-fixture".to_string());
            config.binance.api_secret = Some("secret-fixture".to_string());
        }
        config
    }

    #[test]
    fn a_factory_stub_never_selects_itself_as_the_funding_route() {
        use crate::config::{Environment::*, VenueSelection::*};

        let cases = [
            // No credentials to reach the real route: blocked.
            (Stub, false, false, Development, FundingRouteMode::Blocked, "stub"),
            (Stub, false, true, Development, FundingRouteMode::Blocked, "stub"),
            (Unset, false, false, Development, FundingRouteMode::Blocked, "stub"),
            (Unset, false, false, Production, FundingRouteMode::Blocked, "stub"),
            // Credentials the environment markers refuse: blocked.
            (Stub, true, false, Development, FundingRouteMode::Blocked, "stub"),
            (Unset, true, false, Development, FundingRouteMode::Blocked, "stub"),
            // The real route's credentials are usable: recovery on that route.
            (Stub, true, true, Development, FundingRouteMode::Recovery, "binance:usdm"),
            // A real venue keeps its own funding surface.
            (Unset, true, false, Production, FundingRouteMode::Selected, "binance:usdm"),
            (Unset, true, true, Development, FundingRouteMode::Selected, "binance:usdm"),
            (BinanceUsdm, true, false, Production, FundingRouteMode::Selected, "binance:usdm"),
        ];
        for (selection, credentials, use_testnet, environment, mode, route_id) in cases {
            let case = format!("{selection:?} {credentials} {use_testnet} {environment:?}");
            let daemon = daemon_from_factory(factory_config(
                selection,
                credentials,
                use_testnet,
                environment,
            ));
            let (route, route_mode) = daemon.funding_worker_route();
            assert_eq!(route_mode, mode, "{case}");
            assert_eq!(route.id().as_str(), route_id, "{case}");
        }
    }

    /// Without a database only the stub starts: a venue that can mutate,
    /// selected explicitly or from credentials, is refused at its epoch, which
    /// comes before any request to it (ADR-0056 step 7).
    #[tokio::test]
    async fn without_a_database_only_the_stub_starts() {
        use crate::config::{Environment::*, VenueSelection::*};

        let cases = [
            (Stub, false, false, Development, true),
            (Unset, false, false, Production, true),
            (Unset, true, false, Development, true),
            (BinanceUsdm, true, true, Development, false),
            (Unset, true, true, Development, false),
            (Unset, true, false, Production, false),
        ];
        for (selection, credentials, use_testnet, environment, starts) in cases {
            let case = format!("{selection:?} {credentials} {use_testnet} {environment:?}");
            let daemon = daemon_from_factory(factory_config(
                selection,
                credentials,
                use_testnet,
                environment,
            ));
            match daemon.start_epoch(&StopRequest::default()).await {
                Ok(_) => assert!(starts, "{case}: {} started", daemon.exchange.id()),
                Err(error) => {
                    assert!(!starts, "{case}: {error}");
                    assert!(error.to_string().contains("process epoch"), "{case}: {error}");
                },
            }
        }
    }

    #[tokio::test]
    async fn a_factory_stub_serves_no_endpoint_that_creates_a_saga() {
        use crate::config::{Environment::Development, VenueSelection::*};

        for selection in [Stub, Unset] {
            let daemon = daemon_from_factory(factory_config(selection, false, false, Development));
            let addr = daemon.start_api_server().await.unwrap();
            let client = reqwest::Client::new();

            for path in [
                "/funding/quote",
                "/funding/execute",
                "/funding/recover-spot-usdt-to-futures",
            ] {
                let response = client
                    .post(format!("http://{addr}{path}"))
                    .json(&serde_json::json!({ "asset": "USDT", "execute": true }))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), 405, "{selection:?} {path}");
            }
        }
    }

    #[tokio::test]
    async fn test_daemon_restore_empty() {
        let config = Config::test();
        let daemon = Daemon::new_stub(config);

        // Should not fail with empty store
        daemon.restore_positions().await.unwrap();
    }

    #[cfg(feature = "postgres")]
    struct FailingProjectionRecovery;

    #[cfg(feature = "postgres")]
    #[async_trait::async_trait]
    impl robson_store::ProjectionRecovery for FailingProjectionRecovery {
        async fn find_active_from_projection(
            &self,
            _tenant_id: uuid::Uuid,
        ) -> Result<Vec<robson_domain::Position>, robson_store::StoreError> {
            Err(robson_store::StoreError::Connection("simulated projection outage".to_string()))
        }
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn projection_recovery_failure_aborts_startup_instead_of_using_empty_store() {
        let mut config = Config::test();
        config.projection.tenant_id = Some(uuid::Uuid::now_v7());
        let daemon =
            Daemon::new_stub_with_recovery(config, Some(Arc::new(FailingProjectionRecovery)), None);

        let error = daemon.restore_positions().await.unwrap_err();
        assert!(matches!(
            error,
            DaemonError::Store(robson_store::StoreError::Connection(ref detail))
                if detail == "simulated projection outage"
        ));
        assert!(daemon.store.positions().find_active().await.unwrap().is_empty());
    }

    #[cfg(feature = "postgres")]
    struct OneLegProjectionRecovery(Position);

    #[cfg(feature = "postgres")]
    #[async_trait::async_trait]
    impl robson_store::ProjectionRecovery for OneLegProjectionRecovery {
        async fn find_active_from_projection(
            &self,
            _tenant_id: uuid::Uuid,
        ) -> Result<Vec<robson_domain::Position>, robson_store::StoreError> {
            Ok(vec![self.0.clone()])
        }
    }

    /// ADR-0056 §5: an event log that cannot be read at restart aborts startup
    /// on the exit code that gets retried; it must not read as evidence
    /// against the leg. The pool points at nothing, so this needs no
    /// database. It is ignored only because the postgres-feature pass in CI
    /// runs `--ignored`.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    #[ignore = "Runs in the postgres-feature pass; needs no database"]
    async fn an_event_log_read_failure_aborts_startup_with_a_retryable_exit() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://robson@127.0.0.1:1/unreachable")
            .unwrap();
        let mut config = Config::test();
        config.projection.tenant_id = Some(uuid::Uuid::now_v7());
        let mut position = Position::new(
            uuid::Uuid::now_v7(),
            Symbol::from_pair("BTCUSDT").unwrap(),
            robson_domain::Side::Long,
        );
        position.quantity = robson_domain::Quantity::new(dec!(0.105)).unwrap();
        position.state = PositionState::Active {
            current_price: Price::new(dec!(77500)).unwrap(),
            trailing_stop: Price::new(dec!(76000)).unwrap(),
            favorable_extreme: Price::new(dec!(77500)).unwrap(),
            extreme_at: Utc::now(),
            insurance_stop_id: Some("ins-1".to_string()),
            invalidation_guard_level: None,
            last_emitted_stop: None,
        };
        let daemon = Daemon::new_stub_with_recovery(
            config,
            Some(Arc::new(OneLegProjectionRecovery(position))),
            Some(Arc::new(pool)),
        );

        let error = daemon.restore_positions().await.unwrap_err();

        assert!(matches!(error, DaemonError::EventLog(_)), "{error:?}");
        assert_eq!(crate::error::exit_code_for_daemon_error(&error), 1);
        assert!(daemon.store.positions().find_active().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_daemon_shutdown() {
        // Test that daemon shutdown properly calls position manager shutdown
        let config = Config::test();
        let daemon = Daemon::new_stub(config);

        // Shutdown should complete without errors
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_poll_month_boundary_emits_reset_once_per_month() {
        let daemon = Daemon::new_stub(Config::test());
        {
            let mut last_month_check = daemon.last_month_check.write().await;
            *last_month_check = (2026, 4);
        }

        let first = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 1).single().unwrap();
        assert!(daemon.poll_month_boundary(first).await.unwrap());

        let second = Utc.with_ymd_and_hms(2026, 5, 2, 12, 0, 0).single().unwrap();
        assert!(!daemon.poll_month_boundary(second).await.unwrap());

        let events = daemon.store.events().get_all_events().await.unwrap();
        let month_events: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                robson_domain::Event::MonthBoundaryReset {
                    capital_base,
                    carried_positions_risk,
                    month,
                    year,
                    ..
                } => Some((*capital_base, *carried_positions_risk, *month, *year)),
                _ => None,
            })
            .collect();

        assert_eq!(month_events.len(), 1, "month boundary must emit once per in-process month");
        assert_eq!(month_events[0], (dec!(10000), dec!(0), 5, 2026));
    }

    #[tokio::test]
    async fn test_first_poll_after_startup_always_verifies_month_boundary() {
        // Regression (2026-07 incident): seeding last_month_check with the
        // wall-clock month made a restart landing after a month boundary
        // skip that month's MonthBoundaryReset forever. The sentinel seed
        // must force the first poll to run the boundary check.
        let daemon = Daemon::new_stub(Config::test());

        let now = Utc.with_ymd_and_hms(2026, 7, 2, 8, 29, 4).single().unwrap();
        assert!(daemon.poll_month_boundary(now).await.unwrap());
        assert!(!daemon.poll_month_boundary(now).await.unwrap());
    }

    /// The `MonthBoundaryReset` events in the daemon's store: base, carried
    /// risk, month, year.
    async fn month_resets(
        daemon: &Daemon<StubExchange, MemoryStore>,
    ) -> Vec<(Decimal, Decimal, u32, i32)> {
        let events = daemon.store.events().get_all_events().await.unwrap();
        events
            .iter()
            .filter_map(|event| match event {
                robson_domain::Event::MonthBoundaryReset {
                    capital_base,
                    carried_positions_risk,
                    month,
                    year,
                    ..
                } => Some((*capital_base, *carried_positions_risk, *month, *year)),
                _ => None,
            })
            .collect()
    }

    /// A gauge of the test's own in place of the shared one.
    fn watch_month_boundary_pending(
        daemon: &mut Daemon<StubExchange, MemoryStore>,
    ) -> prometheus::Gauge {
        let pending = prometheus::Gauge::new("test_month_boundary_pending", "test").unwrap();
        daemon.month_boundary_pending = pending.clone();
        pending
    }

    /// ADR-0024 §6: only the operated wallet sets the basis. A boundary whose
    /// wallet read fails appends no reset, with no local estimate in its place;
    /// the month stays pending and the next poll appends the wallet's basis.
    /// The configured capital (10,000) differs from the wallet (8,000), so a
    /// fallback to it would show.
    #[tokio::test]
    async fn a_failed_wallet_read_appends_no_reset_and_the_next_poll_retries() {
        let mut daemon = Daemon::new_stub(Config::test());
        let pending = watch_month_boundary_pending(&mut daemon);
        daemon.exchange.set_futures_balance(dec!(8000));
        let boundary = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 1).single().unwrap();

        daemon.exchange.set_fail_next(true);
        let error = daemon.poll_month_boundary(boundary).await.unwrap_err();

        assert!(matches!(error, DaemonError::Exec(_)), "{error:?}");
        assert!(month_resets(&daemon).await.is_empty());
        assert_eq!(pending.get(), 1.0);

        let retry = boundary + chrono::Duration::seconds(60);
        assert!(daemon.poll_month_boundary(retry).await.unwrap());

        assert_eq!(month_resets(&daemon).await, vec![(dec!(8000), dec!(0), 5, 2026)]);
        assert_eq!(pending.get(), 0.0);
        assert!(!daemon.poll_month_boundary(retry).await.unwrap());
    }

    /// The pending gauge exports 0 from startup, before any poll.
    #[tokio::test]
    async fn the_month_boundary_gauge_starts_at_zero() {
        let mut daemon = Daemon::new_stub(Config::test());
        let pending = watch_month_boundary_pending(&mut daemon);
        pending.set(1.0);
        let stop = StopRequest::default();
        stop.ask();

        daemon.run_until(stop).await.unwrap();

        assert_eq!(pending.get(), 0.0);
    }

    /// ADR-0056 §5: a restart reads the leg evidence back from `event_log`,
    /// since `positions_current` has no column for it (§8: no migration in
    /// step 6). In stream order: timestamps here run against the stream to
    /// show they do not decide, and the first signal has no snapshot. Repeated
    /// short replacements write one residual and stops after it do not clear
    /// it.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "Requires DATABASE_URL to be set"]
    async fn restart_reads_leg_evidence_back_in_stream_order(pool: sqlx::PgPool) {
        let tenant_id = uuid::Uuid::from_u128(0x56601);
        let mut config = Config::test();
        config.projection.tenant_id = Some(tenant_id);
        let daemon = Daemon::new_stub_with_recovery(config, None, Some(Arc::new(pool.clone())));

        let symbol = Symbol::from_pair("BTCUSDT").unwrap();
        let mut position =
            Position::new(uuid::Uuid::now_v7(), symbol.clone(), robson_domain::Side::Long);
        position.quantity = robson_domain::Quantity::new(dec!(0.105)).unwrap();
        position.state = PositionState::Active {
            current_price: Price::new(dec!(77500)).unwrap(),
            trailing_stop: Price::new(dec!(76000)).unwrap(),
            favorable_extreme: Price::new(dec!(77500)).unwrap(),
            extreme_at: Utc::now(),
            insurance_stop_id: Some("ins-3".to_string()),
            invalidation_guard_level: None,
            last_emitted_stop: None,
        };
        let rules = |step: Decimal| {
            robson_domain::SymbolTradingRules::new(
                symbol.clone(),
                dec!(0.10),
                dec!(556.80),
                step,
                step,
                dec!(120),
                dec!(50),
                2,
                3,
            )
            .unwrap()
        };
        let signal = |rules_snapshot| robson_domain::Event::EntrySignalReceived {
            position_id: position.id,
            signal_id: uuid::Uuid::now_v7(),
            entry_price: Price::new(dec!(77500)).unwrap(),
            stop_loss: Price::new(dec!(76000)).unwrap(),
            quantity: robson_domain::Quantity::new(dec!(0.105)).unwrap(),
            initial_executable_stop: None,
            executable_span: None,
            cap_basis_distance: None,
            tick_size: None,
            rules_snapshot,
            timestamp: Utc::now(),
        };
        let residual = |residual_quantity| robson_domain::Event::ResidualInventoryRecorded {
            position_id: position.id,
            order_kind: robson_domain::ReductionKind::Protection,
            requested_quantity: dec!(0.105),
            accepted_quantity: dec!(0.105) - residual_quantity,
            residual_quantity,
            exchange_order_id: None,
            fill_price: None,
            fee: None,
            step_size: Some(dec!(0.01)),
            min_qty: Some(dec!(0.01)),
            timestamp: Utc::now(),
        };
        let placed = |order: &str| robson_domain::Event::InsuranceStopPlaced {
            position_id: position.id,
            order_id: order.to_string(),
            stop_price: Price::new(dec!(76000)).unwrap(),
            timestamp: Utc::now(),
        };
        let stop = |previous: &str, order: &str| robson_domain::Event::InsuranceStopReplaced {
            position_id: position.id,
            previous_order_id: previous.to_string(),
            order_id: order.to_string(),
            stop_price: Price::new(dec!(76000)).unwrap(),
            timestamp: Utc::now(),
        };
        let stream = format!("position:{}", position.id);
        let events = [
            signal(None),
            signal(Some(rules(dec!(0.001)))),
            signal(Some(rules(dec!(0.01)))),
            residual(dec!(0.001)),
            residual(dec!(0.005)),
            placed("ins-1"),
            placed("ins-2"),
            stop("ins-2", "ins-3"),
        ];
        for (index, event) in events.iter().enumerate() {
            let payload = serde_json::to_value(event).unwrap();
            let mut envelope =
                robson_eventlog::Event::new(tenant_id, &stream, event.event_type(), payload);
            // Later in the stream, earlier on the clock.
            envelope.occurred_at -= chrono::Duration::seconds(index as i64 + 1);
            robson_eventlog::append_event(&pool, &stream, None, envelope).await.unwrap();
        }

        daemon.restore_leg_evidence(tenant_id, &mut position).await.unwrap();

        assert_eq!(position.rules_snapshot, Some(rules(dec!(0.001))));
        assert_eq!(position.residual_quantity, Some(dec!(0.005)));
        assert!(!position.residual_unknown);
        assert_eq!(position.superseded_stop_ids, ["ins-2", "ins-1"]);
    }

    /// A residual row that cannot be read blocks admissions without aborting
    /// startup, and nothing later in the stream clears that; rules that cannot
    /// be read stay degraded.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "Requires DATABASE_URL to be set"]
    async fn an_unreadable_residual_row_blocks_admissions_and_unreadable_rules_do_not(
        pool: sqlx::PgPool,
    ) {
        let tenant_id = uuid::Uuid::from_u128(0x56602);
        let mut config = Config::test();
        config.projection.tenant_id = Some(tenant_id);
        let daemon = Daemon::new_stub_with_recovery(config, None, Some(Arc::new(pool.clone())));
        let active = || {
            let mut position = Position::new(
                uuid::Uuid::now_v7(),
                Symbol::from_pair("BTCUSDT").unwrap(),
                robson_domain::Side::Long,
            );
            position.quantity = robson_domain::Quantity::new(dec!(0.105)).unwrap();
            position.state = PositionState::Active {
                current_price: Price::new(dec!(77500)).unwrap(),
                trailing_stop: Price::new(dec!(76000)).unwrap(),
                favorable_extreme: Price::new(dec!(77500)).unwrap(),
                extreme_at: Utc::now(),
                insurance_stop_id: Some("ins-1".to_string()),
                invalidation_guard_level: None,
                last_emitted_stop: None,
            };
            position
        };

        let mut unreadable_rules = active();
        let stream = format!("position:{}", unreadable_rules.id);
        let envelope = robson_eventlog::Event::new(
            tenant_id,
            &stream,
            "entry_signal_received",
            serde_json::json!({ "type": "entry_signal_received", "garbage": true }),
        );
        robson_eventlog::append_event(&pool, &stream, None, envelope).await.unwrap();
        daemon.restore_leg_evidence(tenant_id, &mut unreadable_rules).await.unwrap();
        assert!(!unreadable_rules.has_unresolved_residual());

        let mut unreadable_residual = active();
        let stream = format!("position:{}", unreadable_residual.id);
        let envelope = robson_eventlog::Event::new(
            tenant_id,
            &stream,
            "residual_inventory_recorded",
            serde_json::json!({ "type": "residual_inventory_recorded", "garbage": true }),
        );
        robson_eventlog::append_event(&pool, &stream, None, envelope).await.unwrap();
        daemon.restore_leg_evidence(tenant_id, &mut unreadable_residual).await.unwrap();
        assert!(unreadable_residual.residual_unknown);
        assert_eq!(unreadable_residual.residual_quantity, None);

        let readable = robson_domain::Event::ResidualInventoryRecorded {
            position_id: unreadable_residual.id,
            order_kind: robson_domain::ReductionKind::Protection,
            requested_quantity: dec!(0.105),
            accepted_quantity: dec!(0.1),
            residual_quantity: dec!(0.005),
            exchange_order_id: None,
            fill_price: None,
            fee: None,
            step_size: None,
            min_qty: None,
            timestamp: Utc::now(),
        };
        let envelope = robson_eventlog::Event::new(
            tenant_id,
            &stream,
            readable.event_type(),
            serde_json::to_value(&readable).unwrap(),
        );
        robson_eventlog::append_event(&pool, &stream, None, envelope).await.unwrap();
        let mut reread = active();
        reread.id = unreadable_residual.id;
        daemon.restore_leg_evidence(tenant_id, &mut reread).await.unwrap();
        assert!(reread.residual_unknown);
        assert_eq!(reread.residual_quantity, Some(dec!(0.005)));
    }

    /// ADR-0056 step 7, PR C: a stop heal the last process left outstanding is
    /// rebuilt from the event log, on real rows, in stream order.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "Requires DATABASE_URL to be set"]
    async fn restart_rebuilds_a_stop_heal_from_the_latest_stop_event(pool: sqlx::PgPool) {
        use robson_domain::Event;
        let tenant_id = uuid::Uuid::from_u128(0x56603);
        let mut config = Config::test();
        config.projection.tenant_id = Some(tenant_id);
        let daemon = Daemon::new_stub_with_recovery(config, None, Some(Arc::new(pool.clone())));
        let price = || Price::new(dec!(76000)).unwrap();
        let failed = |position_id| Event::InsuranceStopFailed {
            position_id,
            stop_price: Price::zero(),
            error: "order gateway unavailable".to_string(),
            timestamp: Utc::now(),
        };
        let placed = |position_id| Event::InsuranceStopPlaced {
            position_id,
            order_id: "ins-2".to_string(),
            stop_price: price(),
            timestamp: Utc::now(),
        };
        let replaced = |position_id| Event::InsuranceStopReplaced {
            position_id,
            previous_order_id: "ins-1".to_string(),
            order_id: "ins-2".to_string(),
            stop_price: price(),
            timestamp: Utc::now(),
        };
        let cancelled = |position_id| Event::InsuranceStopCancelled {
            position_id,
            order_id: "ins-1".to_string(),
            timestamp: Utc::now(),
        };
        let unrelated = |position_id| Event::ResidualInventoryRecorded {
            position_id,
            order_kind: robson_domain::ReductionKind::Protection,
            requested_quantity: dec!(0.105),
            accepted_quantity: dec!(0.1),
            residual_quantity: dec!(0.005),
            exchange_order_id: None,
            fill_price: None,
            fee: None,
            step_size: None,
            min_qty: None,
            timestamp: Utc::now(),
        };
        let active = PositionState::Active {
            current_price: Price::new(dec!(77500)).unwrap(),
            trailing_stop: price(),
            favorable_extreme: Price::new(dec!(77500)).unwrap(),
            extreme_at: Utc::now(),
            insurance_stop_id: Some("ins-1".to_string()),
            invalidation_guard_level: None,
            last_emitted_stop: None,
        };
        let exiting = PositionState::Exiting {
            exit_order_id: uuid::Uuid::now_v7(),
            exit_reason: robson_domain::ExitReason::TrailingStop,
        };
        let id = uuid::Uuid::nil();
        let cases: Vec<(&str, PositionState, Vec<Event>, bool)> = vec![
            ("latest is failed", active.clone(), vec![placed(id), failed(id)], true),
            (
                "a later event of another kind changes nothing",
                active.clone(),
                vec![placed(id), failed(id), unrelated(id)],
                true,
            ),
            ("failed then placed", active.clone(), vec![failed(id), placed(id)], false),
            ("failed then replaced", active.clone(), vec![failed(id), replaced(id)], false),
            ("failed then cancelled", active.clone(), vec![failed(id), cancelled(id)], false),
            ("no stop event at all", active.clone(), vec![unrelated(id)], false),
            ("not Active", exiting, vec![placed(id), failed(id)], false),
        ];

        for (name, state, events, expected) in cases {
            let mut position = Position::new(
                uuid::Uuid::now_v7(),
                Symbol::from_pair("BTCUSDT").unwrap(),
                robson_domain::Side::Long,
            );
            position.quantity = robson_domain::Quantity::new(dec!(0.105)).unwrap();
            position.state = state;
            let stream = format!("position:{}", position.id);
            for event in events {
                let mut payload = serde_json::to_value(&event).unwrap();
                payload["position_id"] = serde_json::json!(position.id);
                let envelope =
                    robson_eventlog::Event::new(tenant_id, &stream, event.event_type(), payload);
                robson_eventlog::append_event(&pool, &stream, None, envelope).await.unwrap();
            }

            daemon.restore_leg_evidence(tenant_id, &mut position).await.unwrap();

            let manager = daemon.position_manager.read().await;
            assert_eq!(
                manager.stop_heal_deadline_for_test(position.id).await.is_some(),
                expected,
                "{name}"
            );
        }
    }

    /// The whole restore path: a leg recovered from the projection with a
    /// failure as its latest stop event comes out with its heal scheduled.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "Requires DATABASE_URL to be set"]
    async fn restore_positions_schedules_the_heal_a_failed_stop_left(pool: sqlx::PgPool) {
        let tenant_id = uuid::Uuid::from_u128(0x56604);
        let mut config = Config::test();
        config.projection.tenant_id = Some(tenant_id);
        let mut position = Position::new(
            uuid::Uuid::now_v7(),
            Symbol::from_pair("BTCUSDT").unwrap(),
            robson_domain::Side::Long,
        );
        position.quantity = robson_domain::Quantity::new(dec!(0.105)).unwrap();
        position.state = PositionState::Active {
            current_price: Price::new(dec!(77500)).unwrap(),
            trailing_stop: Price::new(dec!(76000)).unwrap(),
            favorable_extreme: Price::new(dec!(77500)).unwrap(),
            extreme_at: Utc::now(),
            insurance_stop_id: Some("ins-1".to_string()),
            invalidation_guard_level: None,
            last_emitted_stop: None,
        };
        let id = position.id;
        let stream = format!("position:{id}");
        let event = robson_domain::Event::InsuranceStopFailed {
            position_id: id,
            stop_price: Price::zero(),
            error: "order gateway unavailable".to_string(),
            timestamp: Utc::now(),
        };
        let envelope = robson_eventlog::Event::new(
            tenant_id,
            &stream,
            event.event_type(),
            serde_json::to_value(&event).unwrap(),
        );
        robson_eventlog::append_event(&pool, &stream, None, envelope).await.unwrap();
        let daemon = Daemon::new_stub_with_recovery(
            config,
            Some(Arc::new(OneLegProjectionRecovery(position))),
            Some(Arc::new(pool.clone())),
        );

        daemon.restore_positions().await.unwrap();

        let manager = daemon.position_manager.read().await;
        assert!(manager.stop_heal_deadline_for_test(id).await.is_some());
        assert_eq!(daemon.store.positions().find_active().await.unwrap().len(), 1);
    }

    /// The daemon itself starts the ADR-0051 §1 alarm: a zero basis on an idle
    /// system raises the exported metric with nothing else asking.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "Requires DATABASE_URL to be set"]
    async fn the_daemon_raises_the_budget_basis_alarm_on_its_own(pool: sqlx::PgPool) {
        let now = Utc::now();
        sqlx::query(
            r#"
            INSERT INTO monthly_state (
                year, month, capital_base, month_peak_net, boundary_reset_at, created_at
            )
            VALUES ($1, $2, 0, 0, $3, $3)
            ON CONFLICT (year, month) DO UPDATE SET
                capital_base = 0,
                boundary_reset_at = EXCLUDED.boundary_reset_at
            "#,
        )
        .bind(now.year() as i16)
        .bind(now.month() as i16)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();

        let mut config = Config::test();
        config.projection.tenant_id = Some(uuid::Uuid::from_u128(0x13203));
        let daemon = Daemon::new_stub_with_recovery(config, None, Some(Arc::new(pool)));

        let shutdown = StopRequest::default();
        let raised = async {
            let mut raised = false;
            for _ in 0..1000 {
                if crate::metrics::MONTHLY_BUDGET_BASIS_INVALID.get() == 1.0 {
                    raised = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            shutdown.ask();
            raised
        };

        let (result, raised) = tokio::join!(daemon.run_until(shutdown.clone()), raised);

        assert!(raised, "the alarm must rise with no traffic");
        result.unwrap();
    }

    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "Requires DATABASE_URL to be set"]
    async fn test_month_boundary_row_without_reset_evidence_does_not_block(pool: sqlx::PgPool) {
        let now = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 1).single().unwrap();

        // Mirrors refresh_month_peak_net_from_snapshot: the row exists, but no
        // MonthBoundaryReset event has supplied durable reset evidence yet.
        sqlx::query(
            r#"
            INSERT INTO monthly_state (year, month, capital_base, month_peak_net, created_at)
            VALUES ($1, $2, $3, $4, $5)
            ON CONFLICT (year, month) DO UPDATE SET
                month_peak_net = GREATEST(monthly_state.month_peak_net, EXCLUDED.month_peak_net)
            "#,
        )
        .bind(now.year() as i16)
        .bind(now.month() as i16)
        .bind(dec!(10000))
        .bind(dec!(250))
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();

        let before: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
            "SELECT boundary_reset_at FROM monthly_state WHERE year = $1 AND month = $2",
        )
        .bind(now.year() as i16)
        .bind(now.month() as i16)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(before.is_none());

        let tenant_id = uuid::Uuid::from_u128(0x13201);
        let mut config = Config::test();
        config.projection.tenant_id = Some(tenant_id);
        let daemon = Daemon::new_stub_with_recovery(config, None, Some(Arc::new(pool.clone())));

        daemon.handle_month_boundary(now).await.unwrap();

        let after: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
            "SELECT boundary_reset_at FROM monthly_state WHERE year = $1 AND month = $2",
        )
        .bind(now.year() as i16)
        .bind(now.month() as i16)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(after, Some(now));

        let event_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM event_log WHERE tenant_id = $1 AND event_type = 'month_boundary_reset'",
        )
        .bind(tenant_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(event_count, 1);
    }

    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "Requires DATABASE_URL to be set"]
    async fn test_month_boundary_row_with_reset_evidence_blocks_duplicate(pool: sqlx::PgPool) {
        let reset_at = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 1).single().unwrap();
        sqlx::query(
            r#"
            INSERT INTO monthly_state (
                year, month, capital_base, month_peak_net, boundary_reset_at, created_at
            )
            VALUES ($1, $2, $3, 0, $4, $4)
            "#,
        )
        .bind(reset_at.year() as i16)
        .bind(reset_at.month() as i16)
        .bind(dec!(10000))
        .bind(reset_at)
        .execute(&pool)
        .await
        .unwrap();

        let tenant_id = uuid::Uuid::from_u128(0x13202);
        let mut config = Config::test();
        config.projection.tenant_id = Some(tenant_id);
        let daemon = Daemon::new_stub_with_recovery(config, None, Some(Arc::new(pool.clone())));
        let retry = Utc.with_ymd_and_hms(2026, 5, 2, 0, 0, 1).single().unwrap();

        daemon.handle_month_boundary(retry).await.unwrap();

        let event_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM event_log WHERE tenant_id = $1 AND event_type = 'month_boundary_reset'",
        )
        .bind(tenant_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(event_count, 0);

        let persisted_reset_at: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
            "SELECT boundary_reset_at FROM monthly_state WHERE year = $1 AND month = $2",
        )
        .bind(reset_at.year() as i16)
        .bind(reset_at.month() as i16)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(persisted_reset_at, Some(reset_at));
    }

    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "Requires DATABASE_URL to be set"]
    async fn test_month_boundary_runs_on_a_fresh_database(pool: sqlx::PgPool) {
        let tenant_id = uuid::Uuid::from_u128(0x13203);
        let mut config = Config::test();
        config.projection.tenant_id = Some(tenant_id);
        let daemon = Daemon::new_stub_with_recovery(config, None, Some(Arc::new(pool.clone())));
        let now = Utc::now();

        daemon.handle_month_boundary(now).await.unwrap();

        let event_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM event_log WHERE tenant_id = $1 AND event_type = 'month_boundary_reset'",
        )
        .bind(tenant_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(event_count, 1);

        // Same parameter types as the production reads of this table: SQLx
        // caches the prepared statement per connection.
        let capital_base: Decimal = sqlx::query_scalar(
            "SELECT capital_base FROM monthly_state WHERE year = $1 AND month = $2",
        )
        .bind(now.year())
        .bind(now.month() as i16)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(capital_base > Decimal::ZERO, "capital_base = {capital_base}");
    }

    #[cfg(feature = "postgres")]
    async fn month_reset_events(pool: &sqlx::PgPool, tenant_id: uuid::Uuid) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM event_log WHERE tenant_id = $1 AND event_type = 'month_boundary_reset'",
        )
        .bind(tenant_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// The month's row as the reset leaves it: base and reset time. Text of its
    /// own, so no production statement is cached with other parameter types.
    #[cfg(feature = "postgres")]
    async fn month_row(
        pool: &sqlx::PgPool,
        at: chrono::DateTime<Utc>,
    ) -> Option<(Decimal, Option<chrono::DateTime<Utc>>)> {
        sqlx::query_as(
            "SELECT capital_base, boundary_reset_at FROM monthly_state \
             WHERE year = $1 AND month = $2 /* test */",
        )
        .bind(at.year() as i16)
        .bind(at.month() as i16)
        .fetch_optional(pool)
        .await
        .unwrap()
    }

    /// On PostgreSQL: a boundary whose wallet read fails leaves nothing in
    /// `event_log` or `monthly_state`, so the month is not marked as reset, and
    /// the next poll persists the wallet's basis.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "Requires DATABASE_URL to be set"]
    async fn a_failed_wallet_read_at_the_boundary_persists_no_reset(pool: sqlx::PgPool) {
        let tenant_id = uuid::Uuid::from_u128(0x13205);
        let mut config = Config::test();
        config.projection.tenant_id = Some(tenant_id);
        let mut daemon = Daemon::new_stub_with_recovery(config, None, Some(Arc::new(pool.clone())));
        let pending = watch_month_boundary_pending(&mut daemon);
        daemon.exchange.set_futures_balance(dec!(8000));
        let boundary = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 1).single().unwrap();

        daemon.exchange.set_fail_next(true);
        let error = daemon.poll_month_boundary(boundary).await.unwrap_err();

        assert!(matches!(error, DaemonError::Exec(_)), "{error:?}");
        assert_eq!(month_reset_events(&pool, tenant_id).await, 0);
        assert_eq!(month_row(&pool, boundary).await, None);
        assert_eq!(pending.get(), 1.0);

        let retry = boundary + chrono::Duration::seconds(60);
        assert!(daemon.poll_month_boundary(retry).await.unwrap());

        assert_eq!(month_reset_events(&pool, tenant_id).await, 1);
        assert_eq!(month_row(&pool, boundary).await, Some((dec!(8000), Some(retry))));
        assert_eq!(pending.get(), 0.0);
    }

    /// An Armed leg in the in-memory book, to be reserved at the boundary.
    #[cfg(feature = "postgres")]
    async fn save_armed(daemon: &Daemon<StubExchange, MemoryStore>) {
        let mut armed =
            Position::new(uuid::Uuid::now_v7(), Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        armed.state = PositionState::Armed;
        daemon.store.positions().save(&armed).await.unwrap();
    }

    /// The previous month's base cannot be read (a NaN, which no `Decimal`
    /// holds), so Armed risk is unknown: the boundary appends no reset rather
    /// than count it as zero. Once the row reads, the next poll appends it,
    /// reserving 1% of that recorded base (9,000), not of the configured
    /// capital (10,000), for the Armed leg.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "Requires DATABASE_URL to be set"]
    async fn a_failed_previous_month_read_at_the_boundary_persists_no_reset(pool: sqlx::PgPool) {
        let previous = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 1).single().unwrap();
        sqlx::query(
            "INSERT INTO monthly_state (year, month, capital_base, boundary_reset_at, created_at) \
             VALUES ($1, $2, 'NaN', $3, $3)",
        )
        .bind(previous.year() as i16)
        .bind(previous.month() as i16)
        .bind(previous)
        .execute(&pool)
        .await
        .unwrap();
        let tenant_id = uuid::Uuid::from_u128(0x13206);
        let mut config = Config::test();
        config.projection.tenant_id = Some(tenant_id);
        let mut daemon = Daemon::new_stub_with_recovery(config, None, Some(Arc::new(pool.clone())));
        let pending = watch_month_boundary_pending(&mut daemon);
        save_armed(&daemon).await;
        let boundary = Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 1).single().unwrap();

        let error = daemon.poll_month_boundary(boundary).await.unwrap_err();

        assert!(matches!(error, DaemonError::Database(_)), "{error:?}");
        assert_eq!(month_reset_events(&pool, tenant_id).await, 0);
        assert_eq!(month_row(&pool, boundary).await, None);
        assert_eq!(pending.get(), 1.0);

        sqlx::query("UPDATE monthly_state SET capital_base = 9000 WHERE year = $1 AND month = $2")
            .bind(previous.year() as i16)
            .bind(previous.month() as i16)
            .execute(&pool)
            .await
            .unwrap();
        let retry = boundary + chrono::Duration::seconds(60);
        assert!(daemon.poll_month_boundary(retry).await.unwrap());

        assert_eq!(month_reset_events(&pool, tenant_id).await, 1);
        assert_eq!(month_row(&pool, boundary).await, Some((dec!(9910), Some(retry))));
        assert_eq!(month_resets(&daemon).await, vec![(dec!(9910), dec!(90), 6, 2026)]);
        assert_eq!(pending.get(), 0.0);
    }

    /// With an Armed leg, a previous month with no recorded base, no row or a
    /// row no reset stamped, defers the reset instead of reserving 1% of the
    /// configured capital. Once a reset-stamped base is on record, it lands.
    /// With nothing Armed, the fresh-database test above shows a missing
    /// previous month needs nothing.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "Requires DATABASE_URL to be set"]
    async fn an_armed_leg_without_a_recorded_previous_base_defers_the_reset(pool: sqlx::PgPool) {
        let tenant_id = uuid::Uuid::from_u128(0x13207);
        let mut config = Config::test();
        config.projection.tenant_id = Some(tenant_id);
        let mut daemon = Daemon::new_stub_with_recovery(config, None, Some(Arc::new(pool.clone())));
        let pending = watch_month_boundary_pending(&mut daemon);
        save_armed(&daemon).await;
        let previous = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 1).single().unwrap();
        let boundary = Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 1).single().unwrap();

        let missing = daemon.poll_month_boundary(boundary).await.unwrap_err();
        assert!(matches!(missing, DaemonError::MonthBoundaryDeferred { .. }), "{missing:?}");

        sqlx::query(
            "INSERT INTO monthly_state (year, month, capital_base, created_at) \
             VALUES ($1, $2, 9000, $3)",
        )
        .bind(previous.year() as i16)
        .bind(previous.month() as i16)
        .bind(previous)
        .execute(&pool)
        .await
        .unwrap();
        let unstamped = daemon.poll_month_boundary(boundary).await.unwrap_err();
        assert!(matches!(unstamped, DaemonError::MonthBoundaryDeferred { .. }), "{unstamped:?}");
        assert_eq!(month_reset_events(&pool, tenant_id).await, 0);
        assert_eq!(month_row(&pool, boundary).await, None);
        assert_eq!(pending.get(), 1.0);

        sqlx::query(
            "UPDATE monthly_state SET boundary_reset_at = created_at \
             WHERE year = $1 AND month = $2",
        )
        .bind(previous.year() as i16)
        .bind(previous.month() as i16)
        .execute(&pool)
        .await
        .unwrap();
        assert!(daemon.poll_month_boundary(boundary).await.unwrap());

        assert_eq!(month_row(&pool, boundary).await, Some((dec!(9910), Some(boundary))));
        assert_eq!(pending.get(), 0.0);
    }

    /// Before the first poll of a month with no landed reset, the daemon's own
    /// manager refuses entries; the poll lands the reset and they reopen. The
    /// guard reads `monthly_state`, not the pending gauge.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "Requires DATABASE_URL to be set"]
    async fn admissions_reopen_once_the_boundary_poll_lands_the_reset(pool: sqlx::PgPool) {
        let tenant_id = uuid::Uuid::from_u128(0x13208);
        let mut config = Config::test();
        config.projection.tenant_id = Some(tenant_id);
        let mut daemon = Daemon::new_stub_with_recovery(config, None, Some(Arc::new(pool.clone())));
        let pending = watch_month_boundary_pending(&mut daemon);
        daemon.exchange.set_futures_balance(dec!(8000));
        let now = Utc::now();
        let manager = Arc::clone(&daemon.position_manager);

        let before = manager.read().await.admission_capital_base(now).await;
        assert!(matches!(before, Err(DaemonError::AdmissionsClosed { .. })), "{before:?}");
        assert!(
            manager
                .read()
                .await
                .canonical_budget_snapshot(now)
                .await
                .unwrap()
                .capital_base_invalid
        );
        assert_eq!(pending.get(), 0.0, "the gauge is not what refuses");

        assert!(daemon.poll_month_boundary(now).await.unwrap());

        let snapshot = manager.read().await.canonical_budget_snapshot(now).await.unwrap();
        assert!(!snapshot.capital_base_invalid);
        assert_eq!(snapshot.capital_base, dec!(8000));
        assert_eq!(manager.read().await.admission_capital_base(now).await.unwrap(), dec!(8000));
    }

    #[tokio::test]
    async fn test_month_boundary_includes_armed_risk_in_carried_risk() {
        let daemon = Daemon::new_stub(Config::test());
        {
            let manager = daemon.position_manager.read().await;
            manager
                .arm_position(
                    Symbol::from_pair("BTCUSDT").unwrap(),
                    Side::Long,
                    RiskConfig::new(dec!(10000)).unwrap(),
                    None,
                    uuid::Uuid::now_v7(),
                )
                .await
                .unwrap();
        }

        let now = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 1).single().unwrap();
        daemon.handle_month_boundary(now).await.unwrap();

        let events = daemon.store.events().get_all_events().await.unwrap();
        let month_event = events
            .iter()
            .find_map(|event| match event {
                robson_domain::Event::MonthBoundaryReset {
                    capital_base,
                    carried_positions_risk,
                    month,
                    year,
                    ..
                } => Some((*capital_base, *carried_positions_risk, *month, *year)),
                _ => None,
            })
            .expect("month boundary event must be emitted");

        assert_eq!(month_event, (dec!(9900), dec!(100), 5, 2026));
    }

    #[test]
    fn test_calculate_carried_risk_uses_effective_stop_by_state() {
        let account_id = uuid::Uuid::now_v7();
        let now = Utc::now();

        let mut active =
            Position::new(account_id, Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        active.entry_price = Some(Price::new(dec!(100)).unwrap());
        active.quantity = Quantity::new(dec!(2)).unwrap();
        active.state = PositionState::Active {
            current_price: Price::new(dec!(110)).unwrap(),
            trailing_stop: Price::new(dec!(95)).unwrap(),
            favorable_extreme: Price::new(dec!(110)).unwrap(),
            extreme_at: now,
            insurance_stop_id: None,
            invalidation_guard_level: None,
            last_emitted_stop: None,
        };

        let mut entering =
            Position::new(account_id, Symbol::from_pair("ETHUSDT").unwrap(), Side::Long);
        entering.quantity = Quantity::new(dec!(3)).unwrap();
        entering.tech_stop_distance = Some(TechnicalStopDistance::from_entry_and_stop(
            Price::new(dec!(100)).unwrap(),
            Price::new(dec!(90)).unwrap(),
        ));
        entering.state = PositionState::Entering {
            entry_order_id: uuid::Uuid::now_v7(),
            expected_entry: Price::new(dec!(100)).unwrap(),
            signal_id: uuid::Uuid::now_v7(),
        };

        let carried_risk =
            Daemon::<StubExchange, MemoryStore>::calculate_carried_risk(&[active, entering]);

        assert_eq!(carried_risk, dec!(40));
    }

    #[cfg(feature = "postgres")]
    fn ts(hour: u32, minute: u32, second: u32) -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 4, 5, hour, minute, second).single().unwrap()
    }

    #[cfg(feature = "postgres")]
    fn awaiting_approval_query(
        query_id: uuid::Uuid,
        position_id: uuid::Uuid,
        started_at: chrono::DateTime<Utc>,
    ) -> ExecutionQuery {
        use robson_domain::{Price, Side, Symbol};

        let mut query = ExecutionQuery::new(
            QueryKind::ProcessSignal {
                signal_id: uuid::Uuid::from_u128(0xB1),
                symbol: Symbol::from_pair("BTCUSDT").unwrap(),
                side: Side::Long,
                entry_price: Price::new(dec!(95000)).unwrap(),
                stop_loss: Price::new(dec!(85500)).unwrap(),
            },
            ActorKind::Detector,
        );
        query.id = query_id;
        query.position_id = Some(position_id);
        query.started_at = started_at;
        query.transition(crate::query::QueryState::Processing).unwrap();
        query.transition(crate::query::QueryState::RiskChecked).unwrap();
        query.await_approval("manual approval".to_string(), 300).unwrap();
        query.approval.as_mut().unwrap().expires_at = ts(10, 5, 0);
        query
    }

    #[cfg(feature = "postgres")]
    async fn append_query_snapshot(
        pool: &sqlx::PgPool,
        tenant_id: uuid::Uuid,
        stream_key: &str,
        query: &ExecutionQuery,
        transition_cause: &str,
        occurred_at: chrono::DateTime<Utc>,
    ) {
        let payload = QueryStateChangedEvent::from_query(query, transition_cause);
        let mut event = Event::new(
            tenant_id,
            stream_key,
            QUERY_STATE_CHANGED_EVENT_TYPE,
            serde_json::to_value(payload).unwrap(),
        )
        .with_actor(ActorType::Daemon, Some("daemon-restart-test".to_string()));
        event.occurred_at = occurred_at;

        let event_id = append_event(pool, stream_key, None, event).await.unwrap();
        let envelope: robson_eventlog::EventEnvelope =
            sqlx::query_as("SELECT * FROM event_log WHERE event_id = $1")
                .bind(event_id)
                .fetch_one(pool)
                .await
                .unwrap();
        apply_event_to_projections(pool, &envelope).await.unwrap();
    }

    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "Requires DATABASE_URL to be set"]
    async fn test_restart_invalidates_awaiting_approval_queries(pool: sqlx::PgPool) {
        let tenant_id = uuid::Uuid::from_u128(0x200);
        let stream_key = "robson:daemon:phase4:restart";
        let query_id = uuid::Uuid::from_u128(0x201);
        let position_id = uuid::Uuid::from_u128(0x202);

        let awaiting_query = awaiting_approval_query(query_id, position_id, ts(10, 0, 0));
        append_query_snapshot(
            &pool,
            tenant_id,
            stream_key,
            &awaiting_query,
            "awaiting_approval",
            ts(10, 0, 1),
        )
        .await;

        let mut config = Config::test();
        config.projection.tenant_id = Some(tenant_id);
        config.projection.stream_key = stream_key.to_string();

        let daemon = Daemon::new_stub_with_recovery(config, None, Some(Arc::new(pool.clone())));
        daemon.invalidate_restart_pending_queries().await.unwrap();
        daemon.invalidate_restart_pending_queries().await.unwrap();

        let events = query_events(
            &pool,
            QueryOptions::new(tenant_id)
                .stream(stream_key)
                .event_type(QUERY_STATE_CHANGED_EVENT_TYPE),
        )
        .await
        .unwrap();

        assert_eq!(events.len(), 2, "restart invalidation must be idempotent");

        let last_payload: QueryStateChangedEvent =
            serde_json::from_value(events.last().unwrap().payload.clone()).unwrap();
        assert_eq!(last_payload.query_id, query_id);
        assert_eq!(last_payload.state, "Expired");
        assert_eq!(last_payload.transition_cause, "restart_invalidated");

        apply_event_to_projections(&pool, events.last().unwrap()).await.unwrap();

        let projected_state: String = sqlx::query_scalar(
            r#"
            SELECT state
            FROM queries_current
            WHERE query_id = $1
            "#,
        )
        .bind(query_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(projected_state, "Expired");
    }

    // -------------------------------------------------------------------------
    // TD-2026-05-05-001 Slice 5A — Startup stale-active gate tests
    // -------------------------------------------------------------------------

    // ---- Operation permits and the stop (ADR-0056 step 7, PR S) --------

    /// Every venue mutation the stub saw ran under `kind`, the one permit held,
    /// in one internal slot.
    fn assert_every_mutation_under(exchange: &StubExchange, kind: OperationKind) {
        let mutations = exchange.mutations();
        assert!(!mutations.is_empty(), "the operation reached the venue");
        for mutation in mutations {
            assert_eq!(mutation.permit, Some(kind), "{mutation:?}");
            let gate = mutation.gate.expect("the daemon's stub passes the gate");
            assert_eq!((gate.permits, gate.internal, gate.unpermitted), (1, 1, 0), "{mutation:?}");
        }
    }

    /// One main-loop event runs under the main loop's permit, the entry it
    /// makes and that entry's stop included; once Closing has begun, a new
    /// event is not handled at all.
    #[tokio::test]
    async fn a_main_loop_event_runs_under_the_main_loop_permit() {
        use robson_domain::{DetectorSignal, Symbol};
        use rust_decimal_macros::dec;

        let daemon = Daemon::new_stub_with_capital(Config::test(), dec!(10000)).unwrap();
        let arm = || async {
            daemon
                .position_manager
                .read()
                .await
                .arm_position(
                    Symbol::from_pair("BTCUSDT").unwrap(),
                    Side::Long,
                    RiskConfig::new(dec!(10000)).unwrap(),
                    Some(TechnicalStopDistance::from_entry_and_stop(
                        Price::new(dec!(100)).unwrap(),
                        Price::new(dec!(90)).unwrap(),
                    )),
                    uuid::Uuid::now_v7(),
                )
                .await
                .unwrap()
        };
        let signal = |position: &robson_domain::Position| {
            DaemonEvent::DetectorSignal(DetectorSignal {
                signal_id: uuid::Uuid::now_v7(),
                position_id: position.id,
                symbol: position.symbol.clone(),
                side: Side::Long,
                entry_price: Price::new(dec!(95000)).unwrap(),
                stop_loss: Price::new(dec!(86000)).unwrap(),
                technical_stop_analysis: None,
                timestamp: Utc::now(),
            })
        };

        let first = arm().await;
        daemon.handle_event_permitted(&daemon.order_journal, signal(&first)).await;
        let what: Vec<_> = daemon.exchange.mutations().iter().map(|m| m.what).collect();
        assert!(what.contains(&"POST /fapi/v1/order"), "the entry: {what:?}");
        assert!(what.contains(&"POST /fapi/v1/algoOrder"), "its stop: {what:?}");
        assert_every_mutation_under(&daemon.exchange, OperationKind::MainLoop);

        let second = arm().await;
        daemon.order_journal.gate().begin_closing();
        let sent = daemon.exchange.mutations().len();
        daemon.handle_event_permitted(&daemon.order_journal, signal(&second)).await;
        assert_eq!(daemon.exchange.mutations().len(), sent);
        let second = daemon.store.positions().find_by_id(second.id).await.unwrap().unwrap();
        assert!(matches!(second.state, PositionState::Armed), "{:?}", second.state);
        assert_eq!(daemon.order_journal.gate().snapshot().permits, 0);
    }

    /// A main-loop event that never finishes holds its permit past the stop's
    /// deadline: the daemon does not wait for it. The stop ends unclean at the
    /// deadline, and the daemon returns then, dropping the event, aborted.
    #[tokio::test]
    async fn a_stuck_main_loop_event_does_not_hold_the_daemon_past_the_stop_deadline() {
        use robson_domain::{DetectorSignal, Symbol};
        use rust_decimal_macros::dec;

        let timings = StopTimings {
            drain_limit: Duration::from_millis(200),
            deadline: Duration::from_millis(600),
        };
        let daemon = Daemon::new_stub_with_capital(Config::test(), dec!(10000))
            .unwrap()
            .with_stop_timings(timings);
        let (exchange, event_bus, journal) = (
            Arc::clone(&daemon.exchange),
            Arc::clone(&daemon.event_bus),
            Arc::clone(&daemon.order_journal),
        );
        let venue = Arc::clone(&exchange);
        let position = daemon
            .position_manager
            .read()
            .await
            .arm_position(
                Symbol::from_pair("BTCUSDT").unwrap(),
                Side::Long,
                RiskConfig::new(dec!(10000)).unwrap(),
                Some(TechnicalStopDistance::from_entry_and_stop(
                    Price::new(dec!(100)).unwrap(),
                    Price::new(dec!(90)).unwrap(),
                )),
                uuid::Uuid::now_v7(),
            )
            .await
            .unwrap();
        let _held = exchange.hold_next_mutation();
        let stop = StopRequest::default();
        let asking = {
            let stop = stop.clone();
            async move {
                let signal = DaemonEvent::DetectorSignal(DetectorSignal {
                    signal_id: uuid::Uuid::now_v7(),
                    position_id: position.id,
                    symbol: position.symbol.clone(),
                    side: Side::Long,
                    entry_price: Price::new(dec!(95000)).unwrap(),
                    stop_loss: Price::new(dec!(86000)).unwrap(),
                    technical_stop_analysis: None,
                    timestamp: Utc::now(),
                });
                // Sent until the main loop, once listening, takes it: its entry
                // reaches the venue and is held there, with the main loop's
                // permit. The detector listens too, and ignores it.
                while venue.mutations().is_empty() {
                    event_bus.send(signal.clone());
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                stop.ask();
                // When the stop was asked for, by its own clock: the deadline
                // runs from there. A reading taken here, after the ask, is
                // late by however long this thread was descheduled between.
                stop.asked().await
            }
        };
        let running = async { tokio::join!(Box::pin(daemon.run_until(stop.clone())), asking) };
        let (result, asked) = tokio::time::timeout(Duration::from_secs(20), running)
            .await
            .expect("the daemon returns once the stop has its result");
        result.unwrap();
        let took = asked.elapsed();
        assert!(took >= timings.deadline && took < Duration::from_secs(3), "{took:?}");
        assert_eq!(exchange.mutations().len(), 1, "the entry's first request was the one held");
        assert_eq!(journal.gate().snapshot().aborted, 1, "dropped at the deadline");
    }

    /// A startup still holding its permit at the stop's deadline is not waited
    /// for either: the stop ends unclean, and the daemon returns then, the
    /// startup dropped, aborted.
    #[tokio::test]
    async fn a_stuck_startup_does_not_hold_the_daemon_past_the_stop_deadline() {
        use rust_decimal_macros::dec;

        let timings = StopTimings {
            drain_limit: Duration::from_millis(200),
            deadline: Duration::from_millis(600),
        };
        let daemon = Daemon::new_stub(Config::test()).with_stop_timings(timings);
        let (exchange, journal) = (Arc::clone(&daemon.exchange), Arc::clone(&daemon.order_journal));
        // An untracked position: the startup scan closes it, and the close is
        // held at the venue, under the startup permit.
        exchange.set_open_position(
            Symbol::from_pair("BTCUSDT").unwrap(),
            Side::Long,
            Quantity::new(dec!(0.01)).unwrap(),
            Price::new(dec!(95000)).unwrap(),
        );
        let _held = exchange.hold_next_mutation();
        let stop = StopRequest::default();
        let asking = {
            let (stop, venue) = (stop.clone(), Arc::clone(&exchange));
            async move {
                while venue.mutations().is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                stop.ask();
                // When the stop was asked for, by its own clock: the deadline
                // runs from there. A reading taken here, after the ask, is
                // late by however long this thread was descheduled between.
                stop.asked().await
            }
        };
        let running = async { tokio::join!(Box::pin(daemon.run_until(stop.clone())), asking) };
        let (result, asked) = tokio::time::timeout(Duration::from_secs(20), running)
            .await
            .expect("the daemon returns once the stop has its result");
        result.unwrap();
        let took = asked.elapsed();
        assert!(took >= timings.deadline && took < Duration::from_secs(3), "{took:?}");
        assert_eq!(exchange.mutations().len(), 1, "the startup's close was the one held");
        assert_eq!(journal.gate().snapshot().aborted, 1, "dropped at the deadline");
    }

    /// The startup phase holds the startup slot's one permit, and the startup
    /// scan's close of an untracked position runs under it, not under a
    /// reconciliation permit of its own.
    #[tokio::test]
    async fn the_startup_scan_runs_under_the_startup_permit() {
        use rust_decimal_macros::dec;

        let daemon = Daemon::new_stub(Config::test());
        let (exchange, journal) = (Arc::clone(&daemon.exchange), Arc::clone(&daemon.order_journal));
        exchange.set_open_position(
            Symbol::from_pair("BTCUSDT").unwrap(),
            Side::Long,
            Quantity::new(dec!(0.01)).unwrap(),
            Price::new(dec!(95000)).unwrap(),
        );

        let result = daemon.run_until(StopRequest::default()).await;

        assert!(
            matches!(result, Err(DaemonError::Config(ref error)) if error.contains("UNTRACKED")),
            "{result:?}"
        );
        assert_every_mutation_under(&exchange, OperationKind::Startup);
        let gate = journal.gate().snapshot();
        assert_eq!((gate.permits, gate.aborted), (0, 0));
    }

    /// A predecessor that stopped clean at version 2, so the next start of
    /// `tenant` is clean and opens no incident (ADR-0056 step 7, PR F).
    #[cfg(feature = "postgres")]
    async fn seed_clean_predecessor(pool: &sqlx::PgPool, tenant: uuid::Uuid) {
        sqlx::query(
            "INSERT INTO process_epochs (epoch_id, tenant_id, binary_version, clean_stop_at, \
                 marker_version) VALUES ($1, $2, 'test-seed', NOW(), 2)",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(tenant)
        .execute(pool)
        .await
        .unwrap();
    }

    /// The two-phase stop through the daemon itself: its epoch lands at
    /// start, a clean stop marks it at version 2 and returns, and a stop after
    /// an aborted permit leaves its epoch unmarked.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_daemon_stop_marks_its_epoch_only_when_clean(pool: sqlx::PgPool) {
        let tenant = uuid::Uuid::now_v7();
        seed_clean_predecessor(&pool, tenant).await;
        for (run, abort) in [(2, false), (3, true)] {
            let mut config = Config::test();
            config.projection.tenant_id = Some(tenant);
            let daemon = Daemon::new_stub_with_recovery(config, None, Some(Arc::new(pool.clone())))
                .with_stop_timings(StopTimings {
                    drain_limit: Duration::from_secs(2),
                    deadline: Duration::from_secs(10),
                });
            let journal = Arc::clone(&daemon.order_journal);
            let stop = StopRequest::default();
            let asking = {
                let (pool, stop) = (pool.clone(), stop.clone());
                async move {
                    // The epoch lands before anything else is done.
                    loop {
                        let epochs: i64 = sqlx::query_scalar(
                            "SELECT COUNT(*) FROM process_epochs WHERE tenant_id = $1",
                        )
                        .bind(tenant)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                        if epochs == run {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    if abort {
                        drop(journal.acquire(OperationKind::Panic).unwrap());
                    }
                    stop.ask();
                }
            };
            let started = std::time::Instant::now();
            let (result, ()) = tokio::join!(Box::pin(daemon.run_until(stop.clone())), asking);
            result.unwrap();
            assert!(started.elapsed() < Duration::from_secs(10), "run {run}");
        }

        let marks: Vec<(bool, Option<i16>)> = sqlx::query_as(
            "SELECT clean_stop_at IS NOT NULL, marker_version FROM process_epochs
             WHERE tenant_id = $1 ORDER BY epoch_seq",
        )
        .bind(tenant)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(marks, [(true, Some(2)), (true, Some(2)), (false, None)]);
    }

    /// Design §8: A starts unclean and stops without a release, B is fenced
    /// at start, releases and stops clean, C starts clean. Every start of a
    /// tenant with no epoch on record is unclean too, and an incident open at
    /// the stop keeps the marker off (ADR-0056 step 7, PR F).
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn an_unclean_start_is_fenced_until_a_release_and_only_then_stops_clean(
        pool: sqlx::PgPool,
    ) {
        use robson_exec::order_journal::ReleaseRecord;

        let tenant = uuid::Uuid::now_v7();
        let mut fenced_at_start = Vec::new();
        for (run, release) in [(1, false), (2, true), (3, false)] {
            let mut config = Config::test();
            config.projection.tenant_id = Some(tenant);
            let daemon = Daemon::new_stub_with_durable_journal(config, Arc::new(pool.clone()))
                .with_stop_timings(StopTimings {
                    drain_limit: Duration::from_secs(2),
                    deadline: Duration::from_secs(10),
                });
            let durable = Arc::clone(&daemon.order_journal);
            let stop = StopRequest::default();
            let asking = {
                let (pool, stop, journal) = (pool.clone(), stop.clone(), Arc::clone(&durable));
                async move {
                    loop {
                        let epochs: i64 = sqlx::query_scalar(
                            "SELECT COUNT(*) FROM process_epochs WHERE tenant_id = $1",
                        )
                        .bind(tenant)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                        if epochs == run {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let fenced = journal.gate().fenced();
                    if release {
                        journal.flush_pending().await;
                        let receipt = journal
                            .release(ReleaseRecord {
                                decision_id: uuid::Uuid::now_v7(),
                                generation: journal.gate().generation(),
                                actor: "test".to_string(),
                                auth_kind: "verified",
                                note: "reviewed".to_string(),
                                treatment: "unbooked_accepted",
                                decided_at: Utc::now(),
                            })
                            .await
                            .unwrap();
                        assert!(receipt.fence_open);
                        assert_eq!(receipt.counts.incidents_released, 1);
                    }
                    stop.ask();
                    fenced
                }
            };
            let (result, fenced) = tokio::join!(Box::pin(daemon.run_until(stop.clone())), asking);
            result.unwrap();
            fenced_at_start.push(fenced);
        }
        assert_eq!(fenced_at_start, [true, true, false]);

        let marks: Vec<(bool, Option<i16>)> = sqlx::query_as(
            "SELECT clean_stop_at IS NOT NULL, marker_version FROM process_epochs
             WHERE tenant_id = $1 ORDER BY epoch_seq",
        )
        .bind(tenant)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(marks, [(false, None), (true, Some(2)), (true, Some(2))]);
        let (open, count): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*) FILTER (WHERE released_at IS NULL), MAX(count) \
             FROM recovery_incidents WHERE tenant_id = $1",
        )
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((open, count), (0, 2), "A's and B's unclean starts, one incident, released");
    }

    fn active_position(symbol: robson_domain::Symbol, side: Side) -> robson_domain::Position {
        use rust_decimal_macros::dec;
        let mut pos = robson_domain::Position::new(uuid::Uuid::now_v7(), symbol, side);
        pos.entry_price = Some(Price::new(dec!(100)).unwrap());
        pos.quantity = Quantity::new(dec!(0.010)).unwrap();
        pos.state = PositionState::Active {
            current_price: Price::new(dec!(101)).unwrap(),
            trailing_stop: Price::new(dec!(99)).unwrap(),
            favorable_extreme: Price::new(dec!(101)).unwrap(),
            extreme_at: chrono::Utc::now(),
            insurance_stop_id: None,
            invalidation_guard_level: None,
            last_emitted_stop: None,
        };
        pos
    }

    #[tokio::test]
    async fn test_startup_gate_clean_no_positions() {
        let daemon = Daemon::new_stub(Config::test());
        // Store empty, exchange empty → gate passes.
        daemon.abort_if_stale_active().await.unwrap();
    }

    #[tokio::test]
    async fn test_startup_gate_stale_active_returns_typed_error() {
        use robson_domain::Symbol;
        let daemon = Daemon::new_stub(Config::test());

        let position = active_position(Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        daemon.store.positions().save(&position).await.unwrap();
        // Exchange returns empty — position is stale-active.

        let err = daemon.abort_if_stale_active().await.unwrap_err();
        assert!(
            matches!(err, DaemonError::StartupStaleActiveDetected { count: 1, .. }),
            "expected StartupStaleActiveDetected with count 1, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_startup_gate_stale_active_does_not_mutate_store() {
        use robson_domain::Symbol;
        let daemon = Daemon::new_stub(Config::test());

        let position = active_position(Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        let pid = position.id;
        daemon.store.positions().save(&position).await.unwrap();

        let _ = daemon.abort_if_stale_active().await;

        let stored = daemon.store.positions().find_by_id(pid).await.unwrap().unwrap();
        assert!(
            matches!(stored.state, PositionState::Active { .. }),
            "gate must not close or mutate the position"
        );
    }

    #[tokio::test]
    async fn test_startup_gate_armed_on_exchange_returns_typed_error() {
        use robson_domain::Symbol;
        let daemon = Daemon::new_stub(Config::test());
        let symbol = Symbol::from_pair("BTCUSDT").unwrap();

        let mut position = active_position(symbol.clone(), Side::Long);
        let pid = position.id;
        position.state = PositionState::Armed;
        daemon.store.positions().save(&position).await.unwrap();
        daemon.exchange.set_open_position(
            symbol,
            Side::Long,
            position.quantity,
            position.entry_price.unwrap(),
        );

        let err = daemon.abort_if_stale_active().await.unwrap_err();
        assert!(
            matches!(err, DaemonError::StartupStaleActiveDetected { count: 1, .. }),
            "expected StartupStaleActiveDetected with count 1, got: {err:?}"
        );

        let stored = daemon.store.positions().find_by_id(pid).await.unwrap().unwrap();
        assert!(matches!(stored.state, PositionState::Armed));
    }

    #[tokio::test]
    async fn test_startup_gate_entering_does_not_abort() {
        use robson_domain::Symbol;
        let daemon = Daemon::new_stub(Config::test());

        let mut pos = active_position(Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        pos.state = PositionState::Entering {
            entry_order_id: uuid::Uuid::now_v7(),
            expected_entry: Price::new(rust_decimal_macros::dec!(100)).unwrap(),
            signal_id: uuid::Uuid::now_v7(),
        };
        daemon.store.positions().save(&pos).await.unwrap();

        // Entering missing on exchange must NOT cause abort.
        daemon.abort_if_stale_active().await.unwrap();
    }

    #[tokio::test]
    async fn test_startup_gate_exiting_does_not_abort() {
        use robson_domain::{ExitReason, Symbol};
        let daemon = Daemon::new_stub(Config::test());

        let mut pos = active_position(Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        pos.state = PositionState::Exiting {
            exit_order_id: uuid::Uuid::now_v7(),
            exit_reason: ExitReason::TrailingStop,
        };
        daemon.store.positions().save(&pos).await.unwrap();

        daemon.abort_if_stale_active().await.unwrap();
    }

    // -------------------------------------------------------------------------
    // TD-2026-05-05-001 Slice 5B2B — Startup auto-reconcile tests
    // -------------------------------------------------------------------------

    fn config_with_auto_reconcile() -> Config {
        let mut config = Config::test();
        config.reconciliation.on_startup_stale_active = StartupStaleActivePolicy::AutoReconcile;
        config
    }

    fn order_result(
        exchange_order_id: &str,
        price: rust_decimal::Decimal,
        quantity: rust_decimal::Decimal,
        filled_at: chrono::DateTime<chrono::Utc>,
    ) -> robson_exec::OrderResult {
        use robson_domain::{Price, Quantity};
        robson_exec::OrderResult {
            exchange_order_id: exchange_order_id.to_string(),
            client_order_id: format!("client-{exchange_order_id}"),
            fill_price: Price::new(price).unwrap(),
            filled_quantity: Quantity::new(quantity).unwrap(),
            fee: rust_decimal_macros::dec!(0.01),
            fee_asset: "USDT".to_string(),
            filled_at,
            evidence: None,
        }
    }

    fn user_trade(
        exchange_trade_id: &str,
        exchange_order_id: &str,
        price: rust_decimal::Decimal,
        quantity: rust_decimal::Decimal,
        filled_at: chrono::DateTime<chrono::Utc>,
    ) -> robson_exec::UserTradeRecord {
        use robson_domain::{Price, Quantity};
        robson_exec::UserTradeRecord {
            exchange_order_id: exchange_order_id.to_string(),
            exchange_trade_id: exchange_trade_id.to_string(),
            fill_price: Price::new(price).unwrap(),
            filled_quantity: Quantity::new(quantity).unwrap(),
            fee: rust_decimal_macros::dec!(0.01),
            fee_asset: "USDT".to_string(),
            filled_at,
        }
    }

    async fn attach_insurance_order(
        store: &std::sync::Arc<robson_store::MemoryStore>,
        position: &mut robson_domain::Position,
        exchange_order_id: &str,
    ) {
        use robson_domain::{Order, OrderSide, Price};
        let order = {
            let mut order = Order::new_stop_loss_limit(
                position.id,
                position.symbol.clone(),
                OrderSide::Sell,
                position.quantity,
                Price::new(rust_decimal_macros::dec!(99)).unwrap(),
                Price::new(rust_decimal_macros::dec!(99)).unwrap(),
            );
            order.exchange_order_id = Some(exchange_order_id.to_string());
            order
        };

        if let PositionState::Active { insurance_stop_id, .. } = &mut position.state {
            *insurance_stop_id = Some(exchange_order_id.to_string());
        }
        position.insurance_stop_id = Some(exchange_order_id.to_string());
        store.orders().save(&order).await.unwrap();
        store.positions().save(position).await.unwrap();
    }

    #[tokio::test]
    async fn test_startup_dispatch_abort_vs_auto_reconcile_is_observable() {
        use robson_domain::Symbol;
        let symbol = Symbol::from_pair("BTCUSDT").unwrap();

        // --- Abort path ---
        let mut config_abort = Config::test();
        config_abort.reconciliation.on_startup_stale_active = StartupStaleActivePolicy::Abort;
        let daemon_abort = Daemon::new_stub(config_abort);

        let pos_abort = active_position(symbol.clone(), Side::Long);
        let pid_abort = pos_abort.id;
        daemon_abort.store.positions().save(&pos_abort).await.unwrap();

        let err = daemon_abort.run_startup_stale_active_gate().await.unwrap_err();
        assert!(
            matches!(err, DaemonError::StartupStaleActiveDetected { count: 1, .. }),
            "Abort policy must fail with stale-active, got: {err:?}"
        );
        let stored_abort =
            daemon_abort.store.positions().find_by_id(pid_abort).await.unwrap().unwrap();
        assert!(
            matches!(stored_abort.state, PositionState::Active { .. }),
            "Abort must leave position Active"
        );

        // --- AutoReconcile path ---
        let mut config_auto = Config::test();
        config_auto.reconciliation.on_startup_stale_active =
            StartupStaleActivePolicy::AutoReconcile;
        let daemon_auto = Daemon::new_stub(config_auto);

        let mut pos_auto = active_position(symbol.clone(), Side::Long);
        let pid_auto = pos_auto.id;
        attach_insurance_order(&daemon_auto.store, &mut pos_auto, "EX-ORDER-1").await;
        daemon_auto.store.positions().save(&pos_auto).await.unwrap();

        let now = chrono::Utc::now();
        daemon_auto
            .exchange
            .set_order_result("EX-ORDER-1", order_result("EX-ORDER-1", dec!(90), dec!(0.010), now));

        daemon_auto.run_startup_stale_active_gate().await.unwrap();
        let stored_auto =
            daemon_auto.store.positions().find_by_id(pid_auto).await.unwrap().unwrap();
        assert!(
            matches!(stored_auto.state, PositionState::Closed {
                exit_reason: robson_domain::ExitReason::ReconciledMissingOnExchange,
                ..
            }),
            "AutoReconcile policy must close stale-active with real evidence"
        );
    }

    #[tokio::test]
    async fn test_startup_auto_reconcile_zero_stale_active_returns_ok() {
        let daemon = Daemon::new_stub(config_with_auto_reconcile());
        daemon.run_startup_auto_reconcile().await.unwrap();
    }

    #[tokio::test]
    async fn test_startup_auto_reconcile_active_on_exchange_not_closed() {
        use robson_domain::Symbol;
        let daemon = Daemon::new_stub(config_with_auto_reconcile());
        let symbol = Symbol::from_pair("BTCUSDT").unwrap();

        let position = active_position(symbol.clone(), Side::Long);
        let pid = position.id;
        daemon.store.positions().save(&position).await.unwrap();
        daemon.exchange.set_open_position(
            symbol,
            Side::Long,
            position.quantity,
            position.entry_price.unwrap(),
        );

        daemon.run_startup_auto_reconcile().await.unwrap();

        let stored = daemon.store.positions().find_by_id(pid).await.unwrap().unwrap();
        assert!(matches!(stored.state, PositionState::Active { .. }));
    }

    #[tokio::test]
    async fn test_startup_auto_reconcile_order_fill_closes_position() {
        use robson_domain::Symbol;
        let daemon = Daemon::new_stub(config_with_auto_reconcile());
        let symbol = Symbol::from_pair("BTCUSDT").unwrap();

        let mut position = active_position(symbol.clone(), Side::Long);
        let pid = position.id;
        attach_insurance_order(&daemon.store, &mut position, "EX-ORDER-1").await;
        daemon.store.positions().save(&position).await.unwrap();

        let now = chrono::Utc::now();
        daemon
            .exchange
            .set_order_result("EX-ORDER-1", order_result("EX-ORDER-1", dec!(90), dec!(0.010), now));

        daemon.run_startup_auto_reconcile().await.unwrap();

        let stored = daemon.store.positions().find_by_id(pid).await.unwrap().unwrap();
        assert!(matches!(stored.state, PositionState::Closed {
            exit_reason: robson_domain::ExitReason::ReconciledMissingOnExchange,
            ..
        }));
    }

    #[tokio::test]
    async fn test_startup_auto_reconcile_user_trade_closes_position() {
        use robson_domain::Symbol;
        let daemon = Daemon::new_stub(config_with_auto_reconcile());
        let symbol = Symbol::from_pair("BTCUSDT").unwrap();

        let position = active_position(symbol.clone(), Side::Long);
        let pid = position.id;
        daemon.store.positions().save(&position).await.unwrap();

        let now = chrono::Utc::now();
        daemon.exchange.set_user_trades(&symbol.as_pair(), vec![user_trade(
            "TRADE-1",
            "EX-ORDER-2",
            dec!(90),
            dec!(0.010),
            now,
        )]);

        daemon.run_startup_auto_reconcile().await.unwrap();

        let stored = daemon.store.positions().find_by_id(pid).await.unwrap().unwrap();
        assert!(matches!(stored.state, PositionState::Closed {
            exit_reason: robson_domain::ExitReason::ReconciledMissingOnExchange,
            ..
        }));
    }

    #[tokio::test]
    async fn test_startup_auto_reconcile_no_evidence_aborts_startup() {
        use robson_domain::Symbol;
        let daemon = Daemon::new_stub(config_with_auto_reconcile());

        let position = active_position(Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        let pid = position.id;
        daemon.store.positions().save(&position).await.unwrap();

        let result = daemon.run_startup_auto_reconcile().await;
        assert!(
            matches!(result, Err(DaemonError::StartupStaleActiveDetected { count: 1, ref positions }) if positions.len() == 1 && positions[0].position_id == pid),
            "startup_missing_real_evidence_must_abort: {result:?}"
        );

        let stored = daemon.store.positions().find_by_id(pid).await.unwrap().unwrap();
        assert!(matches!(stored.state, PositionState::Active { .. }));
    }

    include!("daemon/startup_evidence_tests.rs");

    #[tokio::test]
    async fn test_startup_auto_reconcile_entering_not_processed() {
        use robson_domain::Symbol;
        let daemon = Daemon::new_stub(config_with_auto_reconcile());

        let mut pos = active_position(Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        pos.state = PositionState::Entering {
            entry_order_id: uuid::Uuid::now_v7(),
            expected_entry: Price::new(dec!(100)).unwrap(),
            signal_id: uuid::Uuid::now_v7(),
        };
        daemon.store.positions().save(&pos).await.unwrap();

        daemon.run_startup_auto_reconcile().await.unwrap();
    }

    #[tokio::test]
    async fn test_startup_auto_reconcile_exiting_not_processed() {
        use robson_domain::{ExitReason, Symbol};
        let daemon = Daemon::new_stub(config_with_auto_reconcile());

        let mut pos = active_position(Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        pos.state = PositionState::Exiting {
            exit_order_id: uuid::Uuid::now_v7(),
            exit_reason: ExitReason::TrailingStop,
        };
        daemon.store.positions().save(&pos).await.unwrap();

        daemon.run_startup_auto_reconcile().await.unwrap();
    }

    // -------------------------------------------------------------------------
    // Phase 2 fail-fast tests via apply_startup_auto_reconcile_batch
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn test_startup_auto_reconcile_batch_rejected_unsupported_evidence() {
        use robson_domain::{AccountSnapshotEvidence, Price, Quantity, ReconciliationEvidence};
        let daemon = Daemon::new_stub(config_with_auto_reconcile());
        let symbol = robson_domain::Symbol::from_pair("BTCUSDT").unwrap();

        let position = active_position(symbol.clone(), Side::Long);
        let pid = position.id;
        daemon.store.positions().save(&position).await.unwrap();

        let now = chrono::Utc::now();
        let input = ReconciledCloseInput {
            position_id: pid,
            exit_price: Price::new(dec!(90)).unwrap(),
            filled_quantity: Quantity::new(dec!(0.010)).unwrap(),
            fee: dec!(0.01),
            fee_asset: "USDT".to_string(),
            closed_at: now,
            authored_client_order_id: None,
            evidence: ReconciliationEvidence::AccountSnapshot(AccountSnapshotEvidence {
                first_observed_missing_at: now,
                confirmed_missing_at: now,
                futures_balance_delta: None,
            }),
        };

        let err = daemon
            .apply_startup_auto_reconcile_batch(vec![input], vec![StartupStaleActiveInfo {
                position_id: pid,
                symbol: symbol.as_pair(),
                side: "Long".to_string(),
                quantity: dec!(0.010),
                entry_price: Some(dec!(100)),
            }])
            .await
            .unwrap_err();

        assert!(
            matches!(err, DaemonError::StartupStaleActiveDetected { count: 1, .. }),
            "expected fail-fast on unsupported evidence, got: {err:?}"
        );

        let stored = daemon.store.positions().find_by_id(pid).await.unwrap().unwrap();
        assert!(
            matches!(stored.state, PositionState::Active { .. }),
            "position must remain Active"
        );
    }

    #[tokio::test]
    async fn test_startup_auto_reconcile_batch_skipped_non_active() {
        use robson_domain::{
            ExitReason, OrderFillEvidence, Price, Quantity, ReconciliationEvidence,
        };
        let daemon = Daemon::new_stub(config_with_auto_reconcile());
        let symbol = robson_domain::Symbol::from_pair("BTCUSDT").unwrap();

        let mut position = active_position(symbol.clone(), Side::Long);
        let pid = position.id;
        daemon.store.positions().save(&position).await.unwrap();

        // Mutate to Exiting before calling the batch helper
        position.state = PositionState::Exiting {
            exit_order_id: uuid::Uuid::now_v7(),
            exit_reason: ExitReason::TrailingStop,
        };
        daemon.store.positions().save(&position).await.unwrap();

        let now = chrono::Utc::now();
        let input = ReconciledCloseInput {
            position_id: pid,
            exit_price: Price::new(dec!(90)).unwrap(),
            filled_quantity: Quantity::new(dec!(0.010)).unwrap(),
            fee: dec!(0.01),
            fee_asset: "USDT".to_string(),
            closed_at: now,
            authored_client_order_id: None,
            evidence: ReconciliationEvidence::OrderFillRecord(OrderFillEvidence {
                exchange_order_id: "EX-ORDER-1".to_string(),
                fill_price: Price::new(dec!(90)).unwrap(),
                filled_quantity: Quantity::new(dec!(0.010)).unwrap(),
                fee: dec!(0.01),
                fee_asset: "USDT".to_string(),
                filled_at: now,
            }),
        };

        let err = daemon
            .apply_startup_auto_reconcile_batch(vec![input], vec![StartupStaleActiveInfo {
                position_id: pid,
                symbol: symbol.as_pair(),
                side: "Long".to_string(),
                quantity: dec!(0.010),
                entry_price: Some(dec!(100)),
            }])
            .await
            .unwrap_err();

        assert!(
            matches!(err, DaemonError::StartupStaleActiveDetected { count: 1, .. }),
            "expected fail-fast on skipped non-active, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_startup_auto_reconcile_batch_rejected_inconsistent_evidence() {
        use robson_domain::{OrderFillEvidence, Price, Quantity, ReconciliationEvidence};
        let daemon = Daemon::new_stub(config_with_auto_reconcile());
        let symbol = robson_domain::Symbol::from_pair("BTCUSDT").unwrap();

        let position = active_position(symbol.clone(), Side::Long);
        let pid = position.id;
        daemon.store.positions().save(&position).await.unwrap();

        let now = chrono::Utc::now();
        // exit_price (95) != evidence.fill_price (90) → inconsistent
        let input = ReconciledCloseInput {
            position_id: pid,
            exit_price: Price::new(dec!(95)).unwrap(),
            filled_quantity: Quantity::new(dec!(0.010)).unwrap(),
            fee: dec!(0.01),
            fee_asset: "USDT".to_string(),
            closed_at: now,
            authored_client_order_id: None,
            evidence: ReconciliationEvidence::OrderFillRecord(OrderFillEvidence {
                exchange_order_id: "EX-ORDER-1".to_string(),
                fill_price: Price::new(dec!(90)).unwrap(),
                filled_quantity: Quantity::new(dec!(0.010)).unwrap(),
                fee: dec!(0.01),
                fee_asset: "USDT".to_string(),
                filled_at: now,
            }),
        };

        let err = daemon
            .apply_startup_auto_reconcile_batch(vec![input], vec![StartupStaleActiveInfo {
                position_id: pid,
                symbol: symbol.as_pair(),
                side: "Long".to_string(),
                quantity: dec!(0.010),
                entry_price: Some(dec!(100)),
            }])
            .await
            .unwrap_err();

        assert!(
            matches!(err, DaemonError::StartupStaleActiveDetected { count: 1, .. }),
            "expected fail-fast on inconsistent evidence, got: {err:?}"
        );

        let stored = daemon.store.positions().find_by_id(pid).await.unwrap().unwrap();
        assert!(
            matches!(stored.state, PositionState::Active { .. }),
            "position must remain Active"
        );
    }

    #[tokio::test]
    async fn test_startup_auto_reconcile_batch_fail_fast_stops_at_first_rejection() {
        use robson_domain::{
            AccountSnapshotEvidence, OrderFillEvidence, Price, Quantity, ReconciliationEvidence,
            Symbol,
        };
        let daemon = Daemon::new_stub(config_with_auto_reconcile());
        let symbol_a = Symbol::from_pair("BTCUSDT").unwrap();
        let symbol_b = Symbol::from_pair("ETHUSDT").unwrap();

        let pos_a = active_position(symbol_a.clone(), Side::Long);
        let pid_a = pos_a.id;
        daemon.store.positions().save(&pos_a).await.unwrap();

        let mut pos_b = active_position(symbol_b.clone(), Side::Long);
        let pid_b = pos_b.id;
        attach_insurance_order(&daemon.store, &mut pos_b, "EX-ORDER-B").await;
        daemon.store.positions().save(&pos_b).await.unwrap();

        let now = chrono::Utc::now();

        // First input: unsupported evidence (will be rejected)
        let input_a = ReconciledCloseInput {
            position_id: pid_a,
            exit_price: Price::new(dec!(90)).unwrap(),
            filled_quantity: Quantity::new(dec!(0.010)).unwrap(),
            fee: dec!(0.01),
            fee_asset: "USDT".to_string(),
            closed_at: now,
            authored_client_order_id: None,
            evidence: ReconciliationEvidence::AccountSnapshot(AccountSnapshotEvidence {
                first_observed_missing_at: now,
                confirmed_missing_at: now,
                futures_balance_delta: None,
            }),
        };

        // Second input: valid order-fill evidence (would close if executed)
        let input_b = ReconciledCloseInput {
            position_id: pid_b,
            exit_price: Price::new(dec!(90)).unwrap(),
            filled_quantity: Quantity::new(dec!(0.010)).unwrap(),
            fee: dec!(0.01),
            fee_asset: "USDT".to_string(),
            closed_at: now,
            authored_client_order_id: None,
            evidence: ReconciliationEvidence::OrderFillRecord(OrderFillEvidence {
                exchange_order_id: "EX-ORDER-B".to_string(),
                fill_price: Price::new(dec!(90)).unwrap(),
                filled_quantity: Quantity::new(dec!(0.010)).unwrap(),
                fee: dec!(0.01),
                fee_asset: "USDT".to_string(),
                filled_at: now,
            }),
        };

        let err = daemon
            .apply_startup_auto_reconcile_batch(vec![input_a, input_b], vec![
                StartupStaleActiveInfo {
                    position_id: pid_a,
                    symbol: symbol_a.as_pair(),
                    side: "Long".to_string(),
                    quantity: dec!(0.010),
                    entry_price: Some(dec!(100)),
                },
                StartupStaleActiveInfo {
                    position_id: pid_b,
                    symbol: symbol_b.as_pair(),
                    side: "Long".to_string(),
                    quantity: dec!(0.010),
                    entry_price: Some(dec!(100)),
                },
            ])
            .await
            .unwrap_err();

        assert!(
            matches!(err, DaemonError::StartupStaleActiveDetected { count: 2, .. }),
            "expected fail-fast on first rejection, got: {err:?}"
        );

        // pos_a was never going to be closed (rejected first)
        let stored_a = daemon.store.positions().find_by_id(pid_a).await.unwrap().unwrap();
        assert!(
            matches!(stored_a.state, PositionState::Active { .. }),
            "pos_a must remain Active"
        );

        // pos_b must also remain Active because the batch stopped at pos_a
        let stored_b = daemon.store.positions().find_by_id(pid_b).await.unwrap().unwrap();
        assert!(
            matches!(stored_b.state, PositionState::Active { .. }),
            "pos_b must remain Active (fail-fast)"
        );
    }
}

#[cfg(test)]
mod account_worker_tests;

#[cfg(all(test, feature = "postgres"))]
mod boundary_tests;

#[cfg(all(test, feature = "postgres"))]
#[path = "daemon/ordinary_tick_tests.rs"]
mod ordinary_tick_tests;

#[cfg(all(test, feature = "postgres"))]
#[path = "daemon_non_trading_pg_tests.rs"]
mod non_trading_pg_tests;
