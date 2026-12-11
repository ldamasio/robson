//! Daemon configuration.
//!
//! Loads configuration from environment variables with sensible defaults.

use std::{env, str::FromStr};

use rust_decimal::Decimal;
use uuid::Uuid;

use crate::error::{DaemonError, DaemonResult};

// =============================================================================
// Configuration
// =============================================================================

/// Daemon configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// API server configuration
    pub api: ApiConfig,

    /// Engine configuration
    pub engine: EngineConfig,

    /// Technical stop policy configuration (ADR-0024)
    pub tech_stop: TechStopConfigEnv,

    /// Projection configuration
    pub projection: ProjectionConfig,

    /// Market data WebSocket configuration
    pub market_data: MarketDataConfig,

    /// Binance exchange credentials.
    pub binance: BinanceConfig,

    /// Venue selected by `ROBSON_VENUE` (ADR-0056 §3).
    pub venue: VenueSelection,

    /// Reconciliation worker configuration.
    pub reconciliation: ReconciliationConfig,

    /// Funding treasury capability configuration.
    pub funding: FundingConfig,

    /// Environment (test, development, production)
    pub environment: Environment,
}

/// API server configuration.
///
/// CORS allow-list is read directly from `ROBSON_CORS_ALLOWED_ORIGINS`
/// (comma-separated) inside `api::build_cors_layer`; not duplicated here.
///
/// ADR-0054 replaced the static `ROBSON_API_TOKEN` bearer token with Google
/// OAuth ID token verification. `google_web_client_id` / `google_cli_client_id`
/// are the acceptable `aud` values (frontend GIS flow and `robson-cli`'s
/// Device Authorization Grant respectively); `allowed_email` is the single
/// operator allowlisted to authenticate. At least one client id plus
/// `allowed_email` is required when `ROBSON_ENV=production`.
#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// Host to bind to
    pub host: String,
    /// Port to bind to
    pub port: u16,
    /// Google OAuth Web client id — `aud` for ID tokens issued to the
    /// SvelteKit frontend via Google Identity Services.
    pub google_web_client_id: Option<String>,
    /// Google OAuth CLI (TV/limited-input) client id — `aud` for ID tokens
    /// issued to `robson-cli` via the Device Authorization Grant.
    pub google_cli_client_id: Option<String>,
    /// The single allowlisted operator email (case-insensitive match).
    pub allowed_email: Option<String>,
    /// TEMPORARY: dual-accept bridge during ADR-0054 rollout, remove after
    /// cutover — see ADR-0054 migration plan. Read from the renamed
    /// `ROBSON_LEGACY_API_TOKEN` env var (the old `ROBSON_API_TOKEN` name is
    /// rejected outright, see `reject_removed_api_token_env`). When set, the
    /// auth middleware still accepts an exact match against this value for
    /// non-JWT-shaped bearer credentials, alongside Google ID token
    /// verification.
    pub legacy_api_token: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FundingConfig {
    pub enabled: bool,
    pub dust_usdt: Decimal,
    pub quote_ttl_secs: u64,
    pub slippage_bps: u32,
}

impl Default for FundingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dust_usdt: Decimal::ONE,
            quote_ttl_secs: 60,
            slippage_bps: 20,
        }
    }
}

/// Stream namespaces the position manager writes and applies itself; the
/// projection worker may not poll them.
pub const MANAGED_STREAM_NAMESPACES: [&str; 2] = ["position:", "system:"];

/// Projection configuration.
#[derive(Debug, Clone)]
pub struct ProjectionConfig {
    /// Database connection URL
    pub database_url: Option<String>,
    /// Tenant ID for event polling
    pub tenant_id: Option<Uuid>,
    /// Stream key to poll events from
    pub stream_key: String,
    /// Poll interval in milliseconds
    pub poll_interval_ms: u64,
}

/// Engine configuration.
///
/// Note: risk per trade is NOT configurable — it is fixed at 1% by v3 policy.
/// See `RiskConfig::RISK_PER_TRADE_PCT` in robson-domain.
///
/// Capital is NOT configured here — it is derived from the exchange balance
/// at startup and from `monthly_state` after the first month boundary.
/// See ADR-0024 §6.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Minimum tech stop distance (0.001 = 0.1%)
    pub min_tech_stop_percent: Decimal,
    /// Maximum tech stop distance (0.10 = 10%)
    pub max_tech_stop_percent: Decimal,
    /// Taker fee rate per fill for the sizing execution-cost buffer
    /// (env: ROBSON_TAKER_FEE_RATE, default 0.0005 = 0.05%). ADR-0039.
    pub taker_fee_rate: Decimal,
    /// Gap allowance past the stop in basis points of the stop price
    /// (env: ROBSON_STOP_GAP_BPS, default 10). ADR-0039.
    pub stop_gap_bps: Decimal,
    /// Executable-stop buffer beyond the technical stop in basis points
    /// (env: ROBSON_STOP_BUFFER_BPS, default 0 = execute at the technical
    /// level). ADR-0041.
    pub stop_buffer_bps: Decimal,
    /// Headroom reserved when the 1x capital cap binds, in basis points of
    /// capital (env: ROBSON_MARGIN_HEADROOM_BPS, default 100). Covers the
    /// taker fee and the exchange's mark-price cushion so capital-capped
    /// orders are executable on the exchange.
    pub margin_headroom_bps: Decimal,
    /// Whether the entry-time invalidation guard clamps the effective stop
    /// beyond a recent adverse extreme (env:
    /// `ROBSON_STOP_INVALIDATION_GUARD_ENABLED`, default false). ADR-0042.
    pub stop_invalidation_guard_enabled: bool,
    /// Number of 15m candles (incl. the forming candle) used to sample the
    /// recent adverse extreme when the guard is enabled (env:
    /// `ROBSON_STOP_INVALIDATION_LOOKBACK_CANDLES`, default 20). ADR-0042.
    pub stop_invalidation_lookback_candles: usize,
    /// Minimum seconds between two `position_monitor_tick` audit events for
    /// the same position when the tick carries no exit or trailing advance
    /// (env: `ROBSON_POSITION_MONITOR_TICK_INTERVAL_SECS`, default 20;
    /// 0 emits one event per market trade). ADR-0049.
    pub position_monitor_tick_interval_secs: u64,
}

