//! Robson v2 Daemon Library
//!
//! Runtime orchestrator for the Robson trading engine.
//!
//! # Architecture
//!
//! ```text
//! CLI → API Server → Position Manager → Engine → Executor → Exchange
//!                         ↑
//!                    Event Bus (signals, market data)
//!                         ↑
//!                    Detector Tasks
//!
//! Exchange → Reconciliation Worker → UNTRACKED close
//! ```
//!
//! # Components
//!
//! - **Daemon**: Main runtime orchestrator
//! - **Position Manager**: Manages position lifecycle and detector tasks
//! - **Reconciliation Worker**: Runs current Futures reconciliation and closes
//!   unmatched exchange positions; exact ADR-0022 order-id authorship remains
//!   follow-up work
//! - **Event Bus**: Internal communication (detector → engine, market data)
//! - **API**: HTTP endpoints for CLI interaction
//! - **Config**: Environment-based configuration
//! - **Venue**: Factory for the venue selected by `ROBSON_VENUE`
//!
//! # Example
//!
//! ```text
//! use robsond::{Config, Daemon};
//!
//! #[tokio::main]
//! async fn main() {
//!     let config = Config::from_env().expect("Failed to load config");
//!     let daemon = Daemon::new_stub(config);
//!     daemon.run().await.expect("Daemon error");
//! }
//! ```

#![warn(clippy::all)]

#[cfg(all(test, feature = "postgres"))]
extern crate self as robsond;

pub mod api;
pub mod auth;
#[cfg(feature = "postgres")]
#[cfg_attr(
    not(all(test, feature = "crash-points")),
    allow(
        dead_code,
        unused_imports,
        reason = "8k-2 detector: no production caller until 8k-1 transport and 8k-3 consequences"
    )
)]
mod balance_reconciliation;
mod capability;
pub mod circuit_breaker;
pub mod config;
pub mod control_delivery;
pub mod daemon;
pub mod detector;
pub mod error;
pub mod event_bus;
mod event_streams;
pub mod funding;
pub mod google_jwks;
pub mod market_data;
pub mod metrics;
pub mod operation_observation;
pub mod position_manager;
pub mod query;
pub mod query_engine;
pub mod reconciliation_worker;
#[cfg(feature = "postgres")]
#[allow(
    dead_code,
    reason = "the order-set owner will consume the observed persisted identity"
)]
mod spot_order_set_store;
// Test-only in package 4: it drives the supervised startup, the cold owner's
// capture and the cold installer, none of which is production code.
#[cfg(all(test, target_os = "linux", feature = "postgres"))]
pub mod spot_supervised_preflight;
mod sse;
#[cfg(test)]
mod stack_budget_tests;
pub mod startup_recovery;
pub mod stop;
pub mod venue;
mod wall;

