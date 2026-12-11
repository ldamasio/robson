//! HTTP API for the Robson daemon.
//!
//! Provides REST endpoints for:
//! - Health check
//! - Status (active positions)
//! - Arm position
//! - Cancel/close a single position
//! - Panic (emergency close all)
//! - SSE events for operator-facing runtime updates

use std::{
    convert::Infallible,
    sync::Arc,
    time::{Duration, Instant},
};

use async_stream::stream;
use axum::{
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{
        sse::{KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{delete, get, post},
    Json, Router,
};
#[cfg(feature = "postgres")]
use chrono::DateTime;
use chrono::{Datelike, Duration as ChronoDuration, NaiveDate, Utc};
use robson_domain::{
    ApprovalPolicy as DomainApprovalPolicy, DetectorSignal, EntryPolicy, EntryPolicyConfig,
    MonthlyBudgetModel, Position, PositionState, Price, Side, Symbol, TradingPolicy,
};
#[cfg(feature = "postgres")]
use robson_eventlog::{query_events, QueryOptions};
use robson_exec::{
    gate::{OperationKind, PermitRefusal},
    order_journal::OrderJournal,
    venue::{MarketKind, Venue, VenueId},
    ExchangePort, ExchangePosition, UniversalTransferType,
};
#[cfg(feature = "postgres")]
use robson_store::find_positions_overlapping_month;
use robson_store::Store;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock};
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{error, warn};
use uuid::Uuid;

use crate::{
    auth::{
        constant_time_eq, looks_like_jwt, verify_google_id_token, GoogleAuthConfig,
        OperatorIdentity,
    },
    circuit_breaker::{CircuitBreaker, HaltState, MonthlyHaltSnapshot},
    config::FundingConfig,
    error::DaemonError,
    event_bus::{EventBus, FeedKey},
    funding::{CapitalRefreshResponse, ExecuteFundingRequest, FundingRouteMode},
    position_manager::{PositionManager, PriceCache},
    sse::{map_daemon_event, resync_required_event},
};

#[cfg(feature = "postgres")]
mod balance_month;
#[cfg(feature = "postgres")]
mod balance_status;
#[cfg(feature = "postgres")]
mod cash_reanchor;
#[cfg(feature = "postgres")]
mod cutover;

// =============================================================================
// API State
// =============================================================================

/// Shared state for API handlers.
pub struct ApiState<E: ExchangePort + 'static, S: Store + 'static> {
    pub exchange: Arc<E>,
    pub position_manager: Arc<RwLock<PositionManager<E, S>>>,
    pub event_bus: Arc<EventBus>,
    pub circuit_breaker: Arc<CircuitBreaker>,
    pub(crate) wallet_balance_cache: Mutex<Option<(Decimal, Instant)>>,
    /// PostgreSQL pool for liveness check. Present only when DATABASE_URL is
    /// configured.
    #[cfg(feature = "postgres")]
    pub pg_pool: Option<std::sync::Arc<sqlx::PgPool>>,
    #[cfg(feature = "postgres")]
    pub tenant_id: Option<Uuid>,
    /// Google OAuth ID token verification config for authenticating
    /// mutating routes (ADR-0054). `None` means auth is disabled
    /// (non-production environments only).
    pub google_auth: Option<GoogleAuthConfig>,
    /// TEMPORARY: dual-accept bridge during ADR-0054 rollout, remove after
    /// cutover — see ADR-0054 migration plan. When set, a non-JWT-shaped
    /// bearer credential is still accepted via exact string match against
    /// this legacy value, alongside Google ID token verification.
    pub legacy_api_token: Option<String>,
    pub funding: FundingConfig,
    /// How the funding worker treats unfinished sagas, so the funding views
    /// report what holds them.
    pub funding_route_mode: FundingRouteMode,
    /// What `/readyz.venue` reads about the venue's feed.
    pub(crate) venue_feed: VenueFeedView,
    /// The order journal, for what its memory knows about an intent. Never
    /// reached through the position manager, whose lock an incident can hold.
    pub order_journal: Arc<OrderJournal>,
}

/// The venue's feed as `/readyz` sees it: a handle on the price cache taken at
/// startup, so a probe never waits on the position manager lock, which entry
/// handling holds across venue requests.
#[derive(Clone, Default)]
pub(crate) struct VenueFeedView {
    pub(crate) prices: PriceCache,
    /// The symbols the feed is configured for.
    pub(crate) symbols: Vec<Symbol>,
}

// =============================================================================
impl<E, S> ApiState<E, S>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    async fn wallet_balance(&self) -> Result<Decimal, DaemonError> {
        const WALLET_BALANCE_CACHE_TTL: Duration = Duration::from_secs(5);

        let mut cache = self.wallet_balance_cache.lock().await;
        if let Some((cached_balance, fetched_at)) = *cache {
            if fetched_at.elapsed() < WALLET_BALANCE_CACHE_TTL {
                return Ok(cached_balance);
            }
        }

        let wallet_balance = self
            .exchange
            .get_futures_balance()
            .await
            .map_err(DaemonError::Exec)?
            .wallet_balance;

        *cache = Some((wallet_balance, Instant::now()));
        Ok(wallet_balance)
    }
}

// Request/Response Types
// =============================================================================

/// Health check response.
#[derive(Debug, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
}

/// Readiness check response.
#[derive(Debug, Serialize, Deserialize)]
pub struct ReadinessResponse {
    pub status: String,
    pub checks: ReadinessChecks,
    /// The selected venue. Additive and informational: it never changes
    /// `status` or the HTTP code (ADR-0056 §3).
    pub venue: VenueReadiness,
    pub timestamp: String,
}

/// Execution and accounting eligibility of the selected venue (ADR-0056 §3).
#[derive(Debug, Serialize, Deserialize)]
pub struct VenueReadiness {
    pub id: VenueId,
    pub kind: MarketKind,
    /// Rules, costs, valuation and account observation are all fresh. `false`
    /// whenever one of them is stale or not tracked; `reasons` says which.
    pub eligible: bool,
    pub reasons: Vec<String>,
}

/// Individual readiness checks.
#[derive(Debug, Serialize, Deserialize)]
pub struct ReadinessChecks {
    pub database: String,
    pub binance_api: String,
}

/// Status response.
///
/// `active_positions` is a historical field name. It currently counts open core
/// positions returned by `/status` (Armed, Entering, Active, Exiting).
#[derive(Debug, Serialize, Deserialize)]
pub struct StatusResponse {
    pub active_positions: usize,
    pub positions: Vec<PositionSummary>,
    pub pending_approvals: Vec<PendingApprovalSummary>,
    /// Open book positions that are missing on the exchange and need
    /// reconciliation.
    pub stale_active_count: usize,
    pub reconciliation_blockers: Vec<ReconciliationBlockerSummary>,
    /// Slots available for new entries under the current monthly risk budget.
    pub new_slots_available: u32,
    /// Slots currently occupied by open core positions.
    pub occupied_slots: usize,
    /// Total cells the UI should render: occupied slots plus new slots.
    pub slot_cells_total: usize,
    /// Governed realized loss for the current month. Only Robson-authored
    /// closes count; out-of-band exchange drift is excluded.
    pub monthly_realized_loss: Decimal,
    /// Governed realized loss as a percentage of capital_base.
    pub monthly_realized_loss_pct: Decimal,
    /// Persisted monthly budget accounting model.
    pub monthly_budget_model: String,
    /// Signed sum of governed closed-position P&L net of fees for the current
    /// month. This is not yet ADR-0051 settlement-complete: funding and other
    /// typed income evidence are excluded, an activation blocker under
    /// ADR-0051 §3/§5.4.
    pub month_governed_realized_net: Decimal,
    /// Net loss consumed under ADR-0051's net-from-start model.
    pub monthly_net_loss_consumed: Decimal,
    /// Canonical latent risk reserved for live Active + Entering positions.
    pub monthly_open_risk_reserved: Decimal,
    /// Fixed 4% monetary budget for the persisted monthly capital base.
    pub monthly_budget_amount: Decimal,
    /// Governed month equity net: realized net plus unrealized PnL of open
    /// Robson positions. Drives the budget under `hwm_v1` (ADR-0046); under
    /// `net_from_start_non_expanding_v1` it is informational mark-to-market
    /// only (ADR-0051 §4) and never feeds admission, slots or halt.
    pub month_equity_net: Decimal,
    /// Persisted high-water mark of governed month equity net (ADR-0046).
    /// Served only while `hwm_v1` is the active model; `null` otherwise
    /// (ADR-0051 §4: HWM fields are retired with the peak anchor).
    pub month_peak_net: Option<Decimal>,
    /// Monthly give-back from peak as percentage of the 4% monthly budget.
    /// Served only while `hwm_v1` is the active model; `null` otherwise.
    pub monthly_giveback_pct: Option<Decimal>,
    /// Share of the 4% monthly budget consumed under the ACTIVE model, as a
    /// percentage of the budget (0-100, may exceed 100 on a breach): give-back
    /// from peak under `hwm_v1`, net governed loss since month start under
    /// `net_from_start_non_expanding_v1` (ADR-0051 §4). Open-position risk is
    /// reserved separately in `monthly_open_risk_reserved` and already
    /// subtracted from `monthly_budget_remaining`.
    pub monthly_budget_utilization_pct: Decimal,
    /// Remaining monthly budget under the persisted active model.
    pub monthly_budget_remaining: Decimal,
    /// Starting capital basis for the current month.
    pub capital_base: Decimal,
    /// Whether the persisted monthly budget basis is invalid under ADR-0051
    /// §1 (`capital_base <= 0`, or the month's reset has not landed), or its
    /// latent risk unresolved.
    pub monthly_budget_basis_invalid: bool,
    /// Current futures wallet balance reported by the exchange.
    pub wallet_balance: Decimal,
    /// Income-ledger items past the evidence-lag grace period with no
    /// governed match (ADR-0045 §2) — a named, persistent anomaly, never
    /// silently absorbed into `capital_base`. Zero when no `pg_pool` is
    /// configured (the ledger requires postgres).
    #[serde(default)]
    pub unmatched_income_count: usize,
    /// A balance account's own fields (ADR-0056 step 8l-8b2); absent on a
    /// position account, whose response is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance_account: Option<BalanceAccountStatus>,
}

/// `/status`'s additive fields on a balance account (DESIGN-r6 §4.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BalanceAccountStatus {
    pub account_kind: String,
    /// Whether `wallet_balance` is the ledger's `E(now)` (else 0, unknown).
    pub wallet_balance_available: bool,
    /// No futures positions exist to sync on a balance account.
    pub exchange_sync: String,
    /// The gross realized loss is not a balance account's budget input.
    pub realized_loss_source: String,
    pub halt_basis: Option<Decimal>,
    pub withdrawal_fence: bool,
    pub budget_closed_by_correction: bool,
    pub snapshot_invalid_reasons: Vec<String>,
}

/// Historical monthly positions response.
#[derive(Debug, Serialize, Deserialize)]
pub struct MonthlyPositionsResponse {
    pub month: String,
    pub positions: Vec<PositionSummary>,
    pub occupied_slots: usize,
    pub slot_cells_total: usize,
    /// The month's basis cannot meter capacity, and its new-entry cells are
    /// zero: for the current month, `capital_base <= 0` or its reset has not
    /// landed (ADR-0051 §1); for any month, current or history, its system
    /// stream is suspended (ADR-0056 step 7), whatever a release did.
    #[serde(default)]
    pub capacity_invalid: bool,
    /// A balance account's month before its certified activation, or with
    /// none (ADR-0056 step 8l-8c2): no capacity is metered there. Absent
    /// when false, so a position account's response is unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uncertified: bool,
}

/// Durable audit events for one UTC calendar day, newest first.
#[derive(Debug, Serialize, Deserialize)]
pub struct EventHistoryResponse {
    pub date: String,
    pub events: Vec<EventHistoryItem>,
}

/// Operator-facing subset of a durable event-log envelope.
#[derive(Debug, Serialize, Deserialize)]
pub struct EventHistoryItem {
    pub event_id: Uuid,
    pub event_type: String,
    pub occurred_at: chrono::DateTime<chrono::Utc>,
    pub payload: serde_json::Value,
}

/// Summary of a position.
#[derive(Debug, Serialize, Deserialize)]
pub struct PositionSummary {
    pub id: Uuid,
    pub symbol: String,
    pub side: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exchange_sync_state: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_price: Option<Decimal>,
    /// Signal entry reference anchoring the ADR-0052 executable-span ladder.
    /// May differ from the exchange fill in `entry_price`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_reference: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trailing_stop: Option<Decimal>,
    /// Best favorable price observed for an Active position (the ADR-0052
    /// ruler watermark), persisted as it advances (issue #192).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favorable_extreme: Option<Decimal>,
    /// Executable stop (technical trailing stop offset by the configured
    /// buffer, ADR-0041; clamped to the entry-time invalidation guard while
    /// it is still active, ADR-0042). Equals `trailing_stop` when the buffer
    /// is zero and no guard binds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_stop: Option<Decimal>,
    /// Analyzer technical stop before the invalidation guard clamp, when a
    /// guard is active for this position (ADR-0042).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_technical_stop: Option<Decimal>,
    /// Entry-time invalidation guard level clamping the effective stop, when
    /// active (ADR-0042).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalidation_guard_level: Option<Decimal>,
    /// Which level forms the effective stop basis before buffering:
    /// `"technical_stop"` or `"invalidation_guard"` (ADR-0042).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_stop_basis: Option<String>,
    /// Stop-policy version pinned at arm (issue #154):
    /// `"legacy_uncapped"` or `"executable_span"`.
    pub stop_policy: String,
    /// Immutable ADR-0052 executable span `S`; absent for legacy positions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executable_span: Option<Decimal>,
    /// ADR-0041 buffer (bps) snapshotted at arm; absent on positions armed
    /// before stop-policy versioning (they follow the live config).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_buffer_bps_at_arm: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tech_stop_distance: Option<Decimal>,
    /// How the technical stop was derived: `"swing_point"` (chart level) or
    /// `"atr_fallback"` (no valid level in bounds; ADR-0050 §7). Absent when
    /// no analysis audit is on record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tech_stop_method: Option<String>,
    /// 1-indexed support/resistance level a swing-point stop anchored at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tech_stop_level_n: Option<usize>,
    /// Analyzer confidence: `"high"`, `"medium"` or `"low"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tech_stop_confidence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_price: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pnl: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variation_pct: Option<Decimal>,
    /// `"needs_operator_rearm"` when the position's entry attempt exhausted
    /// its autonomy (ADR-0050 §2); absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_status: Option<String>,
    /// The terminal rejection behind `needs_operator_rearm` (ADR-0050 §7).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_rejection: Option<LastRejectionSummary>,
    /// The latest residual recorded on this position (ADR-0056 §5). It blocks
    /// new admissions until the position closes, and is not priced anywhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub residual_quantity: Option<Decimal>,
}

/// Terminal entry rejection surfaced with an Armed position (ADR-0050 §7).
#[derive(Debug, Serialize, Deserialize)]
pub struct LastRejectionSummary {
    pub reason_code: String,
    pub reason: String,
    pub rejected_at: chrono::DateTime<chrono::Utc>,
}

/// Reconciliation blocker surfaced by `/status`.
#[derive(Debug, Serialize, Deserialize)]
pub struct ReconciliationBlockerSummary {
    pub position_id: Uuid,
    pub symbol: String,
    pub side: String,
    pub reason: String,
}

/// Summary of a pending approval query for REST bootstrap.
#[derive(Debug, Serialize, Deserialize)]
pub struct PendingApprovalSummary {
    pub query_id: Uuid,
    pub position_id: Option<Uuid>,
    pub state: String,
    pub reason: String,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Deserialize)]
struct MonthQuery {
    month: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EventHistoryQuery {
    date: String,
}

/// Entry policy sub-object for `ArmRequest`.
///
/// Both fields default so the entire `entry_policy` object and each field are
/// optional in JSON. Omitting the object is equivalent to
/// `{ "mode": "confirmed_trend", "approval": "automatic" }`.
///
/// Valid `mode` values:
/// - `"confirmed_trend"` (default) — SMA crossover confirmation strategy.
/// - `"confirmed_reversal"` — reversal pattern confirmation strategy.
/// - `"confirmed_key_level"` — key level confirmation strategy.
/// - `"immediate"` — no strategy; system stop + risk only.
///
/// Valid `approval` values:
/// - `"automatic"` (default) — execution proceeds without human review.
/// - `"human_confirmation"` — execution always waits for operator approval.
#[derive(Debug, Deserialize)]
pub struct ArmEntryPolicyRequest {
    #[serde(default)]
    pub mode: EntryPolicy,
    #[serde(default)]
    pub approval: DomainApprovalPolicy,
}

impl Default for ArmEntryPolicyRequest {
    fn default() -> Self {
        Self {
            mode: EntryPolicy::default(),
            approval: DomainApprovalPolicy::default(),
        }
    }
}

/// Request for an entry preview (same shape as the arm request's identity
/// fields; the policy is always immediate for a preview).
#[derive(Debug, Deserialize)]
pub struct PreviewEntryRequest {
    pub symbol: String,
    pub side: String,
}

/// Request to arm a new position.
///
/// Note: risk per trade is fixed at 1% by v3 policy. Not configurable via API.
///
/// Omitting `entry_policy` is equivalent to:
/// ```json
/// { "mode": "confirmed_trend", "approval": "automatic" }
/// ```
/// See `ArmEntryPolicyRequest` for valid mode and approval values.
#[derive(Debug, Deserialize)]
pub struct ArmRequest {
    pub symbol: String,
    pub side: String,
    #[serde(default = "default_account_id")]
    pub account_id: Uuid,
    #[serde(default)]
    pub entry_policy: ArmEntryPolicyRequest,
}

fn default_account_id() -> Uuid {
    Uuid::nil()
}

/// Response after arming a position.
#[derive(Debug, Serialize, Deserialize)]
pub struct ArmResponse {
    pub position_id: Uuid,
    pub symbol: String,
    pub side: String,
    pub state: String,
}

/// Request to inject a signal (for testing).
#[derive(Debug, Deserialize)]
pub struct SignalRequest {
    pub position_id: Uuid,
    pub entry_price: Decimal,
    pub stop_loss: Decimal,
}

/// Panic response.
#[derive(Debug, Serialize, Deserialize)]
pub struct PanicResponse {
    pub closed_positions: Vec<Uuid>,
    pub count: usize,
}

/// Response after approving a query.
#[derive(Debug, Serialize, Deserialize)]
pub struct ApproveQueryResponse {
    pub query_id: Uuid,
    pub state: String,
}

/// MonthlyHalt status response — returned by GET and trigger endpoints.
///
/// `state` serializes as snake_case: `"active"` | `"monthly_halt"`.
#[derive(Debug, Serialize, Deserialize)]
pub struct MonthlyHaltStatusResponse {
    /// Current state (snake_case: "active" | "monthly_halt").
    pub state: HaltState,
    pub description: &'static str,
    pub reason: Option<String>,
    pub triggered_at: Option<chrono::DateTime<chrono::Utc>>,
    pub blocks_new_entries: bool,
    pub blocks_signals: bool,
}

impl From<MonthlyHaltSnapshot> for MonthlyHaltStatusResponse {
    fn from(s: MonthlyHaltSnapshot) -> Self {
        Self {
            state: s.state,
            description: s.description,
            reason: s.reason,
            triggered_at: s.triggered_at,
            blocks_new_entries: s.blocks_new_entries,
            blocks_signals: s.blocks_signals,
        }
    }
}

/// Request body for `POST /monthly-halt` (conservative operator trigger).
#[derive(Debug, Deserialize)]
pub struct MonthlyHaltTriggerRequest {
    /// Human-readable reason for triggering MonthlyHalt.
    pub reason: String,
}

/// Error response.
#[derive(Debug, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
}

fn default_usdt_asset() -> String {
    "USDT".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub struct FundingRecoverSpotUsdtRequest {
    #[serde(default = "default_usdt_asset")]
    pub asset: String,
    pub amount: Option<Decimal>,
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub execute: bool,
    pub confirm: Option<String>,
    pub correlation_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FundingRecoverSpotUsdtResponse {
    pub correlation_id: String,
    pub asset: String,
    pub amount: Decimal,
    pub from: String,
    pub to: String,
    pub transfer_type: String,
    pub spot_usdt_before: Decimal,
    pub futures_usdt_wallet_before: Decimal,
    pub futures_usdt_available_before: Decimal,
    pub spot_usdt_after_expected: Decimal,
    pub futures_usdt_wallet_after_expected: Decimal,
    pub spot_usdt_after_actual: Option<Decimal>,
    pub futures_usdt_wallet_after_actual: Option<Decimal>,
    pub futures_usdt_available_after_actual: Option<Decimal>,
    pub transfer_id: Option<String>,
    pub dry_run: bool,
    pub idempotent_skip: bool,
}

// =============================================================================
// Reconcile Close Types (Slice 5B1)
// =============================================================================

#[derive(Debug, Deserialize)]
pub struct ReconcileCloseRequest {
    pub position_id: Uuid,
    pub evidence: robson_domain::ReconciliationEvidence,
}

#[derive(Debug, Serialize)]
pub struct ReconcileCloseSuccessResponse {
    pub status: String,
    pub position_id: Uuid,
    pub realized_pnl: String,
    pub exit_price: String,
    pub closure_evidence: serde_json::Value,
}

#[derive(Debug, Serialize)]
pub struct ReconcileCloseErrorResponse {
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_state: Option<String>,
}

// =============================================================================
// Income Ledger Acknowledgement Types (Issue #140)
// =============================================================================

#[derive(Debug, Deserialize)]
pub struct IncomeAckRequest {
    pub reason: String,
    pub actor: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct IncomeAckResponse {
    pub status: String,
    pub exchange_income_id: String,
    pub acked_at: chrono::DateTime<chrono::Utc>,
    pub ack_reason: String,
    pub acked_by: String,
}

#[derive(Debug, Serialize)]
pub struct IncomeAckErrorResponse {
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exchange_income_id: Option<String>,
}

// =============================================================================
// Router
// =============================================================================

/// Create the API router.
///
/// Public read-only routes are mounted without authentication.
/// Operator-sensitive and mutating routes use bearer-token authentication.
pub fn create_router<E, S>(state: Arc<ApiState<E, S>>) -> Router
where
    E: Venue + 'static,
    S: Store + 'static,
{
    // Read-only routes — no auth required
    let read_only = Router::new()
        // Kubernetes health probes
        .route("/healthz", get(health_liveness))
        .route("/readyz", get(health_readiness))
        // Standard read-only endpoints
        .route("/health", get(health_handler))
        .route("/status", get(status_handler))
        .route("/positions", get(month_positions_handler))
        .route("/positions/:id", get(get_position_handler))
        // Prometheus metrics
        .route("/metrics", get(metrics_handler))
        // MonthlyHalt status (read-only)
        .route("/monthly-halt", get(monthly_halt_status_handler))
        .with_state(state.clone());

    // Operator-sensitive and mutating routes — Google ID token required
    // (ADR-0054). See `verify_google_id_token` for the verification steps;
    // any failure returns a generic 401 here and the real reason is logged
    // via `tracing::warn!` inside that function — never leaked to the
    // client.
    let google_auth = state.google_auth.clone();
    // TEMPORARY: dual-accept bridge during ADR-0054 rollout, remove after
    // cutover — see ADR-0054 migration plan.
    let legacy_api_token = state.legacy_api_token.clone();
    let auth_layer = axum::middleware::from_fn(move |mut req: Request, next: Next| {
        let google_auth = google_auth.clone();
        let legacy_api_token = legacy_api_token.clone();
        async move {
            // Neither Google auth nor the legacy bridge is configured — auth
            // disabled (non-production environments only).
            if google_auth.is_none() && legacy_api_token.is_none() {
                return next.run(req).await;
            }

            let unauthorized = || {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(ErrorResponse { error: "Unauthorized".to_string() }),
                )
                    .into_response()
            };

            let auth_header =
                req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());

            let Some(value) = auth_header.and_then(|v| v.strip_prefix("Bearer ")) else {
                return unauthorized();
            };

            if looks_like_jwt(value) {
                let Some(cfg) = google_auth.as_ref() else {
                    warn!("Received JWT-shaped credential but Google auth is not configured");
                    return unauthorized();
                };
                match verify_google_id_token(value, cfg).await {
                    Ok(claims) => {
                        req.extensions_mut().insert(OperatorIdentity::from_claims(&claims));
                        next.run(req).await
                    },
                    Err(e) => {
                        warn!(error = %e, "Google ID token verification failed");
                        unauthorized()
                    },
                }
            } else {
                // TEMPORARY: dual-accept bridge during ADR-0054 rollout,
                // remove after cutover — see ADR-0054 migration plan.
                match legacy_api_token.as_deref() {
                    Some(expected) if constant_time_eq(expected, value) => {
                        warn!(
                            "Authenticated via deprecated legacy bearer token bridge \
                             (ADR-0054 rollout); migrate this caller to Google OAuth"
                        );
                        req.extensions_mut().insert(OperatorIdentity::legacy_token());
                        next.run(req).await
                    },
                    _ => unauthorized(),
                }
            }
        }
    });
    // New funding sagas and the endpoints that create them exist only on a
    // venue with a funding surface (ADR-0056 §3). The read endpoints below stay
    // so an older saga remains visible after switching venues.
    let has_funding = state.exchange.funding().is_some();
    let authenticated = Router::new()
        // SSE — authenticated via Bearer header (not query param)
        .route("/events", get(events_handler))
        // Durable event bootstrap for the operator dashboard.
        .route("/events/history", get(event_history_handler))
        .route("/positions", post(arm_handler))
        // Dry run of an immediate arm: analysis, sizing and the rejection the
        // real arm would hit, with nothing persisted.
        .route("/entry/preview", post(preview_entry_handler::<E, S>))
        .route("/positions/:id", delete(cancel_or_close_handler))
        .route("/positions/:id/signal", post(signal_handler))
        .route("/queries/:id/approve", post(approve_query_handler))
        .route("/panic", post(panic_handler))
        // MonthlyHalt trigger (mutating)
        .route("/monthly-halt", post(monthly_halt_trigger_handler))
        // Manual reconciliation close (Slice 5B1)
        .route("/reconcile-close", post(reconcile_close_handler))
        // Manual acknowledgement of an unmatched income-ledger item.
        .route("/income/:exchange_income_id/ack", post(income_ack_handler::<E, S>));
    let authenticated = if has_funding {
        authenticated
            .route("/funding/quote", post(funding_quote_handler::<E, S>))
            .route("/funding/execute", post(funding_execute_handler::<E, S>))
            .route(
                "/funding/recover-spot-usdt-to-futures",
                post(funding_recover_spot_usdt_to_futures_handler::<E, S>),
            )
    } else {
        authenticated
    };
    let authenticated = authenticated
        .route("/funding/:id", get(funding_get_handler::<E, S>))
        .route("/funding", get(funding_list_handler::<E, S>))
        .route("/capital/refresh", post(capital_refresh_handler::<E, S>));
    #[cfg(feature = "postgres")]
    let authenticated = authenticated
        .route("/recovery/disposition", post(recovery_disposition_handler::<E, S>))
        .route("/recovery/release", post(recovery_release_handler::<E, S>))
        .route("/recovery/pending", get(recovery_pending_handler::<E, S>))
        .route("/venue/cash-reanchor", post(cash_reanchor::handler))
        .route("/venue/cutover", get(cutover::status_handler))
        .route("/venue/cutover/certify", post(cutover::certify_handler));
    #[cfg(feature = "postgres")]
    let authenticated = {
        let gate = Arc::clone(state.order_journal.gate());
        authenticated.route_layer(axum::middleware::from_fn(move |req: Request, next: Next| {
            let gate = Arc::clone(&gate);
            async move {
                if let Some(reason) = gate.read_only() {
                    if let Err(refusal) =
                        crate::cutover_mode::admit_read_only(reason, req.method(), req.uri().path())
                    {
                        return (
                            crate::cutover_mode::RouteRefusal::STATUS,
                            Json(ErrorResponse { error: refusal.error.to_string() }),
                        )
                            .into_response();
                    }
                }
                next.run(req).await
            }
        }))
    };
    let authenticated = authenticated.layer(auth_layer).with_state(state);

    read_only.merge(authenticated).layer(build_cors_layer())
}

// =============================================================================
// Operation permits (ADR-0056 step 7)
// =============================================================================

/// Run one mutating API operation under its permit, taken here: before any
/// manager lock, venue request or other mutation, and held until `work`
/// returns. Handlers pass `work` boxed: a whole operation's future is large. A
/// full class answers 503 `busy` and a stopping daemon 503 `stopping`, both at
/// once and with nothing done.
///
/// The operation runs in its own task, which owns the permit; the handler only
/// awaits its answer. A client that disconnects drops the handler, not the
/// operation, which runs on to completion. One that panics drops its permit
/// unfinished, so it is aborted and sets the latch, and the answer is 500.
async fn permitted<E, S, R>(
    state: &ApiState<E, S>,
    kind: OperationKind,
    work: impl std::future::Future<Output = R> + Send + 'static,
) -> Response
where
    E: ExchangePort + 'static,
    S: Store + 'static,
    R: IntoResponse + Send + 'static,
{
    match state.order_journal.acquire(kind) {
        Ok(permit) => match tokio::spawn(permit.run(work)).await {
            Ok(answer) => answer.into_response(),
            Err(failed) => {
                error!(kind = kind.as_str(), error = %failed, "API operation failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse { error: "operation failed".to_string() }),
                )
                    .into_response()
            },
        },
        Err(refusal) => {
            let error = match refusal {
                PermitRefusal::Busy(class) => {
                    crate::metrics::API_SLOT_BUSY.with_label_values(&[class.label()]).inc();
                    warn!(kind = kind.as_str(), class = class.label(), "API slot class full");
                    "busy"
                },
                PermitRefusal::Stopping(_) => "stopping",
            };
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse { error: error.to_string() }),
            )
                .into_response()
        },
    }
}

// =============================================================================
// Handlers
// =============================================================================

/// Build a CORS layer from the `ROBSON_CORS_ALLOWED_ORIGINS` env var.
/// Comma-separated origin URLs. Empty/unset → no CORS headers (preserves test
/// behavior).
fn build_cors_layer() -> CorsLayer {
    let raw = std::env::var("ROBSON_CORS_ALLOWED_ORIGINS").unwrap_or_default();
    let origins: Vec<HeaderValue> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|s| HeaderValue::from_str(s).ok())
        .collect();
    if origins.is_empty() {
        return CorsLayer::new();
    }
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::HeaderName::from_static("idempotency-key"),
        ])
}

/// Prometheus metrics endpoint.
///
/// Returns all registered metrics in the Prometheus exposition format.
/// Unauthenticated (read-only).
// =============================================================================
// Recovery (ADR-0056 step 7)
// =============================================================================

/// What to do about the liabilities an intent may have left. One choice in the
/// core; booking comes with step 8.
#[cfg(feature = "postgres")]
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LiabilityTreatment {
    UnbookedAccepted,
}

#[cfg(feature = "postgres")]
impl LiabilityTreatment {
    fn as_str(self) -> &'static str {
        match self {
            Self::UnbookedAccepted => "unbooked_accepted",
        }
    }
}

#[cfg(feature = "postgres")]
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum TerminalStatus {
    Filled,
    Cancelled,
    Expired,
    Rejected,
}

/// Evidence about one named order and its terminal state, with the venue's own
/// record of it attached. An observation that the account is empty has no shape
/// here, and neither does an operator's bare assertion: without a record, the
/// disposition to make is `accepted_risk`.
#[cfg(feature = "postgres")]
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TerminalEvidenceBody {
    /// The intent's client id, or for a cancel the venue reference of the order
    /// it cancels: a cancel's own id never reached the venue.
    order_ref: String,
    terminal_status: TerminalStatus,
    filled_qty: Decimal,
    /// Where the operator read it.
    source: String,
    observed_at: DateTime<Utc>,
    /// The venue's record of the order, as it was returned.
    venue_record: serde_json::Map<String, serde_json::Value>,
}