impl EngineConfig {
    /// Technical-stop distance bounds derived from the loaded fractions
    /// (ADR-0050 §5, issue #148). This is the single source installed into
    /// `RiskConfig`, from which the analyzer config and every validation
    /// stage observe the same limits.
    ///
    /// # Errors
    /// Returns the domain validation error when the configured fractions are
    /// not `0 < min < max <= 1`.
    pub fn stop_distance_bounds(
        &self,
    ) -> Result<robson_domain::StopDistanceBounds, robson_domain::DomainError> {
        let bps = Decimal::from(10_000);
        robson_domain::StopDistanceBounds::new(
            self.min_tech_stop_percent * bps,
            self.max_tech_stop_percent * bps,
        )
    }
}

/// Technical stop policy configuration loaded from environment (ADR-0024).
///
/// Canonical env vars use percentage semantics (e.g., 1.0 = 1%).
/// Legacy vars (ROBSON_MIN_TECH_STOP_PERCENT, ROBSON_MAX_TECH_STOP_PERCENT)
/// use fraction semantics and are mapped by multiplying by 100.
#[derive(Debug, Clone)]
pub struct TechStopConfigEnv {
    /// Minimum tech stop as percentage (env: ROBSON_MIN_TECH_STOP_PCT, default
    /// 1.0%)
    pub min_stop_pct: Decimal,
    /// Maximum tech stop as percentage (env: ROBSON_MAX_TECH_STOP_PCT, default
    /// 10.0%)
    pub max_stop_pct: Decimal,
    /// Support/resistance level to use (env: ROBSON_TECH_STOP_SUPPORT_N,
    /// default 2)
    pub support_level_n: usize,
    /// Lookback candles for analysis (env: ROBSON_TECH_STOP_LOOKBACK, default
    /// 100)
    pub lookback_candles: usize,
}

/// Market data configuration.
#[derive(Debug, Clone)]
pub struct MarketDataConfig {
    /// Symbols to subscribe via WebSocket (e.g., ["BTCUSDT", "ETHUSDT"])
    pub symbols: Vec<String>,
    /// Ordered market-stream base URLs. Each base omits the trailing `/ws`.
    /// An empty list selects the environment-specific built-in default.
    pub ws_endpoints: Vec<String>,
}

impl Default for MarketDataConfig {
    fn default() -> Self {
        Self { symbols: vec![], ws_endpoints: vec![] }
    }
}

/// Binance exchange configuration.
#[derive(Clone, Default)]
pub struct BinanceConfig {
    /// Binance API key used by the primary exchange adapter.
    pub api_key: Option<String>,
    /// Binance API secret used by the primary exchange adapter.
    pub api_secret: Option<String>,
    /// `ROBSON_BINANCE_USE_TESTNET=true`: a birth-time environment marker set
    /// in the ConfigMap, never a runtime toggle. See ADR-0003.
    pub use_testnet: bool,
}

impl std::fmt::Debug for BinanceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BinanceConfig")
            .field("api_key_configured", &self.api_key.is_some())
            .field("api_secret_configured", &self.api_secret.is_some())
            .field("use_testnet", &self.use_testnet)
            .finish()
    }
}

/// Venue selected by `ROBSON_VENUE` (ADR-0056 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VenueSelection {
    /// `ROBSON_VENUE` is not set: the historical selection from credentials
    /// and environment markers, including its fallback to the stub exchange.
    Unset,
    /// `binance_usdm`: Binance USDⓈ-M, never anything else.
    BinanceUsdm,
    /// `stub`: the in-memory venue and feed, for tests.
    Stub,
    /// `binance_spot`: Binance Spot on a balance account, started only as a
    /// non-trading daemon (ADR-0056 step 8m-6): every venue mutation refused.
    BinanceSpot,
}

impl VenueSelection {
    /// Parse the value of `ROBSON_VENUE`. Anything that does not name an
    /// available venue is a startup error; it never falls through to another
    /// venue.
    pub fn parse(value: Option<&str>) -> DaemonResult<Self> {
        match value {
            None => Ok(Self::Unset),
            Some("binance_usdm") => Ok(Self::BinanceUsdm),
            Some("stub") => Ok(Self::Stub),
            Some("binance_spot") => Ok(Self::BinanceSpot),
            Some(other) => Err(DaemonError::Config(format!(
                "Unknown ROBSON_VENUE value: \"{other}\". Expected: binance_usdm, binance_spot, stub, \
                 or unset. Refusing to start on any other venue."
            ))),
        }
    }
}

/// Policy controlling daemon behavior when stale-Active positions are detected
/// at startup (Amendment §3 of TD-2026-05-05-001).
///
/// `Abort` is the default fail-closed behavior. `AutoReconcile` is an
/// opt-in two-phase startup reconciliation path (Slice 5B2B).
/// Unknown values produce a config error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StartupStaleActivePolicy {
    /// Fail closed: log CRITICAL, return exit code 78, refuse to start.
    #[default]
    Abort,
    /// Attempt to gather real fill evidence and reconcile-close each
    /// stale-active position at startup. Fails closed if any position lacks
    /// unambiguous evidence.
    AutoReconcile,
}

impl std::fmt::Display for StartupStaleActivePolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Abort => write!(f, "abort"),
            Self::AutoReconcile => write!(f, "auto_reconcile"),
        }
    }
}

impl std::str::FromStr for StartupStaleActivePolicy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "abort" => Ok(Self::Abort),
            "auto_reconcile" => Ok(Self::AutoReconcile),
            other => Err(format!(
                "Unknown ROBSON_RECONCILIATION_ON_STARTUP_STALE_ACTIVE value: \"{}\". \
                 Accepted: abort, auto_reconcile",
                other
            )),
        }
    }
}

/// Reconciliation worker configuration.
#[derive(Debug, Clone)]
pub struct ReconciliationConfig {
    /// Interval between full account reconciliation scans.
    pub interval_secs: u64,
    /// Grace period before a missing Active position triggers a close attempt.
    /// Controls the periodic worker; the startup gate is always immediate.
    ///
    /// Env: `ROBSON_RECONCILIATION_MISSING_GRACE_SECS` (default: 60)
    pub missing_grace_secs: u64,
    /// Behavior when stale-Active positions are found at startup.
    ///
    /// Env: `ROBSON_RECONCILIATION_ON_STARTUP_STALE_ACTIVE` (default: abort)
    pub on_startup_stale_active: StartupStaleActivePolicy,
}