#[cfg(feature = "postgres")]
mod balance_accounting;
// ADR-0056 step 8p-2: a balance-account daemon's month boundaries.
#[cfg(feature = "postgres")]
mod boundary;
// ADR-0056 step 8l-8a2: the balance-account budget snapshot.
#[cfg(feature = "postgres")]
mod balance_snapshot;
// ADR-0056 step 8m-3: the cutover report, read only; 8m-4 and 8m-6 call it.
#[cfg(feature = "postgres")]
pub mod budget_basis_alarm;
#[cfg(feature = "postgres")]
#[cfg_attr(not(test), allow(dead_code))]
mod cutover_report;
// ADR-0056 step 8m-4: the certificate's tx1, private and uncalled until 8m-6.
#[cfg(feature = "postgres")]
#[cfg_attr(not(test), allow(dead_code))]
mod cutover_tx;
// ADR-0056 step 8m-5a: the completion's O1 and O2; 8m-5b calls them.
#[cfg(feature = "postgres")]
#[cfg_attr(not(test), allow(dead_code))]
mod cutover_observation;
// ADR-0056 step 8m-5b: the completion's writes on its caller's transaction;
// 8m-5's completion transaction calls them.
#[cfg(feature = "postgres")]
#[cfg_attr(not(test), allow(dead_code))]
mod cutover_completion_writes;
// ADR-0056 step 8m-6: the balance daemon's mode and route policy. Only the
// non-trading start's mode read and label are called (§6.9 step 1); the
// UID qualification and the routes wait for 8m-6's step 5 and API wiring.
#[cfg(feature = "postgres")]
#[cfg_attr(not(test), allow(dead_code))]
mod cutover_mode;
// ADR-0056 step 8m-6: the certificate service behind `/venue/cutover`; the
// router mounts its routes, and the daemon composes it in cutover mode.
#[cfg(feature = "postgres")]
#[cfg_attr(not(test), allow(dead_code))]
mod cutover_certificate;
// ADR-0056 C-1b: the certificate's production venue evidence, which only the
// sealed Spot selection's evidence builder constructs (cutover mode only).
#[cfg(feature = "postgres")]
mod cutover_evidence;
#[cfg(feature = "postgres")]
pub mod db_session;
#[cfg(feature = "postgres")]
pub mod income_ledger;
#[cfg(feature = "postgres")]
mod ledger_connection;
#[cfg(feature = "postgres")]
pub mod order_journal_store;
#[cfg(feature = "postgres")]
pub mod process_epoch;
// The Spot TIME and request-budget owner: its one production composition is
// the daemon's non-trading Spot start (PS-6), which `main` does not build,
// while production still refuses `binance_spot`. Much of it stays dormant.
#[cfg(feature = "postgres")]
#[cfg_attr(not(test), allow(dead_code))]
mod venue_budget;
#[cfg(feature = "postgres")]
#[cfg_attr(not(test), allow(dead_code))]
mod venue_clock_http;
#[cfg(feature = "postgres")]
#[cfg_attr(not(test), allow(dead_code))]
mod venue_clock_owner;
#[cfg(feature = "postgres")]
mod venue_clock_store;
#[cfg(feature = "postgres")]
pub mod venue_ledger_store;

#[cfg(feature = "postgres")]
pub mod projection_worker;

#[cfg(test)]
mod chaos_tests;

// Re-exports for convenience
pub use auth::{AuthError, GoogleAuthConfig, GoogleClaims};
pub use circuit_breaker::{CircuitBreaker, HaltState, MonthlyHaltSnapshot};
pub use config::{
    ApiConfig, BinanceConfig, Config, EngineConfig, Environment, FundingConfig, MarketDataConfig,
    ProjectionConfig, ReconciliationConfig, StartupStaleActivePolicy, VenueSelection,
};
pub use daemon::Daemon;
pub use detector::{DetectorConfig, DetectorTask};
pub use error::{exit_code_for_daemon_error, DaemonError, DaemonResult};
pub use event_bus::{DaemonEvent, EventBus, EventReceiver, FeedKey, MarketData, OrderFill};
pub use google_jwks::GoogleJwksCache;
#[cfg(feature = "postgres")]
pub use income_ledger::IncomeLedgerWorker;
pub use position_manager::PositionManager;
// Query engine re-exports
pub use query::{
    ActionClass, ActorKind, ApprovalRequirement, CommandSource, ContextSummary, ExecutionQuery,
    PermissionDecision, QueryError, QueryKind, QueryOutcome, QueryState,
};
// GovernedAction and CheckRiskError are pub(crate) — not re-exported publicly.
// External consumers observe governance outcomes via QueryState::Denied.
#[cfg(feature = "postgres")]
pub use query_engine::EventLogQueryRecorder;
pub use query_engine::{
    QueryEngine, QueryRecorder, QueryRecorderError, QueryStateChangedEvent, QueryTransitionError,
    TracingQueryRecorder,
};
pub use reconciliation_worker::ReconciliationWorker;
pub use venue::{VenueFactory, VenueParts, VenueRuntime};