#[cfg(feature = "postgres")]
impl TerminalEvidenceBody {
    /// What no real order could have reported.
    fn impossibility(&self, now: DateTime<Utc>) -> Option<&'static str> {
        if self.filled_qty.is_sign_negative() && !self.filled_qty.is_zero() {
            return Some("filled_qty cannot be negative");
        }
        match self.terminal_status {
            TerminalStatus::Filled if self.filled_qty.is_zero() => {
                return Some("a filled order has a filled quantity");
            },
            TerminalStatus::Rejected if !self.filled_qty.is_zero() => {
                return Some("a rejected order filled nothing");
            },
            _ => {},
        }
        if self.source.trim().is_empty() {
            return Some("evidence needs its source");
        }
        if self.observed_at > now {
            return Some("evidence cannot come from the future");
        }
        if self.venue_record.is_empty() {
            return Some("evidence needs the venue's record");
        }
        None
    }
}

#[cfg(feature = "postgres")]
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DispositionKindBody {
    TerminalEvidence,
    AcceptedRisk,
}

#[cfg(feature = "postgres")]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DispositionBody {
    intent_id: Uuid,
    disposition_kind: DispositionKindBody,
    treatment: LiabilityTreatment,
    note: String,
    evidence: Option<TerminalEvidenceBody>,
}

#[cfg(feature = "postgres")]
#[derive(Debug, Serialize)]
struct DispositionResponse {
    decision_id: Uuid,
    boundary_b_blockers: i64,
}

/// `POST /recovery/disposition`: the operator's decision about one outstanding
/// intent, for the rollback boundary and the audit trail. It never sets a venue
/// outcome, never books and never touches admissions. Takes no manager lock.
#[cfg(feature = "postgres")]
async fn recovery_disposition_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    identity: Option<axum::Extension<OperatorIdentity>>,
    Json(body): Json<DispositionBody>,
) -> Result<Json<DispositionResponse>, (StatusCode, Json<ErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    use crate::order_journal_store::{
        record_disposition, Disposition, DispositionError, TerminalEvidence,
    };

    let fail = |status: StatusCode, message: &str| {
        (status, Json(ErrorResponse { error: message.to_string() }))
    };
    let Some(axum::Extension(identity)) = identity else {
        return Err(fail(StatusCode::UNAUTHORIZED, "a verified identity is required"));
    };
    // ADR-0056 step 8: this legacy decision opens an unbounded journal
    // transaction, so a balance account is refused before any SQL.
    crate::capability::require_position_account(
        &state.exchange.capabilities(),
        "recovery disposition",
    )
    .map_err(|error| fail(StatusCode::BAD_REQUEST, &error.to_string()))?;
    let note = body.note.trim();
    if note.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "a note is required"));
    }
    let terminal_evidence = match (body.disposition_kind, body.evidence) {
        (DispositionKindBody::TerminalEvidence, Some(evidence)) => {
            if let Some(impossibility) = evidence.impossibility(Utc::now()) {
                return Err(fail(StatusCode::BAD_REQUEST, impossibility));
            }
            Some(TerminalEvidence {
                order_ref: evidence.order_ref.clone(),
                filled_qty: evidence.filled_qty,
                document: serde_json::to_value(&evidence)
                    .map_err(|_| fail(StatusCode::BAD_REQUEST, "unusable evidence"))?,
            })
        },
        (DispositionKindBody::TerminalEvidence, None) => {
            return Err(fail(StatusCode::BAD_REQUEST, "terminal_evidence needs evidence"));
        },
        (DispositionKindBody::AcceptedRisk, None) => None,
        (DispositionKindBody::AcceptedRisk, Some(_)) => {
            return Err(fail(StatusCode::BAD_REQUEST, "accepted_risk carries no evidence"));
        },
    };
    let Some(pool) = &state.pg_pool else {
        return Err(fail(StatusCode::SERVICE_UNAVAILABLE, "no database is configured"));
    };

    let client_order_id: Option<String> =
        sqlx::query_scalar("SELECT client_order_id FROM order_intents WHERE intent_id = $1")
            .bind(body.intent_id)
            .fetch_optional(pool.as_ref())
            .await
            .map_err(|_| fail(StatusCode::SERVICE_UNAVAILABLE, "database unavailable"))?;
    let Some(client_order_id) = client_order_id else {
        return Err(fail(StatusCode::NOT_FOUND, "no such intent"));
    };
    // Still being worked on here, or not fully written: too early to decide.
    if state.order_journal.is_live(&client_order_id) {
        return Err(fail(StatusCode::CONFLICT, "the intent is still in flight"));
    }

    let disposition = Disposition {
        intent_id: body.intent_id,
        terminal_evidence,
        treatment: body.treatment.as_str(),
        note: note.to_string(),
        actor: identity.subject,
        auth_kind: identity.auth.as_str(),
    };
    match record_disposition(pool, &disposition).await {
        Ok(receipt) => Ok(Json(DispositionResponse {
            decision_id: receipt.decision_id,
            boundary_b_blockers: receipt.boundary_b_blockers,
        })),
        Err(error @ DispositionError::NotFound) => {
            Err(fail(StatusCode::NOT_FOUND, &error.to_string()))
        },
        Err(error @ DispositionError::NotOutstanding) => {
            Err(fail(StatusCode::CONFLICT, &error.to_string()))
        },
        Err(
            error @ (DispositionError::EvidenceForAnotherOrder
            | DispositionError::ImpossibleQuantity),
        ) => Err(fail(StatusCode::BAD_REQUEST, &error.to_string())),
        Err(DispositionError::Database(error)) => {
            tracing::error!(%error, "Recording a disposition failed");
            Err(fail(StatusCode::SERVICE_UNAVAILABLE, "database unavailable"))
        },
    }
}

/// `POST /recovery/release` (ADR-0056 step 7, PR F, design §2.7): the
/// operator's audited acceptance of the risk behind every open incident and
/// uncertain intent up to the generation quoted, which must be the current one
/// (`GET /recovery/pending` shows it).
#[cfg(feature = "postgres")]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseBody {
    generation: i64,
    note: String,
    /// The accounting treatment of the remaining liabilities.
    treatment: LiabilityTreatment,
}

/// What a release did.
#[derive(Debug, Serialize, Deserialize)]
pub struct ReleaseResponse {
    pub decision_id: Uuid,
    pub generation: i64,
    pub intents_tombstoned: u64,
    pub incidents_released: u64,
    /// Whether the admission fence opened. False when an occurrence moved the
    /// generation meanwhile: the newer incident stays open, and so does the
    /// fence.
    pub fence_open: bool,
}

/// Why a release was refused, with what the operator needs to retry it.
#[derive(Debug, Serialize, Deserialize)]
pub struct ReleaseRefusedResponse {
    /// `latched`, `stale`, `persisting` or `release_not_completed`.
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<usize>,
}

/// Release is risk acceptance, never finality: it sets no venue outcome and
/// books nothing. It takes no slot and no manager lock. Refused while the
/// latch is set (a restart clears it), for a stale generation, and while
/// anything waits to persist; then one transaction tombstones the uncertain
/// intents at or below the generation and releases the incidents it covers,
/// and the fence opens only if the generation did not move meanwhile.
#[cfg(feature = "postgres")]
async fn recovery_release_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    identity: Option<axum::Extension<OperatorIdentity>>,
    Json(body): Json<ReleaseBody>,
) -> Result<Json<ReleaseResponse>, (StatusCode, Json<ReleaseRefusedResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    use robson_exec::order_journal::{ReleaseRecord, ReleaseRefusal};

    let refused = |status: StatusCode, error: &str| {
        (
            status,
            Json(ReleaseRefusedResponse {
                error: error.to_string(),
                current_generation: None,
                pending: None,
            }),
        )
    };
    let Some(axum::Extension(identity)) = identity else {
        return Err(refused(StatusCode::UNAUTHORIZED, "a verified identity is required"));
    };
    let note = body.note.trim();
    if note.is_empty() {
        return Err(refused(StatusCode::BAD_REQUEST, "a note is required"));
    }
    let record = ReleaseRecord {
        decision_id: Uuid::now_v7(),
        generation: body.generation,
        actor: identity.subject,
        auth_kind: identity.auth.as_str(),
        note: note.to_string(),
        treatment: body.treatment.as_str(),
        decided_at: Utc::now(),
    };
    let (actor, auth_kind) = (record.actor.clone(), record.auth_kind);
    let released = state.order_journal.release(record).await;
    crate::metrics::observe_fence(&state.order_journal);
    match released {
        Ok(receipt) => {
            warn!(
                %actor,
                auth_kind,
                generation = receipt.generation,
                intents_tombstoned = receipt.counts.intents_tombstoned,
                incidents_released = receipt.counts.incidents_released,
                fence_open = receipt.fence_open,
                decision_id = %receipt.decision_id,
                "Recovery release recorded: risk accepted, nothing booked"
            );
            Ok(Json(ReleaseResponse {
                decision_id: receipt.decision_id,
                generation: receipt.generation,
                intents_tombstoned: receipt.counts.intents_tombstoned,
                incidents_released: receipt.counts.incidents_released,
                fence_open: receipt.fence_open,
            }))
        },
        Err(ReleaseRefusal::Latched) => Err(refused(StatusCode::CONFLICT, "latched")),
        Err(ReleaseRefusal::AwaitsBalanceRelease) => {
            Err(refused(StatusCode::CONFLICT, "balance_release_required"))
        },
        Err(ReleaseRefusal::Stale { current }) => Err((
            StatusCode::CONFLICT,
            Json(ReleaseRefusedResponse {
                error: "stale".to_string(),
                current_generation: Some(current),
                pending: None,
            }),
        )),
        Err(ReleaseRefusal::Persisting { pending }) => Err((
            StatusCode::CONFLICT,
            Json(ReleaseRefusedResponse {
                error: "persisting".to_string(),
                current_generation: None,
                pending: Some(pending),
            }),
        )),
        Err(ReleaseRefusal::Backend(error)) => {
            tracing::error!(%error, "Recovery release did not complete; the fence stays closed");
            Err(refused(StatusCode::SERVICE_UNAVAILABLE, "release_not_completed"))
        },
    }
}

/// Items of one page of the pending list.
pub const PENDING_PAGE_SIZE: usize = 100;

/// One page of a pending collection, with its total.
#[derive(Debug, Serialize, Deserialize)]
pub struct PendingPage<T> {
    pub total: u64,
    pub items: Vec<T>,
}

impl<T> PendingPage<T> {
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    /// The page starting at `offset`, the one offset every collection of a
    /// request shares.
    fn of(all: Vec<T>, offset: usize) -> Self {
        let total = all.len() as u64;
        let items = all.into_iter().skip(offset).take(PENDING_PAGE_SIZE);
        Self { total, items: items.collect() }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PendingIncident {
    pub reason: String,
    pub first_at: chrono::DateTime<Utc>,
    pub last_at: chrono::DateTime<Utc>,
    pub count: i64,
    pub first_generation: i64,
    pub last_generation: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PendingIntent {
    pub intent_id: Uuid,
    pub client_order_id: String,
    pub kind: String,
    pub position_id: Option<Uuid>,
    pub cancels_order_id: Option<String>,
    pub uncertain_at: Option<chrono::DateTime<Utc>>,
    pub uncertain_generation: i64,
    pub created_at: chrono::DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PendingOperation {
    /// The permit's kind; `None` for an operation without one.
    pub permit: Option<String>,
    pub intents: Vec<PendingOperationIntent>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PendingOperationIntent {
    pub client_order_id: String,
    pub kind: String,
    pub send_started: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PendingWrite {
    /// `intent`, `suspension` or `incident`.
    pub kind: String,
    /// The client id, the stream key or the incident's reason.
    pub key: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PendingStream {
    pub stream_key: String,
    pub stream_kind: String,
    pub failed_seq: Option<i64>,
    pub repaired_through_seq: Option<i64>,
    pub month: Option<NaiveDate>,
    pub error: String,
    pub repair_error: Option<String>,
    pub suspended_at: chrono::DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PendingLeg {
    pub position_id: Uuid,
    pub symbol: String,
    pub side: String,
    pub state: String,
    pub updated_at: chrono::DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PendingEpoch {
    pub epoch_seq: i64,
    /// Why this start was unclean; absent when it was clean.
    pub unclean_reason: Option<String>,
}

/// `GET /recovery/pending` (design §2.8): what is unresolved and what a
/// release would cover. Each collection is one page of at most 100 with its
/// total; `?page=` selects the same page of each.
#[derive(Debug, Serialize, Deserialize)]
pub struct PendingResponse {
    /// The current generation: the one a release must quote.
    pub generation: i64,
    pub fenced: bool,
    pub latch: bool,
    pub aborted_operations: u64,
    pub unpermitted_mutations: u64,
    pub epoch: Option<PendingEpoch>,
    pub page: usize,
    pub incidents: PendingPage<PendingIncident>,
    /// Stamped, with no outcome and no tombstone: what a release quoting
    /// their generation or a later one tombstones.
    pub uncertain_intents: PendingPage<PendingIntent>,
    /// From `operations_in_flight`: never released.
    pub in_flight: PendingPage<PendingOperation>,
    /// From `persistence_pending`: a release answers `persisting` while any.
    pub persisting: PendingPage<PendingWrite>,
    pub suspended_streams: PendingPage<PendingStream>,
    /// Legs now `entering` or `exiting`.
    pub legs_in_flight: PendingPage<PendingLeg>,
    /// The orphan sweep's last report of the `ins-` orders it withheld
    /// (design §2.9).
    pub withheld_protective_orders: PendingWithheld,
}

/// The orphan sweep's last report: at most 500 orders listed, `total`
/// counting every one withheld, `truncated` when some are not listed. The veto
/// applied to every one.
#[derive(Debug, Serialize, Deserialize)]
pub struct PendingWithheld {
    pub total: u64,
    pub truncated: bool,
    /// When the last scan reported; absent before the first.
    pub at: Option<chrono::DateTime<Utc>>,
    pub items: Vec<PendingWithheldOrder>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PendingWithheldOrder {
    pub symbol: String,
    pub exchange_order_id: String,
    pub client_order_id: String,
}

#[cfg(feature = "postgres")]
#[derive(Debug, Deserialize)]
struct PendingQuery {
    page: Option<usize>,
}

/// The pending list: memory (the gate, `operations_in_flight`,
/// `persistence_pending`) and six SQL queries, a count and a page for each of
/// three durable collections. No venue request, no manager lock. It requires
/// an identity itself, as release and disposition do: with neither Google
/// auth nor the legacy token configured the router lets a request through
/// unauthenticated, and this answers 401 then.
#[cfg(feature = "postgres")]
async fn recovery_pending_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    identity: Option<axum::Extension<OperatorIdentity>>,
    Query(query): Query<PendingQuery>,
) -> Result<Json<PendingResponse>, (StatusCode, Json<ErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let fail = |status: StatusCode, message: &str| {
        (status, Json(ErrorResponse { error: message.to_string() }))
    };
    if identity.is_none() {
        return Err(fail(StatusCode::UNAUTHORIZED, "a verified identity is required"));
    }
    let (Some(pool), Some(tenant_id)) = (&state.pg_pool, state.tenant_id) else {
        return Err(fail(StatusCode::SERVICE_UNAVAILABLE, "no database is configured"));
    };
    let page = query.page.unwrap_or(0);
    // One offset for every collection, saturated once: a page past every total
    // is empty in each, memory and SQL alike, and never overflows.
    let offset = page.saturating_mul(PENDING_PAGE_SIZE);
    let sql_offset = i64::try_from(offset).unwrap_or(i64::MAX);
    let limit = PENDING_PAGE_SIZE as i64;
    let journal = &state.order_journal;
    let gate = journal.gate().snapshot();

    let incidents = journal
        .gate()
        .open_incidents()
        .into_iter()
        .map(|incident| PendingIncident {
            reason: incident.reason.as_str().to_string(),
            first_at: incident.first_at,
            last_at: incident.last_at,
            count: incident.count,
            first_generation: incident.first_generation,
            last_generation: incident.last_generation,
        })
        .collect();
    let in_flight = journal
        .operations_in_flight_view()
        .into_iter()
        .map(|operation| PendingOperation {
            permit: operation.permit.map(|kind| kind.as_str().to_string()),
            intents: operation
                .intents
                .into_iter()
                .map(|(client_order_id, kind, send_started)| PendingOperationIntent {
                    client_order_id,
                    kind: kind.as_str().to_string(),
                    send_started,
                })
                .collect(),
        })
        .collect();
    let persisting = journal
        .pending_entries()
        .into_iter()
        .map(|entry| {
            use robson_exec::order_journal::PendingEntry;
            let (kind, key) = match entry {
                PendingEntry::Intent(id) => ("intent", id),
                PendingEntry::Suspension(key) => ("suspension", key),
                PendingEntry::Incident(reason) => ("incident", reason.as_str().to_string()),
            };
            PendingWrite { kind: kind.to_string(), key }
        })
        .collect();

    let unavailable = |error: sqlx::Error| {
        tracing::error!(%error, "Reading the pending list failed");
        fail(StatusCode::SERVICE_UNAVAILABLE, "database unavailable")
    };
    const UNCERTAIN: &str = "FROM order_intents WHERE tenant_id = $1 \
        AND uncertain_generation IS NOT NULL AND venue_outcome IS NULL AND NOT not_sent \
        AND disposition_kind IS NULL";
    let uncertain_total: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) {UNCERTAIN}"))
        .bind(tenant_id)
        .fetch_one(pool.as_ref())
        .await
        .map_err(unavailable)?;
    type IntentRow = (
        Uuid,
        String,
        String,
        Option<Uuid>,
        Option<String>,
        Option<chrono::DateTime<Utc>>,
        i64,
        chrono::DateTime<Utc>,
    );
    let uncertain: Vec<IntentRow> = sqlx::query_as(&format!(
        "SELECT intent_id, client_order_id, kind, position_id, cancels_order_id, uncertain_at, \
         uncertain_generation, created_at {UNCERTAIN} \
         ORDER BY uncertain_generation, created_at LIMIT $2 OFFSET $3"
    ))
    .bind(tenant_id)
    .bind(limit)
    .bind(sql_offset)
    .fetch_all(pool.as_ref())
    .await
    .map_err(unavailable)?;

    const SUSPENDED: &str = "FROM stream_suspensions WHERE tenant_id = $1 AND cleared_at IS NULL";
    let suspended_total: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) {SUSPENDED}"))
        .bind(tenant_id)
        .fetch_one(pool.as_ref())
        .await
        .map_err(unavailable)?;
    type StreamRow = (
        String,
        String,
        Option<i64>,
        Option<i64>,
        Option<NaiveDate>,
        String,
        Option<String>,
        chrono::DateTime<Utc>,
    );
    let suspended: Vec<StreamRow> = sqlx::query_as(&format!(
        "SELECT stream_key, stream_kind, failed_seq, repaired_through_seq, month, error, \
         repair_error, suspended_at {SUSPENDED} ORDER BY suspended_at LIMIT $2 OFFSET $3"
    ))
    .bind(tenant_id)
    .bind(limit)
    .bind(sql_offset)
    .fetch_all(pool.as_ref())
    .await
    .map_err(unavailable)?;

    const LEGS: &str = "FROM positions_current WHERE tenant_id = $1 \
        AND state IN ('entering', 'exiting')";
    let legs_total: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) {LEGS}"))
        .bind(tenant_id)
        .fetch_one(pool.as_ref())
        .await
        .map_err(unavailable)?;
    let legs: Vec<(Uuid, String, String, String, chrono::DateTime<Utc>)> =
        sqlx::query_as(&format!(
            "SELECT position_id, symbol, side, state, updated_at {LEGS} \
             ORDER BY updated_at LIMIT $2 OFFSET $3"
        ))
        .bind(tenant_id)
        .bind(limit)
        .bind(sql_offset)
        .fetch_all(pool.as_ref())
        .await
        .map_err(unavailable)?;

    let total = |count: i64| u64::try_from(count).unwrap_or(0);
    let report = journal.withheld_report();
    let withheld_protective_orders = PendingWithheld {
        total: report.total,
        truncated: report.truncated,
        at: report.at,
        items: report
            .orders
            .into_iter()
            .skip(offset)
            .take(PENDING_PAGE_SIZE)
            .map(|order| PendingWithheldOrder {
                symbol: order.symbol,
                exchange_order_id: order.exchange_order_id,
                client_order_id: order.client_order_id,
            })
            .collect(),
    };
    Ok(Json(PendingResponse {
        generation: gate.generation,
        fenced: gate.fenced,
        latch: journal.latch_set(),
        aborted_operations: gate.aborted,
        unpermitted_mutations: gate.unpermitted,
        epoch: journal.gate().epoch().map(|epoch| PendingEpoch {
            epoch_seq: epoch.epoch_seq,
            unclean_reason: epoch.unclean_reason.map(str::to_string),
        }),
        page,
        incidents: PendingPage::of(incidents, offset),
        uncertain_intents: PendingPage {
            total: total(uncertain_total),
            items: uncertain
                .into_iter()
                .map(|row| PendingIntent {
                    intent_id: row.0,
                    client_order_id: row.1,
                    kind: row.2,
                    position_id: row.3,
                    cancels_order_id: row.4,
                    uncertain_at: row.5,
                    uncertain_generation: row.6,
                    created_at: row.7,
                })
                .collect(),
        },
        in_flight: PendingPage::of(in_flight, offset),
        persisting: PendingPage::of(persisting, offset),
        suspended_streams: PendingPage {
            total: total(suspended_total),
            items: suspended
                .into_iter()
                .map(|row| PendingStream {
                    stream_key: row.0,
                    stream_kind: row.1,
                    failed_seq: row.2,
                    repaired_through_seq: row.3,
                    month: row.4,
                    error: row.5,
                    repair_error: row.6,
                    suspended_at: row.7,
                })
                .collect(),
        },
        legs_in_flight: PendingPage {
            total: total(legs_total),
            items: legs
                .into_iter()
                .map(|(position_id, symbol, side, state, updated_at)| PendingLeg {
                    position_id,
                    symbol,
                    side,
                    state,
                    updated_at,
                })
                .collect(),
        },
        withheld_protective_orders,
    }))
}

async fn metrics_handler() -> impl IntoResponse {
    let body = crate::metrics::render();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
        body,
    )
}

/// Map only this pure account-kind refusal to HTTP 400. Existing supported
/// account errors retain each handler's current mapping.
fn account_operation_refusal<E: ExchangePort>(
    exchange: &E,
    operation: &'static str,
) -> Option<Response> {
    crate::capability::require_position_account(&exchange.capabilities(), operation)
        .err()
        .map(|error| {
            (StatusCode::BAD_REQUEST, Json(ErrorResponse { error: error.to_string() }))
                .into_response()
        })
}

#[cfg(feature = "postgres")]
fn funding_service<E, S>(
    state: &ApiState<E, S>,
) -> Result<crate::funding::FundingService<E, S>, (StatusCode, Json<ErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let (Some(pool), Some(tenant_id)) = (&state.pg_pool, state.tenant_id) else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse {
                error: "funding_store_unavailable".to_string(),
            }),
        ));
    };
    Ok(crate::funding::FundingService::new(
        pool.clone(),
        tenant_id,
        state.exchange.clone(),
        state.position_manager.clone(),
        state.funding.clone(),
    )
    .with_route_mode(state.funding_route_mode))
}

#[cfg(feature = "postgres")]
async fn funding_quote_handler<E, S>(State(state): State<Arc<ApiState<E, S>>>) -> impl IntoResponse
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    if let Some(response) = account_operation_refusal(state.exchange.as_ref(), "funding") {
        return response;
    }

    match funding_service(&state) {
        Ok(service) => match service.quote().await {
            Ok(quote) => (StatusCode::OK, Json(quote)).into_response(),
            Err(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse { error: error.to_string() }),
            )
                .into_response(),
        },
        Err(response) => response.into_response(),
    }
}

#[cfg(not(feature = "postgres"))]
async fn funding_quote_handler<E, S>(State(state): State<Arc<ApiState<E, S>>>) -> impl IntoResponse
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    if let Some(response) = account_operation_refusal(state.exchange.as_ref(), "funding") {
        return response;
    }

    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ErrorResponse {
            error: "funding_store_unavailable".to_string(),
        }),
    )
        .into_response()
}

/// `POST /funding/execute`, ordinary class: the saga can convert and transfer
/// before it reaches the manager, so the slot is taken first.
#[cfg(feature = "postgres")]
async fn funding_execute_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    headers: HeaderMap,
    Json(request): Json<ExecuteFundingRequest>,
) -> Response
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    if let Some(response) = account_operation_refusal(state.exchange.as_ref(), "funding") {
        return response;
    }

    let work = Box::pin(funding_execute(State(Arc::clone(&state)), headers, Json(request)));
    permitted(&state, OperationKind::FundingExecute, work).await
}

#[cfg(feature = "postgres")]
async fn funding_execute<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    headers: HeaderMap,
    Json(request): Json<ExecuteFundingRequest>,
) -> impl IntoResponse
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    if let Some(response) = account_operation_refusal(state.exchange.as_ref(), "funding") {
        return response;
    }

    if !state.funding.enabled {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "funding_disabled" })),
        )
            .into_response();
    }
    let Some(idempotency_key) =
        headers.get("Idempotency-Key").and_then(|value| value.to_str().ok())
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "missing_idempotency_key".to_string(),
            }),
        )
            .into_response();
    };

    match funding_service(&state) {
        Ok(service) => match service.execute(request.quote_id, idempotency_key).await {
            Ok(response) => (StatusCode::OK, Json(response)).into_response(),
            Err(error) if error.to_string().contains("quote_expired") => (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse { error: "quote_expired".to_string() }),
            )
                .into_response(),
            Err(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse { error: error.to_string() }),
            )
                .into_response(),
        },
        Err(response) => response.into_response(),
    }
}

#[cfg(not(feature = "postgres"))]
async fn funding_execute_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    _headers: HeaderMap,
    Json(_request): Json<ExecuteFundingRequest>,
) -> impl IntoResponse
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    if let Some(response) = account_operation_refusal(state.exchange.as_ref(), "funding") {
        return response;
    }

    if !state.funding.enabled {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "funding_disabled" })),
        )
            .into_response();
    }
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({ "error": "funding_store_unavailable" })),
    )
        .into_response()
}

/// `POST /funding/recover-spot-usdt-to-futures`. A request that executes takes
/// an ordinary slot before its first venue read; a dry run mutates nothing and
/// takes none.
async fn funding_recover_spot_usdt_to_futures_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Json(request): Json<FundingRecoverSpotUsdtRequest>,
) -> Response
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    if let Some(response) = account_operation_refusal(state.exchange.as_ref(), "funding") {
        return response;
    }

    let executes = request.execute && !request.dry_run;
    let work = Box::pin(recover_spot_usdt(State(Arc::clone(&state)), Json(request)));
    if !executes {
        return work.await.into_response();
    }
    permitted(&state, OperationKind::RecoverSpotUsdt, work).await
}

async fn recover_spot_usdt<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Json(request): Json<FundingRecoverSpotUsdtRequest>,
) -> impl IntoResponse
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    if let Some(response) = account_operation_refusal(state.exchange.as_ref(), "funding") {
        return response;
    }

    const CONFIRM: &str = "TRANSFER_SPOT_USDT_TO_FUTURES";
    const TRANSFER_TYPE: UniversalTransferType = UniversalTransferType::MainUmfuture;

    fn bad_request(message: &str) -> axum::response::Response {
        (StatusCode::BAD_REQUEST, Json(ErrorResponse { error: message.to_string() }))
            .into_response()
    }

    let asset = request.asset.trim().to_uppercase();
    if asset != "USDT" {
        return bad_request("only_usdt_recovery_is_supported");
    }

    let dry_run = request.dry_run || !request.execute;
    if !dry_run && request.confirm.as_deref() != Some(CONFIRM) {
        return bad_request("missing_exact_confirmation");
    }

    let spot_balances = match state.exchange.get_spot_account_balances().await {
        Ok(balances) => balances,
        Err(error) => {
            return (StatusCode::BAD_GATEWAY, Json(ErrorResponse { error: error.to_string() }))
                .into_response()
        },
    };
    let spot_usdt_before = spot_balances
        .iter()
        .find(|balance| balance.asset.eq_ignore_ascii_case("USDT"))
        .map(|balance| balance.free)
        .unwrap_or(Decimal::ZERO);

    let futures_before = match state.exchange.get_futures_balance().await {
        Ok(balance) => balance,
        Err(error) => {
            return (StatusCode::BAD_GATEWAY, Json(ErrorResponse { error: error.to_string() }))
                .into_response()
        },
    };

    let amount = request.amount.unwrap_or(spot_usdt_before);
    if amount <= Decimal::ZERO {
        return bad_request("amount_must_be_positive");
    }
    if amount > spot_usdt_before {
        return bad_request("insufficient_spot_usdt");
    }

    let correlation_id = request
        .correlation_id
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| funding_recovery_correlation_id(amount));
    let transfer_history_start = Utc::now() - ChronoDuration::days(7);
    let existing_transfer =
        match state.exchange.get_transfer_history(TRANSFER_TYPE, transfer_history_start).await {
            Ok(transfers) => transfers.into_iter().find(|transfer| {
                transfer.client_tran_key.as_deref() == Some(correlation_id.as_str())
                    && transfer.asset.eq_ignore_ascii_case("USDT")
                    && transfer.amount == amount
                    && transfer.transfer_type == TRANSFER_TYPE
            }),
            Err(error) => {
                return (StatusCode::BAD_GATEWAY, Json(ErrorResponse { error: error.to_string() }))
                    .into_response()
            },
        };

    let mut transfer_id = existing_transfer.as_ref().map(|transfer| transfer.transfer_id.0.clone());
    let idempotent_skip = existing_transfer.is_some();
    if !dry_run && transfer_id.is_none() {
        match state
            .exchange
            .universal_transfer("USDT", amount, TRANSFER_TYPE, &correlation_id)
            .await
        {
            Ok(id) => transfer_id = Some(id.0),
            Err(error) => {
                return (StatusCode::BAD_GATEWAY, Json(ErrorResponse { error: error.to_string() }))
                    .into_response()
            },
        }
    }

    let moved_amount = if dry_run || idempotent_skip {
        Decimal::ZERO
    } else {
        amount
    };
    let (
        spot_usdt_after_actual,
        futures_usdt_wallet_after_actual,
        futures_usdt_available_after_actual,
    ) = if dry_run {
        (None, None, None)
    } else {
        let spot_after = match state.exchange.get_spot_account_balances().await {
            Ok(balances) => balances
                .iter()
                .find(|balance| balance.asset.eq_ignore_ascii_case("USDT"))
                .map(|balance| balance.free)
                .unwrap_or(Decimal::ZERO),
            Err(error) => {
                return (StatusCode::BAD_GATEWAY, Json(ErrorResponse { error: error.to_string() }))
                    .into_response()
            },
        };
        let futures_after = match state.exchange.get_futures_balance().await {
            Ok(balance) => balance,
            Err(error) => {
                return (StatusCode::BAD_GATEWAY, Json(ErrorResponse { error: error.to_string() }))
                    .into_response()
            },
        };
        (
            Some(spot_after),
            Some(futures_after.wallet_balance),
            Some(futures_after.available_balance),
        )
    };

    (
        StatusCode::OK,
        Json(FundingRecoverSpotUsdtResponse {
            correlation_id,
            asset,
            amount,
            from: "spot".to_string(),
            to: "futures".to_string(),
            transfer_type: "MAIN_UMFUTURE".to_string(),
            spot_usdt_before,
            futures_usdt_wallet_before: futures_before.wallet_balance,
            futures_usdt_available_before: futures_before.available_balance,
            spot_usdt_after_expected: spot_usdt_before - moved_amount,
            futures_usdt_wallet_after_expected: futures_before.wallet_balance + moved_amount,
            spot_usdt_after_actual,
            futures_usdt_wallet_after_actual,
            futures_usdt_available_after_actual,
            transfer_id,
            dry_run,
            idempotent_skip,
        }),
    )
        .into_response()
}

fn funding_recovery_correlation_id(amount: Decimal) -> String {
    format!("rbx-recover-spot-to-futures-usdt-{}", amount.normalize())
}

#[cfg(feature = "postgres")]
async fn funding_get_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Path(id): Path<Uuid>,
) -> impl IntoResponse
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    match funding_service(&state) {
        Ok(service) => match service.get(id).await {
            Ok(view) => (StatusCode::OK, Json(view)).into_response(),
            Err(error) => (StatusCode::NOT_FOUND, Json(ErrorResponse { error: error.to_string() }))
                .into_response(),
        },
        Err(response) => response.into_response(),
    }
}

#[cfg(not(feature = "postgres"))]
async fn funding_get_handler<E, S>(
    State(_state): State<Arc<ApiState<E, S>>>,
    Path(_id): Path<Uuid>,
) -> impl IntoResponse
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ErrorResponse {
            error: "funding_store_unavailable".to_string(),
        }),
    )
}