impl Default for ReconciliationConfig {
    fn default() -> Self {
        Self {
            interval_secs: 60,
            missing_grace_secs: 60,
            on_startup_stale_active: StartupStaleActivePolicy::Abort,
        }
    }
}

/// Environment type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Environment {
    /// Test environment (uses stubs)
    Test,
    /// Development environment
    Development,
    /// Production environment
    Production,
}

impl Config {
    /// Load configuration from environment variables.
    pub fn from_env() -> DaemonResult<Self> {
        // Load .env file if present (ignore errors)
        let _ = dotenvy::dotenv();
        Self::reject_removed_stop_policy_env()?;
        Self::reject_removed_api_token_env()?;

        let environment = Self::load_environment()?;
        let api = Self::load_api_config()?;
        let engine = Self::load_engine_config()?;
        let tech_stop = Self::load_tech_stop_config()?;
        let projection = Self::load_projection_config()?;
        let market_data = Self::load_market_data_config()?;
        let binance = Self::load_binance_config();
        let venue = Self::load_venue_selection()?;
        let reconciliation = Self::load_reconciliation_config()?;
        let funding = Self::load_funding_config()?;

        // Fail-fast: Google OAuth auth is mandatory in production (ADR-0054).
        if environment == Environment::Production {
            if api.allowed_email.is_none() {
                return Err(DaemonError::Config(
                    "ROBSON_ALLOWED_EMAIL is required when ROBSON_ENV=production".to_string(),
                ));
            }
            if api.google_web_client_id.is_none() && api.google_cli_client_id.is_none() {
                return Err(DaemonError::Config(
                    "At least one of ROBSON_GOOGLE_WEB_CLIENT_ID / ROBSON_GOOGLE_CLI_CLIENT_ID \
                     is required when ROBSON_ENV=production"
                        .to_string(),
                ));
            }
        }

        Ok(Self {
            api,
            engine,
            tech_stop,
            projection,
            market_data,
            binance,
            venue,
            reconciliation,
            funding,
            environment,
        })
    }

    /// Create test configuration.
    pub fn test() -> Self {
        Self {
            api: ApiConfig {
                host: "127.0.0.1".to_string(),
                port: 0, // Let OS assign port
                google_web_client_id: None,
                google_cli_client_id: None,
                allowed_email: None,
                legacy_api_token: None,
            },
            engine: EngineConfig {
                min_tech_stop_percent: Decimal::new(1, 3),  // 0.1%
                max_tech_stop_percent: Decimal::new(10, 2), // 10%
                taker_fee_rate: Decimal::new(5, 4),         // 0.05% per fill
                stop_gap_bps: Decimal::from(10),            // 10 bps
                stop_buffer_bps: Decimal::ZERO,             // execute at technical stop
                margin_headroom_bps: Decimal::from(100),    // 1% capital-cap headroom
                stop_invalidation_guard_enabled: false,
                stop_invalidation_lookback_candles: 20,
                position_monitor_tick_interval_secs: 20,
            },
            tech_stop: TechStopConfigEnv {
                min_stop_pct: Decimal::new(1, 1), // 0.1%
                max_stop_pct: Decimal::from(20),
                support_level_n: 2,
                lookback_candles: 100,
            },
            projection: ProjectionConfig {
                database_url: None,
                tenant_id: None,
                stream_key: "test:stream".to_string(),
                poll_interval_ms: 100,
            },
            market_data: MarketDataConfig {
                symbols: vec!["BTCUSDT".to_string()],
                ws_endpoints: vec![],
            },
            binance: BinanceConfig::default(),
            venue: VenueSelection::Unset,
            reconciliation: ReconciliationConfig {
                interval_secs: 1,
                missing_grace_secs: 60,
                on_startup_stale_active: StartupStaleActivePolicy::Abort,
            },
            funding: FundingConfig::default(),
            environment: Environment::Test,
        }
    }

    fn load_environment() -> DaemonResult<Environment> {
        let env_str = env::var("ROBSON_ENV").unwrap_or_else(|_| "development".to_string());

        match env_str.to_lowercase().as_str() {
            "test" => Ok(Environment::Test),
            "development" | "dev" => Ok(Environment::Development),
            "production" | "prod" => Ok(Environment::Production),
            other => Err(DaemonError::Config(format!(
                "Invalid ROBSON_ENV: {}. Expected: test, development, production",
                other
            ))),
        }
    }