#[cfg(feature = "postgres")]
async fn funding_list_handler<E, S>(State(state): State<Arc<ApiState<E, S>>>) -> impl IntoResponse
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    match funding_service(&state) {
        Ok(service) => match service.list().await {
            Ok(rows) => (StatusCode::OK, Json(rows)).into_response(),
            Err(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse { error: error.to_string() }),
            )
                .into_response(),
        },
        Err(response) => response.into_response(),
    }
}

#[cfg(not(feature = "postgres"))]
async fn funding_list_handler<E, S>(State(_state): State<Arc<ApiState<E, S>>>) -> impl IntoResponse
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ErrorResponse {
            error: "funding_store_unavailable".to_string(),
        }),
    )
}

async fn capital_refresh_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
) -> impl IntoResponse
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    // ADR-0056 step 8l-8c1: a balance account's refresh is a fresh snapshot
    // and its sync, never a futures balance read.
    #[cfg(feature = "postgres")]
    {
        let manager = state.position_manager.read().await;
        if let Some(observed) = manager.observe_balance_capital().await {
            use crate::position_manager::capital_owner::CapitalSync;
            return match observed {
                Ok(CapitalSync::Applied | CapitalSync::Stale) => (
                    StatusCode::OK,
                    Json(CapitalRefreshResponse { capital: manager.engine_capital() }),
                )
                    .into_response(),
                Ok(other) => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(ErrorResponse {
                        error: format!(
                            "balance snapshot gave no capital ({}): engine capital unchanged",
                            other.label()
                        ),
                    }),
                )
                    .into_response(),
                Err(failure) => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(ErrorResponse {
                        error: format!(
                            "balance snapshot unanswered ({failure}): engine capital unchanged"
                        ),
                    }),
                )
                    .into_response(),
            };
        }
    }
    if let Some(response) = account_operation_refusal(state.exchange.as_ref(), "capital refresh") {
        return response;
    }

    match refresh_capital_from_exchange(&state.exchange, &state.position_manager).await {
        Ok(capital) => (StatusCode::OK, Json(CapitalRefreshResponse { capital })).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse { error: error.to_string() }),
        )
            .into_response(),
    }
}

pub(crate) async fn refresh_capital_from_exchange<E, S>(
    exchange: &Arc<E>,
    position_manager: &Arc<RwLock<PositionManager<E, S>>>,
) -> Result<Decimal, DaemonError>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    crate::capability::require_position_account(&exchange.capabilities(), "capital refresh")?;
    let balance = exchange.get_futures_balance().await?;
    let capital = balance.wallet_balance;
    if capital <= Decimal::ZERO {
        return Err(DaemonError::Config(format!(
            "Exchange reports zero or negative wallet balance: {capital}"
        )));
    }
    let manager = position_manager.read().await;
    manager.update_engine_capital(capital);
    Ok(capital)
}

/// Liveness probe for Kubernetes - checks if the process is alive.
///
/// This endpoint always returns 200 OK if the process is running.
/// Used by Kubernetes to determine if the pod should be restarted.
async fn health_liveness() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    })
}

/// Readiness probe for Kubernetes - checks if the service is ready to accept
/// traffic.
///
/// Checks database connectivity via the configured store. The response retains
/// a Binance field for compatibility, but no exchange probe is implemented.
/// `venue` reports the selected venue from state the daemon already holds; it
/// does not affect `status` or the HTTP code.
///
/// Returns 200 OK if all checks pass, 503 Service Unavailable otherwise.
async fn health_readiness<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
) -> Result<Json<ReadinessResponse>, (StatusCode, Json<ReadinessResponse>)>
where
    E: Venue + 'static,
    S: Store + 'static,
{
    let database_ok;

    // Check PostgreSQL connectivity with a real ping when pool is configured.
    // Falls back to MemoryStore check (always OK) when Postgres is not wired.
    #[cfg(feature = "postgres")]
    {
        if let Some(pool) = &state.pg_pool {
            database_ok = sqlx::query("SELECT 1").execute(pool.as_ref()).await.is_ok();
        } else {
            // No PG configured: readiness passes (foundation mode without DB)
            database_ok = true;
        }
    }
    #[cfg(not(feature = "postgres"))]
    {
        database_ok = true;
    }

    // Compatibility field only: no live Binance probe is implemented. This is
    // the Kubernetes readiness probe, so no venue request belongs here; use
    // `venue.id` for the selection. Nothing in /readyz is evidence of
    // reachability.
    let binance_ok = true;

    let checks = ReadinessChecks {
        database: if database_ok {
            "ok".to_string()
        } else {
            "failed".to_string()
        },
        binance_api: if binance_ok {
            "ok".to_string()
        } else {
            "failed".to_string()
        },
    };

    let response = ReadinessResponse {
        status: if database_ok && binance_ok {
            "ready".to_string()
        } else {
            "not_ready".to_string()
        },
        checks,
        venue: venue_readiness(state.exchange.as_ref(), &state.venue_feed).await,
        timestamp: chrono::Utc::now().to_rfc3339(),
    };

    if database_ok && binance_ok {
        Ok(Json(response))
    } else {
        Err((StatusCode::SERVICE_UNAVAILABLE, Json(response)))
    }
}

/// Valuation age that invalidates eligibility (ADR-0056 §2.4, proposed
/// `ROBSON_VALUATION_MAX_AGE`).
const VENUE_VALUATION_MAX_AGE: Duration = Duration::from_secs(60);

/// Compute `/readyz.venue` from state the daemon already holds: no venue
/// request. A ping says nothing about execution eligibility, so what the daemon
/// does not track yet is reported as a reason, never assumed fresh; only the
/// feed's valuation has freshness data today.
async fn venue_readiness<E: Venue + ?Sized>(venue: &E, feed: &VenueFeedView) -> VenueReadiness {
    let mut reasons = vec![
        "rules_freshness_not_tracked".to_string(),
        "costs_freshness_not_tracked".to_string(),
        "account_observation_freshness_not_tracked".to_string(),
    ];

    if feed.symbols.is_empty() {
        reasons.push("valuation_no_feed_symbols".to_string());
    }
    {
        let prices = feed.prices.read().await;
        for symbol in &feed.symbols {
            let key = FeedKey::new(venue.id().clone(), symbol.clone());
            match prices.get(&key) {
                None => reasons.push(format!("valuation_missing:{}", symbol.as_pair())),
                Some((_, seen_at)) if seen_at.elapsed() > VENUE_VALUATION_MAX_AGE => {
                    reasons.push(format!("valuation_stale:{}", symbol.as_pair()));
                },
                Some(_) => {},
            }
        }
    }

    VenueReadiness {
        id: venue.id().clone(),
        kind: venue.capabilities().market_kind,
        eligible: reasons.is_empty(),
        reasons,
    }
}

/// Health check endpoint.
async fn health_handler() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "healthy".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    })
}

const EVENT_HISTORY_LIMIT: i64 = 100;

fn utc_day_bounds(
    date: &str,
) -> Result<(NaiveDate, chrono::DateTime<Utc>, chrono::DateTime<Utc>), &'static str> {
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map_err(|_| "date must be a valid UTC day in YYYY-MM-DD format")?;
    let next_day = day.succ_opt().ok_or("date is outside the supported range")?;
    let from = day.and_hms_opt(0, 0, 0).ok_or("date is outside the supported range")?.and_utc();
    let to = next_day
        .and_hms_opt(0, 0, 0)
        .ok_or("date is outside the supported range")?
        .and_utc();
    Ok((day, from, to))
}

/// Return the newest durable audit events for one UTC calendar day.
async fn event_history_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Query(query): Query<EventHistoryQuery>,
) -> impl IntoResponse
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let (day, from, to) = match utc_day_bounds(&query.date) {
        Ok(bounds) => bounds,
        Err(error) => {
            return (StatusCode::BAD_REQUEST, Json(ErrorResponse { error: error.to_string() }))
                .into_response();
        },
    };

    #[cfg(feature = "postgres")]
    {
        let (Some(pool), Some(tenant_id)) = (&state.pg_pool, state.tenant_id) else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse {
                    error: "event history is unavailable".to_string(),
                }),
            )
                .into_response();
        };

        // Audit-only heartbeat ticks (ADR-0049) are telemetry, not history:
        // at one row per market trade they would fill the whole page and
        // evict every decision event from the operator feed. The same goes
        // for watermark steps.
        let options = QueryOptions::new(tenant_id)
            .time_range(from, to)
            .exclude_event_type("position_monitor_tick")
            // Bounded watermark persistence (#192) is state, not a decision:
            // the card already shows the extreme, the feed should not list
            // every step of it.
            .exclude_event_type("favorable_extreme_advanced")
            .limit(EVENT_HISTORY_LIMIT)
            .descending();
        let envelopes = match query_events(pool.as_ref(), options).await {
            Ok(events) => events,
            Err(error) => {
                warn!(%error, %tenant_id, %day, "Failed to query event history");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        error: "failed to load event history".to_string(),
                    }),
                )
                    .into_response();
            },
        };
        let events = envelopes
            .into_iter()
            .map(|event| EventHistoryItem {
                event_id: event.event_id,
                event_type: event.event_type,
                occurred_at: event.occurred_at,
                payload: event.payload,
            })
            .collect();

        return (StatusCode::OK, Json(EventHistoryResponse { date: day.to_string(), events }))
            .into_response();
    }

    #[cfg(not(feature = "postgres"))]
    {
        let _ = (state, day, from, to, EVENT_HISTORY_LIMIT);
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse {
                error: "event history is unavailable".to_string(),
            }),
        )
            .into_response()
    }
}

/// Stream public operator events over Server-Sent Events.
///
/// Clients should bootstrap state via REST and use this stream only for
/// incremental updates. `event_id` is emitted for uniqueness and client-side
/// deduplication, but v2.5 does not implement replay or `Last-Event-ID` resume.
async fn events_handler<E, S>(State(state): State<Arc<ApiState<E, S>>>) -> impl IntoResponse
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let mut receiver = state.event_bus.subscribe();

    let event_stream = stream! {
        // RAII connection accounting: inc on first poll, dec + record a
        // disconnect on drop. Living inside the stream state guarantees a
        // dropped response future (client disconnect) always releases the slot.
        let _connection_guard = crate::metrics::SseConnectionGuard::new();

        loop {
            match receiver.recv().await {
                Some(Ok(event)) => {
                    if let Some(public_event) = map_daemon_event(&event) {
                        let event_type = public_event.event_type.clone();
                        crate::metrics::SSE_EVENTS
                            .with_label_values(&[&event_type])
                            .inc();
                        yield Ok::<_, Infallible>(public_event.into_sse_event());
                    }
                }
                Some(Err(lag_message)) => {
                    warn!(message = %lag_message, "SSE receiver lagged; operator client must re-sync");
                    let resync = resync_required_event("lagged", lag_message);
                    let event_type = resync.event_type.clone();
                    crate::metrics::SSE_EVENTS
                        .with_label_values(&[&event_type])
                        .inc();
                    yield Ok::<_, Infallible>(resync.into_sse_event());
                    break;
                }
                None => break,
            }
        }
    };

    let sse = Sse::new(event_stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("heartbeat"));

    (
        [
            (header::CACHE_CONTROL, header::HeaderValue::from_static("no-cache")),
            (
                header::HeaderName::from_static("x-accel-buffering"),
                header::HeaderValue::from_static("no"),
            ),
        ],
        sse,
    )
}

/// Get status (all open core positions).
async fn status_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
) -> Result<Json<StatusResponse>, (StatusCode, Json<ErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let manager = state.position_manager.read().await;
    // ADR-0056 step 8l-8b2: a balance account's status reads its balance
    // snapshot only; no futures balance, futures positions or legacy budget.
    #[cfg(feature = "postgres")]
    if let Some(accounting) = manager.balance_accounting() {
        return Ok(Json(balance_status::balance_status(&state, &manager, &accounting).await?));
    }
    let positions = manager.get_open_positions().await.map_err(|e| to_error_response(e))?;
    let pending_approvals = manager.get_pending_approvals().await;
    let now = chrono::Utc::now();
    let budget_snapshot =
        manager.canonical_budget_snapshot(now).await.map_err(|e| to_error_response(e))?;
    let new_slots_available = budget_snapshot.slots_active;
    let exchange_positions = match manager.exchange_open_positions().await {
        Ok(positions) => Some(positions),
        Err(error) => {
            warn!(error = %error, "failed to query exchange open positions for sync check");
            None
        },
    };
    let governed_monthly_realized_loss: Decimal = manager
        .governed_monthly_realized_loss(now)
        .await
        .map_err(|e| to_error_response(e))?;
    let wallet_balance = state.wallet_balance().await.map_err(|e| to_error_response(e))?;
    let monthly_realized_loss_pct = if budget_snapshot.capital_base > Decimal::ZERO {
        governed_monthly_realized_loss / budget_snapshot.capital_base * Decimal::from(100u32)
    } else {
        Decimal::ZERO
    };
    let monthly_budget = budget_snapshot.budget_amount();
    let pct_of_budget = |consumed: Decimal| {
        if monthly_budget > Decimal::ZERO {
            consumed / monthly_budget * Decimal::from(100u32)
        } else {
            Decimal::ZERO
        }
    };
    // ADR-0051 §4: the peak anchor and its give-back are HWM-only outputs.
    // Once net-from-start is the persisted model they are withheld so no
    // consumer can keep rendering a limit the daemon no longer enforces.
    let hwm_active = budget_snapshot.model == MonthlyBudgetModel::HwmV1;
    let monthly_giveback_pct = hwm_active.then(|| pct_of_budget(budget_snapshot.consumed_hwm));
    let month_peak_net = hwm_active.then_some(budget_snapshot.month_peak_net);
    let monthly_budget_utilization_pct = pct_of_budget(budget_snapshot.consumed_active);

    let mut summaries: Vec<PositionSummary> = Vec::with_capacity(positions.len());
    for position in &positions {
        summaries.push(
            position_to_summary_with_live_price_and_sync(
                &manager,
                position,
                exchange_positions.as_deref(),
            )
            .await,
        );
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

    summaries.retain(|summary| {
        summary.exchange_sync_state.as_deref() != Some("stale_missing_on_exchange")
    });
    let occupied_slots = summaries.len();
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

    #[cfg(feature = "postgres")]
    let unmatched_income_count = if let Some(pool) = &state.pg_pool {
        crate::income_ledger::count_confirmed_anomalies(pool, chrono::Duration::minutes(5))
            .await
            .unwrap_or_else(|error| {
                warn!(%error, "failed to query income ledger unmatched count");
                0
            })
    } else {
        0
    };
    #[cfg(not(feature = "postgres"))]
    let unmatched_income_count = 0;

    Ok(Json(StatusResponse {
        active_positions: summaries.len(),
        positions: summaries,
        pending_approvals: pending_summaries,
        stale_active_count,
        reconciliation_blockers,
        new_slots_available,
        occupied_slots,
        slot_cells_total,
        monthly_realized_loss: governed_monthly_realized_loss,
        monthly_realized_loss_pct,
        monthly_budget_model: budget_snapshot.model.as_str().to_string(),
        month_governed_realized_net: budget_snapshot.governed_realized_net,
        monthly_net_loss_consumed: budget_snapshot.consumed_nfs,
        monthly_open_risk_reserved: budget_snapshot.latent_risk,
        monthly_budget_amount: monthly_budget,
        month_equity_net: budget_snapshot.month_equity_net,
        month_peak_net,
        monthly_giveback_pct,
        monthly_budget_utilization_pct,
        monthly_budget_remaining: budget_snapshot.remaining_active,
        capital_base: budget_snapshot.capital_base,
        monthly_budget_basis_invalid: budget_snapshot.capital_base_invalid
            || budget_snapshot.latent_risk_invalid,
        wallet_balance,
        unmatched_income_count,
        balance_account: None,
    }))
}

/// Get positions that were alive during a given month.
async fn month_positions_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Query(query): Query<MonthQuery>,
) -> Result<Json<MonthlyPositionsResponse>, (StatusCode, Json<ErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let requested = parse_month_query(query.month.as_deref())?;
    let manager = state.position_manager.read().await;
    // ADR-0056 step 8l-8c2: a balance account's month view; its capacity is
    // its snapshot's (the current month only), its audits one batched read;
    // no legacy loss or monthly row is read.
    #[cfg(feature = "postgres")]
    if let Some(accounting) = manager.balance_accounting() {
        return balance_month::month_view(&state, &manager, &accounting, requested)
            .await
            .map(Json)
            .map_err(to_error_response);
    }
    let positions = load_positions_for_month(&manager, requested, &state)
        .await
        .map_err(|e| to_error_response(e))?;
    let monthly = manager.load_monthly_state(requested).await.map_err(|e| to_error_response(e))?;
    // Same source as `/status` and the budget. The `realized_loss` counter misses
    // closes from before the month's row and reset.
    let realized_loss = manager
        .governed_monthly_realized_loss(requested)
        .await
        .map_err(|e| to_error_response(e))?;
    let occupied_slots = positions.len();
    let inherited_slots =
        positions.iter().filter(|position| position.created_at < requested).count();
    let now = chrono::Utc::now();
    let current_month = (requested.year(), requested.month()) == (now.year(), now.month());
    // A suspended month stays untrusted after it becomes history: a later month
    // does not make it right (ADR-0056 step 7, design §2.5).
    let capacity_invalid = (current_month && monthly.basis_invalid()) || monthly.month_suspended;
    let base_slots_available = if capacity_invalid {
        0
    } else {
        TradingPolicy::default().slots_available(monthly.capital_base, realized_loss, Decimal::ZERO)
            as usize
    };
    let slot_cells_total = base_slots_available.saturating_add(inherited_slots);

    Ok(Json(MonthlyPositionsResponse {
        month: format!("{:04}-{:02}", requested.year(), requested.month()),
        positions,
        occupied_slots,
        slot_cells_total,
        capacity_invalid,
        uncertified: false,
    }))
}

/// Get a single position.
async fn get_position_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Path(id): Path<Uuid>,
) -> Result<Json<PositionSummary>, (StatusCode, Json<ErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let manager = state.position_manager.read().await;
    let position =
        manager
            .get_position(id)
            .await
            .map_err(|e| to_error_response(e))?
            .ok_or_else(|| {
                (
                    StatusCode::NOT_FOUND,
                    Json(ErrorResponse {
                        error: format!("Position not found: {}", id),
                    }),
                )
            })?;
    let exchange_positions = match manager.exchange_open_positions().await {
        Ok(positions) => Some(positions),
        Err(error) => {
            warn!(error = %error, "failed to query exchange open positions for sync check");
            None
        },
    };

    Ok(Json(
        position_to_summary_with_live_price_and_sync(
            &manager,
            &position,
            exchange_positions.as_deref(),
        )
        .await,
    ))
}

/// `POST /positions`, ordinary class.
async fn arm_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Json(req): Json<ArmRequest>,
) -> Response
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let work = Box::pin(arm(State(Arc::clone(&state)), Json(req)));
    permitted(&state, OperationKind::Arm, work).await
}

/// Arm a new position.
async fn arm<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Json(req): Json<ArmRequest>,
) -> Result<(StatusCode, Json<ArmResponse>), (StatusCode, Json<ErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    // Parse symbol
    let symbol = Symbol::from_pair(&req.symbol).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse { error: format!("Invalid symbol: {}", e) }),
        )
    })?;

    // Parse side
    let side = match req.side.to_uppercase().as_str() {
        "LONG" | "BUY" => Side::Long,
        "SHORT" | "SELL" => Side::Short,
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: format!("Invalid side: {}. Expected: LONG or SHORT", req.side),
                }),
            ));
        },
    };

    crate::capability::require_side(&state.exchange.capabilities(), side)
        .inspect_err(|_| crate::capability::record_refusal("api_arm"))
        .map_err(to_error_response)?;

    // Capital base for position sizing.
    //
    // Source: `monthly_state` table, populated by `MonthBoundaryReset` event.
    // Falls back to engine startup value when DB is unavailable.
    //
    // Policy (ADR-0024 §6, v3-risk-engine-spec §Month Boundary Rule):
    //   capital_base = current_equity − latent_risk_carried
    //
    // The capital base is pessimistic: it assumes every inherited open position
    // will hit its current stop. Inherited risk is absorbed into the base
    // rather than carried as debt against the new month's budget. If a carried
    // position's trailing stop advances (winning trade), the freed risk
    // increments the capital base of the following month — never the current
    // one. This guarantees every month starts with 4 available slots.
    //
    // The caller never supplies capital. Position sizing is derived:
    //   position_size = (capital_base × 1%) / technical_stop_distance
    //
    // A month whose reset has not landed answers 503: its basis did not come
    // from the operated wallet.
    let capital = {
        let manager = state.position_manager.read().await;
        // ADR-0056 step 8l-8c1: on a balance account the snapshot's
        // effective basis, for the response and the 503 when invalid; the
        // arm itself keeps the engine's capital (the capital owner's).
        #[cfg(feature = "postgres")]
        let balance = match manager.balance_accounting() {
            Some(accounting) => Some(manager.arm_balance_basis(&accounting).await),
            None => None,
        };
        #[cfg(not(feature = "postgres"))]
        let balance = None;
        match balance {
            Some(basis) => basis,
            None => manager.admission_capital_base(chrono::Utc::now()).await,
        }
    };
    let capital = capital.map_err(|e| match e {
        DaemonError::AdmissionsClosed { .. } => to_error_response(e),
        e => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: format!("Failed to load capital base: {}", e),
            }),
        ),
    })?;
    // Rebuild from the engine snapshot so the operator-configured
    // execution-cost parameters survive the capital swap (ADR-0039).
    let risk_config = {
        let manager = state.position_manager.read().await;
        manager.risk_config_snapshot()
    }
    .with_capital(capital)
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: format!("Capital base invalid: {}", e),
            }),
        )
    })?;

    // Build entry policy from request (defaults to ConfirmedTrend + Automatic)
    let entry_policy = EntryPolicyConfig::new(req.entry_policy.mode, req.entry_policy.approval);

    // Arm position
    let manager = state.position_manager.write().await;
    let position = manager
        .arm_position_with_policy(
            symbol.clone(),
            side,
            risk_config,
            None,
            req.account_id,
            entry_policy,
        )
        .await
        .map_err(|e| to_error_response(e))?;

    Ok((
        StatusCode::CREATED,
        Json(ArmResponse {
            position_id: position.id,
            symbol: symbol.as_pair(),
            side: format!("{:?}", side),
            state: format!("{:?}", position.state),
        }),
    ))
}

/// `DELETE /positions/:id`, protective class.
async fn cancel_or_close_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Path(id): Path<Uuid>,
) -> Response
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let work = Box::pin(cancel_or_close(State(Arc::clone(&state)), Path(id)));
    permitted(&state, OperationKind::CancelOrClose, work).await
}

/// Cancel an Armed position or close an Active position.
async fn cancel_or_close<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, (StatusCode, Json<ErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let manager = state.position_manager.write().await;
    manager.cancel_or_close_position(id).await.map_err(|e| to_error_response(e))?;

    Ok(StatusCode::NO_CONTENT)
}

/// `POST /positions/:id/signal`, ordinary class.
async fn signal_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Path(id): Path<Uuid>,
    Json(req): Json<SignalRequest>,
) -> Response
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let work = Box::pin(inject_signal(State(Arc::clone(&state)), Path(id), Json(req)));
    permitted(&state, OperationKind::Signal, work).await
}

/// Inject a signal (for testing).
async fn inject_signal<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Path(id): Path<Uuid>,
    Json(req): Json<SignalRequest>,
) -> Result<StatusCode, (StatusCode, Json<ErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let manager = state.position_manager.write().await;

    // Load position to get symbol and side
    let position =
        manager
            .get_position(id)
            .await
            .map_err(|e| to_error_response(e))?
            .ok_or_else(|| {
                (
                    StatusCode::NOT_FOUND,
                    Json(ErrorResponse {
                        error: format!("Position not found: {}", id),
                    }),
                )
            })?;

    // Create signal
    let signal = DetectorSignal {
        signal_id: Uuid::now_v7(),
        position_id: id,
        symbol: position.symbol.clone(),
        side: position.side,
        entry_price: Price::new(req.entry_price).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: format!("Invalid entry price: {}", e),
                }),
            )
        })?,
        stop_loss: Price::new(req.stop_loss).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: format!("Invalid stop loss: {}", e),
                }),
            )
        })?,
        technical_stop_analysis: None,
        timestamp: chrono::Utc::now(),
    };

    manager.handle_signal(signal).await.map_err(|e| to_error_response(e))?;

    Ok(StatusCode::OK)
}

/// `POST /panic`, protective class.
async fn panic_handler<E, S>(State(state): State<Arc<ApiState<E, S>>>) -> Response
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let work = Box::pin(panic_close_all(State(Arc::clone(&state))));
    permitted(&state, OperationKind::Panic, work).await
}

/// Emergency close all positions.
async fn panic_close_all<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
) -> Result<Json<PanicResponse>, (StatusCode, Json<ErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let manager = state.position_manager.write().await;
    let closed = manager.panic_close_all().await.map_err(|e| to_error_response(e))?;

    Ok(Json(PanicResponse {
        count: closed.len(),
        closed_positions: closed,
    }))
}

/// `POST /queries/:id/approve`, ordinary class.
async fn approve_query_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Path(id): Path<Uuid>,
) -> Response
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let work = Box::pin(approve_query(State(Arc::clone(&state)), Path(id)));
    permitted(&state, OperationKind::Approve, work).await
}

/// Approve a pending query and resume execution.
async fn approve_query<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Path(id): Path<Uuid>,
) -> Result<Json<ApproveQueryResponse>, (StatusCode, Json<ErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let manager = state.position_manager.write().await;
    let query = manager.approve_query(id).await.map_err(|e| to_error_response(e))?;

    Ok(Json(ApproveQueryResponse {
        query_id: query.id,
        state: format!("{:?}", query.state),
    }))
}

/// `POST /reconcile-close`, protective class: MonthlyHalt and `/panic` are
/// reachable under its permit.
async fn reconcile_close_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Json(req): Json<ReconcileCloseRequest>,
) -> Response
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let work = Box::pin(reconcile_close(State(Arc::clone(&state)), Json(req)));
    permitted(&state, OperationKind::ReconcileClose, work).await
}

/// `POST /reconcile-close` — operator-driven manual reconciliation close.
///
/// Accepts real evidence (`OrderFillRecord` or `UserTradeRecord`) and closes
/// a stale-Active position. Rejects `AccountSnapshot` and `Estimated` in
/// Slice 5B1.
async fn reconcile_close<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Json(req): Json<ReconcileCloseRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    use robson_domain::ReconciliationEvidence;

    // Reject unsupported evidence types before touching position manager.
    match &req.evidence {
        ReconciliationEvidence::AccountSnapshot(_) => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(
                    serde_json::to_value(ReconcileCloseErrorResponse {
                        error: "unsupported_evidence".to_string(),
                        details: Some(
                            "account_snapshot evidence is not supported in Slice 5B1".to_string(),
                        ),
                        position_id: None,
                        current_state: None,
                    })
                    .unwrap(),
                ),
            ));
        },
        ReconciliationEvidence::Estimated(_) => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(
                    serde_json::to_value(ReconcileCloseErrorResponse {
                        error: "unsupported_evidence".to_string(),
                        details: Some(
                            "estimated evidence is not supported in Slice 5B1".to_string(),
                        ),
                        position_id: None,
                        current_state: None,
                    })
                    .unwrap(),
                ),
            ));
        },
        _ => {},
    }

    if let Err(details) = validate_reconcile_close_evidence(&req.evidence) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(
                serde_json::to_value(ReconcileCloseErrorResponse {
                    error: "invalid_evidence".to_string(),
                    details: Some(details),
                    position_id: Some(req.position_id),
                    current_state: None,
                })
                .unwrap(),
            ),
        ));
    }

    // Build ReconciledCloseInput from the request evidence.
    let (exit_price, filled_quantity, fee, fee_asset, closed_at) = match &req.evidence {
        ReconciliationEvidence::OrderFillRecord(e) => {
            (e.fill_price, e.filled_quantity, e.fee, e.fee_asset.clone(), e.filled_at)
        },
        ReconciliationEvidence::UserTradeRecord(e) => {
            (e.fill_price, e.filled_quantity, e.fee, e.fee_asset.clone(), e.filled_at)
        },
        _ => unreachable!("guarded above"),
    };

    let closure_evidence_for_response =
        robson_domain::ClosureEvidence::Reconciled(req.evidence.clone());

    let input = crate::position_manager::ReconciledCloseInput {
        position_id: req.position_id,
        exit_price,
        filled_quantity,
        fee,
        fee_asset,
        closed_at,
        // Operator-supplied evidence carries no client order id, so the
        // close classifies as the generic reconciled reason.
        authored_client_order_id: None,
        evidence: req.evidence,
    };

    let manager = state.position_manager.write().await;
    let outcome = manager.reconcile_close(input).await.map_err(|e| match e {
        DaemonError::PositionNotFound(id) => (
            StatusCode::NOT_FOUND,
            Json(
                serde_json::to_value(ReconcileCloseErrorResponse {
                    error: "position_not_found".to_string(),
                    details: None,
                    position_id: Some(id),
                    current_state: None,
                })
                .unwrap(),
            ),
        ),
        other => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": other.to_string() })),
        ),
    })?;

    match outcome {
        crate::position_manager::ReconcileCloseOutcome::Closed => {
            // Reload position to get the realized PnL from state.
            let position = manager.get_position(req.position_id).await.ok().flatten();
            let (realized_pnl, exit_price_val, closure_evidence) = match &position {
                Some(p) => match &p.state {
                    PositionState::Closed { realized_pnl, exit_price: ep, .. } => {
                        let ce = serde_json::to_value(&closure_evidence_for_response).unwrap();
                        (*realized_pnl, ep.as_decimal(), ce)
                    },
                    _ => (
                        rust_decimal::Decimal::ZERO,
                        rust_decimal::Decimal::ZERO,
                        serde_json::json!({}),
                    ),
                },
                None => (
                    rust_decimal::Decimal::ZERO,
                    rust_decimal::Decimal::ZERO,
                    serde_json::json!({}),
                ),
            };
            let resp = ReconcileCloseSuccessResponse {
                status: "closed".to_string(),
                position_id: req.position_id,
                realized_pnl: realized_pnl.to_string(),
                exit_price: exit_price_val.to_string(),
                closure_evidence,
            };
            Ok((StatusCode::OK, Json(serde_json::to_value(resp).unwrap())))
        },
        crate::position_manager::ReconcileCloseOutcome::AlreadyTerminal => {
            // Reload to report current state.
            let current_state = manager
                .get_position(req.position_id)
                .await
                .ok()
                .flatten()
                .map(|p| p.state.name().to_string())
                .unwrap_or_else(|| "unknown".to_string());
            Err((
                StatusCode::CONFLICT,
                Json(
                    serde_json::to_value(ReconcileCloseErrorResponse {
                        error: "position_not_active".to_string(),
                        details: Some("Position is already terminal".to_string()),
                        position_id: Some(req.position_id),
                        current_state: Some(current_state),
                    })
                    .unwrap(),
                ),
            ))
        },
        crate::position_manager::ReconcileCloseOutcome::SkippedNonActive { state } => Err((
            StatusCode::CONFLICT,
            Json(
                serde_json::to_value(ReconcileCloseErrorResponse {
                    error: "position_not_active".to_string(),
                    details: Some(format!("Position is in {} state, expected Active", state)),
                    position_id: Some(req.position_id),
                    current_state: Some(state),
                })
                .unwrap(),
            ),
        )),
        crate::position_manager::ReconcileCloseOutcome::RejectedUnsupportedEvidence { source } => {
            Err((
                StatusCode::BAD_REQUEST,
                Json(
                    serde_json::to_value(ReconcileCloseErrorResponse {
                        error: "unsupported_evidence".to_string(),
                        details: Some(format!("{} evidence is not supported in Slice 5B1", source)),
                        position_id: None,
                        current_state: None,
                    })
                    .unwrap(),
                ),
            ))
        },
        crate::position_manager::ReconcileCloseOutcome::RejectedInconsistentEvidence { field } => {
            Err((
                StatusCode::BAD_REQUEST,
                Json(
                    serde_json::to_value(ReconcileCloseErrorResponse {
                        error: "inconsistent_evidence".to_string(),
                        details: Some(format!("field={} mismatches evidence", field)),
                        position_id: Some(req.position_id),
                        current_state: None,
                    })
                    .unwrap(),
                ),
            ))
        },
    }
}

/// `POST /income/{exchange_income_id}/ack` records an operator acknowledgement
/// without deleting the income item or treating it as governed evidence.
async fn income_ack_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Path(exchange_income_id): Path<String>,
    Json(req): Json<IncomeAckRequest>,
) -> Result<(StatusCode, Json<IncomeAckResponse>), (StatusCode, Json<IncomeAckErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    #[cfg(not(feature = "postgres"))]
    {
        let _ = (state, req);
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(IncomeAckErrorResponse {
                error: "income_ledger_unavailable".to_string(),
                details: Some("robsond was built without postgres support".to_string()),
                exchange_income_id: Some(exchange_income_id),
            }),
        ));
    }

    #[cfg(feature = "postgres")]
    {
        use crate::income_ledger::{
            acknowledge_income_item, AcknowledgeIncomeOutcome, MAX_ACK_ACTOR_LENGTH,
            MAX_ACK_REASON_LENGTH,
        };

        let error_response = |status, error: &str, details: Option<String>| {
            Err((
                status,
                Json(IncomeAckErrorResponse {
                    error: error.to_string(),
                    details,
                    exchange_income_id: Some(exchange_income_id.clone()),
                }),
            ))
        };

        // ADR-0056 step 8: the income ledger is position-account work, so a
        // balance account is refused before any SQL, as on the funding routes.
        if let Err(error) = crate::capability::require_position_account(
            &state.exchange.capabilities(),
            "income acknowledgement",
        ) {
            return error_response(
                StatusCode::BAD_REQUEST,
                "position_account_required",
                Some(error.to_string()),
            );
        }

        let reason = req.reason.trim();
        if reason.is_empty() {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_ack_reason",
                Some("reason must not be empty".to_string()),
            );
        }
        if reason.chars().count() > MAX_ACK_REASON_LENGTH {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_ack_reason",
                Some(format!("reason must be at most {MAX_ACK_REASON_LENGTH} characters")),
            );
        }

        let actor = req.actor.trim();
        if actor.is_empty() {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_ack_actor",
                Some("actor must not be empty".to_string()),
            );
        }
        if actor.chars().count() > MAX_ACK_ACTOR_LENGTH {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_ack_actor",
                Some(format!("actor must be at most {MAX_ACK_ACTOR_LENGTH} characters")),
            );
        }

        let Some(pool) = &state.pg_pool else {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "income_ledger_unavailable",
                Some("robsond has no postgres pool configured".to_string()),
            );
        };

        let outcome = acknowledge_income_item(pool, &exchange_income_id, reason, actor)
            .await
            .map_err(|error| {
                warn!(
                    %error,
                    %exchange_income_id,
                    "failed to acknowledge income ledger item"
                );
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(IncomeAckErrorResponse {
                        error: "income_ack_failed".to_string(),
                        details: None,
                        exchange_income_id: Some(exchange_income_id.clone()),
                    }),
                )
            })?;

        match outcome {
            AcknowledgeIncomeOutcome::Acknowledged(acknowledgement) => Ok((
                StatusCode::OK,
                Json(IncomeAckResponse {
                    status: "acknowledged".to_string(),
                    exchange_income_id: acknowledgement.exchange_income_id,
                    acked_at: acknowledgement.acked_at,
                    ack_reason: acknowledgement.ack_reason,
                    acked_by: acknowledgement.acked_by,
                }),
            )),
            AcknowledgeIncomeOutcome::AlreadyAcknowledged(acknowledgement) => Ok((
                StatusCode::OK,
                Json(IncomeAckResponse {
                    status: "already_acknowledged".to_string(),
                    exchange_income_id: acknowledgement.exchange_income_id,
                    acked_at: acknowledgement.acked_at,
                    ack_reason: acknowledgement.ack_reason,
                    acked_by: acknowledgement.acked_by,
                }),
            )),
            AcknowledgeIncomeOutcome::AlreadyMatched => error_response(
                StatusCode::CONFLICT,
                "income_item_already_matched",
                Some("matched income items cannot be acknowledged".to_string()),
            ),
            AcknowledgeIncomeOutcome::NotFound => {
                error_response(StatusCode::NOT_FOUND, "income_item_not_found", None)
            },
        }
    }
}

fn validate_reconcile_close_evidence(
    evidence: &robson_domain::ReconciliationEvidence,
) -> Result<(), String> {
    use robson_domain::ReconciliationEvidence;

    match evidence {
        ReconciliationEvidence::OrderFillRecord(e) => validate_reconcile_close_fields(
            e.fill_price.as_decimal(),
            e.filled_quantity.as_decimal(),
            e.fee,
            &e.fee_asset,
            &e.exchange_order_id,
            None,
        ),
        ReconciliationEvidence::UserTradeRecord(e) => validate_reconcile_close_fields(
            e.fill_price.as_decimal(),
            e.filled_quantity.as_decimal(),
            e.fee,
            &e.fee_asset,
            &e.exchange_order_id,
            Some(&e.exchange_trade_id),
        ),
        ReconciliationEvidence::AccountSnapshot(_) | ReconciliationEvidence::Estimated(_) => Ok(()),
    }
}

fn validate_reconcile_close_fields(
    fill_price: Decimal,
    filled_quantity: Decimal,
    fee: Decimal,
    fee_asset: &str,
    exchange_order_id: &str,
    exchange_trade_id: Option<&str>,
) -> Result<(), String> {
    if fill_price <= Decimal::ZERO {
        return Err("fill_price must be > 0".to_string());
    }
    if filled_quantity <= Decimal::ZERO {
        return Err("filled_quantity must be > 0".to_string());
    }
    if fee < Decimal::ZERO {
        return Err("fee must be >= 0".to_string());
    }
    if fee_asset.is_empty() {
        return Err("fee_asset must not be empty".to_string());
    }
    if exchange_order_id.is_empty() {
        return Err("exchange_order_id must not be empty".to_string());
    }
    if matches!(exchange_trade_id, Some("")) {
        return Err("exchange_trade_id must not be empty".to_string());
    }
    Ok(())
}

// =============================================================================
// Helpers
// =============================================================================
// MonthlyHalt handlers (v3 policy)
// =============================================================================

/// GET /monthly-halt — current MonthlyHalt status.
async fn monthly_halt_status_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
) -> Json<MonthlyHaltStatusResponse>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let snap = state.circuit_breaker.snapshot().await;
    Json(snap.into())
}

/// `POST /monthly-halt`, protective class.
async fn monthly_halt_trigger_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Json(req): Json<MonthlyHaltTriggerRequest>,
) -> Response
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let work = Box::pin(trigger_monthly_halt(State(Arc::clone(&state)), Json(req)));
    permitted(&state, OperationKind::MonthlyHalt, work).await
}

/// POST /monthly-halt — operator-initiated conservative MonthlyHalt trigger.
///
/// Idempotent: if already in MonthlyHalt, returns current status without
/// mutating state or emitting an event. Closes all open positions on
/// transition.
///
/// Note: there is no reset endpoint. MonthlyHalt persists until next calendar
/// month. Allowing a reset without explicit policy evidence is not permitted.
async fn trigger_monthly_halt<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Json(req): Json<MonthlyHaltTriggerRequest>,
) -> Result<Json<MonthlyHaltStatusResponse>, (StatusCode, Json<ErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let manager = state.position_manager.write().await;
    manager
        .trigger_monthly_halt(req.reason)
        .await
        .map_err(|e| to_error_response(e))?;

    let snap = state.circuit_breaker.snapshot().await;
    Ok(Json(snap.into()))
}

// =============================================================================

fn to_error_response(error: DaemonError) -> (StatusCode, Json<ErrorResponse>) {
    let status = match &error {
        DaemonError::VenueUnsupported { .. } => StatusCode::BAD_REQUEST,
        DaemonError::PositionNotFound(_) => StatusCode::NOT_FOUND,
        DaemonError::QueryNotFound(_) => StatusCode::NOT_FOUND,
        DaemonError::InvalidPositionState { .. } => StatusCode::CONFLICT,
        DaemonError::PositionAlreadyExists(_) => StatusCode::CONFLICT,
        DaemonError::ApprovalExpired(_) => StatusCode::GONE,
        DaemonError::ApprovalDenied { .. } => StatusCode::CONFLICT,
        DaemonError::MonthlyHaltActive { .. } => StatusCode::SERVICE_UNAVAILABLE,
        DaemonError::ResidualInventoryUnresolved { .. } => StatusCode::CONFLICT,
        DaemonError::AdmissionsClosed { .. } => StatusCode::SERVICE_UNAVAILABLE,
        DaemonError::Config(_) => StatusCode::INTERNAL_SERVER_ERROR,
        // Exchange transport failures are upstream errors, not client errors.
        // Immediate-mode arm calls handle_signal synchronously; a connection or
        // timeout failure must not surface as 400. Other Exec variants
        // (OrderRejected, InvalidState) reflect business-rule rejections and
        // stay 400 so callers can distinguish them from infrastructure faults.
        // A venue refusal typed for ADR-0056 §5 is still a venue refusal.
        DaemonError::Exec(robson_exec::ExecError::Exchange(_))
        | DaemonError::Exec(robson_exec::ExecError::RulesRejected(_))
        | DaemonError::Exec(robson_exec::ExecError::ReduceOnlyRejected(_))
        | DaemonError::Exec(robson_exec::ExecError::SendRefused(_))
        | DaemonError::Exec(robson_exec::ExecError::Timeout(_)) => StatusCode::BAD_GATEWAY,
        DaemonError::Exec(_) => StatusCode::BAD_REQUEST,
        DaemonError::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
        DaemonError::EventLog(_) | DaemonError::StreamSuspended { .. } => {
            StatusCode::INTERNAL_SERVER_ERROR
        },
        #[cfg(feature = "postgres")]
        DaemonError::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
        #[cfg(feature = "postgres")]
        DaemonError::Projection(_) => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };

    (status, Json(ErrorResponse { error: error.to_string() }))
}

#[cfg(test)]
pub(crate) async fn position_summary_for_test<E, S>(
    manager: &PositionManager<E, S>,
    position: &Position,
) -> PositionSummary
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    position_to_summary_with_live_price(manager, position).await
}

async fn position_to_summary_with_live_price<E, S>(
    manager: &PositionManager<E, S>,
    position: &Position,
) -> PositionSummary
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let mut summary = position_summary_without_audit(manager, position).await;
    apply_tech_stop_audit(&mut summary, manager.tech_stop_audit_for_position(position.id).await);
    summary
}

/// A position's summary with its technical-stop audit.
fn apply_tech_stop_audit(
    summary: &mut PositionSummary,
    audit: Option<crate::position_manager::TechStopAuditSummary>,
) {
    if let Some(audit) = audit {
        summary.tech_stop_method = Some(audit.method);
        summary.tech_stop_level_n = audit.level_n;
        summary.tech_stop_confidence = Some(audit.confidence);
    }
}

/// A position's summary at its live price, without its technical-stop audit
/// (whose source is the caller's: one lookup per position, or 8l-8b2's
/// batched read).
async fn position_summary_without_audit<E, S>(
    manager: &PositionManager<E, S>,
    position: &Position,
) -> PositionSummary
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let live_price = match &position.state {
        PositionState::Active { .. } | PositionState::Exiting { .. } => {
            // The tick path already holds the last market price per symbol;
            // reading it keeps /status off the exchange REST path. The round
            // trip remains only as a fallback before the first tick after
            // startup.
            match manager.last_market_price_for(&position.symbol).await {
                Some(price) => Some(price),
                None => match manager.get_market_price(&position.symbol).await {
                    Ok(price) => Some(price),
                    Err(error) => {
                        warn!(
                            position_id = %position.id,
                            symbol = %position.symbol,
                            %error,
                            "failed to fetch live market price for position summary"
                        );
                        None
                    },
                },
            }
        },
        _ => None,
    };

    let entry_policy = manager.entry_policy_for_position(position.id).await;
    let entry_mode = Some(
        match entry_policy.mode {
            robson_domain::EntryPolicy::Immediate => "immediate",
            robson_domain::EntryPolicy::ConfirmedTrend => "confirmed_trend",
            robson_domain::EntryPolicy::ConfirmedReversal => "confirmed_reversal",
            robson_domain::EntryPolicy::ConfirmedKeyLevel => "confirmed_key_level",
        }
        .to_string(),
    );
    let approval_mode = Some(
        match entry_policy.approval {
            robson_domain::ApprovalPolicy::Automatic => "automatic",
            robson_domain::ApprovalPolicy::HumanConfirmation => "human_confirmation",
        }
        .to_string(),
    );

    let engine = manager.engine();
    let trading_rules = manager.trading_rules_for(position).await;
    let mut summary = position_to_summary(
        position,
        live_price,
        entry_mode,
        approval_mode,
        &engine,
        trading_rules.as_ref(),
    );
    if matches!(position.state, PositionState::Armed) {
        if let Some(rejection) = manager.entry_exhaustion(position.id).await {
            summary.entry_status = Some("needs_operator_rearm".to_string());
            summary.last_rejection = Some(LastRejectionSummary {
                reason_code: rejection.reason_code,
                reason: rejection.reason,
                rejected_at: rejection.rejected_at,
            });
        }
    }
    summary
}

async fn position_to_summary_with_live_price_and_sync<E, S>(
    manager: &PositionManager<E, S>,
    position: &Position,
    exchange_positions: Option<&[ExchangePosition]>,
) -> PositionSummary
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let mut summary = position_to_summary_with_live_price(manager, position).await;
    summary.exchange_sync_state = exchange_sync_state(position, exchange_positions);
    summary
}

fn exchange_sync_state(
    position: &Position,
    exchange_positions: Option<&[ExchangePosition]>,
) -> Option<String> {
    let exchange_positions = exchange_positions?;
    if !matches!(&position.state, PositionState::Active { .. }) {
        return None;
    }

    let found = exchange_positions.iter().any(|exchange_position| {
        &exchange_position.symbol == &position.symbol && &exchange_position.side == &position.side
    });

    if found {
        None
    } else {
        Some("stale_missing_on_exchange".to_string())
    }
}

async fn preview_entry_handler<E, S>(
    State(state): State<Arc<ApiState<E, S>>>,
    Json(req): Json<PreviewEntryRequest>,
) -> Result<Json<crate::position_manager::EntryPreview>, (StatusCode, Json<ErrorResponse>)>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let symbol = Symbol::from_pair(&req.symbol).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse { error: format!("Invalid symbol: {}", e) }),
        )
    })?;
    let side = match req.side.to_uppercase().as_str() {
        "LONG" | "BUY" => Side::Long,
        "SHORT" | "SELL" => Side::Short,
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: format!("Invalid side: {}. Expected: LONG or SHORT", req.side),
                }),
            ));
        },
    };
    // Request budget across all inputs: a preview costs two candle fetches,
    // a balance read and possibly an exchangeInfo call, and alternating
    // symbols must not turn the endpoint into an exchange-call amplifier.
    // Human operator pace fits easily; beyond it the caller gets 429.
    if !preview_budget_allows() {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(ErrorResponse {
                error: format!(
                    "Entry preview budget exhausted: at most {PREVIEW_BUDGET_MAX} per {}s",
                    PREVIEW_BUDGET_WINDOW.as_secs()
                ),
            }),
        ));
    }
    // One preview at a time per daemon: the real arm serializes through the
    // manager write lock. Overlapping callers get 429 instead of queueing
    // exchange requests.
    let _permit = PREVIEW_GATE.try_acquire().map_err(|_| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            Json(ErrorResponse {
                error: "An entry preview is already running; retry in a moment".to_string(),
            }),
        )
    })?;
    // Hold the manager lock only to capture the inputs; the exchange and
    // candle I/O runs after it is released so a slow exchange cannot delay
    // arm, close or panic handlers waiting for `write()`.
    let job = {
        let manager = state.position_manager.read().await;
        manager.prepare_entry_preview(symbol, side).await.map_err(to_error_response)?
    };
    match tokio::time::timeout(PREVIEW_TIMEOUT, job.run()).await {
        Ok(preview) => Ok(Json(preview.map_err(to_error_response)?)),
        Err(_elapsed) => Err((
            StatusCode::GATEWAY_TIMEOUT,
            Json(ErrorResponse {
                error: format!(
                    "Entry preview timed out after {}s waiting for the exchange",
                    PREVIEW_TIMEOUT.as_secs()
                ),
            }),
        )),
    }
}

/// Serializes `POST /entry/preview` (single operator, single daemon).
static PREVIEW_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
/// Upper bound for the exchange/candle I/O of one preview.
const PREVIEW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Sliding-window request budget for previews, across every symbol/side.
/// No memoisation: every served preview reloads capital and candles, so a
/// REFRESH after a recalibration or a month rollover is always current.
const PREVIEW_BUDGET_MAX: usize = 6;
const PREVIEW_BUDGET_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
static PREVIEW_HISTORY: std::sync::Mutex<Vec<Instant>> = std::sync::Mutex::new(Vec::new());

/// Admit one preview into the budget (recording it) or refuse it.
fn preview_budget_allows() -> bool {
    let Ok(mut history) = PREVIEW_HISTORY.lock() else {
        return false;
    };
    let now = Instant::now();
    history.retain(|at| now.duration_since(*at) < PREVIEW_BUDGET_WINDOW);
    if history.len() >= PREVIEW_BUDGET_MAX {
        return false;
    }
    history.push(now);
    true
}

fn position_to_summary(
    position: &Position,
    live_price: Option<Price>,
    entry_mode: Option<String>,
    approval_mode: Option<String>,
    engine: &robson_engine::Engine,
    trading_rules: Option<&robson_domain::SymbolTradingRules>,
) -> PositionSummary {
    let entry_reference = (position.stop_policy == robson_domain::StopPolicy::ExecutableSpan)
        .then(|| {
            position
                .stop_plan_entry_reference
                .or_else(|| position.tech_stop_distance.as_ref().map(|stop| stop.entry_price))
        })
        .flatten()
        .map(|price| price.as_decimal());

    let favorable_extreme = match &position.state {
        PositionState::Active { favorable_extreme, .. } => Some(favorable_extreme.as_decimal()),
        _ => None,
    };
    let (
        state_str,
        entry_price,
        trailing_stop,
        tech_stop_distance,
        current_price,
        pnl,
        variation_pct,
    ) = match &position.state {
        PositionState::Armed => ("Armed".to_string(), None, None, None, None, None, None),
        PositionState::Entering { expected_entry, .. } => (
            "Entering".to_string(),
            Some(expected_entry.as_decimal()),
            None,
            position.tech_stop_distance.as_ref().map(|t| t.span()),
            None,
            None,
            None,
        ),
        PositionState::Active { current_price, trailing_stop, .. } => {
            let observed_price = live_price.unwrap_or(*current_price);
            let valuation_price = stop_trigger_price(position.side, observed_price, *trailing_stop)
                .unwrap_or(observed_price);
            (
                "Active".to_string(),
                position.entry_price.map(|p| p.as_decimal()),
                Some(trailing_stop.as_decimal()),
                position.tech_stop_distance.as_ref().map(|t| t.span()),
                Some(observed_price.as_decimal()),
                pnl_at_price(position, valuation_price),
                variation_pct_at_price(position, valuation_price),
            )
        },
        PositionState::Exiting { .. } => {
            let current_price = live_price;
            (
                "Exiting".to_string(),
                position.entry_price.map(|p| p.as_decimal()),
                None,
                position.tech_stop_distance.as_ref().map(|t| t.span()),
                current_price.map(|p| p.as_decimal()),
                current_price.and_then(|p| pnl_at_price(position, p)),
                current_price.and_then(|p| variation_pct_at_price(position, p)),
            )
        },
        PositionState::Closed { exit_price, exit_reason, .. } => {
            let realized_pnl = if let PositionState::Closed { realized_pnl, .. } = &position.state {
                *realized_pnl
            } else {
                rust_decimal::Decimal::ZERO
            };
            (
                format!("Closed ({:?})", exit_reason),
                position.entry_price.map(|p| p.as_decimal()),
                Some(exit_price.as_decimal()),
                position.tech_stop_distance.as_ref().map(|t| t.span()),
                Some(exit_price.as_decimal()),
                Some(realized_pnl),
                variation_pct_at_price(position, *exit_price),
            )
        },
        PositionState::Error { error, .. } => {
            (format!("Error: {}", error), None, None, None, None, None, None)
        },
        PositionState::Cancelled => ("Cancelled".to_string(), None, None, None, None, None, None),
    };

    // Executable stop and invalidation-guard summary fields (ADR-0041/ADR-0042),
    // derived from the Active state. `raw_technical_stop`,
    // `invalidation_guard_level`, and `effective_stop_basis` are populated only
    // while an entry-time guard is still active (None once released).
    let (effective_stop, raw_technical_stop, invalidation_guard_level, effective_stop_basis) =
        match &position.state {
            PositionState::Active {
                trailing_stop, invalidation_guard_level, ..
            } => {
                let guard = *invalidation_guard_level;
                // The SAME plan derivation the engine executes with (issue
                // #154): policy- and snapshot-aware, tick-quantized under
                // ExecutableSpan. A plan failure (missing rules/persistence)
                // surfaces as an absent effective stop rather than a wrong
                // number.
                let effective = engine
                    .stop_plan(position, *trailing_stop, guard, trading_rules)
                    .map(|plan| plan.trigger.as_decimal());
                let effective = match effective {
                    Ok(effective) => effective,
                    Err(error) => {
                        warn!(
                            position_id = %position.id,
                            %error,
                            "Stop plan derivation failed for position summary"
                        );
                        return PositionSummary {
                            id: position.id,
                            symbol: position.symbol.as_pair(),
                            side: format!("{:?}", position.side),
                            state: state_str,
                            exchange_sync_state: None,
                            created_at: position.created_at,
                            entry_mode,
                            approval_mode,
                            quantity: (position.quantity.as_decimal() > Decimal::ZERO)
                                .then(|| position.quantity.as_decimal()),
                            entry_price,
                            entry_reference,
                            trailing_stop: Some(trailing_stop.as_decimal()),
                            effective_stop: None,
                            raw_technical_stop: None,
                            invalidation_guard_level: None,
                            effective_stop_basis: None,
                            stop_policy: position.stop_policy.as_str().to_string(),
                            executable_span: position.executable_span,
                            stop_buffer_bps_at_arm: position.stop_buffer_bps_at_arm,
                            tech_stop_distance,
                            tech_stop_method: None,
                            favorable_extreme,
                            tech_stop_level_n: None,
                            tech_stop_confidence: None,
                            current_price,
                            pnl,
                            variation_pct,
                            entry_status: None,
                            last_rejection: None,
                            residual_quantity: position.residual_quantity,
                        };
                    },
                };
                let (raw, basis) = match guard {
                    Some(g) => {
                        // Mirrors the domain clamp: the guard binds only when it
                        // lies beyond the technical stop on the adverse side.
                        let binds = match position.side {
                            Side::Short => g.as_decimal() > trailing_stop.as_decimal(),
                            Side::Long => g.as_decimal() < trailing_stop.as_decimal(),
                        };
                        let basis = if binds {
                            "invalidation_guard"
                        } else {
                            "technical_stop"
                        }
                        .to_string();
                        let raw = position
                            .tech_stop_distance
                            .as_ref()
                            .map(|t| t.initial_stop.as_decimal());
                        (raw, Some(basis))
                    },
                    None => (None, None),
                };
                (Some(effective), raw, guard.map(|g| g.as_decimal()), basis)
            },
            _ => (None, None, None, None),
        };

    PositionSummary {
        id: position.id,
        symbol: position.symbol.as_pair(),
        side: format!("{:?}", position.side),
        state: state_str,
        exchange_sync_state: None,
        created_at: position.created_at,
        entry_mode,
        approval_mode,
        quantity: if position.quantity.as_decimal() > Decimal::ZERO {
            Some(position.quantity.as_decimal())
        } else {
            None
        },
        entry_price,
        entry_reference,
        trailing_stop,
        effective_stop,
        raw_technical_stop,
        invalidation_guard_level,
        effective_stop_basis,
        stop_policy: position.stop_policy.as_str().to_string(),
        executable_span: position.executable_span,
        stop_buffer_bps_at_arm: position.stop_buffer_bps_at_arm,
        tech_stop_distance,
        tech_stop_method: None,
        favorable_extreme,
        tech_stop_level_n: None,
        tech_stop_confidence: None,
        current_price,
        pnl,
        variation_pct,
        entry_status: None,
        last_rejection: None,
        residual_quantity: position.residual_quantity,
    }
}

fn pnl_at_price(position: &Position, current_price: Price) -> Option<Decimal> {
    let entry_price = position.entry_price?.as_decimal();
    let quantity = position.quantity.as_decimal();
    Some(match position.side {
        Side::Long => (current_price.as_decimal() - entry_price) * quantity,
        Side::Short => (entry_price - current_price.as_decimal()) * quantity,
    })
}

fn variation_pct_at_price(position: &Position, current_price: Price) -> Option<Decimal> {
    let entry_price = position.entry_price?.as_decimal();
    if entry_price <= Decimal::ZERO {
        return None;
    }

    let diff = match position.side {
        Side::Long => current_price.as_decimal() - entry_price,
        Side::Short => entry_price - current_price.as_decimal(),
    };
    Some((diff / entry_price) * Decimal::new(100, 0))
}

fn stop_trigger_price(side: Side, current_price: Price, trailing_stop: Price) -> Option<Price> {
    let is_hit = match side {
        Side::Long => current_price.as_decimal() <= trailing_stop.as_decimal(),
        Side::Short => current_price.as_decimal() >= trailing_stop.as_decimal(),
    };

    is_hit.then_some(trailing_stop)
}

fn parse_month_query(
    month: Option<&str>,
) -> Result<chrono::DateTime<chrono::Utc>, (StatusCode, Json<ErrorResponse>)> {
    let now = chrono::Utc::now();
    let Some(month) = month else {
        return Ok(month_start(now.year(), now.month()));
    };

    let parsed =
        chrono::NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d").map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: format!("Invalid month format: {month}. Expected YYYY-MM"),
                }),
            )
        })?;

    let naive = parsed.and_hms_opt(0, 0, 0).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: format!("Invalid month value: {month}"),
            }),
        )
    })?;

    Ok(chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(naive, chrono::Utc))
}

async fn load_positions_for_month<E, S>(
    manager: &PositionManager<E, S>,
    month_start: chrono::DateTime<chrono::Utc>,
    state: &ApiState<E, S>,
) -> Result<Vec<PositionSummary>, DaemonError>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    let mut positions: Vec<Position> =
        load_positions_for_month_positions(manager, month_start, state).await?;

    positions.sort_by_key(|position| position.created_at);

    let mut summaries = Vec::with_capacity(positions.len());
    for position in &positions {
        summaries.push(position_to_summary_with_live_price(manager, position).await);
    }

    Ok(summaries)
}

async fn load_positions_for_month_positions<E, S>(
    manager: &PositionManager<E, S>,
    month_start: chrono::DateTime<chrono::Utc>,
    state: &ApiState<E, S>,
) -> Result<Vec<Position>, DaemonError>
where
    E: ExchangePort + 'static,
    S: Store + 'static,
{
    #[cfg(feature = "postgres")]
    if let (Some(pool), Some(tenant_id)) = (&state.pg_pool, state.tenant_id) {
        return find_positions_overlapping_month(pool.as_ref(), tenant_id, month_start)
            .await
            .map_err(|e| DaemonError::Config(format!("Failed to load month projection: {}", e)));
    }

    let active = manager.store().positions().find_active().await?;
    let closed = manager.store().positions().find_all_closed().await?;
    let error = manager.store().positions().find_by_state("error").await?;
    let cancelled = manager.store().positions().find_by_state("cancelled").await?;

    let (next_year, next_month) = next_month(month_start.year(), month_start.month());
    let month_end = chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(
        chrono::NaiveDate::from_ymd_opt(next_year, next_month, 1)
            .expect("valid next month")
            .and_hms_opt(0, 0, 0)
            .expect("valid month boundary"),
        chrono::Utc,
    );

    Ok(active
        .into_iter()
        .chain(closed.into_iter())
        .chain(error.into_iter())
        .chain(cancelled.into_iter())
        .filter(|position| position_overlaps_month(position, month_start, month_end))
        .collect())
}

fn position_overlaps_month(
    position: &Position,
    month_start: chrono::DateTime<chrono::Utc>,
    month_end: chrono::DateTime<chrono::Utc>,
) -> bool {
    position.created_at < month_end
        && position.closed_at.map(|closed_at| closed_at >= month_start).unwrap_or(true)
}

fn next_month(year: i32, month: u32) -> (i32, u32) {
    if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    }
}