    /// ADR-0052 removed runtime stop-policy selection. Presence is rejected
    /// even when the value is empty so stale deployment manifests cannot
    /// silently retain a risk-policy knob.
    fn reject_removed_stop_policy_env() -> DaemonResult<()> {
        if env::var_os("ROBSON_STOP_POLICY").is_some() {
            return Err(DaemonError::Config(
                "ROBSON_STOP_POLICY was removed by ADR-0052; remove it from the deployment manifest"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// ADR-0054 replaced the static `ROBSON_API_TOKEN` bearer token with
    /// Google OAuth ID token verification. Presence of the old var is
    /// rejected outright (not silently ignored) so a stale deployment
    /// manifest can't keep the old scheme's blast radius around by
    /// accident. Operators who still need the temporary dual-accept
    /// rollout bridge (see `ApiConfig::legacy_api_token`) must rename the
    /// value to `ROBSON_LEGACY_API_TOKEN`.
    fn reject_removed_api_token_env() -> DaemonResult<()> {
        if env::var_os("ROBSON_API_TOKEN").is_some() {
            return Err(DaemonError::Config(
                "ROBSON_API_TOKEN was removed by ADR-0054; rename it to \
                 ROBSON_LEGACY_API_TOKEN to keep the temporary dual-accept rollout bridge, \
                 or remove it once Google OAuth is confirmed stable"
                    .to_string(),
            ));
        }
        Ok(())
    }

    fn load_api_config() -> DaemonResult<ApiConfig> {
        let host = env::var("ROBSON_API_HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
        let port_str = env::var("ROBSON_API_PORT").unwrap_or_else(|_| "8080".to_string());

        let port = port_str
            .parse::<u16>()
            .map_err(|_| DaemonError::Config(format!("Invalid ROBSON_API_PORT: {}", port_str)))?;

        let google_web_client_id =
            env::var("ROBSON_GOOGLE_WEB_CLIENT_ID").ok().filter(|v| !v.trim().is_empty());
        let google_cli_client_id =
            env::var("ROBSON_GOOGLE_CLI_CLIENT_ID").ok().filter(|v| !v.trim().is_empty());
        let allowed_email = env::var("ROBSON_ALLOWED_EMAIL").ok().filter(|v| !v.trim().is_empty());

        // TEMPORARY: dual-accept bridge during ADR-0054 rollout, remove
        // after cutover — see ADR-0054 migration plan. Deliberately a
        // separate, clearly-deprecated env var name (not `ROBSON_API_TOKEN`,
        // which `reject_removed_api_token_env` rejects outright above).
        let legacy_api_token =
            env::var("ROBSON_LEGACY_API_TOKEN").ok().filter(|v| !v.trim().is_empty());

        Ok(ApiConfig {
            host,
            port,
            google_web_client_id,
            google_cli_client_id,
            allowed_email,
            legacy_api_token,
        })
    }

    fn load_engine_config() -> DaemonResult<EngineConfig> {
        // Note: risk per trade is NOT loaded from env — fixed at 1% by v3 policy.
        // Capital is NOT loaded from env — derived from exchange balance.
        let min_tech_stop = Self::load_decimal_env(
            "ROBSON_MIN_TECH_STOP_PERCENT",
            Decimal::new(1, 3), // 0.1%
        )?;

        let max_tech_stop = Self::load_decimal_env(
            "ROBSON_MAX_TECH_STOP_PERCENT",
            Decimal::new(10, 2), // 10%
        )?;

        // Execution-cost buffer parameters (ADR-0039). Operator-configured;
        // validated by RiskConfig::with_execution_costs at engine build time.
        let taker_fee_rate = Self::load_decimal_env(
            "ROBSON_TAKER_FEE_RATE",
            Decimal::new(5, 4), // 0.05% per fill
        )?;
        let stop_gap_bps = Self::load_decimal_env(
            "ROBSON_STOP_GAP_BPS",
            Decimal::from(10), // 10 bps past the stop
        )?;

        // Executable-stop buffer (ADR-0041): offset execution beyond the
        // technical stop. Default 0 keeps the historical behavior.
        let stop_buffer_bps = Self::load_decimal_env("ROBSON_STOP_BUFFER_BPS", Decimal::ZERO)?;

        // Capital-cap headroom: fraction of capital (bps) reserved when the 1x
        // capital cap binds, so the exchange's taker fee and mark-price cushion
        // fit inside the wallet (2026-07-04 prod incident, Binance -2019).
        let margin_headroom_bps =
            Self::load_decimal_env("ROBSON_MARGIN_HEADROOM_BPS", Decimal::from(100))?;

        // Invalidation guard (ADR-0042): opt-in clamp of the effective stop
        // beyond a recent adverse extreme. Defaults keep the historical
        // behavior (disabled, 20-candle lookback).
        let stop_invalidation_guard_enabled = env::var("ROBSON_STOP_INVALIDATION_GUARD_ENABLED")
            .ok()
            .map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        let stop_invalidation_lookback_candles =
            env::var("ROBSON_STOP_INVALIDATION_LOOKBACK_CANDLES")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(20);

        // Audit tick throttle (ADR-0049): the engine evaluates every market
        // trade, but the heartbeat event is persisted at most once per
        // interval per position unless it accompanies an exit or a trailing
        // advance.
        let tick_interval_str = env::var("ROBSON_POSITION_MONITOR_TICK_INTERVAL_SECS")
            .unwrap_or_else(|_| "20".to_string());
        let position_monitor_tick_interval_secs =
            tick_interval_str.parse::<u64>().map_err(|_| {
                DaemonError::Config(format!(
                    "Invalid ROBSON_POSITION_MONITOR_TICK_INTERVAL_SECS: {}",
                    tick_interval_str
                ))
            })?;

        Ok(EngineConfig {
            min_tech_stop_percent: min_tech_stop,
            max_tech_stop_percent: max_tech_stop,
            taker_fee_rate,
            stop_gap_bps,
            stop_buffer_bps,
            margin_headroom_bps,
            stop_invalidation_guard_enabled,
            stop_invalidation_lookback_candles,
            position_monitor_tick_interval_secs,
        })
    }

    fn load_tech_stop_config() -> DaemonResult<TechStopConfigEnv> {
        // Primary: ROBSON_MIN_TECH_STOP_PCT / ROBSON_MAX_TECH_STOP_PCT (percentage
        // semantics) Legacy fallback: ROBSON_MIN_TECH_STOP_PERCENT /
        // ROBSON_MAX_TECH_STOP_PERCENT (fraction semantics → × 100)
        let min_stop_pct = match env::var("ROBSON_MIN_TECH_STOP_PCT") {
            Ok(val) => Decimal::from_str(&val).map_err(|_| {
                DaemonError::Config(format!("Invalid ROBSON_MIN_TECH_STOP_PCT value: {}", val))
            })?,
            Err(_) => {
                let legacy =
                    Self::load_decimal_env("ROBSON_MIN_TECH_STOP_PERCENT", Decimal::new(1, 3))?;
                legacy * Decimal::from(100)
            },
        };

        let max_stop_pct = match env::var("ROBSON_MAX_TECH_STOP_PCT") {
            Ok(val) => Decimal::from_str(&val).map_err(|_| {
                DaemonError::Config(format!("Invalid ROBSON_MAX_TECH_STOP_PCT value: {}", val))
            })?,
            Err(_) => {
                let legacy =
                    Self::load_decimal_env("ROBSON_MAX_TECH_STOP_PERCENT", Decimal::new(10, 2))?;
                legacy * Decimal::from(100)
            },
        };

        let support_level_n = env::var("ROBSON_TECH_STOP_SUPPORT_N")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(2);

        let lookback_candles = env::var("ROBSON_TECH_STOP_LOOKBACK")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(100);

        Ok(TechStopConfigEnv {
            min_stop_pct,
            max_stop_pct,
            support_level_n,
            lookback_candles,
        })
    }

    fn load_decimal_env(key: &str, default: Decimal) -> DaemonResult<Decimal> {
        match env::var(key) {
            Ok(val) => Decimal::from_str(&val)
                .map_err(|_| DaemonError::Config(format!("Invalid {} value: {}", key, val))),
            Err(_) => Ok(default),
        }
    }

    fn load_funding_config() -> DaemonResult<FundingConfig> {
        let enabled = env::var("FUNDING_ENABLED")
            .map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        let dust_usdt = Self::load_decimal_env("DUST_USDT", Decimal::ONE)?;
        let quote_ttl_secs = env::var("FUNDING_QUOTE_TTL_SECS")
            .ok()
            .map(|v| {
                v.parse::<u64>().map_err(|_| {
                    DaemonError::Config(format!("Invalid FUNDING_QUOTE_TTL_SECS: {v}"))
                })
            })
            .transpose()?
            .unwrap_or(60);

        Ok(FundingConfig {
            enabled,
            dust_usdt,
            quote_ttl_secs,
            slippage_bps: 20,
        })
    }

    fn load_projection_config() -> DaemonResult<ProjectionConfig> {
        let database_url = env::var("DATABASE_URL").ok();

        let tenant_id = if database_url.is_some() {
            let tenant_str = env::var("PROJECTION_TENANT_ID").map_err(|_| {
                DaemonError::Config(
                    "PROJECTION_TENANT_ID required when DATABASE_URL is set".to_string(),
                )
            })?;
            Some(Uuid::parse_str(&tenant_str).map_err(|_| {
                DaemonError::Config(format!("Invalid PROJECTION_TENANT_ID: {}", tenant_str))
            })?)
        } else {
            None
        };

        let stream_key =
            env::var("PROJECTION_STREAM_KEY").unwrap_or_else(|_| "robson:daemon".to_string());
        Self::refuse_a_managed_stream_namespace(&stream_key)?;

        let poll_interval_str =
            env::var("PROJECTION_POLL_INTERVAL_MS").unwrap_or_else(|_| "100".to_string());
        let poll_interval_ms = poll_interval_str.parse::<u64>().map_err(|_| {
            DaemonError::Config(format!(
                "Invalid PROJECTION_POLL_INTERVAL_MS: {}",
                poll_interval_str
            ))
        })?;

        Ok(ProjectionConfig {
            database_url,
            tenant_id,
            stream_key,
            poll_interval_ms,
        })
    }

    /// The projection worker applies the stream it polls with no stream lock,
    /// so it must never poll one the position manager writes (ADR-0056 step 7):
    /// `position:` and `system:` are applied, serialized and suspended there.
    fn refuse_a_managed_stream_namespace(stream_key: &str) -> DaemonResult<()> {
        for namespace in MANAGED_STREAM_NAMESPACES {
            if stream_key.starts_with(namespace) {
                return Err(DaemonError::Config(format!(
                    "PROJECTION_STREAM_KEY {stream_key} is in the {namespace} namespace, which the \
                     daemon writes and applies itself; refusing to start"
                )));
            }
        }
        Ok(())
    }

    fn load_market_data_config() -> DaemonResult<MarketDataConfig> {
        let symbols_str = env::var("ROBSON_MARKET_DATA_SYMBOLS").unwrap_or_default();
        let symbols: Vec<String> = symbols_str
            .split(',')
            .map(|s| s.trim().to_uppercase())
            .filter(|s| !s.is_empty())
            .collect();

        if symbols.is_empty() {
            return Err(DaemonError::Config("ROBSON_MARKET_DATA_SYMBOLS is required".to_string()));
        }

        let ws_endpoints = match env::var("ROBSON_MARKET_DATA_WS_ENDPOINTS") {
            Ok(raw) => Self::parse_market_data_ws_endpoints(&raw)?,
            Err(env::VarError::NotPresent) => Vec::new(),
            Err(env::VarError::NotUnicode(_)) => {
                return Err(DaemonError::Config(
                    "ROBSON_MARKET_DATA_WS_ENDPOINTS must be valid UTF-8".to_string(),
                ));
            },
        };

        Ok(MarketDataConfig { symbols, ws_endpoints })
    }

    fn parse_market_data_ws_endpoints(raw: &str) -> DaemonResult<Vec<String>> {
        let mut endpoints = Vec::new();

        for candidate in raw.split(',').map(str::trim).filter(|value| !value.is_empty()) {
            let endpoint = candidate.trim_end_matches('/');
            let authority = endpoint
                .strip_prefix("wss://")
                .and_then(|remainder| remainder.split('/').next())
                .filter(|authority| !authority.is_empty());

            if authority.is_none()
                || authority.is_some_and(|authority| authority.contains('@'))
                || endpoint.contains('?')
                || endpoint.contains('#')
            {
                return Err(DaemonError::Config(
                    "ROBSON_MARKET_DATA_WS_ENDPOINTS entries must be credential-free wss:// base URLs without query strings or fragments"
                        .to_string(),
                ));
            }

            if !endpoints.iter().any(|configured| configured == endpoint) {
                endpoints.push(endpoint.to_string());
            }
        }

        if endpoints.is_empty() {
            return Err(DaemonError::Config(
                "ROBSON_MARKET_DATA_WS_ENDPOINTS must contain at least one endpoint when set"
                    .to_string(),
            ));
        }

        Ok(endpoints)
    }

    fn load_binance_config() -> BinanceConfig {
        let api_key = env::var("ROBSON_BINANCE_API_KEY")
            .ok()
            .or_else(|| env::var("BINANCE_API_KEY").ok())
            .filter(|v| !v.trim().is_empty());
        let api_secret = env::var("ROBSON_BINANCE_API_SECRET")
            .ok()
            .or_else(|| env::var("BINANCE_API_SECRET").ok())
            .filter(|v| !v.trim().is_empty());

        let use_testnet = env::var("ROBSON_BINANCE_USE_TESTNET").unwrap_or_default() == "true";

        BinanceConfig { api_key, api_secret, use_testnet }
    }

    fn load_venue_selection() -> DaemonResult<VenueSelection> {
        match env::var("ROBSON_VENUE") {
            Ok(value) => VenueSelection::parse(Some(&value)),
            Err(env::VarError::NotPresent) => VenueSelection::parse(None),
            Err(env::VarError::NotUnicode(_)) => {
                Err(DaemonError::Config("ROBSON_VENUE must be valid UTF-8".to_string()))
            },
        }
    }

    fn load_reconciliation_config() -> DaemonResult<ReconciliationConfig> {
        let interval_str =
            env::var("ROBSON_RECONCILIATION_INTERVAL_SECS").unwrap_or_else(|_| "60".to_string());
        let interval_secs = interval_str.parse::<u64>().map_err(|_| {
            DaemonError::Config(format!(
                "Invalid ROBSON_RECONCILIATION_INTERVAL_SECS: {}",
                interval_str
            ))
        })?;

        if interval_secs == 0 {
            return Err(DaemonError::Config(
                "ROBSON_RECONCILIATION_INTERVAL_SECS must be greater than 0".to_string(),
            ));
        }

        let grace_str = env::var("ROBSON_RECONCILIATION_MISSING_GRACE_SECS")
            .unwrap_or_else(|_| "60".to_string());
        let missing_grace_secs = grace_str.parse::<u64>().map_err(|_| {
            DaemonError::Config(format!(
                "Invalid ROBSON_RECONCILIATION_MISSING_GRACE_SECS: {}",
                grace_str
            ))
        })?;

        let on_startup_stale_active =
            match env::var("ROBSON_RECONCILIATION_ON_STARTUP_STALE_ACTIVE") {
                Ok(val) => val.parse::<StartupStaleActivePolicy>().map_err(DaemonError::Config)?,
                Err(_) => StartupStaleActivePolicy::default(),
            };

        Ok(ReconciliationConfig {
            interval_secs,
            missing_grace_secs,
            on_startup_stale_active,
        })
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api: ApiConfig {
                host: "0.0.0.0".to_string(),
                port: 8080,
                google_web_client_id: None,
                google_cli_client_id: None,
                allowed_email: None,
                legacy_api_token: None,
            },
            engine: EngineConfig {
                min_tech_stop_percent: Decimal::new(1, 3),  // 0.1%
                max_tech_stop_percent: Decimal::new(10, 2), // 10%
                taker_fee_rate: Decimal::new(5, 4),         // 0.05% per fill
                stop_gap_bps: Decimal::from(10),            // 10 bps
                stop_buffer_bps: Decimal::ZERO,             // execute at technical stop
                margin_headroom_bps: Decimal::from(100),    // 1% capital-cap headroom
                stop_invalidation_guard_enabled: false,
                stop_invalidation_lookback_candles: 20,
                position_monitor_tick_interval_secs: 20,
            },
            tech_stop: TechStopConfigEnv {
                min_stop_pct: Decimal::ONE,      // 1%
                max_stop_pct: Decimal::from(10), // 10%
                support_level_n: 2,
                lookback_candles: 100,
            },
            projection: ProjectionConfig {
                database_url: None,
                tenant_id: None,
                stream_key: "robson:daemon".to_string(),
                poll_interval_ms: 100,
            },
            market_data: MarketDataConfig::default(),
            binance: BinanceConfig::default(),
            venue: VenueSelection::Unset,
            reconciliation: ReconciliationConfig::default(),
            funding: FundingConfig::default(),
            environment: Environment::Development,
        }
    }
}

impl std::fmt::Display for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Environment::Test => write!(f, "test"),
            Environment::Development => write!(f, "development"),
            Environment::Production => write!(f, "production"),
        }
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, OnceLock};

    use super::*;

    struct EnvGuard {
        saved: Vec<(String, Option<String>)>,
    }

    impl EnvGuard {
        fn new(updates: &[(&str, Option<&str>)]) -> Self {
            let mut saved = Vec::with_capacity(updates.len());

            for (key, value) in updates {
                saved.push(((*key).to_string(), std::env::var(key).ok()));
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }

            Self { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.saved.iter().rev() {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    #[test]
    fn test_default_config() {
        let config = Config::default();

        assert_eq!(config.api.port, 8080);
        assert_eq!(config.environment, Environment::Development);
        assert_eq!(config.tech_stop.min_stop_pct, Decimal::ONE);
        assert_eq!(config.tech_stop.max_stop_pct, Decimal::from(10));
        assert_eq!(config.tech_stop.support_level_n, 2);
        assert_eq!(config.tech_stop.lookback_candles, 100);
        assert!(config.market_data.symbols.is_empty());
        assert!(config.market_data.ws_endpoints.is_empty());
        assert!(config.binance.api_key.is_none());
        assert!(config.binance.api_secret.is_none());
        assert_eq!(config.reconciliation.interval_secs, 60);
        assert_eq!(config.reconciliation.missing_grace_secs, 60);
        assert_eq!(config.reconciliation.on_startup_stale_active, StartupStaleActivePolicy::Abort);
    }

    #[test]
    fn test_test_config() {
        let config = Config::test();

        assert_eq!(config.api.port, 0);
        assert_eq!(config.environment, Environment::Test);
        assert_eq!(config.tech_stop.min_stop_pct, Decimal::new(1, 1)); // 0.1%
        assert_eq!(config.tech_stop.max_stop_pct, Decimal::from(20));
        assert_eq!(config.market_data.symbols, vec!["BTCUSDT"]);
        assert!(config.market_data.ws_endpoints.is_empty());
        assert_eq!(config.reconciliation.interval_secs, 1);
    }

    #[test]
    fn test_engine_config_defaults() {
        let config = Config::default();

        // Risk per trade is NOT in engine config — fixed at 1% in domain
        assert_eq!(config.engine.min_tech_stop_percent, Decimal::new(1, 3));
        assert_eq!(config.engine.max_tech_stop_percent, Decimal::new(10, 2));
    }

    #[test]
    fn venue_selection_names_only_available_venues() {
        assert_eq!(VenueSelection::parse(None).unwrap(), VenueSelection::Unset);
        assert_eq!(
            VenueSelection::parse(Some("binance_usdm")).unwrap(),
            VenueSelection::BinanceUsdm
        );
        assert_eq!(VenueSelection::parse(Some("stub")).unwrap(), VenueSelection::Stub);

        // ADR-0056 step 8m-6: a non-trading balance daemon, nothing else.
        assert_eq!(
            VenueSelection::parse(Some("binance_spot")).unwrap(),
            VenueSelection::BinanceSpot
        );

        // Exact names only: a typo or an empty value selects nothing.
        for unknown in [
            "",
            " ",
            "BINANCE_USDM",
            "binance:usdm",
            "binance_usdm ",
            "b3",
            "binance_usdn",
            "BINANCE_SPOT",
            "binance:spot",
            "binance_spot ",
        ] {
            let error = VenueSelection::parse(Some(unknown)).unwrap_err().to_string();
            assert!(error.contains("Unknown ROBSON_VENUE"), "{unknown:?}: {error}");
        }
    }

    #[test]
    fn startup_fails_closed_on_an_unavailable_venue() {
        let _lock = env_lock().lock().unwrap();
        for value in ["binance_usdn", "BINANCE_SPOT"] {
            let _env = EnvGuard::new(&[
                ("ROBSON_VENUE", Some(value)),
                ("ROBSON_MARKET_DATA_SYMBOLS", Some("BTCUSDT")),
            ]);
            let error = Config::from_env().unwrap_err().to_string();
            assert!(error.contains("ROBSON_VENUE"), "{value}: {error}");
        }
    }

    #[test]
    fn unset_venue_loads_with_the_testnet_marker_unchanged() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[
            ("ROBSON_VENUE", None),
            ("ROBSON_BINANCE_USE_TESTNET", Some("true")),
            ("ROBSON_MARKET_DATA_SYMBOLS", Some("BTCUSDT")),
        ]);
        let config = Config::from_env().unwrap();
        assert_eq!(config.venue, VenueSelection::Unset);
        assert!(config.binance.use_testnet);
        drop(_env);

        // Only the exact value marks testnet, as main.rs always read it.
        let _env = EnvGuard::new(&[
            ("ROBSON_VENUE", None),
            ("ROBSON_BINANCE_USE_TESTNET", Some("TRUE")),
            ("ROBSON_MARKET_DATA_SYMBOLS", Some("BTCUSDT")),
        ]);
        assert!(!Config::from_env().unwrap().binance.use_testnet);
    }

    #[test]
    fn startup_fails_fast_when_removed_stop_policy_env_is_present() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[("ROBSON_STOP_POLICY", Some("legacy_uncapped"))]);

        let error = Config::from_env().unwrap_err();
        assert!(matches!(
            error,
            DaemonError::Config(message)
                if message.contains("ROBSON_STOP_POLICY")
                    && message.contains("removed by ADR-0052")
        ));
    }

    #[test]
    fn startup_fails_fast_when_removed_stop_policy_env_is_empty() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[("ROBSON_STOP_POLICY", Some(""))]);