fn month_start(year: i32, month: u32) -> chrono::DateTime<chrono::Utc> {
    let naive = chrono::NaiveDate::from_ymd_opt(year, month, 1)
        .expect("valid month start")
        .and_hms_opt(0, 0, 0)
        .expect("valid month start time");
    chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(naive, chrono::Utc)
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn preview_budget_admits_at_most_max_per_window() {
        // Process-wide state: drain whatever earlier tests left behind by
        // consuming until refused, then assert the refusal is sticky within
        // the window.
        let mut admitted = 0usize;
        while super::preview_budget_allows() {
            admitted += 1;
            assert!(admitted <= super::PREVIEW_BUDGET_MAX, "budget must be bounded");
        }
        assert!(!super::preview_budget_allows());
    }

    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use async_trait::async_trait;
    use axum::{
        body::Body,
        http::{header::CONTENT_TYPE, Request},
    };
    use http_body_util::BodyExt;
    use robson_domain::{
        Event, OrderSide, Price, Quantity, RiskConfig, Side, Symbol, TechnicalStopDistance,
        TradingPolicy,
    };
    use robson_engine::Engine;
    use robson_exec::{
        gate::SlotClass, order_journal::Permit, ExchangePort, ExchangePosition, ExecError,
        Executor, FuturesBalance, FuturesSettings, IntentJournal, OpenOrderRecord, OrderResult,
        SpotBalance, SpotOrder, SpotOrderRequest, StopCancelOutcome, StubExchange, Transfer,
        TransferId, UniversalTransferType, UserTradeRecord,
    };
    use robson_store::MemoryStore;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    #[cfg(feature = "postgres")]
    use serde_json::{json, Value};
    use tokio::time::timeout;
    use tower::ServiceExt;

    use super::*;
    use crate::query_engine::TracingQueryRecorder;

    struct WalletBalanceCacheExchange {
        account: robson_exec::StubExchange,
        calls: Arc<AtomicUsize>,
        balance: FuturesBalance,
    }

    impl WalletBalanceCacheExchange {
        fn new(wallet_balance: Decimal) -> (Arc<Self>, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            let account = robson_exec::StubExchange::new(dec!(100));
            account.set_futures_balance(wallet_balance);
            let exchange = Arc::new(Self {
                account,
                calls: Arc::clone(&calls),
                balance: FuturesBalance {
                    wallet_balance,
                    available_balance: wallet_balance,
                    unrealized_pnl: Decimal::ZERO,
                },
            });
            (exchange, calls)
        }
    }

    #[async_trait]
    impl robson_exec::venue::AccountPort for WalletBalanceCacheExchange {
        async fn cash(&self, asset: &str) -> Result<robson_exec::venue::Cash, ExecError> {
            robson_exec::venue::AccountPort::cash(&self.account, asset).await
        }
        async fn valuation(&self, symbol: &Symbol) -> Result<robson_exec::venue::Mark, ExecError> {
            robson_exec::venue::AccountPort::valuation(&self.account, symbol).await
        }
        async fn execution_costs(
            &self,
            symbol: &Symbol,
        ) -> Result<robson_exec::venue::ExecutionCostEnvelope, ExecError> {
            robson_exec::venue::AccountPort::execution_costs(&self.account, symbol).await
        }
        fn capabilities(&self) -> robson_exec::venue::VenueCapabilities {
            robson_exec::venue::AccountPort::capabilities(&self.account)
        }
    }

    #[tokio::test]
    async fn wallet_balance_cache_exchange_forwards_canonical_account_port() {
        let (exchange, calls) = WalletBalanceCacheExchange::new(dec!(4321));
        crate::capability::assert_account_forwarding(exchange.as_ref(), &exchange.account).await;
        assert_eq!(
            robson_exec::venue::AccountPort::cash(exchange.as_ref(), "USDT")
                .await
                .unwrap()
                .free,
            dec!(4321)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[async_trait]
    impl ExchangePort for WalletBalanceCacheExchange {
        async fn validate_futures_settings(
            &self,
            _symbol: &Symbol,
            _expected_leverage: u8,
        ) -> Result<FuturesSettings, ExecError> {
            Err(ExecError::Timeout("unused".to_string()))
        }

        async fn place_market_order(
            &self,
            _symbol: &Symbol,
            _side: OrderSide,
            _quantity: Quantity,
            _client_order_id: &str,
            _reduce_only: bool,
        ) -> Result<OrderResult, ExecError> {
            Err(ExecError::Timeout("unused".to_string()))
        }

        async fn place_stop_market_order(
            &self,
            _symbol: &Symbol,
            _side: OrderSide,
            _quantity: Quantity,
            _stop_price: Price,
            _client_order_id: &str,
        ) -> Result<OrderResult, ExecError> {
            Err(ExecError::Timeout("unused".to_string()))
        }

        async fn cancel_order(&self, _symbol: &Symbol, _order_id: &str) -> Result<(), ExecError> {
            Err(ExecError::Timeout("unused".to_string()))
        }

        async fn cancel_stop_market_order(
            &self,
            _symbol: &Symbol,
            _algo_id: &str,
        ) -> Result<StopCancelOutcome, ExecError> {
            Err(ExecError::Timeout("unused".to_string()))
        }

        async fn get_open_orders(
            &self,
            _symbol: &Symbol,
        ) -> Result<Vec<OpenOrderRecord>, ExecError> {
            Ok(vec![])
        }

        async fn get_price(&self, _symbol: &Symbol) -> Result<Price, ExecError> {
            Err(ExecError::Timeout("unused".to_string()))
        }

        async fn health_check(&self) -> Result<(), ExecError> {
            Ok(())
        }

        async fn get_futures_balance(&self) -> Result<FuturesBalance, ExecError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.balance.clone())
        }

        async fn get_spot_account_balances(&self) -> Result<Vec<SpotBalance>, ExecError> {
            Ok(vec![])
        }

        async fn get_spot_price(&self, _symbol: &str) -> Result<Price, ExecError> {
            Err(ExecError::Timeout("unused".to_string()))
        }

        async fn place_spot_market_order(
            &self,
            _request: SpotOrderRequest,
        ) -> Result<SpotOrder, ExecError> {
            Err(ExecError::Timeout("unused".to_string()))
        }

        async fn get_spot_order(
            &self,
            _symbol: &str,
            _client_order_id: &str,
        ) -> Result<Option<SpotOrder>, ExecError> {
            Ok(None)
        }

        async fn universal_transfer(
            &self,
            _asset: &str,
            _amount: Decimal,
            _transfer_type: UniversalTransferType,
            _client_tran_key: &str,
        ) -> Result<TransferId, ExecError> {
            Err(ExecError::Timeout("unused".to_string()))
        }

        async fn get_transfer_history(
            &self,
            _transfer_type: UniversalTransferType,
            _start_time: chrono::DateTime<chrono::Utc>,
        ) -> Result<Vec<Transfer>, ExecError> {
            Ok(vec![])
        }

        async fn get_all_open_positions(&self) -> Result<Vec<ExchangePosition>, ExecError> {
            Ok(vec![])
        }

        async fn close_position_market(
            &self,
            _symbol: &Symbol,
            _side: Side,
            _quantity: Quantity,
            _client_order_id: &str,
        ) -> Result<OrderResult, ExecError> {
            Err(ExecError::Timeout("unused".to_string()))
        }

        async fn get_order_by_exchange_id(
            &self,
            _symbol: &Symbol,
            _order_id: &str,
        ) -> Result<Option<OrderResult>, ExecError> {
            Ok(None)
        }

        async fn get_stop_order_fill(
            &self,
            _symbol: &Symbol,
            _algo_id: &str,
        ) -> Result<Option<OrderResult>, ExecError> {
            Ok(None)
        }

        async fn get_user_trades_since(
            &self,
            _symbol: &Symbol,
            _since: chrono::DateTime<chrono::Utc>,
            _limit: u16,
        ) -> Result<Vec<UserTradeRecord>, ExecError> {
            Ok(vec![])
        }
    }

    async fn wallet_cache_test_state(
        exchange: Arc<WalletBalanceCacheExchange>,
    ) -> Arc<ApiState<WalletBalanceCacheExchange, MemoryStore>> {
        let journal = Arc::new(IntentJournal::new());
        let store = Arc::new(MemoryStore::new());
        let executor = Arc::new(Executor::new(Arc::clone(&exchange), journal, store.clone()));
        let event_bus = Arc::new(crate::event_bus::EventBus::new(8));
        let risk_config = RiskConfig::new(dec!(10000)).unwrap();
        let engine = Engine::new(risk_config);
        let manager = PositionManager::new(
            engine,
            executor,
            store,
            Arc::clone(&event_bus),
            Arc::new(TracingQueryRecorder),
            TradingPolicy::default(),
        );
        let position_manager = Arc::new(RwLock::new(manager));
        let circuit_breaker = position_manager.read().await.circuit_breaker();

        let order_journal = position_manager.read().await.order_journal();
        Arc::new(ApiState {
            exchange,
            position_manager,
            event_bus,
            circuit_breaker,
            wallet_balance_cache: Mutex::new(None),
            #[cfg(feature = "postgres")]
            pg_pool: None,
            #[cfg(feature = "postgres")]
            tenant_id: None,
            google_auth: None,
            legacy_api_token: None,
            funding: FundingConfig::default(),
            funding_route_mode: FundingRouteMode::Selected,
            venue_feed: VenueFeedView::default(),
            order_journal,
        })
    }

    /// Any repository access would precede the manager's own direction gate.
    struct NoReadStore(MemoryStore);

    impl robson_store::Store for NoReadStore {
        fn positions(&self) -> &dyn robson_store::PositionRepository {
            panic!("API capability gate must precede monthly/store lookup");
        }
        fn orders(&self) -> &dyn robson_store::OrderRepository {
            self.0.orders()
        }
        fn events(&self) -> &dyn robson_store::EventRepository {
            self.0.events()
        }
    }

    #[tokio::test]
    async fn unsupported_api_arm_precedes_monthly_store_access() {
        let exchange = Arc::new(crate::capability::test_exchange::RestrictedExchange::new());
        let store = Arc::new(NoReadStore(MemoryStore::new()));
        let event_bus = Arc::new(EventBus::new(8));
        let executor = Arc::new(Executor::new(
            exchange.clone(),
            Arc::new(IntentJournal::new()),
            store.clone(),
        ));
        let manager = PositionManager::new(
            Engine::new(RiskConfig::new(dec!(10000)).unwrap()),
            executor,
            store,
            event_bus.clone(),
            Arc::new(TracingQueryRecorder),
            TradingPolicy::default(),
        );
        let circuit_breaker = manager.circuit_breaker();
        let order_journal = manager.order_journal();
        let state = Arc::new(ApiState {
            exchange: exchange.clone(),
            position_manager: Arc::new(RwLock::new(manager)),
            event_bus,
            circuit_breaker,
            wallet_balance_cache: Mutex::new(None),
            #[cfg(feature = "postgres")]
            pg_pool: None,
            #[cfg(feature = "postgres")]
            tenant_id: None,
            google_auth: None,
            legacy_api_token: None,
            funding: FundingConfig::default(),
            funding_route_mode: FundingRouteMode::Selected,
            venue_feed: VenueFeedView::default(),
            order_journal,
        });
        for symbol in ["ETHUSDT", "SOLUSDT"] {
            for side in ["SHORT", "SELL", "short"] {
                let request: ArmRequest =
                    serde_json::from_value(serde_json::json!({"symbol": symbol, "side": side}))
                        .unwrap();
                let (status, Json(error)) =
                    arm(State(state.clone()), Json(request)).await.unwrap_err();
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert!(error.error.contains("Venue does not support entry side Short"));
            }
        }
        assert_eq!(exchange.requests(), 0);
    }

    #[tokio::test]
    async fn wallet_balance_cache_reuses_value_within_ttl() {
        let (exchange, calls) = WalletBalanceCacheExchange::new(dec!(351.92));
        let state = wallet_cache_test_state(exchange).await;

        let first = state.wallet_balance().await.unwrap();
        let second = state.wallet_balance().await.unwrap();

        assert_eq!(first, dec!(351.92));
        assert_eq!(second, dec!(351.92));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        *state.wallet_balance_cache.lock().await =
            Some((dec!(111.11), Instant::now() - Duration::from_secs(6)));

        let third = state.wallet_balance().await.unwrap();
        assert_eq!(third, dec!(351.92));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn position_summary_uses_live_price_for_active_variation_pct_before_stop() {
        let mut position =
            Position::new(Uuid::now_v7(), Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        position.entry_price = Some(Price::new(dec!(100)).unwrap());
        position.tech_stop_distance = Some(TechnicalStopDistance::from_entry_and_stop(
            Price::new(dec!(100)).unwrap(),
            Price::new(dec!(95)).unwrap(),
        ));
        position.quantity = robson_domain::Quantity::new(dec!(2)).unwrap();
        position.state = PositionState::Active {
            current_price: Price::new(dec!(100)).unwrap(),
            trailing_stop: Price::new(dec!(95)).unwrap(),
            favorable_extreme: Price::new(dec!(105)).unwrap(),
            extreme_at: chrono::Utc::now(),
            insurance_stop_id: None,
            invalidation_guard_level: None,
            last_emitted_stop: None,
        };

        let engine =
            robson_engine::Engine::new(robson_domain::RiskConfig::new(dec!(10000)).unwrap());
        let summary = position_to_summary(
            &position,
            Some(Price::new(dec!(98)).unwrap()),
            None,
            None,
            &engine,
            None,
        );

        assert_eq!(summary.current_price, Some(dec!(98)));
        assert_eq!(summary.pnl, Some(dec!(-4)));
        assert_eq!(summary.variation_pct, Some(dec!(-2.00)));
        assert_eq!(
            summary.entry_reference, None,
            "entry_reference is an executable-span contract, not a legacy fill alias"
        );
    }

    #[test]
    fn position_summary_uses_trailing_stop_for_active_variation_pct_after_stop_hit() {
        let mut position =
            Position::new(Uuid::now_v7(), Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        position.entry_price = Some(Price::new(dec!(100)).unwrap());
        position.quantity = robson_domain::Quantity::new(dec!(2)).unwrap();
        position.state = PositionState::Active {
            current_price: Price::new(dec!(100)).unwrap(),
            trailing_stop: Price::new(dec!(95)).unwrap(),
            favorable_extreme: Price::new(dec!(105)).unwrap(),
            extreme_at: chrono::Utc::now(),
            insurance_stop_id: None,
            invalidation_guard_level: None,
            last_emitted_stop: None,
        };

        let engine =
            robson_engine::Engine::new(robson_domain::RiskConfig::new(dec!(10000)).unwrap());
        let summary = position_to_summary(
            &position,
            Some(Price::new(dec!(90)).unwrap()),
            None,
            None,
            &engine,
            None,
        );

        assert_eq!(summary.current_price, Some(dec!(90)));
        assert_eq!(summary.pnl, Some(dec!(-10)));
        assert_eq!(summary.variation_pct, Some(dec!(-5.00)));
    }

    #[test]
    fn position_summary_exposes_persisted_executable_span_and_signal_anchor() {
        let symbol = Symbol::from_pair("BTCUSDT").unwrap();
        let entry_reference = Price::new(dec!(62000)).unwrap();
        let technical_stop = Price::new(dec!(61000)).unwrap();
        let mut position = Position::new_with_stop_policy(
            Uuid::now_v7(),
            symbol.clone(),
            Side::Long,
            robson_domain::StopPolicy::ExecutableSpan,
            Some(dec!(10)),
        );
        position.entry_price = Some(Price::new(dec!(62020)).unwrap());
        position.stop_plan_entry_reference = Some(entry_reference);
        position.tech_stop_distance =
            Some(TechnicalStopDistance::from_entry_and_stop(entry_reference, technical_stop));
        position.initial_executable_stop = Some(Price::new(dec!(60939)).unwrap());
        position.executable_span = Some(dec!(1061));
        position.cap_basis_distance = Some(dec!(1000));
        position.tick_size_at_admission = Some(dec!(0.1));
        position.state = PositionState::Active {
            current_price: entry_reference,
            trailing_stop: technical_stop,
            favorable_extreme: entry_reference,
            extreme_at: chrono::Utc::now(),
            insurance_stop_id: None,
            invalidation_guard_level: None,
            last_emitted_stop: None,
        };
        let rules = robson_domain::SymbolTradingRules::new(
            symbol,
            dec!(0.1),
            Decimal::ZERO,
            dec!(0.001),
            dec!(0.001),
            dec!(1000),
            Decimal::ZERO,
            2,
            3,
        )
        .unwrap();

        let engine = robson_engine::Engine::new(
            robson_domain::RiskConfig::new(dec!(10000))
                .unwrap()
                .with_stop_buffer(dec!(10))
                .unwrap(),
        );
        let summary = position_to_summary(&position, None, None, None, &engine, Some(&rules));

        assert_eq!(summary.stop_policy, "executable_span");
        assert_eq!(summary.entry_price, Some(dec!(62020)));
        assert_eq!(summary.entry_reference, Some(dec!(62000)));
        assert_eq!(summary.executable_span, Some(dec!(1061)));
        assert_eq!(summary.effective_stop, Some(dec!(60939)));
    }

    #[test]
    fn position_summary_uses_exit_price_for_closed_variation_pct() {
        let mut position =
            Position::new(Uuid::now_v7(), Symbol::from_pair("BTCUSDT").unwrap(), Side::Short);
        position.entry_price = Some(Price::new(dec!(100)).unwrap());
        position.quantity = robson_domain::Quantity::new(dec!(2)).unwrap();
        position.state = PositionState::Closed {
            exit_price: Price::new(dec!(90)).unwrap(),
            realized_pnl: dec!(20),
            exit_reason: robson_domain::ExitReason::UserPanic,
        };

        let engine =
            robson_engine::Engine::new(robson_domain::RiskConfig::new(dec!(10000)).unwrap());
        let summary = position_to_summary(&position, None, None, None, &engine, None);

        assert_eq!(summary.current_price, Some(dec!(90)));
        assert_eq!(summary.pnl, Some(dec!(20)));
        assert_eq!(summary.variation_pct, Some(dec!(10.0)));
    }

    #[test]
    fn exchange_sync_state_marks_missing_active_position_as_stale() {
        let mut position =
            Position::new(Uuid::now_v7(), Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        position.state = PositionState::Active {
            current_price: Price::new(dec!(100)).unwrap(),
            trailing_stop: Price::new(dec!(95)).unwrap(),
            favorable_extreme: Price::new(dec!(105)).unwrap(),
            extreme_at: chrono::Utc::now(),
            insurance_stop_id: None,
            invalidation_guard_level: None,
            last_emitted_stop: None,
        };

        let stale = exchange_sync_state(&position, Some(&[]));
        assert_eq!(stale, Some("stale_missing_on_exchange".to_string()));

        let exchange_positions = vec![ExchangePosition {
            symbol: Symbol::from_pair("BTCUSDT").unwrap(),
            side: Side::Long,
            quantity: robson_domain::Quantity::new(dec!(1)).unwrap(),
            entry_price: Price::new(dec!(100)).unwrap(),
        }];
        let present = exchange_sync_state(&position, Some(&exchange_positions));
        assert_eq!(present, None);
    }

    #[test]
    fn position_overlaps_month_includes_inherited_and_closed_positions() {
        let month = month_start(2026, 4);
        let next = month_start(2026, 5);

        let mut inherited =
            Position::new(Uuid::now_v7(), Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        inherited.created_at = month - chrono::Duration::days(10);
        inherited.closed_at = None;

        let mut closed_later =
            Position::new(Uuid::now_v7(), Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        closed_later.created_at = month - chrono::Duration::days(10);
        closed_later.closed_at = Some(next + chrono::Duration::days(2));

        let mut closed_before =
            Position::new(Uuid::now_v7(), Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        closed_before.created_at = month - chrono::Duration::days(20);
        closed_before.closed_at = Some(month - chrono::Duration::days(1));

        let mut born_after =
            Position::new(Uuid::now_v7(), Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        born_after.created_at = next + chrono::Duration::days(1);
        born_after.closed_at = None;

        let mut closed_at_month_start =
            Position::new(Uuid::now_v7(), Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        closed_at_month_start.created_at = month - chrono::Duration::days(10);
        closed_at_month_start.closed_at = Some(month);

        assert!(position_overlaps_month(&closed_at_month_start, month, next));
        assert!(position_overlaps_month(&inherited, month, next));
        assert!(position_overlaps_month(&closed_later, month, next));
        assert!(!position_overlaps_month(&closed_before, month, next));
        assert!(!position_overlaps_month(&born_after, month, next));
    }

    #[test]
    fn next_month_handles_year_boundary() {
        assert_eq!(next_month(2026, 12), (2027, 1));
        assert_eq!(next_month(2026, 4), (2026, 5));
    }

    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn test_month_view_charges_a_close_the_counter_did_not_see(pool: sqlx::PgPool) {
        let tenant_id = Uuid::now_v7();
        let exchange = Arc::new(StubExchange::new(dec!(95000)));
        let store = Arc::new(MemoryStore::new());
        let executor = Arc::new(Executor::new(
            Arc::clone(&exchange),
            Arc::new(IntentJournal::new()),
            store.clone(),
        ));
        let event_bus = Arc::new(crate::event_bus::EventBus::new(100));
        let manager = PositionManager::new(
            Engine::new(RiskConfig::new(dec!(10000)).unwrap()),
            executor,
            store,
            Arc::clone(&event_bus),
            Arc::new(TracingQueryRecorder),
            TradingPolicy::default(),
        )
        .with_event_log(pool.clone(), tenant_id);
        let circuit_breaker = manager.circuit_breaker();
        let order_journal = manager.order_journal();
        let app = create_router(Arc::new(ApiState {
            exchange,
            position_manager: Arc::new(RwLock::new(manager)),
            event_bus,
            circuit_breaker,
            wallet_balance_cache: Mutex::new(None),
            pg_pool: Some(Arc::new(pool.clone())),
            tenant_id: Some(tenant_id),
            google_auth: None,
            legacy_api_token: None,
            funding: FundingConfig::default(),
            funding_route_mode: FundingRouteMode::Selected,
            venue_feed: VenueFeedView::default(),
            order_journal,
        }));

        // Each close is a net loss of 100 on a base of 10000: budget 400, one
        // full-cap unit 100.
        let seed_close = |closed_at: chrono::DateTime<chrono::Utc>| {
            let pool = pool.clone();
            async move {
                sqlx::query(
                    r#"
                    INSERT INTO positions_current (
                        position_id, tenant_id, account_id, symbol, side,
                        entry_price, entry_quantity, entry_filled_at,
                        technical_stop_price, technical_stop_distance, current_quantity,
                        trailing_stop_price, current_price, realized_pnl, total_fees, exit_reason,
                        state, last_event_id, last_seq, created_at, updated_at, closed_at
                    ) VALUES (
                        $1, $2, $3, 'BTCUSDT', 'long',
                        100, 1, $4,
                        90, 10, 1,
                        90, 90, -90, 10, 'TrailingStop',
                        'closed', $5, 1, $4, $4, $4
                    )
                    "#,
                )
                .bind(Uuid::now_v7())
                .bind(tenant_id)
                .bind(Uuid::now_v7())
                .bind(closed_at)
                .bind(Uuid::now_v7())
                .execute(&pool)
                .await
                .unwrap();
            }
        };
        let view = || async {
            let response = app
                .clone()
                .oneshot(
                    Request::builder().uri("/positions?month=2027-04").body(Body::empty()).unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let month: MonthlyPositionsResponse = serde_json::from_slice(&body).unwrap();
            (month.occupied_slots, month.slot_cells_total)
        };

        seed_close(month_start(2027, 4) + chrono::Duration::seconds(10)).await;
        assert_eq!(view().await, (1, 3), "no month row yet");

        // Recalibration and the peak refresh create the row with zero counters,
        // and so does the reset.
        sqlx::query(
            "INSERT INTO monthly_state (year, month, capital_base) VALUES (2027, 4, 10000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(view().await, (1, 3), "row with a zero counter");

        seed_close(month_start(2027, 4)).await;
        assert_eq!(view().await, (2, 2), "close exactly at the month's start");
    }

    /// Until the current month's reset lands, `/status` and that month's view
    /// report the basis invalid with no new-entry capacity, and an arm answers
    /// 503 with nothing armed. A row the peak writer created reads the same.
    /// Once the reset stamps the row, both report capacity and the arm goes
    /// through.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_month_without_a_landed_reset_reports_no_capacity(pool: sqlx::PgPool) {
        let tenant_id = Uuid::now_v7();
        let exchange = Arc::new(StubExchange::new(dec!(95000)));
        let store = Arc::new(MemoryStore::new());
        let executor = Arc::new(Executor::new(
            Arc::clone(&exchange),
            Arc::new(IntentJournal::new()),
            store.clone(),
        ));
        let event_bus = Arc::new(crate::event_bus::EventBus::new(100));
        let manager = PositionManager::new(
            Engine::new(RiskConfig::new(dec!(10000)).unwrap()),
            executor,
            store.clone(),
            Arc::clone(&event_bus),
            Arc::new(TracingQueryRecorder),
            TradingPolicy::default(),
        )
        .with_event_log(pool.clone(), tenant_id);
        let circuit_breaker = manager.circuit_breaker();
        let order_journal = manager.order_journal();
        let app = create_router(Arc::new(ApiState {
            exchange,
            position_manager: Arc::new(RwLock::new(manager)),
            event_bus,
            circuit_breaker,
            wallet_balance_cache: Mutex::new(None),
            pg_pool: Some(Arc::new(pool.clone())),
            tenant_id: Some(tenant_id),
            google_auth: None,
            legacy_api_token: None,
            funding: FundingConfig::default(),
            funding_route_mode: FundingRouteMode::Selected,
            venue_feed: VenueFeedView::default(),
            order_journal,
        }));
        let now = chrono::Utc::now();
        let this_month = format!("{:04}-{:02}", now.year(), now.month());
        let capacity = || async {
            let response = app
                .clone()
                .oneshot(Request::builder().uri("/status").body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let status: StatusResponse = serde_json::from_slice(&body).unwrap();
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/positions?month={this_month}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let month: MonthlyPositionsResponse = serde_json::from_slice(&body).unwrap();
            (
                status.monthly_budget_basis_invalid,
                status.new_slots_available,
                month.capacity_invalid,
                month.slot_cells_total,
            )
        };
        let arm = || async {
            let body = serde_json::json!({ "symbol": "BTCUSDT", "side": "long" });
            app.clone()
                .oneshot(api_request("POST", "/positions", Some(body)))
                .await
                .unwrap()
                .status()
        };

        assert_eq!(capacity().await, (true, 0, true, 0), "no row");
        assert_eq!(arm().await, StatusCode::SERVICE_UNAVAILABLE);
        assert!(store.positions().find_active().await.unwrap().is_empty());

        sqlx::query(
            "INSERT INTO monthly_state (year, month, capital_base, month_peak_net, created_at) \
             VALUES ($1, $2, 10000, 0, $3)",
        )
        .bind(now.year() as i16)
        .bind(now.month() as i16)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(capacity().await, (true, 0, true, 0), "a row no reset stamped");
        assert_eq!(arm().await, StatusCode::SERVICE_UNAVAILABLE);

        sqlx::query(
            "UPDATE monthly_state SET boundary_reset_at = $3 WHERE year = $1 AND month = $2",
        )
        .bind(now.year() as i16)
        .bind(now.month() as i16)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(capacity().await, (false, 4, false, 4), "the reset landed");
        assert_eq!(arm().await, StatusCode::CREATED);
    }

    #[tokio::test]
    async fn test_month_positions_endpoint_includes_inherited_positions() {
        let (app, _event_bus, position_manager) = create_test_app_with_event_bus(100).await;
        let april = month_start(2026, 4);
        let may = month_start(2026, 5);

        let mut ada_armed =
            Position::new(Uuid::now_v7(), Symbol::from_pair("ADAUSDT").unwrap(), Side::Long);
        ada_armed.created_at = april + chrono::Duration::days(1);
        ada_armed.updated_at = april + chrono::Duration::days(3);
        ada_armed.state = PositionState::Armed;
        ada_armed.entry_price = Some(Price::new(dec!(100)).unwrap());

        let mut btc_long =
            Position::new(Uuid::now_v7(), Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        btc_long.created_at = april + chrono::Duration::days(2);
        btc_long.updated_at = may + chrono::Duration::days(1);
        btc_long.closed_at = Some(may + chrono::Duration::days(1));
        btc_long.quantity = robson_domain::Quantity::new(dec!(1)).unwrap();
        btc_long.entry_price = Some(Price::new(dec!(100)).unwrap());
        btc_long.state = PositionState::Closed {
            exit_price: Price::new(dec!(110)).unwrap(),
            realized_pnl: dec!(10),
            exit_reason: robson_domain::ExitReason::TrailingStop,
        };

        let mut btc_short =
            Position::new(Uuid::now_v7(), Symbol::from_pair("BTCUSDT").unwrap(), Side::Short);
        btc_short.created_at = may + chrono::Duration::days(4);
        btc_short.updated_at = may + chrono::Duration::days(4);
        btc_short.state = PositionState::Armed;
        btc_short.entry_price = Some(Price::new(dec!(200)).unwrap());

        {
            let manager = position_manager.write().await;
            manager.store().positions().save(&ada_armed).await.unwrap();
            manager.store().positions().save(&btc_long).await.unwrap();
            manager.store().positions().save(&btc_short).await.unwrap();
        }

        let april_response = app
            .clone()
            .oneshot(
                Request::builder().uri("/positions?month=2026-04").body(Body::empty()).unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(april_response.status(), StatusCode::OK);
        let april_body = april_response.into_body().collect().await.unwrap().to_bytes();
        let april_month: MonthlyPositionsResponse = serde_json::from_slice(&april_body).unwrap();

        let may_response = app
            .oneshot(
                Request::builder().uri("/positions?month=2026-05").body(Body::empty()).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(may_response.status(), StatusCode::OK);
        let may_body = may_response.into_body().collect().await.unwrap().to_bytes();
        let may_month: MonthlyPositionsResponse = serde_json::from_slice(&may_body).unwrap();

        assert_eq!(april_month.month, "2026-04");
        assert_eq!(may_month.month, "2026-05");

        assert_eq!(april_month.occupied_slots, 2);
        assert_eq!(april_month.slot_cells_total, 4);
        assert_eq!(april_month.positions.len(), 2);
        assert_eq!(april_month.positions[0].id, ada_armed.id);
        assert_eq!(april_month.positions[1].id, btc_long.id);

        assert_eq!(may_month.occupied_slots, 3);
        assert_eq!(may_month.slot_cells_total, 6);
        assert_eq!(may_month.positions.len(), 3);
        assert_eq!(may_month.positions[0].id, ada_armed.id);
        assert_eq!(may_month.positions[1].id, btc_long.id);
        assert_eq!(may_month.positions[2].id, btc_short.id);
    }

    /// A month whose system stream is suspended reports no new-entry capacity,
    /// and keeps reporting it once it is history: the month after it does not
    /// make it right, and neither does a release (ADR-0056 step 7, design
    /// §2.5). Its inherited cells still show; the month after it is unaffected.
    #[tokio::test]
    async fn a_suspended_month_reports_no_capacity_as_history_too() {
        let (app, _event_bus, position_manager) = create_test_app_with_event_bus(100).await;
        let april = month_start(2026, 4);
        let mut inherited =
            Position::new(Uuid::now_v7(), Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        inherited.created_at = april - chrono::Duration::days(2);
        inherited.updated_at = april + chrono::Duration::days(3);
        inherited.state = PositionState::Armed;
        inherited.entry_price = Some(Price::new(dec!(100)).unwrap());
        {
            let manager = position_manager.write().await;
            manager.store().positions().save(&inherited).await.unwrap();
        }
        let view = |month: &'static str| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .uri(format!("/positions?month={month}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = response.into_body().collect().await.unwrap().to_bytes();
                let month: MonthlyPositionsResponse = serde_json::from_slice(&body).unwrap();
                (month.capacity_invalid, month.occupied_slots, month.slot_cells_total)
            }
        };
        assert_eq!(view("2026-04").await, (false, 1, 5), "trusted: four new cells");

        position_manager.read().await.event_streams().restore([(
            "system:month_boundary:2026-04".to_string(),
            crate::event_streams::Suspended {
                suspension_id: Uuid::now_v7(),
                stream: crate::event_streams::ManagedStream::Month { year: 2026, month: 4 },
                repaired_through_seq: None,
            },
        )]);
        assert_eq!(view("2026-04").await, (true, 1, 1), "only the inherited cell");
        assert!(!view("2026-05").await.0, "the next month is its own");
    }

    #[tokio::test]
    async fn test_month_positions_endpoint_keeps_april_may_overlap_and_month_slots_change() {
        let (app, _event_bus, position_manager) = create_test_app_with_event_bus(100).await;
        let april = month_start(2026, 4);
        let may = month_start(2026, 5);

        let mut overlap =
            Position::new(Uuid::now_v7(), Symbol::from_pair("BTCUSDT").unwrap(), Side::Long);
        overlap.created_at = april + chrono::Duration::days(10);
        overlap.updated_at = may + chrono::Duration::days(2);
        overlap.closed_at = Some(may + chrono::Duration::days(2));
        overlap.quantity = robson_domain::Quantity::new(dec!(1)).unwrap();
        overlap.entry_price = Some(Price::new(dec!(100)).unwrap());
        overlap.state = PositionState::Closed {
            exit_price: Price::new(dec!(110)).unwrap(),
            realized_pnl: dec!(10),
            exit_reason: robson_domain::ExitReason::TrailingStop,
        };

        let mut april_only =
            Position::new(Uuid::now_v7(), Symbol::from_pair("ETHUSDT").unwrap(), Side::Short);
        april_only.created_at = april + chrono::Duration::days(2);
        april_only.updated_at = april + chrono::Duration::days(18);
        april_only.closed_at = Some(april + chrono::Duration::days(18));
        april_only.quantity = robson_domain::Quantity::new(dec!(2)).unwrap();
        april_only.entry_price = Some(Price::new(dec!(50)).unwrap());
        april_only.state = PositionState::Closed {
            exit_price: Price::new(dec!(40)).unwrap(),
            realized_pnl: dec!(20),
            exit_reason: robson_domain::ExitReason::UserPanic,
        };

        {
            let manager = position_manager.write().await;
            manager.store().positions().save(&overlap).await.unwrap();
            manager.store().positions().save(&april_only).await.unwrap();
        }

        let april_response = app
            .clone()
            .oneshot(
                Request::builder().uri("/positions?month=2026-04").body(Body::empty()).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(april_response.status(), StatusCode::OK);
        let april_body = april_response.into_body().collect().await.unwrap().to_bytes();
        let april_month: MonthlyPositionsResponse = serde_json::from_slice(&april_body).unwrap();

        let may_response = app
            .oneshot(
                Request::builder().uri("/positions?month=2026-05").body(Body::empty()).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(may_response.status(), StatusCode::OK);
        let may_body = may_response.into_body().collect().await.unwrap().to_bytes();
        let may_month: MonthlyPositionsResponse = serde_json::from_slice(&may_body).unwrap();

        assert_eq!(april_month.month, "2026-04");
        assert_eq!(may_month.month, "2026-05");
        assert_eq!(april_month.occupied_slots, 2);
        assert_eq!(may_month.occupied_slots, 1);
        assert_eq!(april_month.slot_cells_total, 4);
        assert_eq!(may_month.slot_cells_total, 5);

        assert_eq!(april_month.positions.len(), 2);
        assert!(april_month.positions.iter().any(|p| p.id == overlap.id));
        assert!(april_month.positions.iter().any(|p| p.id == april_only.id));

        assert_eq!(may_month.positions.len(), 1);
        assert_eq!(may_month.positions[0].id, overlap.id);
        assert!(may_month.positions.iter().all(|p| p.id != april_only.id));
    }

    async fn create_test_app_with_event_bus(
        capacity: usize,
    ) -> (Router, Arc<EventBus>, Arc<RwLock<PositionManager<StubExchange, MemoryStore>>>) {
        let exchange = Arc::new(StubExchange::new(dec!(95000)));
        let (router, event_bus, position_manager, _) =
            create_test_app_with_event_bus_and_exchange(capacity, exchange).await;
        (router, event_bus, position_manager)
    }

    async fn create_test_app_with_event_bus_and_exchange(
        capacity: usize,
        exchange: Arc<StubExchange>,
    ) -> (
        Router,
        Arc<EventBus>,
        Arc<RwLock<PositionManager<StubExchange, MemoryStore>>>,
        Arc<StubExchange>,
    ) {
        let journal = Arc::new(IntentJournal::new());
        exchange.set_trading_rules(
            robson_domain::SymbolTradingRules::new(
                Symbol::from_pair("BTCUSDT").unwrap(),
                dec!(0.01),
                Decimal::ZERO,
                dec!(0.000001),
                dec!(0.000001),
                dec!(1000000),
                Decimal::ZERO,
                2,
                6,
            )
            .unwrap(),
        );
        let store = Arc::new(MemoryStore::new());
        let executor = Arc::new(Executor::new(Arc::clone(&exchange), journal, store.clone()));
        // As the daemon wires it: the stub's mutations pass the executor
        // journal's gate (ADR-0056 step 7).
        exchange.attach_gate(Arc::clone(executor.order_journal().gate()));
        let event_bus = Arc::new(crate::event_bus::EventBus::new(capacity));
        let risk_config = RiskConfig::new(dec!(10000)).unwrap();
        let engine = Engine::new(risk_config);

        let manager = PositionManager::new(
            engine,
            executor,
            store,
            Arc::clone(&event_bus),
            Arc::new(TracingQueryRecorder),
            TradingPolicy::default(),
        );

        let position_manager = Arc::new(RwLock::new(manager));
        let circuit_breaker = position_manager.read().await.circuit_breaker();

        let state = Arc::new(ApiState {
            exchange: Arc::clone(&exchange),
            position_manager: Arc::clone(&position_manager),
            event_bus: Arc::clone(&event_bus),
            circuit_breaker,
            wallet_balance_cache: Mutex::new(None),
            #[cfg(feature = "postgres")]
            pg_pool: None,
            #[cfg(feature = "postgres")]
            tenant_id: None,
            google_auth: None,
            legacy_api_token: None,
            funding: FundingConfig::default(),
            funding_route_mode: FundingRouteMode::Selected,
            venue_feed: VenueFeedView::default(),
            order_journal: position_manager.read().await.order_journal(),
        });

        (create_router(state), event_bus, position_manager, exchange)
    }

    /// Build a test app with Google ID token verification enabled — mirrors
    /// `create_test_app_with_event_bus` but wires `google_auth` instead of
    /// leaving auth disabled. Used by the ADR-0054 auth middleware tests.
    async fn create_test_app_with_google_auth(google_auth: Option<GoogleAuthConfig>) -> Router {
        let exchange = Arc::new(StubExchange::new(dec!(95000)));
        let journal = Arc::new(IntentJournal::new());
        let store = Arc::new(MemoryStore::new());
        let executor = Arc::new(Executor::new(Arc::clone(&exchange), journal, store.clone()));
        let event_bus = Arc::new(crate::event_bus::EventBus::new(100));
        let risk_config = RiskConfig::new(dec!(10000)).unwrap();
        let engine = Engine::new(risk_config);
        let manager = PositionManager::new(
            engine,
            executor,
            store,
            Arc::clone(&event_bus),
            Arc::new(TracingQueryRecorder),
            TradingPolicy::default(),
        );
        let position_manager = Arc::new(RwLock::new(manager));
        let circuit_breaker = position_manager.read().await.circuit_breaker();

        let order_journal = position_manager.read().await.order_journal();
        let state = Arc::new(ApiState {
            exchange,
            position_manager,
            event_bus,
            circuit_breaker,
            wallet_balance_cache: Mutex::new(None),
            #[cfg(feature = "postgres")]
            pg_pool: None,
            #[cfg(feature = "postgres")]
            tenant_id: None,
            google_auth,
            legacy_api_token: None,
            funding: FundingConfig::default(),
            funding_route_mode: FundingRouteMode::Selected,
            venue_feed: VenueFeedView::default(),
            order_journal,
        });

        create_router(state)
    }

    // =========================================================================
    // ADR-0054: Google OAuth ID token verification — test fixtures.
    // =========================================================================

    const TEST_GOOGLE_KID: &str = "test-key-1";
    const TEST_GOOGLE_CLIENT_ID: &str = "test-client-id.apps.googleusercontent.com";
    const TEST_ALLOWED_EMAIL: &str = "ldamasio@gmail.com";

    /// TEST-ONLY, NON-SECRET RSA keypair used to sign fixture Google ID
    /// tokens — see `robsond/src/testdata/`.
    fn test_rsa_private_pem() -> &'static [u8] {
        include_bytes!("testdata/test_rsa_key.pem")
    }

    fn test_rsa_public_pem() -> &'static [u8] {
        include_bytes!("testdata/test_rsa_key_pub.pem")
    }

    pub(crate) fn test_google_auth_config() -> GoogleAuthConfig {
        let decoding_key = jsonwebtoken::DecodingKey::from_rsa_pem(test_rsa_public_pem())
            .expect("valid test RSA public key");
        let mut keys = std::collections::HashMap::new();
        keys.insert(TEST_GOOGLE_KID.to_string(), decoding_key);

        GoogleAuthConfig {
            client_ids: vec![TEST_GOOGLE_CLIENT_ID.to_string()],
            allowed_email: TEST_ALLOWED_EMAIL.to_string(),
            jwks: crate::google_jwks::GoogleJwksCache::from_keys_for_test(keys),
        }
    }

    #[derive(serde::Serialize)]
    struct TestGoogleClaims {
        sub: String,
        email: String,
        email_verified: bool,
        iss: String,
        aud: String,
        exp: i64,
        iat: i64,
    }

    impl Default for TestGoogleClaims {
        fn default() -> Self {
            let now = chrono::Utc::now().timestamp();
            Self {
                sub: "1234567890".to_string(),
                email: TEST_ALLOWED_EMAIL.to_string(),
                email_verified: true,
                iss: "https://accounts.google.com".to_string(),
                aud: TEST_GOOGLE_CLIENT_ID.to_string(),
                exp: now + 3600,
                iat: now,
            }
        }
    }

    /// Sign `claims` with the test-only RSA key, producing a JWT shaped
    /// exactly like a real Google ID token (RS256, `kid` set in the header).
    fn make_test_google_token(claims: TestGoogleClaims) -> String {
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        header.kid = Some(TEST_GOOGLE_KID.to_string());
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(test_rsa_private_pem())
            .expect("valid test RSA private key");
        jsonwebtoken::encode(&header, &claims, &key).expect("token encoding cannot fail here")
    }

    #[cfg(feature = "postgres")]
    pub(crate) fn verified_cutover_test_token() -> &'static str {
        static TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        TOKEN.get_or_init(|| make_test_google_token(TestGoogleClaims::default()))
    }

    #[tokio::test]
    async fn google_auth_valid_token_returns_200_on_authenticated_route() {
        let app = create_test_app_with_google_auth(Some(test_google_auth_config())).await;
        let token = make_test_google_token(TestGoogleClaims::default());

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/panic")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    // ---- ADR-0056 step 7, PR J: POST /recovery/disposition
    // -----------------------

    #[cfg(feature = "postgres")]
    const LEGACY: &str = "legacy-test-token";

    #[cfg(feature = "postgres")]
    async fn disposition_app(
        pool: sqlx::PgPool,
        journal: Arc<OrderJournal>,
        legacy: Option<&str>,
    ) -> Router {
        recovery_app(pool, journal, legacy, None).await
    }

    #[cfg(feature = "postgres")]
    async fn recovery_app(
        pool: sqlx::PgPool,
        journal: Arc<OrderJournal>,
        legacy: Option<&str>,
        tenant_id: Option<Uuid>,
    ) -> Router {
        let exchange = Arc::new(StubExchange::new(dec!(95000)));
        let store = Arc::new(MemoryStore::new());
        let executor = Arc::new(Executor::new(
            Arc::clone(&exchange),
            Arc::new(IntentJournal::new()),
            store.clone(),
        ));
        let event_bus = Arc::new(EventBus::new(10));
        let manager = PositionManager::new(
            Engine::new(RiskConfig::new(dec!(10000)).unwrap()),
            executor,
            store,
            Arc::clone(&event_bus),
            Arc::new(TracingQueryRecorder),
            TradingPolicy::default(),
        );
        let position_manager = Arc::new(RwLock::new(manager));
        let circuit_breaker = position_manager.read().await.circuit_breaker();
        create_router(Arc::new(ApiState {
            exchange,
            position_manager,
            event_bus,
            circuit_breaker,
            wallet_balance_cache: Mutex::new(None),
            pg_pool: Some(Arc::new(pool)),
            tenant_id,
            google_auth: legacy.is_some().then(test_google_auth_config),
            legacy_api_token: legacy.map(str::to_string),
            funding: FundingConfig::default(),
            funding_route_mode: FundingRouteMode::Selected,
            venue_feed: VenueFeedView::default(),
            order_journal: journal,
        }))
    }

    #[cfg(feature = "postgres")]
    async fn seed_intent(pool: &sqlx::PgPool, id: &str, cancels: Option<&str>) -> Uuid {
        use robson_exec::order_journal::{IntentKind, IntentSpec, JournalBackend, WriteClass};
        let backend = crate::order_journal_store::PgJournalBackend::new(pool, Uuid::now_v7());
        let backend: Arc<dyn JournalBackend> = Arc::new(backend);
        let journal = Arc::new(OrderJournal::new(backend, &VenueId::new("test:venue")));
        let operation = journal.begin_operation();
        let intent = operation
            .scope(async {
                let intent = journal.open_intent(IntentSpec {
                    position_id: None,
                    kind: if cancels.is_some() {
                        IntentKind::Cancel
                    } else {
                        IntentKind::Exit
                    },
                    client_order_id: id.to_string(),
                    cancels_order_id: cancels.map(str::to_string),
                    params: json!({}),
                });
                journal.before_send(&intent, WriteClass::Bounded).await.unwrap();
                intent
            })
            .await;
        std::mem::forget(operation);
        intent.intent_id()
    }

    #[cfg(feature = "postgres")]
    async fn post_disposition(
        app: &Router,
        bearer: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri("/recovery/disposition")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(bearer) = bearer {
            request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[cfg(feature = "postgres")]
    fn accepted_risk(intent_id: Uuid) -> Value {
        json!({
            "intent_id": intent_id,
            "disposition_kind": "accepted_risk",
            "treatment": "unbooked_accepted",
            "note": "operator read the account",
        })
    }

    #[cfg(feature = "postgres")]
    fn terminal_evidence(intent_id: Uuid, order_ref: &str) -> Value {
        json!({
            "intent_id": intent_id,
            "disposition_kind": "terminal_evidence",
            "treatment": "unbooked_accepted",
            "note": "order history shows it terminal",
            "evidence": {
                "order_ref": order_ref,
                "terminal_status": "cancelled",
                "filled_qty": "0",
                "source": "venue order history",
                "observed_at": "2026-11-08T12:00:00Z",
                "venue_record": { "status": "CANCELED", "executedQty": "0" },
            },
        })
    }

    #[cfg(feature = "postgres")]
    type VenueSide = (Option<String>, Option<Value>, i64);

    /// `venue_outcome`, `venue_evidence` and event-log rows, so a test can show
    /// a disposition changed none of them.
    #[cfg(feature = "postgres")]
    async fn venue_side(pool: &sqlx::PgPool, intent_id: Uuid) -> VenueSide {
        let (outcome, evidence): (Option<String>, Option<Value>) = sqlx::query_as(
            "SELECT venue_outcome, venue_evidence FROM order_intents WHERE intent_id = $1",
        )
        .bind(intent_id)
        .fetch_one(pool)
        .await
        .unwrap();
        let events: i64 = sqlx::query_scalar("SELECT COUNT(*)::BIGINT FROM event_log")
            .fetch_one(pool)
            .await
            .unwrap();
        (outcome, evidence, events)
    }

    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_verified_operator_accepts_risk_and_the_venue_side_is_untouched(pool: sqlx::PgPool) {
        let journal = Arc::new(OrderJournal::unpersisted());
        let intent_id = seed_intent(&pool, "c1", None).await;
        let before = venue_side(&pool, intent_id).await;
        let app = disposition_app(pool.clone(), journal, Some(LEGACY)).await;
        let token = make_test_google_token(TestGoogleClaims::default());

        let (status, body) = post_disposition(&app, Some(&token), accepted_risk(intent_id)).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["boundary_b_blockers"], 0);
        assert_eq!(venue_side(&pool, intent_id).await, before, "never a venue outcome");
        let (kind, treatment, by, auth): (String, String, String, String) = sqlx::query_as(
            "SELECT disposition_kind, disposition_treatment, risk_accepted_by, risk_accepted_auth
             FROM order_intents WHERE intent_id = $1",
        )
        .bind(intent_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (kind.as_str(), treatment.as_str(), by.as_str(), auth.as_str()),
            ("accepted_risk", "unbooked_accepted", TEST_ALLOWED_EMAIL, "verified")
        );
        let decision: (String, String, String) = sqlx::query_as(
            "SELECT actor, auth_kind, note FROM journal_decisions WHERE intent_id = $1",
        )
        .bind(intent_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(decision.0, TEST_ALLOWED_EMAIL);
        assert_eq!(decision.1, "verified");
    }

    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn the_legacy_token_is_recorded_as_asserted(pool: sqlx::PgPool) {
        let intent_id = seed_intent(&pool, "c1", None).await;
        let app =
            disposition_app(pool.clone(), Arc::new(OrderJournal::unpersisted()), Some(LEGACY))
                .await;

        let (status, body) = post_disposition(&app, Some(LEGACY), accepted_risk(intent_id)).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let auth: String =
            sqlx::query_scalar("SELECT auth_kind FROM journal_decisions WHERE intent_id = $1")
                .bind(intent_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(auth, "asserted");
    }

    /// Terminal evidence is not accepted risk and not a venue outcome.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn terminal_evidence_names_the_order_and_stays_apart_from_finality(pool: sqlx::PgPool) {
        let intent_id = seed_intent(&pool, "c1", None).await;
        let before = venue_side(&pool, intent_id).await;
        let app =
            disposition_app(pool.clone(), Arc::new(OrderJournal::unpersisted()), Some(LEGACY))
                .await;

        let (status, _) =
            post_disposition(&app, Some(LEGACY), terminal_evidence(intent_id, "other")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "evidence for another order");

        let (status, body) =
            post_disposition(&app, Some(LEGACY), terminal_evidence(intent_id, "c1")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(venue_side(&pool, intent_id).await, before);
        let (kind, accepted_at): (String, Option<chrono::DateTime<Utc>>) = sqlx::query_as(
            "SELECT disposition_kind, risk_accepted_at FROM order_intents WHERE intent_id = $1",
        )
        .bind(intent_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(kind, "terminal_evidence");
        assert_eq!(accepted_at, None, "no risk was accepted");

        // For a cancel, the evidence is about the order it cancels: its local
        // id never reached the venue, so nothing there can be its record.
        let cancel_id = seed_intent(&pool, "cxl-1", Some("777")).await;
        let (status, _) =
            post_disposition(&app, Some(LEGACY), terminal_evidence(cancel_id, "cxl-1")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "the local cancellation id");
        let (status, body) =
            post_disposition(&app, Some(LEGACY), terminal_evidence(cancel_id, "777")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// An empty-account observation has no shape the endpoint will take.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn an_empty_account_observation_is_not_terminal_evidence(pool: sqlx::PgPool) {
        let intent_id = seed_intent(&pool, "c1", None).await;
        let app =
            disposition_app(pool.clone(), Arc::new(OrderJournal::unpersisted()), Some(LEGACY))
                .await;
        let mut body = terminal_evidence(intent_id, "c1");
        body["evidence"] = json!({
            "positions": [],
            "source": "account page",
            "observed_at": "2026-11-08T12:00:00Z",
        });

        let (status, _) = post_disposition(&app, Some(LEGACY), body).await;

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let blockers: i64 =
            sqlx::query_scalar("SELECT COUNT(*)::BIGINT FROM order_intents_blocking_rollback")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(blockers, 1, "still blocks the boundary");
    }

    /// What no real order could have reported, and an operator's assertion
    /// with no venue record, stay outstanding.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn impossible_or_unattached_evidence_is_refused(pool: sqlx::PgPool) {
        let intent_id = seed_intent(&pool, "c1", None).await;
        let app =
            disposition_app(pool.clone(), Arc::new(OrderJournal::unpersisted()), Some(LEGACY))
                .await;
        let mut too_much = terminal_evidence(intent_id, "c1");
        too_much["evidence"]["filled_qty"] = json!("0.5");
        too_much["evidence"]["terminal_status"] = json!("filled");
        sqlx::query("UPDATE order_intents SET params = '{\"quantity\": \"0.1\"}'")
            .execute(&pool)
            .await
            .unwrap();

        let tamper = |field: &str, value: Value| {
            let mut body = terminal_evidence(intent_id, "c1");
            body["evidence"][field] = value;
            body
        };
        let mut filled_nothing = tamper("filled_qty", json!("0"));
        filled_nothing["evidence"]["terminal_status"] = json!("filled");
        let mut rejected_with_fill = tamper("filled_qty", json!("0.01"));
        rejected_with_fill["evidence"]["terminal_status"] = json!("rejected");
        for (case, body) in [
            ("negative", tamper("filled_qty", json!("-1"))),
            ("blank source", tamper("source", json!("  "))),
            ("future", tamper("observed_at", json!("2999-01-01T00:00:00Z"))),
            ("empty record", tamper("venue_record", json!({}))),
            ("filled nothing", filled_nothing),
            ("rejected with a fill", rejected_with_fill),
            ("more than ordered", too_much),
        ] {
            let (status, reply) = post_disposition(&app, Some(LEGACY), body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: {reply}");
        }
        // A record that is missing altogether does not even deserialize.
        let mut assertion = terminal_evidence(intent_id, "c1");
        assertion["evidence"].as_object_mut().unwrap().remove("venue_record");
        assert_eq!(
            post_disposition(&app, Some(LEGACY), assertion).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let blockers: i64 =
            sqlx::query_scalar("SELECT COUNT(*)::BIGINT FROM order_intents_blocking_rollback")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(blockers, 1);

        // The same operator may still accept the risk knowingly.
        let (status, reply) = post_disposition(&app, Some(LEGACY), accepted_risk(intent_id)).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
    }

    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_disposition_is_refused_when_it_cannot_apply(pool: sqlx::PgPool) {
        let intent_id = seed_intent(&pool, "c1", None).await;
        let journal = Arc::new(OrderJournal::unpersisted());
        let app = disposition_app(pool.clone(), journal, Some(LEGACY)).await;

        // Not authenticated.
        let (status, _) = post_disposition(&app, None, accepted_risk(intent_id)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Unknown intent, empty note, evidence that does not belong.
        let (status, _) = post_disposition(&app, Some(LEGACY), accepted_risk(Uuid::now_v7())).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let mut blank = accepted_risk(intent_id);
        blank["note"] = json!("   ");
        assert_eq!(post_disposition(&app, Some(LEGACY), blank).await.0, StatusCode::BAD_REQUEST);
        let mut evidence_on_risk = terminal_evidence(intent_id, "c1");
        evidence_on_risk["disposition_kind"] = json!("accepted_risk");
        assert_eq!(
            post_disposition(&app, Some(LEGACY), evidence_on_risk).await.0,
            StatusCode::BAD_REQUEST
        );
        let mut no_evidence = terminal_evidence(intent_id, "c1");
        no_evidence.as_object_mut().unwrap().remove("evidence");
        assert_eq!(
            post_disposition(&app, Some(LEGACY), no_evidence).await.0,
            StatusCode::BAD_REQUEST
        );

        // A definite outcome is not outstanding.
        sqlx::query("UPDATE order_intents SET venue_outcome = 'success' WHERE intent_id = $1")
            .bind(intent_id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            post_disposition(&app, Some(LEGACY), accepted_risk(intent_id)).await.0,
            StatusCode::CONFLICT
        );
    }

    /// With auth disabled there is no identity to record, so nothing is.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn without_an_identity_there_is_no_disposition(pool: sqlx::PgPool) {
        let intent_id = seed_intent(&pool, "c1", None).await;
        let app = disposition_app(pool.clone(), Arc::new(OrderJournal::unpersisted()), None).await;
        let (status, _) = post_disposition(&app, None, accepted_risk(intent_id)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// A balance account never reaches the legacy disposition's unbounded
    /// transaction: refused before any SQL, here against a database that
    /// cannot be reached, which would otherwise answer 503.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn a_balance_account_disposition_is_refused_before_any_sql() {
        let exchange = Arc::new(crate::capability::test_exchange::RestrictedExchange::new());
        let store = Arc::new(MemoryStore::new());
        let event_bus = Arc::new(EventBus::new(8));
        let executor = Arc::new(Executor::new(
            exchange.clone(),
            Arc::new(IntentJournal::new()),
            store.clone(),
        ));
        let manager = PositionManager::new(
            Engine::new(RiskConfig::new(dec!(10000)).unwrap()),
            executor,
            store,
            event_bus.clone(),
            Arc::new(TracingQueryRecorder),
            TradingPolicy::default(),
        );
        let circuit_breaker = manager.circuit_breaker();
        let unreachable = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://robson@127.0.0.1:1/unreachable")
            .unwrap();
        let state = Arc::new(ApiState {
            exchange: exchange.clone(),
            position_manager: Arc::new(RwLock::new(manager)),
            event_bus,
            circuit_breaker,
            wallet_balance_cache: Mutex::new(None),
            pg_pool: Some(Arc::new(unreachable)),
            tenant_id: None,
            google_auth: None,
            legacy_api_token: None,
            funding: FundingConfig::default(),
            funding_route_mode: FundingRouteMode::Selected,
            venue_feed: VenueFeedView::default(),
            order_journal: Arc::new(OrderJournal::unpersisted().with_balance_account(true)),
        });
        let body: DispositionBody = serde_json::from_value(accepted_risk(Uuid::now_v7())).unwrap();

        let (status, Json(error)) = recovery_disposition_handler(
            State(state),
            Some(axum::Extension(OperatorIdentity::legacy_token())),
            Json(body),
        )
        .await
        .unwrap_err();

        assert_eq!(status, StatusCode::BAD_REQUEST, "{}", error.error);
        assert_eq!(
            error.error,
            "Configuration error: recovery disposition requires a position account"
        );
        assert_eq!(exchange.requests(), 0);
    }

    /// An intent this process is still working on cannot be decided on.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn an_intent_still_in_flight_cannot_be_decided_on(pool: sqlx::PgPool) {
        use robson_exec::order_journal::{IntentKind, IntentSpec};
        let intent_id = seed_intent(&pool, "c1", None).await;
        let journal = Arc::new(OrderJournal::unpersisted());
        let operation = journal.begin_operation();
        operation
            .scope(async {
                journal.open_intent(IntentSpec {
                    position_id: None,
                    kind: IntentKind::Exit,
                    client_order_id: "c1".to_string(),
                    cancels_order_id: None,
                    params: json!({}),
                });
            })
            .await;
        let app = disposition_app(pool.clone(), journal.clone(), Some(LEGACY)).await;

        let (status, _) = post_disposition(&app, Some(LEGACY), accepted_risk(intent_id)).await;

        assert_eq!(status, StatusCode::CONFLICT);
        drop(operation);
    }

    /// ADR-0056 §5: a fill closes the position, however short of it, and the
    /// routes answer as they always have.
    #[tokio::test]
    async fn a_close_that_fills_short_answers_204_and_panic_lists_what_it_closed() {
        for panic in [false, true] {
            let (app, _, position_manager, exchange) = create_test_app_with_event_bus_and_exchange(
                100,
                Arc::new(StubExchange::new(dec!(95000))),
            )
            .await;
            let symbol = Symbol::from_pair("BTCUSDT").unwrap();
            let mut position = Position::new(Uuid::now_v7(), symbol.clone(), Side::Long);
            position.entry_price = Some(Price::new(dec!(95000)).unwrap());
            position.quantity = Quantity::new(dec!(1)).unwrap();
            position.state = PositionState::Active {
                current_price: Price::new(dec!(95000)).unwrap(),
                trailing_stop: Price::new(dec!(90000)).unwrap(),
                favorable_extreme: Price::new(dec!(95000)).unwrap(),
                extreme_at: Utc::now(),
                insurance_stop_id: None,
                invalidation_guard_level: None,
                last_emitted_stop: None,
            };
            position_manager.read().await.store().positions().save(&position).await.unwrap();
            exchange.set_open_position(
                symbol,
                Side::Long,
                Quantity::new(dec!(0.4)).unwrap(),
                Price::new(dec!(95000)).unwrap(),
            );
            exchange.set_short_fill_next(dec!(0.6));

            let request = if panic {
                Request::builder().method("POST").uri("/panic").body(Body::empty()).unwrap()
            } else {
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/positions/{}", position.id))
                    .body(Body::empty())
                    .unwrap()
            };
            let response = app.oneshot(request).await.unwrap();

            if panic {
                assert_eq!(response.status(), StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
                let body: PanicResponse = serde_json::from_slice(&body).unwrap();
                assert_eq!(body.count, 1);
                assert_eq!(body.closed_positions, [position.id]);
            } else {
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
            }
        }
    }

    /// A venue refusal on a live route. Closing answers 502; `/panic` reports
    /// per leg, so it answers 200 and does not claim the leg. Both as
    /// before ADR-0056 step 6.
    #[tokio::test]
    async fn a_venue_refusal_answers_502_on_close_and_200_without_the_leg_on_panic() {
        let refusals: [(fn(&StubExchange), &str); 2] = [
            (
                |exchange| exchange.set_rules_rejections_next(100),
                "Execution error: Exchange error: Simulated rules rejection",
            ),
            (
                |exchange| exchange.set_reduce_only_rejections_next(100),
                "Execution error: Exchange error: Binance API error: -2022 - ReduceOnly Order is \
                 rejected.",
            ),
        ];
        for (refuse, expected_body) in refusals {
            let (app, _, position_manager, exchange) = create_test_app_with_event_bus_and_exchange(
                100,
                Arc::new(StubExchange::new(dec!(95000))),
            )
            .await;
            let symbol = Symbol::from_pair("BTCUSDT").unwrap();
            let mut position = Position::new(Uuid::now_v7(), symbol.clone(), Side::Long);
            position.entry_price = Some(Price::new(dec!(95000)).unwrap());
            position.quantity = Quantity::new(dec!(1)).unwrap();
            position.state = PositionState::Active {
                current_price: Price::new(dec!(95000)).unwrap(),
                trailing_stop: Price::new(dec!(90000)).unwrap(),
                favorable_extreme: Price::new(dec!(95000)).unwrap(),
                extreme_at: Utc::now(),
                insurance_stop_id: None,
                invalidation_guard_level: None,
                last_emitted_stop: None,
            };
            position_manager.read().await.store().positions().save(&position).await.unwrap();
            // Still open on the venue: the refusal is not a position already gone.
            exchange.set_open_position(
                symbol,
                Side::Long,
                position.quantity,
                Price::new(dec!(95000)).unwrap(),
            );
            refuse(&exchange);

            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri(format!("/positions/{}", position.id))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"], expected_body);

            let response = app
                .oneshot(
                    Request::builder().method("POST").uri("/panic").body(Body::empty()).unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: PanicResponse = serde_json::from_slice(&body).unwrap();
            assert_eq!(body.count, 0);
        }
    }

    #[tokio::test]
    async fn google_auth_missing_header_returns_401() {
        let app = create_test_app_with_google_auth(Some(test_google_auth_config())).await;

        let response = app
            .oneshot(Request::builder().method("POST").uri("/panic").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn google_auth_wrong_audience_returns_401() {
        let app = create_test_app_with_google_auth(Some(test_google_auth_config())).await;
        let token = make_test_google_token(TestGoogleClaims {
            aud: "some-other-client-id.apps.googleusercontent.com".to_string(),
            ..TestGoogleClaims::default()
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/panic")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn google_auth_wrong_issuer_returns_401() {
        let app = create_test_app_with_google_auth(Some(test_google_auth_config())).await;
        let token = make_test_google_token(TestGoogleClaims {
            iss: "https://evil.example.com".to_string(),
            ..TestGoogleClaims::default()
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/panic")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn google_auth_expired_token_returns_401() {
        let app = create_test_app_with_google_auth(Some(test_google_auth_config())).await;
        let now = chrono::Utc::now().timestamp();
        // `jsonwebtoken`'s default `Validation` applies a 60s leeway around
        // `exp`, so back this off well past that to land unambiguously
        // outside the acceptance window.
        let token = make_test_google_token(TestGoogleClaims {
            exp: now - 3600,
            iat: now - 7200,
            ..TestGoogleClaims::default()
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/panic")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn google_auth_email_not_verified_returns_401() {
        let app = create_test_app_with_google_auth(Some(test_google_auth_config())).await;
        let token = make_test_google_token(TestGoogleClaims {
            email_verified: false,
            ..TestGoogleClaims::default()
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/panic")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn google_auth_email_not_allowlisted_returns_401() {
        let app = create_test_app_with_google_auth(Some(test_google_auth_config())).await;
        let token = make_test_google_token(TestGoogleClaims {
            email: "someone-else@gmail.com".to_string(),
            ..TestGoogleClaims::default()
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/panic")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn google_auth_disabled_allows_request_without_header() {
        // Mirrors the pre-existing dev-mode-no-op coverage: when neither
        // Google auth nor the legacy bridge is configured, auth is disabled
        // entirely (non-production environments only).
        let app = create_test_app_with_google_auth(None).await;

        let response = app
            .oneshot(Request::builder().method("POST").uri("/panic").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn funding_execute_returns_503_when_disabled() {
        let (app, _, _) = create_test_app_with_event_bus(100).await;
        let body = serde_json::json!({ "quote_id": Uuid::now_v7() });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/funding/execute")
                    .header(CONTENT_TYPE, "application/json")
                    .header("Idempotency-Key", "test-key")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json, serde_json::json!({ "error": "funding_disabled" }));
    }

    /// The income ledger is position-account work: a balance account is
    /// refused before any SQL, here against a database that cannot be
    /// reached, which would otherwise answer 500.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn a_balance_account_income_ack_is_refused_before_any_sql() {
        let exchange = Arc::new(crate::capability::test_exchange::RestrictedExchange::new());
        let store = Arc::new(MemoryStore::new());
        let event_bus = Arc::new(EventBus::new(8));
        let executor = Arc::new(Executor::new(
            exchange.clone(),
            Arc::new(IntentJournal::new()),
            store.clone(),
        ));
        let manager = PositionManager::new(
            Engine::new(RiskConfig::new(dec!(10000)).unwrap()),
            executor,
            store,
            event_bus.clone(),
            Arc::new(TracingQueryRecorder),
            TradingPolicy::default(),
        );
        let circuit_breaker = manager.circuit_breaker();
        let order_journal = manager.order_journal();
        let unreachable = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://robson@127.0.0.1:1/unreachable")
            .unwrap();
        let state = Arc::new(ApiState {
            exchange: exchange.clone(),
            position_manager: Arc::new(RwLock::new(manager)),
            event_bus,
            circuit_breaker,
            wallet_balance_cache: Mutex::new(None),
            pg_pool: Some(Arc::new(unreachable)),
            tenant_id: None,
            google_auth: None,
            legacy_api_token: None,
            funding: FundingConfig::default(),
            funding_route_mode: FundingRouteMode::Selected,
            venue_feed: VenueFeedView::default(),
            order_journal,
        });

        let (status, Json(error)) = income_ack_handler(
            State(state),
            Path("tran-ack".to_string()),
            Json(IncomeAckRequest {
                reason: "reviewed".to_string(),
                actor: "operator".to_string(),
            }),
        )
        .await
        .unwrap_err();

        assert_eq!(status, StatusCode::BAD_REQUEST, "{error:?}");
        assert_eq!(error.error, "position_account_required");
        assert_eq!(
            error.details.as_deref(),
            Some("Configuration error: income acknowledgement requires a position account")
        );
        assert_eq!(exchange.requests(), 0);
    }

    #[tokio::test]
    async fn income_ack_returns_503_without_postgres_pool() {
        let (app, _, _) = create_test_app_with_event_bus(100).await;
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/income/tran-ack/ack")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "reason": "orphaned historical item",
                            "actor": "operator-1"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "income_ledger_unavailable");
        assert_eq!(json["exchange_income_id"], "tran-ack");
    }

    // -------------------------------------------------------------------------
    // ADR-0056 §3: /readyz.venue and funding gating
    // -------------------------------------------------------------------------

    async fn get_readyz(app: Router) -> (StatusCode, serde_json::Value) {
        let response = app
            .oneshot(Request::builder().uri("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn readyz_venue_is_additive_and_ineligible_changes_nothing() {
        let (app, _, _, _) = create_test_app_with_event_bus_and_exchange(
            100,
            Arc::new(StubExchange::new(dec!(95000))),
        )
        .await;
        let (status, body) = get_readyz(app).await;

        // What a readiness consumer reads is what it always was.
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ready");
        assert_eq!(body["checks"]["database"], "ok");
        assert_eq!(body["checks"]["binance_api"], "ok");
        assert!(body["timestamp"].is_string());

        assert_eq!(body["venue"]["id"], "stub");
        assert_eq!(body["venue"]["kind"], "PerpUsdM");
        assert_eq!(body["venue"]["eligible"], false);
        let reasons = body["venue"]["reasons"].as_array().unwrap();
        for reason in [
            "rules_freshness_not_tracked",
            "costs_freshness_not_tracked",
            "account_observation_freshness_not_tracked",
        ] {
            assert!(reasons.iter().any(|r| r == reason), "{reason} missing from {reasons:?}");
        }
    }

    #[tokio::test]
    async fn readyz_sends_nothing_to_the_venue() {
        let (app, _, _, exchange) = create_test_app_with_event_bus_and_exchange(
            100,
            Arc::new(StubExchange::new(dec!(95000))),
        )
        .await;
        // The stub consumes this flag on its next request of any kind.
        exchange.set_fail_next(true);

        let (status, _) = get_readyz(app).await;

        assert_eq!(status, StatusCode::OK);
        assert!(
            exchange.get_futures_balance().await.is_err(),
            "the probe must not have reached the venue"
        );
    }

    #[tokio::test]
    async fn readyz_does_not_wait_on_the_position_manager_lock() {
        let (app, _, position_manager, _) = create_test_app_with_event_bus_and_exchange(
            100,
            Arc::new(StubExchange::new(dec!(95000))),
        )
        .await;
        let _entry_in_progress = position_manager.write().await;

        let (status, body) = tokio::time::timeout(Duration::from_secs(2), get_readyz(app))
            .await
            .expect("the readiness probe must answer while the manager is locked");

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ready");
    }

    #[tokio::test]
    async fn venue_eligibility_is_never_a_pass_it_has_no_data_for() {
        let venue = StubExchange::new(dec!(95000));
        let symbol = Symbol::from_pair("BTCUSDT").unwrap();
        let price = Price::new(dec!(95000)).unwrap();
        let feed = VenueFeedView {
            prices: PriceCache::default(),
            symbols: vec![symbol.clone()],
        };
        let reasons = |readiness: VenueReadiness| {
            assert!(!readiness.eligible);
            readiness.reasons
        };

        // No tick yet.
        let missing = reasons(venue_readiness(&venue, &feed).await);
        assert!(missing.contains(&"valuation_missing:BTCUSDT".to_string()), "{missing:?}");

        // Another venue's tick for the same symbol is not this venue's mark.
        let foreign = FeedKey::new(VenueId::new("binance:spot"), symbol.clone());
        feed.prices.write().await.insert(foreign, (price, Instant::now()));
        let still_missing = reasons(venue_readiness(&venue, &feed).await);
        assert!(
            still_missing.contains(&"valuation_missing:BTCUSDT".to_string()),
            "{still_missing:?}"
        );

        // A fresh tick clears valuation only: the rest has no freshness data.
        let key = FeedKey::new(VenueId::new("stub"), symbol);
        feed.prices.write().await.insert(key.clone(), (price, Instant::now()));
        let fresh = reasons(venue_readiness(&venue, &feed).await);
        assert_eq!(fresh, [
            "rules_freshness_not_tracked",
            "costs_freshness_not_tracked",
            "account_observation_freshness_not_tracked",
        ]);

        let old = Instant::now() - VENUE_VALUATION_MAX_AGE - Duration::from_secs(1);
        feed.prices.write().await.insert(key, (price, old));
        let stale = reasons(venue_readiness(&venue, &feed).await);
        assert!(stale.contains(&"valuation_stale:BTCUSDT".to_string()), "{stale:?}");
    }

    async fn post_json(app: Router, uri: &str, body: serde_json::Value) -> StatusCode {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    }

    #[tokio::test]
    async fn funding_endpoints_that_create_sagas_do_not_exist_without_a_funding_surface() {
        let exchange = Arc::new(StubExchange::new(dec!(95000)).without_funding());
        exchange.set_spot_balance("USDT", dec!(25), Decimal::ZERO);
        let (app, _, _, exchange) =
            create_test_app_with_event_bus_and_exchange(100, exchange).await;
        let quote_id = Uuid::now_v7();

        for (uri, body) in [
            ("/funding/quote", serde_json::json!({})),
            ("/funding/execute", serde_json::json!({ "quote_id": quote_id })),
            (
                "/funding/recover-spot-usdt-to-futures",
                serde_json::json!({ "asset": "USDT", "execute": true }),
            ),
        ] {
            // The path still matches the GET-only `/funding/:id`, hence 405.
            let status = post_json(app.clone(), uri, body).await;
            assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{uri}");
        }
        assert_eq!(exchange.spot_order_call_count(), 0);
        assert_eq!(exchange.transfer_call_count(), 0);

        // An older saga stays visible: the read endpoints are still routed.
        for uri in ["/funding", "/funding/0191d3a6-0000-7000-8000-000000000000"] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["error"], "funding_store_unavailable", "{uri}");
        }
    }

    #[tokio::test]
    async fn funding_endpoints_exist_on_a_venue_with_a_funding_surface() {
        let (app, _, _, _) = create_test_app_with_event_bus_and_exchange(
            100,
            Arc::new(StubExchange::new(dec!(95000))),
        )
        .await;
        assert_eq!(
            post_json(app.clone(), "/funding/quote", serde_json::json!({})).await,
            StatusCode::SERVICE_UNAVAILABLE,
            "routed: no funding store in this fixture"
        );
        assert_eq!(
            post_json(app, "/funding/execute", serde_json::json!({ "quote_id": Uuid::now_v7() }))
                .await,
            StatusCode::SERVICE_UNAVAILABLE,
            "routed: funding is disabled in this fixture"
        );
    }

    #[tokio::test]
    async fn funding_recovery_dry_run_does_not_transfer() {
        let exchange = Arc::new(StubExchange::new(dec!(95000)));
        exchange.set_spot_balance("USDT", dec!(25), Decimal::ZERO);
        exchange.set_futures_balance(dec!(100));
        let (app, _, position_manager, exchange) =
            create_test_app_with_event_bus_and_exchange(100, exchange).await;
        // A dry run mutates nothing and takes no slot: it answers with the
        // ordinary class full (ADR-0056 step 7).
        let journal = position_manager.read().await.order_journal();
        let held: Vec<_> = (0..robson_exec::gate::ORDINARY_API_SLOTS)
            .map(|_| journal.acquire(OperationKind::Arm).unwrap())
            .collect();

        let body = serde_json::json!({ "asset": "USDT", "dry_run": true });
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/funding/recover-spot-usdt-to-futures")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(exchange.transfer_call_count(), 0);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: FundingRecoverSpotUsdtResponse = serde_json::from_slice(&body).unwrap();
        assert!(json.dry_run);
        assert_eq!(json.amount, dec!(25));
        assert_eq!(json.spot_usdt_after_expected, dec!(25));
        assert_eq!(json.futures_usdt_wallet_after_expected, dec!(100));
        held.into_iter().for_each(Permit::complete);
    }

    #[tokio::test]
    async fn funding_recovery_execution_requires_exact_confirmation() {
        let exchange = Arc::new(StubExchange::new(dec!(95000)));
        exchange.set_spot_balance("USDT", dec!(25), Decimal::ZERO);
        let (app, _, _, exchange) =
            create_test_app_with_event_bus_and_exchange(100, exchange).await;

        let body = serde_json::json!({
            "asset": "USDT",
            "amount": "25",
            "dry_run": false,
            "execute": true,
            "confirm": "WRONG"
        });
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/funding/recover-spot-usdt-to-futures")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(exchange.transfer_call_count(), 0);
    }

    #[tokio::test]
    async fn funding_recovery_executes_spot_to_futures_transfer() {
        let exchange = Arc::new(StubExchange::new(dec!(95000)));
        exchange.set_spot_balance("USDT", dec!(25), Decimal::ZERO);
        exchange.set_futures_balance(dec!(100));
        let (app, _, _, exchange) =
            create_test_app_with_event_bus_and_exchange(100, exchange).await;

        let body = serde_json::json!({
            "asset": "USDT",
            "amount": "25",
            "dry_run": false,
            "execute": true,
            "confirm": "TRANSFER_SPOT_USDT_TO_FUTURES",
            "correlation_id": "test-recover-usdt"
        });
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/funding/recover-spot-usdt-to-futures")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(exchange.transfer_call_count(), 1);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: FundingRecoverSpotUsdtResponse = serde_json::from_slice(&body).unwrap();
        assert!(!json.dry_run);
        assert_eq!(json.amount, dec!(25));
        assert_eq!(json.spot_usdt_after_expected, Decimal::ZERO);
        assert_eq!(json.futures_usdt_wallet_after_expected, dec!(125));
        assert_eq!(json.spot_usdt_after_actual, Some(Decimal::ZERO));
        assert_eq!(json.futures_usdt_wallet_after_actual, Some(dec!(125)));
        assert_eq!(json.correlation_id, "test-recover-usdt");
        assert_every_mutation_under(&exchange, OperationKind::RecoverSpotUsdt);
    }

    // #[tokio::test]
    // async fn test_health_endpoint() {
    //     let app = create_test_app().await;
    //
    //     let response = app
    //         .oneshot(Request::builder().uri("/health").body(Body::empty()).
    // unwrap())         .await
    //         .unwrap();
    //
    //     assert_eq!(response.status(), StatusCode::OK);
    //
    //     let body = response.into_body().collect().await.unwrap().to_bytes();
    //     let health: HealthResponse = serde_json::from_slice(&body).unwrap();
    //
    //     assert_eq!(health.status, "healthy");
    // }

    // TODO: Fix tower ServiceExt import for oneshot
    // #[tokio::test]
    // async fn test_status_endpoint_empty() {
    //     let app = create_test_app().await;
    //
    //     let response = app
    //         .oneshot(
    //             Request::builder()
    //                 .uri("/status")
    //                 .body(Body::empty())
    //                 .unwrap(),
    //         )
    //         .await
    //         .unwrap();
    //
    //     assert_eq!(response.status(), StatusCode::OK);
    //
    //     let body = response.into_body().collect().await.unwrap().to_bytes();
    //     let status: StatusResponse = serde_json::from_slice(&body).unwrap();
    //
    //     assert_eq!(status.active_positions, 0);
    //     assert!(status.positions.is_empty());
    // }

    // TODO: Fix tower ServiceExt import for oneshot
    // #[tokio::test]
    // async fn test_arm_position() {
    //     let app = create_test_app().await;
    //
    //     let arm_req = serde_json::json!({
    //         "symbol": "BTCUSDT",
    //         "side": "LONG",
    //         "capital": "10000",
    //         "risk_percent": "0.01",
    //         "max_drawdown": "0.05",
    //         "tech_stop_percent": "0.02"
    //     });
    //
    //     let response = app
    //         .oneshot(
    //             Request::builder()
    //                 .method("POST")
    //                 .uri("/positions")
    //                 .header("content-type", "application/json")
    //                 .body(Body::from(arm_req.to_string()))
    //                 .unwrap(),
    //         )
    //         .await
    //         .unwrap();
    //
    //     assert_eq!(response.status(), StatusCode::CREATED);
    //
    //     let body = response.into_body().collect().await.unwrap().to_bytes();
    //     let arm_resp: ArmResponse = serde_json::from_slice(&body).unwrap();
    //
    //     assert_eq!(arm_resp.symbol, "BTCUSDT");
    //     assert_eq!(arm_resp.side, "Long");
    //     assert_eq!(arm_resp.state, "Armed");
    // }

    // TODO: Fix tower ServiceExt import for oneshot
    // #[tokio::test]
    // async fn test_arm_invalid_symbol() {
    //     let app = create_test_app().await;
    //
    //     let arm_req = serde_json::json!({
    //         "symbol": "INVALID",
    //         "side": "LONG",
    //         "capital": "10000",
    //         "risk_percent": "0.01",
    //         "max_drawdown": "0.05",
    //         "tech_stop_percent": "0.02"
    //     });
    //
    //     let response = app
    //         .oneshot(
    //             Request::builder()
    //                 .method("POST")
    //                 .uri("/positions")
    //                 .header("content-type", "application/json")
    //                 .body(Body::from(arm_req.to_string()))
    //                 .unwrap(),
    //         )
    //         .await
    //         .unwrap();
    //
    //     assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    // }

    // TODO: Fix tower ServiceExt import for oneshot
    // #[tokio::test]
    // async fn test_get_position_not_found() {
    //     let app = create_test_app().await;
    //     let fake_id = Uuid::now_v7();
    //
    //     let response = app
    //         .oneshot(
    //             Request::builder()
    //                 .uri(format!("/positions/{}", fake_id))
    //                 .body(Body::empty())
    //                 .unwrap(),
    //         )
    //         .await
    //         .unwrap();
    //
    //     assert_eq!(response.status(), StatusCode::NOT_FOUND);
    // }

    #[test]
    fn test_event_history_uses_utc_calendar_day_bounds() {
        let (day, from, to) = utc_day_bounds("2026-08-01").unwrap();

        assert_eq!(day.to_string(), "2026-08-01");
        assert_eq!(from.to_rfc3339(), "2026-08-01T00:00:00+00:00");
        assert_eq!(to.to_rfc3339(), "2026-08-02T00:00:00+00:00");
        assert!(utc_day_bounds("2026-02-30").is_err());
    }

    #[tokio::test]
    async fn test_event_history_returns_503_without_event_log() {
        let (app, _, _) = create_test_app_with_event_bus(100).await;

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/events/history?date=2026-08-01")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json, serde_json::json!({ "error": "event history is unavailable" }));
    }

    #[tokio::test]
    async fn test_event_history_rejects_an_invalid_date() {
        let (app, _, _) = create_test_app_with_event_bus(100).await;

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/events/history?date=2026-02-30")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_events_endpoint_returns_sse_headers_and_frame() {
        let (app, event_bus, _) = create_test_app_with_event_bus(100).await;

        let response = app
            .oneshot(Request::builder().uri("/events").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers().get(CONTENT_TYPE).unwrap(), "text/event-stream");
        assert_eq!(response.headers().get(header::CACHE_CONTROL).unwrap(), "no-cache");
        assert_eq!(response.headers().get("x-accel-buffering").unwrap(), "no");

        event_bus.send(crate::event_bus::DaemonEvent::PositionStateChanged {
            position_id: Uuid::now_v7(),
            previous_state: "armed".to_string(),
            new_state: "active".to_string(),
            timestamp: chrono::Utc::now(),
        });

        let mut body = response.into_body();
        let frame = timeout(Duration::from_secs(1), body.frame())
            .await
            .expect("Timed out waiting for SSE frame")
            .expect("Expected SSE body frame")
            .expect("SSE body frame should be valid");
        let bytes = frame.into_data().expect("Expected SSE data frame");
        let frame_text = String::from_utf8(bytes.to_vec()).unwrap();

        assert!(frame_text.contains("id: "));
        assert!(frame_text.contains("event: position.changed"));
        assert!(frame_text.contains("data: "));
        assert!(frame_text.contains("\"event_type\":\"position.changed\""));
    }

    #[tokio::test]
    async fn test_events_endpoint_emits_resync_required_on_broadcast_lag() {
        let (app, event_bus, _) = create_test_app_with_event_bus(1).await;

        let response = app
            .oneshot(Request::builder().uri("/events").body(Body::empty()).unwrap())
            .await
            .unwrap();

        event_bus.send(crate::event_bus::DaemonEvent::PositionStateChanged {
            position_id: Uuid::now_v7(),
            previous_state: "armed".to_string(),
            new_state: "entering".to_string(),
            timestamp: chrono::Utc::now(),
        });
        event_bus.send(crate::event_bus::DaemonEvent::PositionStateChanged {
            position_id: Uuid::now_v7(),
            previous_state: "entering".to_string(),
            new_state: "active".to_string(),
            timestamp: chrono::Utc::now(),
        });

        let mut body = response.into_body();
        let frame = timeout(Duration::from_secs(1), body.frame())
            .await
            .expect("Timed out waiting for lag SSE frame")
            .expect("Expected lag SSE body frame")
            .expect("Lag SSE body frame should be valid");
        let bytes = frame.into_data().expect("Expected lag SSE data frame");
        let frame_text = String::from_utf8(bytes.to_vec()).unwrap();

        assert!(frame_text.contains("event: system.resync_required"));
        assert!(frame_text.contains("\"event_type\":\"system.resync_required\""));
        assert!(frame_text.contains("\"reason\":\"lagged\""));
    }

    #[tokio::test]
    async fn test_status_endpoint_includes_pending_approvals_for_bootstrap() {
        let (app, _event_bus, position_manager) = create_test_app_with_event_bus(100).await;
        let symbol = Symbol::from_pair("BTCUSDT").unwrap();
        let entry = Price::new(dec!(100)).unwrap();
        let stop = Price::new(dec!(90)).unwrap();
        let tech_stop = TechnicalStopDistance::from_entry_and_stop(entry, stop);
        let hc_policy = EntryPolicyConfig::new(
            EntryPolicy::ConfirmedTrend,
            DomainApprovalPolicy::HumanConfirmation,
        );

        let position = {
            let manager = position_manager.write().await;
            manager
                .arm_position_with_policy(
                    symbol.clone(),
                    Side::Long,
                    RiskConfig::new(dec!(10000)).unwrap(),
                    Some(tech_stop),
                    Uuid::now_v7(),
                    hc_policy,
                )
                .await
                .unwrap()
        };

        let signal = DetectorSignal {
            signal_id: Uuid::now_v7(),
            position_id: position.id,
            symbol,
            side: Side::Long,
            entry_price: Price::new(dec!(95000)).unwrap(),
            stop_loss: Price::new(dec!(86000)).unwrap(),
            technical_stop_analysis: None,
            timestamp: chrono::Utc::now(),
        };

        let query_id = {
            let manager = position_manager.write().await;
            manager.handle_signal(signal).await.unwrap();
            manager
                .get_pending_approvals()
                .await
                .into_iter()
                .next()
                .expect("pending approval must exist")
                .id
        };

        let response = app
            .oneshot(Request::builder().uri("/status").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let status: StatusResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(status.active_positions, 1);
        assert_eq!(status.occupied_slots, 1);
        // Armed-position risk is reflected in capital_base at month boundary,
        // not subtracted from the live slot count.
        assert_eq!(status.new_slots_available, 4);
        assert_eq!(status.slot_cells_total, 5);
        assert_eq!(status.monthly_budget_model, "hwm_v1");
        assert_eq!(status.month_governed_realized_net, Decimal::ZERO);
        assert_eq!(status.monthly_net_loss_consumed, Decimal::ZERO);
        // HWM outputs are present while hwm_v1 is the persisted model and the
        // model-agnostic utilization mirrors the active consumption.
        assert_eq!(status.month_peak_net, Some(Decimal::ZERO));
        assert_eq!(status.monthly_giveback_pct, Some(Decimal::ZERO));
        assert_eq!(status.monthly_budget_utilization_pct, Decimal::ZERO);
        assert_eq!(status.monthly_open_risk_reserved, Decimal::ZERO);
        assert_eq!(status.monthly_budget_amount, dec!(400));
        assert_eq!(status.monthly_budget_remaining, dec!(400));
        assert!(!status.monthly_budget_basis_invalid);
        assert_eq!(status.stale_active_count, 0);
        assert!(status.reconciliation_blockers.is_empty());
        assert_eq!(status.pending_approvals.len(), 1);
        assert_eq!(status.pending_approvals[0].query_id, query_id);
        assert_eq!(status.pending_approvals[0].position_id, Some(position.id));
        assert_eq!(status.pending_approvals[0].state, "AwaitingApproval");
    }

    #[tokio::test]
    async fn test_status_with_unpriced_executable_risk_does_not_append_event() {
        let (app, _, position_manager) = create_test_app_with_event_bus(8).await;
        let entry = Price::new(dec!(100)).unwrap();
        let technical_stop = Price::new(dec!(90)).unwrap();
        let mut position = Position::new_with_stop_policy(
            Uuid::now_v7(),
            Symbol::from_pair("ETHUSDT").unwrap(),
            Side::Long,
            robson_domain::StopPolicy::ExecutableSpan,
            Some(dec!(100)),
        );
        position.entry_price = Some(entry);
        position.entry_filled_at = Some(chrono::Utc::now());
        position.tech_stop_distance =
            Some(TechnicalStopDistance::from_entry_and_stop(entry, technical_stop));
        position.quantity = Quantity::new(dec!(1)).unwrap();
        position.initial_executable_stop = Some(Price::new(dec!(89.9)).unwrap());
        position.executable_span = Some(dec!(10.1));
        position.cap_basis_distance = Some(dec!(10));
        position.tick_size_at_admission = Some(dec!(0.01));
        position.state = PositionState::Active {
            current_price: entry,
            trailing_stop: technical_stop,
            favorable_extreme: entry,
            extreme_at: chrono::Utc::now(),
            insurance_stop_id: None,
            invalidation_guard_level: None,
            last_emitted_stop: None,
        };
        position_manager.read().await.store().positions().save(&position).await.unwrap();

        let response = app
            .oneshot(Request::builder().uri("/status").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let status: StatusResponse = serde_json::from_slice(&body).unwrap();
        assert!(status.monthly_budget_basis_invalid);
        assert_eq!(status.new_slots_available, 0);

        let events = position_manager
            .read()
            .await
            .store()
            .events()
            .find_by_position(position.id)
            .await
            .unwrap();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::ExecutableStopRiskResolutionFailed { .. })),
            "GET /status must not append executable-risk failure evidence"
        );
    }

    #[tokio::test]
    async fn test_status_hides_stale_missing_positions_from_live_counts() {
        let (app, _, position_manager) = create_test_app_with_event_bus(8).await;
        save_active_position_for_api(&position_manager, "BTCUSDT", Side::Long, dec!(100), dec!(1))
            .await;

        let response = app
            .oneshot(Request::builder().uri("/status").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let status: StatusResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(status.active_positions, 0);
        assert!(status.positions.is_empty());
        assert_eq!(status.stale_active_count, 1);
        assert_eq!(status.reconciliation_blockers.len(), 1);
        assert_eq!(status.reconciliation_blockers[0].symbol, "BTCUSDT");
        assert_eq!(status.reconciliation_blockers[0].reason, "stale_missing_on_exchange");
        assert_eq!(status.occupied_slots, 0);
        // ADR-0051 failure-mode row "Exchange position inventory unavailable":
        // status hides the stale position from display counts but reserves its
        // durable local risk conservatively in the budget snapshot.
        assert_eq!(status.new_slots_available, 3);
        assert_eq!(status.slot_cells_total, 3);
        assert_eq!(status.monthly_open_risk_reserved, dec!(10));
    }

    // to_error_response unit tests — catch-all was `_ => 400` before this fix.
    // Exchange/store/internal errors must not map to 400 (client error).

    #[test]
    fn to_error_response_exchange_failure_is_502() {
        use robson_exec::ExecError;
        let (status, _) = to_error_response(DaemonError::Exec(ExecError::Exchange(
            "connection refused".to_string(),
        )));
        assert_eq!(status, StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn to_error_response_timeout_is_502() {
        use robson_exec::ExecError;
        let (status, _) =
            to_error_response(DaemonError::Exec(ExecError::Timeout("read timeout".to_string())));
        assert_eq!(status, StatusCode::BAD_GATEWAY);
    }

    /// ADR-0056 step 6 typed these venue refusals, which were `Exchange` before
    /// it: same status, same body.
    #[test]
    fn to_error_response_typed_venue_refusals_answer_as_exchange_failures() {
        use robson_exec::ExecError;
        let message = "Binance API error: -4164 - Order's notional must be no smaller than 50";
        let (_, exchange_body) =
            to_error_response(DaemonError::Exec(ExecError::Exchange(message.to_string())));
        for refusal in [
            ExecError::RulesRejected(message.to_string()),
            ExecError::ReduceOnlyRejected(message.to_string()),
        ] {
            let (status, body) = to_error_response(DaemonError::Exec(refusal));
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            assert_eq!(body.0.error, exchange_body.0.error);
        }
    }

    #[test]
    fn to_error_response_order_rejected_stays_400() {
        use robson_exec::ExecError;
        let (status, _) = to_error_response(DaemonError::Exec(ExecError::InvalidState(
            "quantity below minimum".to_string(),
        )));
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn to_error_response_store_error_is_500() {
        use robson_store::StoreError;
        let (status, _) = to_error_response(DaemonError::Store(StoreError::Database(
            "connection pool exhausted".to_string(),
        )));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn to_error_response_event_log_error_is_500() {
        let (status, _) = to_error_response(DaemonError::EventLog("write failed".to_string()));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn test_approve_query_endpoint_resumes_pending_query() {
        let (app, event_bus, position_manager) = create_test_app_with_event_bus(100).await;
        let mut receiver = event_bus.subscribe();
        let symbol = Symbol::from_pair("BTCUSDT").unwrap();
        let entry = Price::new(dec!(100)).unwrap();
        let stop = Price::new(dec!(90)).unwrap();
        let tech_stop = TechnicalStopDistance::from_entry_and_stop(entry, stop);
        let hc_policy = EntryPolicyConfig::new(
            EntryPolicy::ConfirmedTrend,
            DomainApprovalPolicy::HumanConfirmation,
        );

        let position = {
            let manager = position_manager.write().await;
            manager
                .arm_position_with_policy(
                    symbol.clone(),
                    Side::Long,
                    RiskConfig::new(dec!(10000)).unwrap(),
                    Some(tech_stop),
                    Uuid::now_v7(),
                    hc_policy,
                )
                .await
                .unwrap()
        };

        let signal = DetectorSignal {
            signal_id: Uuid::now_v7(),
            position_id: position.id,
            symbol,
            side: Side::Long,
            entry_price: Price::new(dec!(95000)).unwrap(),
            stop_loss: Price::new(dec!(86000)).unwrap(), /* HumanConfirmation always requires
                                                          * approval */
            technical_stop_analysis: None,
            timestamp: chrono::Utc::now(),
        };

        {
            let manager = position_manager.write().await;
            manager.handle_signal(signal).await.unwrap();
        }

        let query_id = loop {
            if let Ok(Some(event)) =
                tokio::time::timeout(Duration::from_secs(1), receiver.recv()).await
            {
                match event.unwrap() {
                    crate::event_bus::DaemonEvent::QueryAwaitingApproval { query_id, .. } => {
                        break query_id;
                    },
                    _ => continue,
                }
            } else {
                panic!("Expected QueryAwaitingApproval event");
            }
        };

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/queries/{}/approve", query_id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let approval: ApproveQueryResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(approval.query_id, query_id);
        assert_eq!(approval.state, "Completed");
    }

    #[test]
    fn build_cors_layer_parses_origins_from_env() {
        use std::sync::Mutex;
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var("ROBSON_CORS_ALLOWED_ORIGINS");
        let _ = build_cors_layer();
        std::env::set_var("ROBSON_CORS_ALLOWED_ORIGINS", "  , ");
        let _ = build_cors_layer();
        std::env::set_var("ROBSON_CORS_ALLOWED_ORIGINS", "https://robson.rbx.ia.br");
        let _ = build_cors_layer();
        std::env::set_var(
            "ROBSON_CORS_ALLOWED_ORIGINS",
            "https://robson.rbx.ia.br,https://robson.rbxsystems.ch",
        );
        let _ = build_cors_layer();
        std::env::remove_var("ROBSON_CORS_ALLOWED_ORIGINS");
    }

    // ---- ADR-0056 step 7, PR F: POST /recovery/release, GET /recovery/pending

    /// A pool that never connects: for routes that must not reach a database.
    #[cfg(feature = "postgres")]
    fn unreachable_pool() -> sqlx::PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap()
    }

    #[cfg(feature = "postgres")]
    async fn post_release(app: &Router, bearer: Option<&str>, body: Value) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri("/recovery/release")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(bearer) = bearer {
            request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[cfg(feature = "postgres")]
    fn release_body(generation: i64, note: &str) -> Value {
        json!({ "generation": generation, "note": note, "treatment": "unbooked_accepted" })
    }

    /// The release endpoint: authenticated; a note and the treatment are
    /// mandatory; a stale generation answers 409 with the current one, a write
    /// still persisting 409 `persisting`, a latch 409 `latched`; the current
    /// generation releases and opens the fence. No manager lock, no slot.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn the_release_endpoint_refuses_until_it_can_release() {
        use robson_exec::{gate::IncidentReason, order_journal::StubJournalBackend};

        let backend = Arc::new(StubJournalBackend::default());
        let journal = Arc::new(OrderJournal::new(backend.clone(), &VenueId::new("test:venue")));
        journal.gate().record(IncidentReason::UncleanStart);
        let app = recovery_app(unreachable_pool(), Arc::clone(&journal), Some(LEGACY), None).await;
        let current = journal.gate().generation();

        let (status, _) = post_release(&app, None, release_body(current, "x")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = post_release(&app, Some(LEGACY), release_body(current, "  ")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, body) =
            post_release(&app, Some(LEGACY), json!({ "generation": current, "note": "x" })).await;
        assert!(status.is_client_error(), "a treatment is mandatory: {status} {body}");

        let (status, body) = post_release(&app, Some(LEGACY), release_body(current, "x")).await;
        assert_eq!((status, body["error"].clone()), (StatusCode::CONFLICT, json!("persisting")));
        journal.flush_pending().await;
        let (status, body) = post_release(&app, Some(LEGACY), release_body(current - 1, "x")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "stale");
        assert_eq!(body["current_generation"], current);
        assert!(journal.gate().fenced());

        let (status, body) = post_release(&app, Some(LEGACY), release_body(current, "x")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            (body["fence_open"].clone(), body["incidents_released"].clone()),
            (json!(true), json!(1))
        );
        assert!(!journal.gate().fenced());
        let recorded = &backend.releases()[0];
        assert_eq!(
            (recorded.actor.as_str(), recorded.auth_kind),
            ("legacy-bearer-token", "asserted")
        );

        journal.gate().record(IncidentReason::OperationAborted);
        journal.flush_pending().await;
        let latest = journal.gate().generation();
        let (status, body) = post_release(&app, Some(LEGACY), release_body(latest, "x")).await;
        assert_eq!((status, body["error"].clone()), (StatusCode::CONFLICT, json!("latched")));
        assert!(journal.gate().fenced());
    }

    /// 8k-1 B, R2: an open `venue_discrepancy` refuses the release with 409
    /// `balance_release_required`; the backend is not called and the fence
    /// stays closed.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn the_release_endpoint_refuses_a_venue_discrepancy() {
        use robson_exec::{gate::IncidentReason, order_journal::StubJournalBackend};

        let backend = Arc::new(StubJournalBackend::default());
        let journal = Arc::new(OrderJournal::new(backend.clone(), &VenueId::new("test:venue")));
        journal.gate().record(IncidentReason::VenueDiscrepancy);
        journal.flush_pending().await;
        let app = recovery_app(unreachable_pool(), Arc::clone(&journal), Some(LEGACY), None).await;
        let current = journal.gate().generation();

        let (status, body) = post_release(&app, Some(LEGACY), release_body(current, "x")).await;
        assert_eq!(
            (status, body["error"].clone()),
            (StatusCode::CONFLICT, json!("balance_release_required"))
        );
        assert!(backend.releases().is_empty());
        assert!(journal.gate().fenced());
    }

    /// Design §2.8: the pending list shows the current generation, the open
    /// incidents, the uncertain intents a release would tombstone, what is in
    /// flight and persisting, the suspended streams, the legs entering or
    /// exiting and the epoch; each paged at 100 with its total. Authenticated.
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn the_pending_list_shows_what_a_release_would_cover(pool: sqlx::PgPool) {
        use robson_exec::{
            gate::{EpochView, IncidentReason},
            order_journal::{IntentKind, IntentSpec, WriteClass},
        };

        let tenant = Uuid::now_v7();
        let backend = crate::order_journal_store::PgJournalBackend::new(&pool, tenant);
        let journal = Arc::new(OrderJournal::new(Arc::new(backend), &VenueId::new("test:venue")));
        journal.gate().begin_epoch(
            EpochView {
                epoch_seq: 3,
                unclean_reason: Some("no_marker"),
            },
            None,
            Vec::new(),
        );
        // 101 uncertain intents: two pages.
        let ledger = robson_exec::venue::SubmitAttemptLedger::new(256);
        let operation = journal.begin_operation();
        operation
            .scope(async {
                for index in 0..101 {
                    let id = format!("x{index:03}");
                    let intent = journal.open_intent(IntentSpec {
                        position_id: None,
                        kind: IntentKind::Exit,
                        client_order_id: id.clone(),
                        cancels_order_id: None,
                        params: json!({}),
                    });
                    journal.before_send(&intent, WriteClass::Bounded).await.unwrap();
                    let _ = ledger.begin(&id);
                    journal.finish_failed(&intent).await;
                }
                // One in flight: committed, not finished.
                let open = journal.open_intent(IntentSpec {
                    position_id: None,
                    kind: IntentKind::Exit,
                    client_order_id: "in-flight".to_string(),
                    cancels_order_id: None,
                    params: json!({}),
                });
                journal.before_send(&open, WriteClass::Bounded).await.unwrap();
            })
            .await;
        // A suspended stream and a leg entering, on record.
        sqlx::query(
            "INSERT INTO stream_suspensions (suspension_id, tenant_id, stream_key, stream_kind, \
                 month, error, suspended_at) \
             VALUES ($1, $2, 'system:month_boundary:2026-10', 'system', '2026-10-01', 'x', NOW())",
        )
        .bind(Uuid::now_v7())
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO positions_current (position_id, tenant_id, account_id, symbol, side, \
                 current_quantity, state, last_event_id, last_seq, created_at, updated_at) \
             VALUES ($1, $2, $3, 'BTCUSDT', 'long', 1, 'entering', $4, 1, NOW(), NOW())",
        )
        .bind(Uuid::now_v7())
        .bind(tenant)
        .bind(Uuid::now_v7())
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await
        .unwrap();
        journal.gate().record(IncidentReason::UnlandedSend);
        // The orphan sweep's last report (part 4).
        let mut report = robson_exec::order_journal::WithheldReport::default();
        for index in 0..2 {
            report.withhold(robson_exec::order_journal::WithheldOrder {
                symbol: "BTCUSDT".to_string(),
                exchange_order_id: format!("{index}"),
                client_order_id: format!("ins-{index}"),
            });
        }
        journal.replace_withheld_report(report);

        let app =
            recovery_app(pool.clone(), Arc::clone(&journal), Some(LEGACY), Some(tenant)).await;
        let get = |page: u64| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .uri(format!("/recovery/pending?page={page}"))
                            .header(header::AUTHORIZATION, format!("Bearer {LEGACY}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
                serde_json::from_slice::<PendingResponse>(&bytes).unwrap()
            }
        };
        let pending = get(0).await;
        assert_eq!(pending.generation, journal.gate().generation());
        assert_eq!(pending.generation, (3 << 32) | 102);
        assert!(pending.fenced && pending.latch);
        assert_eq!(pending.epoch.as_ref().unwrap().unclean_reason.as_deref(), Some("no_marker"));
        let reasons: Vec<_> = pending.incidents.items.iter().map(|i| i.reason.as_str()).collect();
        assert_eq!(reasons, ["uncertain_outcome", "unlanded_send"]);
        assert_eq!(pending.incidents.items[0].count, 101);
        assert_eq!(
            (pending.uncertain_intents.total, pending.uncertain_intents.items.len()),
            (101, 100)
        );
        assert_eq!(pending.uncertain_intents.items[0].uncertain_generation, (3 << 32) | 1);
        assert_eq!(pending.in_flight.total, 1);
        let listed = &pending.in_flight.items[0].intents;
        assert!(listed.iter().any(|i| i.client_order_id == "in-flight" && !i.send_started));
        assert_eq!(pending.persisting.total, 2, "both incidents' upserts");
        assert_eq!(pending.suspended_streams.total, 1);
        assert_eq!(pending.suspended_streams.items[0].month, NaiveDate::from_ymd_opt(2026, 10, 1));
        assert_eq!(pending.legs_in_flight.total, 1);
        assert_eq!(pending.legs_in_flight.items[0].state, "entering");
        let withheld = &pending.withheld_protective_orders;
        assert_eq!((withheld.total, withheld.truncated, withheld.items.len()), (2, false, 2));
        assert_eq!(withheld.items[1].client_order_id, "ins-1");

        let second = get(1).await;
        assert_eq!(
            (second.uncertain_intents.total, second.uncertain_intents.items.len()),
            (101, 1)
        );
        assert_eq!(second.uncertain_intents.items[0].client_order_id, "x100");
        // Review round 1: a page past every total, as far as the query takes
        // it, is empty in every collection, memory and SQL alike, with the
        // totals kept; it never overflows.
        let past = get(u64::MAX).await;
        assert_eq!(past.page, usize::MAX);
        assert_eq!(past.uncertain_intents.total, 101);
        assert_eq!(past.incidents.total, 2);
        assert_eq!(past.in_flight.total, 1);
        assert!(past.uncertain_intents.items.is_empty());
        assert!(past.incidents.items.is_empty() && past.in_flight.items.is_empty());
        assert!(past.persisting.items.is_empty() && past.legs_in_flight.items.is_empty());
        let withheld = &past.withheld_protective_orders;
        assert_eq!((withheld.total, withheld.items.len()), (2, 0), "the report pages the same");
        drop(operation);

        let unauthenticated = app
            .clone()
            .oneshot(Request::builder().uri("/recovery/pending").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
    }

    /// Review round 1: the pending list requires an identity itself. With
    /// neither Google auth nor the legacy token configured the router lets a
    /// request through unauthenticated, and the list answers 401, as release
    /// and disposition do.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn the_pending_list_requires_an_identity_even_with_auth_unconfigured() {
        let journal = Arc::new(OrderJournal::unpersisted());
        let app = recovery_app(unreachable_pool(), journal, None, Some(Uuid::now_v7())).await;
        let response = app
            .oneshot(Request::builder().uri("/recovery/pending").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// One offset, saturated, for every memory collection: past the end is
    /// empty, never an overflow.
    #[cfg(feature = "postgres")]
    #[test]
    fn a_pending_page_past_its_end_is_empty() {
        let page = PendingPage::of(vec![1, 2, 3], usize::MAX);
        assert_eq!((page.total, page.items.len()), (3, 0));
        let page = PendingPage::of((0..250).collect::<Vec<_>>(), 200);
        assert_eq!((page.total, page.items), (250, (200..250).collect::<Vec<_>>()));
    }

    // =========================================================================
    // Reconcile Close API Tests (Slice 5B1)
    // =========================================================================

    async fn save_active_position_for_api(
        position_manager: &Arc<RwLock<PositionManager<StubExchange, MemoryStore>>>,
        symbol: &str,
        side: Side,
        entry_price: Decimal,
        quantity: Decimal,
    ) -> Position {
        let account_id = Uuid::now_v7();
        let symbol = Symbol::from_pair(symbol).unwrap();
        let entry_price = Price::new(entry_price).unwrap();
        let trailing_stop = match side {
            Side::Long => Price::new(entry_price.as_decimal() - dec!(10)).unwrap(),
            Side::Short => Price::new(entry_price.as_decimal() + dec!(10)).unwrap(),
        };
        let quantity = Quantity::new(quantity).unwrap();
        let now = chrono::Utc::now();

        let mut position = Position::new(account_id, symbol, side);
        position.entry_price = Some(entry_price);
        position.entry_filled_at = Some(now);
        position.quantity = quantity;
        position.state = PositionState::Active {
            current_price: entry_price,
            trailing_stop,
            favorable_extreme: entry_price,
            extreme_at: now,
            insurance_stop_id: None,
            invalidation_guard_level: None,
            last_emitted_stop: None,
        };
        position.updated_at = now;

        position_manager.read().await.store().positions().save(&position).await.unwrap();
        position
    }

    fn make_order_fill_evidence_json(exit_price: &str, quantity: &str) -> serde_json::Value {
        serde_json::json!({
            "source": "order_fill_record",
            "data": {
                "exchange_order_id": "ORD-1",
                "fill_price": exit_price,
                "filled_quantity": quantity,
                "fee": "0.01",
                "fee_asset": "USDT",
                "filled_at": "2026-05-09T14:30:00Z"
            }
        })
    }

    fn make_user_trade_evidence_json(exit_price: &str, quantity: &str) -> serde_json::Value {
        serde_json::json!({
            "source": "user_trade_record",
            "data": {
                "exchange_order_id": "ORD-2",
                "exchange_trade_id": "TRADE-1",
                "fill_price": exit_price,
                "filled_quantity": quantity,
                "fee": "0.01",
                "fee_asset": "USDT",
                "filled_at": "2026-05-09T14:30:00Z"
            }
        })
    }

    #[tokio::test]
    async fn test_reconcile_close_api_success_order_fill() {
        let (app, _event_bus, pm) = create_test_app_with_event_bus(100).await;
        let pos =
            save_active_position_for_api(&pm, "BTCUSDT", Side::Long, dec!(100), dec!(1)).await;

        let body = serde_json::json!({
            "position_id": pos.id,
            "evidence": make_order_fill_evidence_json("90", "1")
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/reconcile-close")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let resp_body = response.into_body().collect().await.unwrap().to_bytes();
        let resp: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        assert_eq!(resp["status"], "closed");
        assert_eq!(resp["position_id"], pos.id.to_string());
        assert_eq!(resp["closure_evidence"]["kind"], "reconciled");
        assert_eq!(resp["closure_evidence"]["evidence"]["source"], "order_fill_record");
        assert_eq!(resp["closure_evidence"]["evidence"]["data"]["exchange_order_id"], "ORD-1");
    }

    #[tokio::test]
    async fn test_reconcile_close_api_success_user_trade() {
        let (app, _event_bus, pm) = create_test_app_with_event_bus(100).await;
        let pos =
            save_active_position_for_api(&pm, "BTCUSDT", Side::Long, dec!(100), dec!(1)).await;

        let body = serde_json::json!({
            "position_id": pos.id,
            "evidence": make_user_trade_evidence_json("90", "1")
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/reconcile-close")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let resp_body = response.into_body().collect().await.unwrap().to_bytes();
        let resp: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        assert_eq!(resp["status"], "closed");
        assert_eq!(resp["closure_evidence"]["kind"], "reconciled");
        assert_eq!(resp["closure_evidence"]["evidence"]["source"], "user_trade_record");
        assert_eq!(resp["closure_evidence"]["evidence"]["data"]["exchange_trade_id"], "TRADE-1");
    }

    #[tokio::test]
    async fn test_reconcile_close_api_position_not_found() {
        let (app, _event_bus, _pm) = create_test_app_with_event_bus(100).await;
        let fake_id = Uuid::now_v7();

        let body = serde_json::json!({
            "position_id": fake_id,
            "evidence": make_order_fill_evidence_json("90", "1")
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/reconcile-close")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let resp_body = response.into_body().collect().await.unwrap().to_bytes();
        let resp: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        assert_eq!(resp["error"], "position_not_found");
    }

    #[tokio::test]
    async fn test_reconcile_close_api_position_not_active() {
        let (app, _event_bus, pm) = create_test_app_with_event_bus(100).await;
        // Save position in Armed state (not Active) — reconcile_close should
        // reject it with SkippedNonActive.
        let account_id = Uuid::now_v7();
        let symbol = Symbol::from_pair("BTCUSDT").unwrap();
        let mut pos = Position::new(account_id, symbol, Side::Long);
        pos.updated_at = chrono::Utc::now();
        pm.read().await.store().positions().save(&pos).await.unwrap();

        let body = serde_json::json!({
            "position_id": pos.id,
            "evidence": make_order_fill_evidence_json("90", "1")
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/reconcile-close")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CONFLICT);
        let resp_body = response.into_body().collect().await.unwrap().to_bytes();
        let resp: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        assert_eq!(resp["error"], "position_not_active");
    }

    #[tokio::test]
    async fn test_reconcile_close_api_rejects_invalid_real_evidence_fields() {
        let (app, _event_bus, pm) = create_test_app_with_event_bus(100).await;
        let pos =
            save_active_position_for_api(&pm, "BTCUSDT", Side::Long, dec!(100), dec!(1)).await;

        let body = serde_json::json!({
            "position_id": pos.id,
            "evidence": make_order_fill_evidence_json("-1", "1")
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/reconcile-close")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let resp_body = response.into_body().collect().await.unwrap().to_bytes();
        let resp: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        assert_eq!(resp["error"], "invalid_evidence");
        assert_eq!(resp["details"], "fill_price must be > 0");
    }

    #[tokio::test]
    async fn test_reconcile_close_api_second_call_conflicts_after_close() {
        let (app, _event_bus, pm) = create_test_app_with_event_bus(100).await;
        let pos =
            save_active_position_for_api(&pm, "BTCUSDT", Side::Long, dec!(100), dec!(1)).await;

        // First close succeeds
        let body = serde_json::json!({
            "position_id": pos.id,
            "evidence": make_order_fill_evidence_json("90", "1")
        });
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/reconcile-close")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Second close returns 409 (idempotent — not active anymore)
        let body2 = serde_json::json!({
            "position_id": pos.id,
            "evidence": make_order_fill_evidence_json("85", "1")
        });
        let response2 = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/reconcile-close")
                    .header("content-type", "application/json")
                    .body(Body::from(body2.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response2.status(), StatusCode::CONFLICT);
        let resp_body = response2.into_body().collect().await.unwrap().to_bytes();
        let resp: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        assert_eq!(resp["error"], "position_not_active");
    }

    #[tokio::test]
    async fn test_reconcile_close_api_unauthorized() {
        let (app_with_token, _event_bus, pm) = {
            let exchange = Arc::new(StubExchange::new(dec!(95000)));
            let journal = Arc::new(IntentJournal::new());
            let store = Arc::new(MemoryStore::new());
            let executor = Arc::new(Executor::new(Arc::clone(&exchange), journal, store.clone()));
            let event_bus = Arc::new(crate::event_bus::EventBus::new(100));
            let risk_config = RiskConfig::new(dec!(10000)).unwrap();
            let engine = Engine::new(risk_config);
            let manager = PositionManager::new(
                engine,
                executor,
                store,
                Arc::clone(&event_bus),
                Arc::new(TracingQueryRecorder),
                TradingPolicy::default(),
            );
            let position_manager = Arc::new(RwLock::new(manager));
            let circuit_breaker = position_manager.read().await.circuit_breaker();

            let state = Arc::new(ApiState {
                exchange,
                position_manager: Arc::clone(&position_manager),
                event_bus: Arc::clone(&event_bus),
                circuit_breaker,
                wallet_balance_cache: Mutex::new(None),
                #[cfg(feature = "postgres")]
                pg_pool: None,
                #[cfg(feature = "postgres")]
                tenant_id: None,
                google_auth: None,
                legacy_api_token: Some("secret-token-123".to_string()),
                funding: FundingConfig::default(),
                funding_route_mode: FundingRouteMode::Selected,
                venue_feed: VenueFeedView::default(),
                order_journal: position_manager.read().await.order_journal(),
            });

            (create_router(state), event_bus, position_manager)
        };

        let _pos =
            save_active_position_for_api(&pm, "BTCUSDT", Side::Long, dec!(100), dec!(1)).await;

        let body = serde_json::json!({
            "position_id": Uuid::now_v7(),
            "evidence": make_order_fill_evidence_json("90", "1")
        });

        let response = app_with_token
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/reconcile-close")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_reconcile_close_api_idempotent() {
        let (app, _event_bus, pm) = create_test_app_with_event_bus(100).await;
        let pos =
            save_active_position_for_api(&pm, "BTCUSDT", Side::Long, dec!(100), dec!(1)).await;

        let body = serde_json::json!({
            "position_id": pos.id,
            "evidence": make_order_fill_evidence_json("90", "1")
        });

        // First call closes
        let r1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/reconcile-close")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);

        // Second call returns 409
        let r2 = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/reconcile-close")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn test_reconcile_close_api_rejects_account_snapshot() {
        let (app, _event_bus, _pm) = create_test_app_with_event_bus(100).await;

        let body = serde_json::json!({
            "position_id": Uuid::now_v7(),
            "evidence": {
                "source": "account_snapshot",
                "data": {
                    "first_observed_missing_at": "2026-05-09T14:00:00Z",
                    "confirmed_missing_at": "2026-05-09T14:01:00Z"
                }
            }
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/reconcile-close")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let resp_body = response.into_body().collect().await.unwrap().to_bytes();
        let resp: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        assert_eq!(resp["error"], "unsupported_evidence");
    }

    #[tokio::test]
    async fn test_reconcile_close_api_rejects_estimated() {
        let (app, _event_bus, _pm) = create_test_app_with_event_bus(100).await;

        let body = serde_json::json!({
            "position_id": Uuid::now_v7(),
            "evidence": {
                "source": "estimated",
                "data": {
                    "estimation_basis": "trailing_stop_at_detection",
                    "exit_price": "95000.00",
                    "evaluator": "op:ldamasio",
                    "detected_at": "2026-05-09T14:30:00Z"
                }
            }
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/reconcile-close")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let resp_body = response.into_body().collect().await.unwrap().to_bytes();
        let resp: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        assert_eq!(resp["error"], "unsupported_evidence");
    }

    // ---- Operation permits (ADR-0056 step 7, PR S) ---------------------

    /// The app, its manager and stub, and the journal whose gate the handlers
    /// and the stub share.
    async fn gated_app() -> (
        Router,
        Arc<RwLock<PositionManager<StubExchange, MemoryStore>>>,
        Arc<StubExchange>,
        Arc<OrderJournal>,
    ) {
        let (app, _, position_manager, exchange) = create_test_app_with_event_bus_and_exchange(
            100,
            Arc::new(StubExchange::new(dec!(95000))),
        )
        .await;
        let journal = position_manager.read().await.order_journal();
        (app, position_manager, exchange, journal)
    }

    fn api_request(method: &str, uri: &str, body: Option<serde_json::Value>) -> Request<Body> {
        let builder = Request::builder().method(method).uri(uri);
        match body {
            Some(body) => builder
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        }
    }

    async fn error_of(response: axum::response::Response) -> String {
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        body["error"].as_str().unwrap_or_default().to_string()
    }

    /// Every venue mutation the stub saw ran under `kind`, with that permit the
    /// only one held and one slot of its class taken: nothing nested took a
    /// second slot or another class.
    fn assert_every_mutation_under(exchange: &StubExchange, kind: OperationKind) {
        assert_every_mutation_under_beside(exchange, kind, 0);
    }

    /// The same, with `others` permits of another class held meanwhile.
    fn assert_every_mutation_under_beside(
        exchange: &StubExchange,
        kind: OperationKind,
        others: u32,
    ) {
        let mutations = exchange.mutations();
        assert!(!mutations.is_empty(), "the operation reached the venue");
        for mutation in mutations {
            assert_eq!(mutation.permit, Some(kind), "{mutation:?}");
            let gate = mutation.gate.expect("the stub passes the gate");
            let taken = match kind.class() {
                SlotClass::Ordinary => gate.ordinary,
                SlotClass::Protective => gate.protective,
                SlotClass::Internal(_) => gate.internal,
            };
            assert_eq!((gate.permits, taken, gate.unpermitted), (1 + others, 1, 0), "{mutation:?}");
        }
    }

    async fn save_closed_loss(store: &MemoryStore, realized_pnl: Decimal) -> Position {
        let symbol = Symbol::from_pair("BTCUSDT").unwrap();
        let mut position = Position::new(Uuid::now_v7(), symbol, Side::Long);
        position.entry_price = Some(Price::new(dec!(95000)).unwrap());
        position.quantity = Quantity::new(dec!(0.1)).unwrap();
        position.realized_pnl = realized_pnl;
        position.closed_at = Some(Utc::now());
        position.state = PositionState::Closed {
            exit_price: Price::new(dec!(95000) + realized_pnl).unwrap(),
            realized_pnl,
            exit_reason: robson_domain::ExitReason::TrailingStop,
        };
        store.positions().save(&position).await.unwrap();
        position
    }

    /// A full class answers 503 `busy` at once with nothing done, and only its
    /// own routes: the ordinary class full leaves every protective route its
    /// slots, and the protective class full refuses only those.
    #[tokio::test]
    async fn a_full_class_refuses_only_its_own_routes_with_nothing_done() {
        let (app, position_manager, exchange, journal) = gated_app().await;
        let leg = save_active_position_for_api(
            &position_manager,
            "BTCUSDT",
            Side::Long,
            dec!(95000),
            dec!(0.01),
        )
        .await;
        let arm = serde_json::json!({ "symbol": "BTCUSDT", "side": "long" });
        let signal = serde_json::json!({ "position_id": leg.id, "entry_price": "95000", "stop_loss": "86000" });
        let recover = serde_json::json!({
            "asset": "USDT", "amount": "1", "dry_run": false, "execute": true,
            "confirm": "TRANSFER_SPOT_USDT_TO_FUTURES",
        });
        let mut ordinary = vec![
            api_request("POST", "/positions", Some(arm)),
            api_request("POST", &format!("/positions/{}/signal", leg.id), Some(signal)),
            api_request("POST", &format!("/queries/{}/approve", Uuid::now_v7()), None),
            api_request("POST", "/funding/recover-spot-usdt-to-futures", Some(recover)),
        ];
        #[cfg(feature = "postgres")]
        ordinary.push(
            Request::builder()
                .method("POST")
                .uri("/funding/execute")
                .header(CONTENT_TYPE, "application/json")
                .header("Idempotency-Key", "k")
                .body(Body::from(serde_json::json!({ "quote_id": Uuid::now_v7() }).to_string()))
                .unwrap(),
        );
        let protective = || {
            vec![
                api_request("POST", "/panic", None),
                api_request("POST", "/monthly-halt", Some(serde_json::json!({ "reason": "test" }))),
                api_request(
                    "POST",
                    "/reconcile-close",
                    Some(serde_json::json!({
                        "position_id": Uuid::now_v7(),
                        "evidence": make_order_fill_evidence_json("90", "1"),
                    })),
                ),
                api_request("DELETE", &format!("/positions/{}", leg.id), None),
            ]
        };

        let held: Vec<_> = (0..robson_exec::gate::ORDINARY_API_SLOTS)
            .map(|_| journal.acquire(OperationKind::Arm).unwrap())
            .collect();
        let routes = ordinary.len() as u64;
        for request in ordinary {
            let uri = request.uri().to_string();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
            assert_eq!(error_of(response).await, "busy", "{uri}");
        }
        assert!(exchange.mutations().is_empty(), "nothing reached the venue");
        assert_eq!(exchange.transfer_call_count(), 0);
        assert_eq!(position_manager.read().await.get_open_positions().await.unwrap().len(), 1);
        assert_eq!(journal.gate().snapshot().busy_ordinary, routes);

        // With every ordinary slot taken, the protective class has its own.
        let protective_slots = robson_exec::gate::PROTECTIVE_API_SLOTS;
        let full: Vec<_> = (0..protective_slots)
            .map(|_| journal.acquire(OperationKind::Panic).unwrap())
            .collect();
        for request in protective() {
            let uri = request.uri().to_string();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
            assert_eq!(error_of(response).await, "busy", "{uri}");
        }
        assert!(exchange.mutations().is_empty());
        let still = position_manager.read().await.get_position(leg.id).await.unwrap().unwrap();
        assert!(matches!(still.state, PositionState::Active { .. }), "{:?}", still.state);
        assert!(!position_manager.read().await.circuit_breaker().blocks_new_entries().await);
        assert_eq!(journal.gate().snapshot().busy_protective, 4);
        full.into_iter().for_each(Permit::complete);

        // Ordinary still full: the real close goes through, and /panic closes
        // the other leg.
        let other = save_active_position_for_api(
            &position_manager,
            "ETHUSDT",
            Side::Long,
            dec!(95000),
            dec!(0.01),
        )
        .await;
        let response = app
            .clone()
            .oneshot(api_request("DELETE", &format!("/positions/{}", leg.id), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let others = robson_exec::gate::ORDINARY_API_SLOTS;
        assert_every_mutation_under_beside(&exchange, OperationKind::CancelOrClose, others);
        let before = exchange.mutations().len();
        let response = app.clone().oneshot(api_request("POST", "/panic", None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let panic: Vec<_> = exchange.mutations().into_iter().skip(before).collect();
        assert!(!panic.is_empty(), "/panic reached the venue");
        for mutation in panic {
            assert_eq!(mutation.permit, Some(OperationKind::Panic), "{mutation:?}");
            let gate = mutation.gate.expect("the stub passes the gate");
            assert_eq!((gate.permits, gate.protective, gate.unpermitted), (1 + others, 1, 0));
        }
        let closed = position_manager.read().await.get_position(other.id).await.unwrap().unwrap();
        assert!(matches!(closed.state, PositionState::Closed { .. }), "{:?}", closed.state);
        assert!(position_manager.read().await.get_open_positions().await.unwrap().is_empty());
        held.into_iter().for_each(Permit::complete);
        assert_eq!(journal.gate().snapshot().permits, 0);
    }

    /// Draining refuses the ordinary class and lets the protective one
    /// through; Closing refuses both. A refusal while stopping is not `busy`.
    #[tokio::test]
    async fn draining_refuses_ordinary_requests_and_closing_refuses_every_one() {
        let (app, position_manager, exchange, journal) = gated_app().await;
        let leg = save_active_position_for_api(
            &position_manager,
            "BTCUSDT",
            Side::Long,
            dec!(95000),
            dec!(0.01),
        )
        .await;
        journal.gate().begin_draining();
        let arm = serde_json::json!({ "symbol": "BTCUSDT", "side": "long" });
        let response =
            app.clone().oneshot(api_request("POST", "/positions", Some(arm))).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error_of(response).await, "stopping");

        let response = app
            .clone()
            .oneshot(api_request("DELETE", &format!("/positions/{}", leg.id), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_every_mutation_under(&exchange, OperationKind::CancelOrClose);

        journal.gate().begin_closing();
        let response = app.clone().oneshot(api_request("POST", "/panic", None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error_of(response).await, "stopping");
        let gate = journal.gate().snapshot();
        assert_eq!((gate.busy_ordinary, gate.busy_protective, gate.permits), (0, 0, 0));
    }

    /// `/reconcile-close` whose close exhausts the month: MonthlyHalt fires
    /// and closes every other leg through `panic_close_all`, all under the
    /// request's one protective permit.
    #[tokio::test]
    async fn reconcile_close_into_monthly_halt_closes_everything_under_its_one_permit() {
        let (app, position_manager, exchange, journal) = gated_app().await;
        let reconciled = save_active_position_for_api(
            &position_manager,
            "BTCUSDT",
            Side::Long,
            dec!(100),
            dec!(1),
        )
        .await;
        let other = save_active_position_for_api(
            &position_manager,
            "ETHUSDT",
            Side::Long,
            dec!(95000),
            dec!(0.01),
        )
        .await;
        let store = position_manager.read().await.store();
        save_closed_loss(&store, dec!(-400)).await;

        let response = app
            .clone()
            .oneshot(api_request(
                "POST",
                "/reconcile-close",
                Some(serde_json::json!({
                    "position_id": reconciled.id,
                    "evidence": make_order_fill_evidence_json("90", "1"),
                })),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(position_manager.read().await.circuit_breaker().blocks_new_entries().await);
        let other = position_manager.read().await.get_position(other.id).await.unwrap().unwrap();
        assert!(!matches!(other.state, PositionState::Active { .. }), "{:?}", other.state);
        assert!(exchange.market_order_call_count() > 0, "the halt closed the other leg");
        assert_every_mutation_under(&exchange, OperationKind::ReconcileClose);
        assert_eq!(journal.gate().snapshot().permits, 0);
    }

    /// The injected signal enters and places the entry's stop under the
    /// request's ordinary permit: one operation, one slot.
    #[tokio::test]
    async fn an_injected_signal_enters_and_protects_under_its_one_permit() {
        let (app, position_manager, exchange, journal) = gated_app().await;
        let entry = Price::new(dec!(100)).unwrap();
        let stop = Price::new(dec!(90)).unwrap();
        let position = position_manager
            .write()
            .await
            .arm_position_with_policy(
                Symbol::from_pair("BTCUSDT").unwrap(),
                Side::Long,
                RiskConfig::new(dec!(10000)).unwrap(),
                Some(TechnicalStopDistance::from_entry_and_stop(entry, stop)),
                Uuid::now_v7(),
                EntryPolicyConfig::new(
                    EntryPolicy::ConfirmedTrend,
                    DomainApprovalPolicy::Automatic,
                ),
            )
            .await
            .unwrap();

        let signal = serde_json::json!({ "position_id": position.id, "entry_price": "95000", "stop_loss": "86000" });
        let response = app
            .oneshot(api_request(
                "POST",
                &format!("/positions/{}/signal", position.id),
                Some(signal),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let what: Vec<_> = exchange.mutations().iter().map(|m| m.what).collect();
        assert!(what.contains(&"POST /fapi/v1/order"), "{what:?}");
        assert!(what.contains(&"POST /fapi/v1/algoOrder"), "the stop: {what:?}");
        assert_every_mutation_under(&exchange, OperationKind::Signal);
        assert_eq!(journal.operation_statements_max(), 22, "entry and stop, one operation");
    }

    /// A request dropped while its operation is in flight, as when the client
    /// disconnects: the operation runs on in its own task, which owns the
    /// permit, and completes. Nothing is aborted and the latch stays clear.
    #[tokio::test]
    async fn a_request_dropped_mid_operation_runs_on_to_completion() {
        let (app, position_manager, exchange, journal) = gated_app().await;
        let leg = save_active_position_for_api(
            &position_manager,
            "BTCUSDT",
            Side::Long,
            dec!(95000),
            dec!(0.01),
        )
        .await;
        let hold = exchange.hold_next_mutation();
        let close = app.oneshot(api_request("DELETE", &format!("/positions/{}", leg.id), None));
        assert!(tokio::time::timeout(Duration::from_millis(300), close).await.is_err());
        assert_eq!(exchange.mutations().len(), 1, "it is held at the venue");
        assert_eq!(journal.gate().snapshot().permits, 1, "with its permit");

        hold.notify_one();
        let done = async {
            while journal.gate().snapshot().permits > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .expect("the close completes");
        let gate = journal.gate().snapshot();
        assert_eq!((gate.aborted, gate.protective), (0, 0));
        assert!(!journal.latch_set());
        let closed = position_manager.read().await.get_position(leg.id).await.unwrap().unwrap();
        assert!(matches!(closed.state, PositionState::Closed { .. }), "{:?}", closed.state);
    }

    /// An operation that panics answers 500. Its permit, dropped unfinished by
    /// the unwind, is aborted and sets the latch, and its slot is released.
    #[tokio::test]
    async fn an_operation_that_panics_answers_500_and_aborts_its_permit() {
        let (exchange, _) = WalletBalanceCacheExchange::new(dec!(1));
        let state = wallet_cache_test_state(exchange).await;
        fn failing() -> StatusCode {
            panic!("the operation failed")
        }
        let response = permitted(&state, OperationKind::Panic, async { failing() }).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let gate = state.order_journal.gate().snapshot();
        assert_eq!((gate.aborted, gate.permits, gate.protective), (1, 0, 0));
        assert!(state.order_journal.latch_set());
    }

    /// A venue mutation outside any permit is counted and latched while the
    /// daemon is open, and refused with nothing sent once it is stopping.
    #[tokio::test]
    async fn an_unpermitted_mutation_is_counted_while_open_and_refused_once_stopping() {
        let (_app, position_manager, exchange, journal) = gated_app().await;
        let first = save_active_position_for_api(
            &position_manager,
            "BTCUSDT",
            Side::Long,
            dec!(95000),
            dec!(0.01),
        )
        .await;
        position_manager.read().await.close_position(first.id).await.unwrap();
        assert!(journal.gate().snapshot().unpermitted > 0);
        assert!(journal.latch_set());
        let sent = exchange.mutations().len();
        assert_eq!(exchange.market_order_call_count(), 1);

        let second = save_active_position_for_api(
            &position_manager,
            "ETHUSDT",
            Side::Long,
            dec!(95000),
            dec!(0.01),
        )
        .await;
        journal.gate().begin_draining();
        assert!(position_manager.read().await.close_position(second.id).await.is_err());
        assert_eq!(exchange.mutations().len(), sent, "nothing refused was sent");
        assert_eq!(exchange.market_order_call_count(), 1);
    }
}

#[cfg(test)]
mod account_worker_tests;