        let error = Config::from_env().unwrap_err();
        assert!(matches!(
            error,
            DaemonError::Config(message)
                if message.contains("ROBSON_STOP_POLICY")
                    && message.contains("removed by ADR-0052")
        ));
    }

    #[test]
    fn startup_fails_fast_when_removed_api_token_env_is_present() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[("ROBSON_API_TOKEN", Some("old-secret-123"))]);

        let error = Config::from_env().unwrap_err();
        assert!(matches!(
            error,
            DaemonError::Config(message)
                if message.contains("ROBSON_API_TOKEN")
                    && message.contains("removed by ADR-0054")
        ));
    }

    #[test]
    fn startup_fails_fast_in_production_without_allowed_email() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[
            ("ROBSON_ENV", Some("production")),
            ("ROBSON_MARKET_DATA_SYMBOLS", Some("BTCUSDT")),
            ("ROBSON_ALLOWED_EMAIL", None),
            ("ROBSON_GOOGLE_WEB_CLIENT_ID", Some("web-client-id")),
        ]);

        let error = Config::from_env().unwrap_err();
        assert!(matches!(
            error,
            DaemonError::Config(message) if message.contains("ROBSON_ALLOWED_EMAIL")
        ));
    }

    #[test]
    fn startup_fails_fast_in_production_without_any_google_client_id() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[
            ("ROBSON_ENV", Some("production")),
            ("ROBSON_MARKET_DATA_SYMBOLS", Some("BTCUSDT")),
            ("ROBSON_ALLOWED_EMAIL", Some("ldamasio@gmail.com")),
            ("ROBSON_GOOGLE_WEB_CLIENT_ID", None),
            ("ROBSON_GOOGLE_CLI_CLIENT_ID", None),
        ]);

        let error = Config::from_env().unwrap_err();
        assert!(matches!(
            error,
            DaemonError::Config(message)
                if message.contains("ROBSON_GOOGLE_WEB_CLIENT_ID")
                    && message.contains("ROBSON_GOOGLE_CLI_CLIENT_ID")
        ));
    }

    #[test]
    fn test_environment_display() {
        assert_eq!(Environment::Test.to_string(), "test");
        assert_eq!(Environment::Development.to_string(), "development");
        assert_eq!(Environment::Production.to_string(), "production");
    }

    #[test]
    fn test_load_market_data_config_requires_symbols() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[
            ("ROBSON_MARKET_DATA_SYMBOLS", Some("")),
            ("ROBSON_MARKET_DATA_WS_ENDPOINTS", None),
        ]);

        let err = Config::load_market_data_config().unwrap_err();
        assert!(matches!(
            err,
            DaemonError::Config(message) if message == "ROBSON_MARKET_DATA_SYMBOLS is required"
        ));
    }

    #[test]
    fn test_load_market_data_config_parses_multiple_symbols() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[
            ("ROBSON_MARKET_DATA_SYMBOLS", Some("BTCUSDT, ethusdt,SOLUSDC")),
            (
                "ROBSON_MARKET_DATA_WS_ENDPOINTS",
                Some(
                    "wss://primary.example/market/, wss://fallback.example/market, \
                     wss://primary.example/market",
                ),
            ),
        ]);

        let config = Config::load_market_data_config().unwrap();
        assert_eq!(config.symbols, vec!["BTCUSDT", "ETHUSDT", "SOLUSDC"]);
        assert_eq!(config.ws_endpoints, vec![
            "wss://primary.example/market",
            "wss://fallback.example/market"
        ]);
    }

    #[test]
    fn test_load_market_data_config_rejects_insecure_ws_endpoint() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[
            ("ROBSON_MARKET_DATA_SYMBOLS", Some("BTCUSDT")),
            ("ROBSON_MARKET_DATA_WS_ENDPOINTS", Some("ws://localhost:9001")),
        ]);

        let err = Config::load_market_data_config().unwrap_err();
        assert!(matches!(
            err,
            DaemonError::Config(message)
                if message.contains("credential-free wss:// base URLs")
        ));
    }

    #[test]
    fn test_binance_config_prefers_canonical_credentials() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[
            ("ROBSON_BINANCE_API_KEY", Some("canonical-test-key")),
            ("ROBSON_BINANCE_API_SECRET", Some("canonical-test-secret")),
            ("BINANCE_API_KEY", Some("fallback-test-key")),
            ("BINANCE_API_SECRET", Some("fallback-test-secret")),
        ]);

        let config = Config::load_binance_config();

        assert_eq!(config.api_key.as_deref(), Some("canonical-test-key"));
        assert_eq!(config.api_secret.as_deref(), Some("canonical-test-secret"));
    }

    #[test]
    fn test_binance_config_loads_fallback_credentials() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[
            ("ROBSON_BINANCE_API_KEY", None),
            ("ROBSON_BINANCE_API_SECRET", None),
            ("BINANCE_API_KEY", Some("fallback-test-key")),
            ("BINANCE_API_SECRET", Some("fallback-test-secret")),
        ]);

        let config = Config::load_binance_config();

        assert_eq!(config.api_key.as_deref(), Some("fallback-test-key"));
        assert_eq!(config.api_secret.as_deref(), Some("fallback-test-secret"));
    }

    #[test]
    fn test_binance_config_debug_redacts_credentials() {
        let config = BinanceConfig {
            api_key: Some("do-not-log-key".to_string()),
            api_secret: Some("do-not-log-secret".to_string()),
            use_testnet: false,
        };

        let rendered = format!("{config:?}");
        assert!(!rendered.contains("do-not-log-key"));
        assert!(!rendered.contains("do-not-log-secret"));
        assert!(rendered.contains("api_key_configured: true"));
        assert!(rendered.contains("api_secret_configured: true"));
    }

    /// ADR-0056 step 7: the worker never polls a stream the manager applies.
    #[test]
    fn test_projection_stream_key_refuses_a_managed_namespace() {
        let _lock = env_lock().lock().unwrap();
        for (key, refused) in [
            ("position:01a1c6b7-3a98-738c-b45e-c504a90376f8", true),
            ("system:month_boundary:2026-11", true),
            ("system:", true),
            ("robson:daemon", false),
            ("funding:saga", false),
        ] {
            let _env = EnvGuard::new(&[
                ("DATABASE_URL", None),
                ("PROJECTION_TENANT_ID", None),
                ("PROJECTION_STREAM_KEY", Some(key)),
            ]);
            match Config::load_projection_config() {
                Err(DaemonError::Config(message)) if refused => {
                    assert!(message.contains("PROJECTION_STREAM_KEY"), "{message}");
                },
                Ok(config) if !refused => assert_eq!(config.stream_key, key),
                other => panic!("{key}: {other:?}"),
            }
        }
        let _env = EnvGuard::new(&[
            ("DATABASE_URL", None),
            ("PROJECTION_TENANT_ID", None),
            ("PROJECTION_STREAM_KEY", None),
        ]);
        assert_eq!(Config::load_projection_config().unwrap().stream_key, "robson:daemon");
    }

    #[test]
    fn test_load_reconciliation_config_defaults_to_sixty_seconds() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[("ROBSON_RECONCILIATION_INTERVAL_SECS", None)]);

        let config = Config::load_reconciliation_config().unwrap();
        assert_eq!(config.interval_secs, 60);
    }

    #[test]
    fn test_load_reconciliation_config_rejects_zero() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[("ROBSON_RECONCILIATION_INTERVAL_SECS", Some("0"))]);

        let err = Config::load_reconciliation_config().unwrap_err();
        assert!(matches!(
            err,
            DaemonError::Config(message)
                if message == "ROBSON_RECONCILIATION_INTERVAL_SECS must be greater than 0"
        ));
    }

    #[test]
    fn test_reconciliation_config_defaults() {
        let config = ReconciliationConfig::default();
        assert_eq!(config.interval_secs, 60);
        assert_eq!(config.missing_grace_secs, 60);
        assert_eq!(config.on_startup_stale_active, StartupStaleActivePolicy::Abort);
    }

    #[test]
    fn test_load_missing_grace_secs_from_env() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[
            ("ROBSON_RECONCILIATION_INTERVAL_SECS", None),
            ("ROBSON_RECONCILIATION_MISSING_GRACE_SECS", Some("120")),
            ("ROBSON_RECONCILIATION_ON_STARTUP_STALE_ACTIVE", None),
        ]);

        let config = Config::load_reconciliation_config().unwrap();
        assert_eq!(config.missing_grace_secs, 120);
    }

    #[test]
    fn test_load_startup_policy_abort_from_env() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[
            ("ROBSON_RECONCILIATION_INTERVAL_SECS", None),
            ("ROBSON_RECONCILIATION_MISSING_GRACE_SECS", None),
            ("ROBSON_RECONCILIATION_ON_STARTUP_STALE_ACTIVE", Some("abort")),
        ]);

        let config = Config::load_reconciliation_config().unwrap();
        assert_eq!(config.on_startup_stale_active, StartupStaleActivePolicy::Abort);
    }

    #[test]
    fn test_load_startup_policy_auto_reconcile_from_env() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[
            ("ROBSON_RECONCILIATION_INTERVAL_SECS", None),
            ("ROBSON_RECONCILIATION_MISSING_GRACE_SECS", None),
            ("ROBSON_RECONCILIATION_ON_STARTUP_STALE_ACTIVE", Some("auto_reconcile")),
        ]);

        let config = Config::load_reconciliation_config().unwrap();
        assert_eq!(config.on_startup_stale_active, StartupStaleActivePolicy::AutoReconcile);
    }

    #[test]
    fn test_load_startup_policy_unknown_is_config_error() {
        let _lock = env_lock().lock().unwrap();
        let _env = EnvGuard::new(&[(
            "ROBSON_RECONCILIATION_ON_STARTUP_STALE_ACTIVE",
            Some("invalid_policy"),
        )]);

        let err = Config::load_reconciliation_config().unwrap_err();
        assert!(
            matches!(err, DaemonError::Config(ref msg) if msg.contains("invalid_policy")),
            "expected config error for unknown policy, got: {err:?}"
        );
    }

    #[test]
    fn test_startup_stale_active_policy_from_str() {
        assert_eq!(
            "abort".parse::<StartupStaleActivePolicy>().unwrap(),
            StartupStaleActivePolicy::Abort
        );
        assert_eq!(
            "auto_reconcile".parse::<StartupStaleActivePolicy>().unwrap(),
            StartupStaleActivePolicy::AutoReconcile
        );
        assert!(
            "unknown".parse::<StartupStaleActivePolicy>().is_err(),
            "unknown policy should fail"
        );
        let err = "unknown".parse::<StartupStaleActivePolicy>().unwrap_err();
        assert!(
            err.contains("abort, auto_reconcile"),
            "error should list accepted values: {err}"
        );
    }
}
