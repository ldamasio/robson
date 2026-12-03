//! Venue construction by configuration (ADR-0056 §3).
//!
//! [`VenueFactory`] is the only place that names a concrete adapter: from
//! `ROBSON_VENUE` it builds the venue, its feeds and its credential scope. A
//! runtime-selected venue is the sized dispatch enum [`VenueRuntime`] (§2),
//! which forwards to the adapter it holds; everything above it stays generic
//! over `Venue`.
//!
//! `ROBSON_VENUE` unset keeps the historical selection, including the fallback
//! to the stub exchange when credentials are absent or refused. An explicit
//! value never falls through to another venue.
//!
//! The stub built here exposes no funding surface. Funding sagas are durable
//! and shared through the database, and a simulator must not create or execute
//! one: a real saga resumed on simulated balances would skip its transfer and
//! persist a false `REFRESHED`, and a simulated saga could later be resumed by
//! a real venue.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
#[cfg(feature = "postgres")]
use robson_connectors::binance::spot::{
    BinanceSpotAdapter, BinanceSpotOhlcv, BinanceSpotTradeFeed,
};
use robson_connectors::{
    binance::usdm::{BinanceExchangeAdapter, BinanceOhlcvAdapter, BinanceUsdmTradeFeed},
    BinanceRestClient,
};
use robson_domain::{Exchange, OrderSide, Price, Quantity, Symbol, SymbolTradingRules};
use robson_exec::{
    gate::OperationGate,
    order_journal::OrderJournal,
    ports::{OpenOrderRecord, OrderResult, UserTradeRecord},
    venue::{
        AccountPort, Cash, EntryOrReduce, ExecutionCostEnvelope, FundingPort, InventoryPort, Mark,
        OrderLookup, PlacedStop, PositionAccountPort, ReplaceOutcome, SettlementPort,
        StopCancelOutcome, StopParams, StopRef, TradingPort, Venue, VenueCapabilities, VenueId,
    },
    ExecError, OhlcvPort, StubExchange, StubOhlcv, StubTradeFeed, TradeFeedPort,
};
use rust_decimal_macros::dec;
use tracing::info;

use crate::{
    config::{Config, Environment, VenueSelection},
    error::{DaemonError, DaemonResult},
};

// =============================================================================
// VenueRuntime
// =============================================================================

/// A venue selected at runtime: one sized type for the daemon to be generic
/// over, with one variant per venue that exists.
pub enum VenueRuntime {
    /// `binance:usdm`
    Usdm(BinanceExchangeAdapter),
    /// `stub`
    Stub(Box<StubExchange>),
}

macro_rules! forward {
    ($self:ident, $venue:ident => $call:expr) => {
        match $self {
            VenueRuntime::Usdm($venue) => $call,
            VenueRuntime::Stub($venue) => $call,
        }
    };
}

#[async_trait]
impl TradingPort for VenueRuntime {
    async fn trading_rules(&self, symbol: &Symbol) -> Result<SymbolTradingRules, ExecError> {
        forward!(self, venue => venue.trading_rules(symbol).await)
    }

    async fn trading_rules_preview(
        &self,
        symbol: &Symbol,
    ) -> Result<SymbolTradingRules, ExecError> {
        forward!(self, venue => venue.trading_rules_preview(symbol).await)
    }

    async fn trading_rules_fresh(&self, symbol: &Symbol) -> Result<SymbolTradingRules, ExecError> {
        forward!(self, venue => venue.trading_rules_fresh(symbol).await)
    }

    fn last_validated_rules(&self, symbol: &Symbol) -> Option<SymbolTradingRules> {
        forward!(self, venue => venue.last_validated_rules(symbol))
    }

    fn rules_refresh_due(&self, symbol: &Symbol) -> bool {
        forward!(self, venue => venue.rules_refresh_due(symbol))
    }

    async fn refresh_trading_rules(
        &self,
        symbol: &Symbol,
    ) -> Result<SymbolTradingRules, ExecError> {
        forward!(self, venue => venue.refresh_trading_rules(symbol).await)
    }

    async fn place_market_order(
        &self,
        symbol: &Symbol,
        side: OrderSide,
        quantity: Quantity,
        client_order_id: &str,
        intent: EntryOrReduce,
    ) -> Result<OrderResult, ExecError> {
        forward!(self, venue => {
            venue.place_market_order(symbol, side, quantity, client_order_id, intent).await
        })
    }

    async fn place_protection(
        &self,
        symbol: &Symbol,
        close_side: OrderSide,
        quantity: Quantity,
        trigger: Price,
        client_order_id: &str,
    ) -> Result<PlacedStop, ExecError> {
        forward!(self, venue => {
            venue.place_protection(symbol, close_side, quantity, trigger, client_order_id).await
        })
    }

    async fn cancel_protection(
        &self,
        symbol: &Symbol,
        stop: &StopRef,
    ) -> Result<StopCancelOutcome, ExecError> {
        forward!(self, venue => venue.cancel_protection(symbol, stop).await)
    }

    async fn replace_protection(
        &self,
        symbol: &Symbol,
        old: &StopRef,
        new: StopParams,
    ) -> Result<ReplaceOutcome, ExecError> {
        forward!(self, venue => venue.replace_protection(symbol, old, new).await)
    }

    async fn cancel_order(&self, symbol: &Symbol, order_id: &str) -> Result<(), ExecError> {
        forward!(self, venue => venue.cancel_order(symbol, order_id).await)
    }

    async fn order_by_client_id(
        &self,
        symbol: &Symbol,
        client_order_id: &str,
    ) -> Result<OrderLookup, ExecError> {
        forward!(self, venue => venue.order_by_client_id(symbol, client_order_id).await)
    }

    async fn order_by_exchange_id(
        &self,
        symbol: &Symbol,
        order_id: &str,
    ) -> Result<Option<OrderResult>, ExecError> {
        forward!(self, venue => venue.order_by_exchange_id(symbol, order_id).await)
    }

    async fn protection_fill(
        &self,
        symbol: &Symbol,
        stop: &StopRef,
    ) -> Result<Option<OrderResult>, ExecError> {
        forward!(self, venue => venue.protection_fill(symbol, stop).await)
    }

    async fn open_protective_orders(
        &self,
        symbol: &Symbol,
    ) -> Result<Vec<OpenOrderRecord>, ExecError> {
        forward!(self, venue => venue.open_protective_orders(symbol).await)
    }

    async fn user_trades_since(
        &self,
        symbol: &Symbol,
        since: DateTime<Utc>,
        limit: u16,
    ) -> Result<Vec<UserTradeRecord>, ExecError> {
        forward!(self, venue => venue.user_trades_since(symbol, since, limit).await)
    }

    async fn price(&self, symbol: &Symbol) -> Result<Price, ExecError> {
        forward!(self, venue => venue.price(symbol).await)
    }

    async fn health(&self) -> Result<(), ExecError> {
        forward!(self, venue => venue.health().await)
    }
}

#[async_trait]
impl AccountPort for VenueRuntime {
    async fn cash(&self, asset: &str) -> Result<Cash, ExecError> {
        forward!(self, venue => venue.cash(asset).await)
    }

    async fn valuation(&self, symbol: &Symbol) -> Result<Mark, ExecError> {
        forward!(self, venue => venue.valuation(symbol).await)
    }

    async fn execution_costs(&self, symbol: &Symbol) -> Result<ExecutionCostEnvelope, ExecError> {
        forward!(self, venue => venue.execution_costs(symbol).await)
    }

    fn capabilities(&self) -> VenueCapabilities {
        forward!(self, venue => venue.capabilities())
    }
}

impl Venue for VenueRuntime {
    fn id(&self) -> &VenueId {
        forward!(self, venue => venue.id())
    }

    fn attach_order_journal(&self, journal: Arc<OrderJournal>) {
        forward!(self, venue => venue.attach_order_journal(journal))
    }

    fn attach_gate(&self, gate: Arc<OperationGate>) {
        forward!(self, venue => venue.attach_gate(gate))
    }

    fn position_account(&self) -> Option<&dyn PositionAccountPort> {
        forward!(self, venue => venue.position_account())
    }

    fn inventory(&self) -> Option<&dyn InventoryPort> {
        forward!(self, venue => venue.inventory())
    }

    fn settlement(&self) -> &dyn SettlementPort {
        forward!(self, venue => venue.settlement())
    }

    fn funding(&self) -> Option<&dyn FundingPort> {
        forward!(self, venue => venue.funding())
    }
}

// =============================================================================
// VenueFactory
// =============================================================================

/// Everything built for the selected venue.
pub struct VenueParts {
    pub venue: Arc<VenueRuntime>,
    /// The venue's live trade feed.
    pub market_data: Arc<dyn TradeFeedPort>,
    /// The venue's chart history, for its technical analysis.
    pub ohlcv: Arc<dyn OhlcvPort>,
    /// The credential identity the venue authenticates with (ADR-0056 §4);
    /// `None` when it uses no credentials.
    pub credential: Option<Exchange>,
    /// Where an older unfinished funding saga is recovered when the venue has
    /// no funding surface; `None` leaves it blocked (see
    /// [`funding_recovery_route`]).
    pub funding_recovery: Option<Arc<VenueRuntime>>,
}

/// Builds the selected venue. The only place that names a concrete adapter.
pub struct VenueFactory;

impl VenueFactory {
    /// Build from `config.venue`. Fails closed: an explicit selection that
    /// cannot be honoured is a startup error, never another venue.
    pub fn build(config: &Config) -> DaemonResult<VenueParts> {
        let credential = usdm_credential(config);
        let mut parts = match config.venue {
            VenueSelection::Unset => match credential {
                Some(credential) => build_usdm(config, credential),
                None => {
                    let has_credentials =
                        config.binance.api_key.is_some() && config.binance.api_secret.is_some();
                    if has_credentials && !config.binance.use_testnet {
                        tracing::error!(
                            "Binance credentials present but neither ROBSON_BINANCE_USE_TESTNET=true \
                             nor ROBSON_ENV=production is set. Refusing to connect. \
                             Falling back to StubExchange."
                        );
                    } else {
                        info!("Exchange: Stub (no Binance credentials)");
                    }
                    build_stub(usdm_trade_feed(config))
                },
            },
            VenueSelection::BinanceUsdm => match credential {
                Some(credential) => build_usdm(config, credential),
                None => {
                    return Err(DaemonError::Config(
                        "ROBSON_VENUE=binance_usdm requires Binance credentials and either \
                         ROBSON_BINANCE_USE_TESTNET=true or ROBSON_ENV=production. \
                         Refusing to start on any other venue."
                            .to_string(),
                    ));
                },
            },
            VenueSelection::BinanceSpot => {
                return Err(DaemonError::Config(
                    "ROBSON_VENUE=binance_spot starts only through VenueFactory::spot_selection, \
                     as a non-trading daemon. Refusing to start on any other venue."
                        .to_string(),
                ));
            },
            VenueSelection::Stub => {
                if config.environment == Environment::Production {
                    return Err(DaemonError::Config(
                        "ROBSON_VENUE=stub is not allowed with ROBSON_ENV=production".to_string(),
                    ));
                }
                info!("Exchange: Stub (ROBSON_VENUE=stub)");
                build_stub(Arc::new(StubTradeFeed::new()))
            },
        };
        parts.funding_recovery = funding_recovery_route(parts.venue.as_ref(), config);
        Ok(parts)
    }
}

/// The runtime stub. No funding surface: see the module docs.
fn stub_venue() -> VenueRuntime {
    VenueRuntime::Stub(Box::new(StubExchange::new(dec!(95000)).without_funding()))
}

/// The credential identity USDⓈ-M may run on: credentials plus an environment
/// marker. `ROBSON_BINANCE_USE_TESTNET` wins, as it always has; without it
/// only `ROBSON_ENV=production` connects.
fn usdm_credential(config: &Config) -> Option<Exchange> {
    let has_credentials = config.binance.api_key.is_some() && config.binance.api_secret.is_some();
    if !has_credentials {
        None
    } else if config.binance.use_testnet {
        Some(Exchange::BinanceTestnet)
    } else if config.environment == Environment::Production {
        Some(Exchange::Binance)
    } else {
        None
    }
}

fn usdm_client(config: &Config, credential: Exchange) -> Option<Arc<BinanceRestClient>> {
    let api_key = config.binance.api_key.clone()?;
    let api_secret = config.binance.api_secret.clone()?;
    #[cfg(feature = "crash-points")]
    if let Ok(base_url) = std::env::var(robson_exec::crash_points::VENUE_URL_ENV) {
        return Some(Arc::new(BinanceRestClient::with_harness_base_url(
            base_url, api_key, api_secret,
        )));
    }
    Some(Arc::new(match credential {
        Exchange::Binance => BinanceRestClient::new(api_key, api_secret),
        Exchange::BinanceTestnet => BinanceRestClient::testnet(api_key, api_secret),
    }))
}

fn usdm_trade_feed(config: &Config) -> Arc<dyn TradeFeedPort> {
    Arc::new(BinanceUsdmTradeFeed::new(
        config.binance.use_testnet,
        config.market_data.ws_endpoints.clone(),
    ))
}

fn build_usdm(config: &Config, credential: Exchange) -> VenueParts {
    match credential {
        Exchange::Binance => info!("Exchange: Binance (production)"),
        Exchange::BinanceTestnet => info!("Exchange: Binance (testnet)"),
    }
    let client = usdm_client(config, credential)
        .expect("usdm_credential only returns an identity when credentials are present");
    VenueParts {
        venue: Arc::new(VenueRuntime::Usdm(BinanceExchangeAdapter::new(Arc::clone(&client)))),
        market_data: usdm_trade_feed(config),
        ohlcv: Arc::new(BinanceOhlcvAdapter::new(client)),
        credential: Some(credential),
        funding_recovery: None,
    }
}

/// The stub venue. Unset `ROBSON_VENUE` keeps the historical no-credentials
/// mode, the stub over the real public feed; explicit `stub` is fully in
/// memory.
fn build_stub(market_data: Arc<dyn TradeFeedPort>) -> VenueParts {
    VenueParts {
        venue: Arc::new(stub_venue()),
        market_data,
        ohlcv: Arc::new(StubOhlcv::default()),
        credential: None,
        funding_recovery: None,
    }
}

/// The daemon of `ROBSON_VENUE=binance_spot` (ADR-0056 step 8m-6): Binance
/// Spot on a balance account, a non-trading start whose gate refuses every
/// venue mutation. Trading Spot is 8o's.
#[cfg(feature = "postgres")]
pub type SpotDaemon = crate::Daemon<BinanceSpotAdapter, robson_store::MemoryStore>;

#[cfg(feature = "postgres")]
impl VenueFactory {
    /// Build the non-trading Spot daemon of `ROBSON_VENUE=binance_spot` on
    /// `pool` (8m-6; PS PLAN-r4 §11). The one place a production Spot venue
    /// is built, in one body: the client is closed by the adapter's
    /// non-trading constructor before anything else wraps it, the chart
    /// history and the daemon take that same client, and nothing returns it.
    /// An identity that is not Binance mainnet production is refused.
    ///
    /// C-1b §1.2, §2: the daemon gets the cutover certificate's production
    /// evidence builder. Here only C6's credential recipe is captured; the
    /// USD-M read client is built inside the builder, which a start calls
    /// only in cutover mode, so no other start has one.
    pub fn spot_selection(config: Config, pool: Arc<sqlx::PgPool>) -> DaemonResult<SpotDaemon> {
        if config.venue != VenueSelection::BinanceSpot {
            return Err(DaemonError::Config(
                "VenueFactory::spot_selection needs ROBSON_VENUE=binance_spot".to_string(),
            ));
        }
        let client = spot_client(&config)?;
        let recipe = UsdmRecipe::of(&config)?;
        let venue = Arc::new(BinanceSpotAdapter::non_trading(Arc::clone(&client))?);
        let ohlcv = Arc::new(BinanceSpotOhlcv::new(Arc::clone(&client))?);
        let feed = Arc::new(BinanceSpotTradeFeed::new());
        info!("Exchange: Binance Spot (non-trading)");
        let evidence: crate::daemon::CutoverEvidenceBuilder =
            Arc::new(move |reads, _epoch, accounting, symbol| {
                let observer: Arc<dyn crate::cutover_evidence::UsdmReadObserver> =
                    recipe.observer();
                Arc::new(crate::cutover_evidence::SpotCutoverEvidence::new(
                    reads,
                    accounting,
                    symbol,
                    Some(observer),
                ))
            });
        crate::Daemon::non_trading_spot(
            config,
            venue,
            feed,
            ohlcv,
            None,
            pool,
            client,
            Some(evidence),
        )
    }
}

/// C6's USD-M read observer as [`VenueFactory::spot_selection`] captures it
/// (C-1b §1.2, 8m Q1): the configured key and secret and the endpoint
/// choice, mainnet as the Spot client's (a `crash-points` build may name the
/// harness venue, as `usdm_client` does). No client exists until
/// [`Self::observer`], which only the cutover-mode evidence builder calls.
/// That client is never closed (it sends only C6's signed GETs) and goes
/// nowhere else.
#[cfg(feature = "postgres")]
struct UsdmRecipe {
    api_key: String,
    api_secret: String,
    #[cfg(feature = "crash-points")]
    harness: Option<String>,
}

#[cfg(feature = "postgres")]
impl UsdmRecipe {
    fn of(config: &Config) -> DaemonResult<Self> {
        let (Some(api_key), Some(api_secret)) =
            (config.binance.api_key.clone(), config.binance.api_secret.clone())
        else {
            return Err(DaemonError::Config(
                "ROBSON_VENUE=binance_spot requires Binance credentials. Refusing to start on any \
                 other venue."
                    .to_string(),
            ));
        };
        Ok(Self {
            api_key,
            api_secret,
            #[cfg(feature = "crash-points")]
            harness: std::env::var(robson_exec::crash_points::VENUE_URL_ENV).ok(),
        })
    }

    /// C6's USD-M client, on the configured key.
    fn observer(&self) -> Arc<BinanceRestClient> {
        let (api_key, api_secret) = (self.api_key.clone(), self.api_secret.clone());
        #[cfg(feature = "crash-points")]
        if let Some(base_url) = &self.harness {
            #[cfg(test)]
            observers::built_on(base_url);
            return Arc::new(BinanceRestClient::with_harness_base_url(
                base_url.clone(),
                api_key,
                api_secret,
            ));
        }
        Arc::new(BinanceRestClient::new(api_key, api_secret))
    }
}

/// Test witnesses of the sealed selection (C-1b T4, T5): how many USD-M
/// observers were built on each harness venue, and the one lock under which a
/// test names a harness venue for the factory.
#[cfg(all(test, feature = "crash-points"))]
pub(crate) mod observers {
    use std::{
        collections::BTreeMap,
        sync::{Mutex, MutexGuard},
    };

    static BUILT: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());
    static HARNESS: Mutex<()> = Mutex::new(());

    pub(super) fn built_on(base_url: &str) {
        *BUILT
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(base_url.into())
            .or_default() += 1;
    }

    /// The observers built on the harness venue at `base_url` so far.
    pub(crate) fn built(base_url: &str) -> usize {
        BUILT
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(base_url)
            .copied()
            .unwrap_or(0)
    }

    /// Held by every test that reads or sets the harness venue variable.
    pub(crate) fn harness() -> MutexGuard<'static, ()> {
        HARNESS.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// `build` with the factory's harness venue set to `base_url`, unset
    /// again before the lock is released.
    pub(crate) fn with_harness<T>(base_url: &str, build: impl FnOnce() -> T) -> T {
        let _held = harness();
        std::env::set_var(robson_exec::crash_points::VENUE_URL_ENV, base_url);
        let built = build();
        std::env::remove_var(robson_exec::crash_points::VENUE_URL_ENV);
        built
    }
}

/// The Spot client of [`VenueFactory::spot_selection`]: Binance mainnet in
/// production only (the Spot adapter refuses a testnet client; step 8 has no
/// Spot testnet). A `crash-points` build, which never runs in production,
/// may instead name a loopback harness venue.
#[cfg(feature = "postgres")]
fn spot_client(config: &Config) -> DaemonResult<Arc<BinanceRestClient>> {
    let refused = |rule: &str| {
        DaemonError::Config(format!(
            "ROBSON_VENUE=binance_spot requires {rule}. Refusing to start on any other venue."
        ))
    };
    let (Some(api_key), Some(api_secret)) =
        (config.binance.api_key.clone(), config.binance.api_secret.clone())
    else {
        return Err(refused("Binance credentials"));
    };
    #[cfg(feature = "crash-points")]
    if let Ok(base_url) = std::env::var(robson_exec::crash_points::VENUE_URL_ENV) {
        if config.environment == Environment::Production {
            return Err(refused("no harness venue in production"));
        }
        return Ok(Arc::new(BinanceRestClient::with_harness_base_url(
            base_url, api_key, api_secret,
        )));
    }
    if config.binance.use_testnet {
        return Err(refused("mainnet: the Spot testnet is not supported"));
    }
    if config.environment != Environment::Production {
        return Err(refused("ROBSON_ENV=production"));
    }
    Ok(Arc::new(BinanceRestClient::new(api_key, api_secret)))
}

/// Where an older unfinished funding saga is recovered when `venue` has no
/// funding surface (ADR-0056 §3).
///
/// Sagas do not persist their route yet, so the route is implied:
/// `binance:usdm` is the only funding route that has ever existed, on the
/// credentials this process is configured with. `None` when `venue` has its own
/// funding surface, and when those credentials are missing, in which case the
/// saga stays visibly blocked with its liabilities retained. Building the
/// route sends nothing to the venue.
pub(crate) fn funding_recovery_route<V: Venue + ?Sized>(
    venue: &V,
    config: &Config,
) -> Option<Arc<VenueRuntime>> {
    if venue.capabilities().account_kind == robson_exec::venue::AccountKind::BalanceAccount {
        return None;
    }
    if venue.funding().is_some() {
        return None;
    }
    let client = usdm_client(config, usdm_credential(config)?)?;
    Some(Arc::new(VenueRuntime::Usdm(BinanceExchangeAdapter::new(client))))
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use robson_connectors::binance::usdm::{
        MAINNET_MARKET_WS_ENDPOINT, TESTNET_MARKET_WS_ENDPOINT,
    };
    use robson_exec::venue::{capability_mismatches, AccountKind, MarketKind};

    use super::*;

    fn config(
        venue: VenueSelection,
        credentials: bool,
        use_testnet: bool,
        environment: Environment,
    ) -> Config {
        let mut config = Config::test();
        config.venue = venue;
        config.binance.use_testnet = use_testnet;
        config.environment = environment;
        if credentials {
            config.binance.api_key = Some("key-fixture".to_string());
            config.binance.api_secret = Some("secret-fixture".to_string());
        }
        config
    }

    fn built(config: &Config) -> VenueParts {
        match VenueFactory::build(config) {
            Ok(parts) => parts,
            Err(error) => panic!("expected a venue: {error}"),
        }
    }

    fn refused(config: &Config) -> String {
        match VenueFactory::build(config) {
            Ok(parts) => panic!("expected a startup error, built {}", parts.venue.id()),
            Err(error) => error.to_string(),
        }
    }

    /// The table `main.rs` applied before `ROBSON_VENUE` existed: venue,
    /// credential identity and feed endpoints for every combination.
    #[test]
    fn unset_matches_the_historical_selection() {
        use Environment::{Development, Production};
        let cases = [
            // credentials + testnet marker: testnet, whatever the environment
            (true, true, Production, "binance:usdm", Some(Exchange::BinanceTestnet)),
            (true, true, Development, "binance:usdm", Some(Exchange::BinanceTestnet)),
            // credentials + production
            (true, false, Production, "binance:usdm", Some(Exchange::Binance)),
            // credentials in neither environment: refused, falls back to stub
            (true, false, Development, "stub", None),
            // no credentials: stub, in production as well
            (false, false, Production, "stub", None),
            (false, false, Development, "stub", None),
            (false, true, Development, "stub", None),
        ];
        for (credentials, use_testnet, environment, venue, credential) in cases {
            let parts =
                built(&config(VenueSelection::Unset, credentials, use_testnet, environment));
            let case = format!("{credentials} {use_testnet} {environment:?}");
            assert_eq!(parts.venue.id().as_str(), venue, "{case}");
            assert_eq!(parts.credential, credential, "{case}");
            // The stub fallback keeps the real public feed.
            let endpoint = if use_testnet {
                TESTNET_MARKET_WS_ENDPOINT
            } else {
                MAINNET_MARKET_WS_ENDPOINT
            };
            assert_eq!(parts.market_data.endpoints(), [endpoint], "{case}");
            assert!(parts.funding_recovery.is_none(), "{case}");
        }
    }

    #[test]
    fn configured_stream_bases_reach_the_feed() {
        let endpoints = vec!["wss://primary.example/market".to_string()];
        for credentials in [true, false] {
            let mut config =
                config(VenueSelection::Unset, credentials, false, Environment::Production);
            config.market_data.ws_endpoints = endpoints.clone();
            assert_eq!(built(&config).market_data.endpoints(), endpoints.as_slice());
        }
    }

    #[test]
    fn explicit_binance_usdm_runs_only_on_binance_usdm() {
        let testnet =
            built(&config(VenueSelection::BinanceUsdm, true, true, Environment::Development));
        assert_eq!(testnet.venue.id().as_str(), "binance:usdm");
        assert_eq!(testnet.credential, Some(Exchange::BinanceTestnet));

        let production =
            built(&config(VenueSelection::BinanceUsdm, true, false, Environment::Production));
        assert_eq!(production.venue.id().as_str(), "binance:usdm");
        assert_eq!(production.credential, Some(Exchange::Binance));

        // Where unset falls back to the stub, the explicit selection refuses.
        for (credentials, environment) in [
            (false, Environment::Production),
            (true, Environment::Development),
        ] {
            let error =
                refused(&config(VenueSelection::BinanceUsdm, credentials, false, environment));
            assert!(error.contains("ROBSON_VENUE=binance_usdm"), "{error}");
        }
    }

    #[test]
    fn explicit_stub_is_in_memory_and_never_production() {
        // Credentials present: the explicit selection still ignores them.
        let parts = built(&config(VenueSelection::Stub, true, false, Environment::Development));
        assert_eq!(parts.venue.id().as_str(), "stub");
        assert_eq!(parts.credential, None);
        assert_eq!(parts.market_data.endpoints(), [robson_exec::stub::STUB_FEED_ENDPOINT]);

        let error = refused(&config(VenueSelection::Stub, false, false, Environment::Production));
        assert!(error.contains("ROBSON_VENUE=stub"), "{error}");
    }

    /// ADR-0056 step 8m-6: `binance_spot` is built only by the sealed
    /// [`VenueFactory::spot_selection`], as a non-trading daemon. The generic
    /// factory refuses it, and no selection it takes, with any credentials in
    /// any environment, builds a spot venue or route, a one-attempt venue, or a
    /// feed on any base but USD-M's and the stub's. Every case is built or
    /// refused exactly as the factory's rules say, so no regression hides as a
    /// skipped case. The connector side checks that nothing else outside it
    /// names the spot module (`inertness_tests.rs`).
    #[test]
    fn only_the_sealed_constructor_builds_a_spot_venue() {
        use Environment::{Development, Production, Test};
        for selection in [
            VenueSelection::Unset,
            VenueSelection::BinanceUsdm,
            VenueSelection::Stub,
            VenueSelection::BinanceSpot,
        ] {
            // A new selection fails to compile here, so this test is revisited.
            match selection {
                VenueSelection::Unset
                | VenueSelection::BinanceUsdm
                | VenueSelection::Stub
                | VenueSelection::BinanceSpot => {},
            }
            let mut built = 0;
            for credentials in [false, true] {
                for use_testnet in [false, true] {
                    for environment in [Test, Development, Production] {
                        let config = config(selection, credentials, use_testnet, environment);
                        let case =
                            format!("{selection:?} {credentials} {use_testnet} {environment:?}");
                        // The factory's rules: unset always builds (falling back
                        // to the stub); binance_usdm only with credentials and
                        // a testnet or production marker; stub anywhere but
                        // production.
                        let expected = match selection {
                            VenueSelection::Unset => true,
                            VenueSelection::BinanceUsdm => {
                                credentials && (use_testnet || environment == Production)
                            },
                            VenueSelection::Stub => environment != Production,
                            VenueSelection::BinanceSpot => false,
                        };
                        let parts = match (VenueFactory::build(&config), expected) {
                            (Ok(parts), true) => parts,
                            (Err(_), false) => continue,
                            (Ok(parts), false) => {
                                panic!("{case}: built {} where it must refuse", parts.venue.id())
                            },
                            (Err(error), true) => panic!("{case}: refused: {error}"),
                        };
                        built += 1;
                        for venue in std::iter::once(&parts.venue).chain(&parts.funding_recovery) {
                            assert_ne!(venue.id().as_str(), "binance:spot", "{case}");
                            let capabilities = venue.capabilities();
                            assert_ne!(capabilities.market_kind, MarketKind::Spot, "{case}");
                            assert_ne!(
                                capabilities.account_kind,
                                AccountKind::BalanceAccount,
                                "{case}"
                            );
                            assert!(venue.inventory().is_none(), "{case}");
                            assert!(!capabilities.one_attempt_per_client_id, "{case}");
                        }
                        for endpoint in parts.market_data.endpoints() {
                            assert!(
                                [
                                    MAINNET_MARKET_WS_ENDPOINT,
                                    TESTNET_MARKET_WS_ENDPOINT,
                                    robson_exec::stub::STUB_FEED_ENDPOINT,
                                ]
                                .contains(&endpoint.as_str()),
                                "{case}: a feed on {endpoint}"
                            );
                        }
                    }
                }
            }
            // Not vacuous: every generic selection builds a venue somewhere;
            // Spot never does here.
            if selection == VenueSelection::BinanceSpot {
                assert_eq!(built, 0);
                let error = refused(&config(selection, true, false, Production));
                assert!(error.contains("VenueFactory::spot_selection"), "{error}");
            } else {
                assert!(built > 0, "{selection:?} built nothing");
            }
        }
    }

    /// A pool that is never connected: construction must not need one.
    #[cfg(feature = "postgres")]
    fn unconnected() -> Arc<sqlx::PgPool> {
        Arc::new(
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgres://robson@127.0.0.1:9/none")
                .unwrap(),
        )
    }

    #[cfg(feature = "postgres")]
    fn spot_config(credentials: bool, use_testnet: bool, environment: Environment) -> Config {
        let mut config = config(VenueSelection::BinanceSpot, credentials, use_testnet, environment);
        config.projection.tenant_id = Some(uuid::Uuid::from_u128(0x5b07));
        config
    }

    /// ADR-0056 step 8m-6: only Binance mainnet in production builds the
    /// Spot daemon, and what it builds is the non-trading one: `binance:spot`
    /// on a balance account with every venue mutation refused.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn the_production_identity_is_mainnet_production_only() {
        use Environment::{Development, Production, Test};
        // No harness venue named meanwhile (C-1b's daemon tests name one).
        #[cfg(feature = "crash-points")]
        let _harness = observers::harness();
        for (credentials, use_testnet, environment) in [
            (false, false, Production),
            (true, true, Production),
            (true, false, Development),
            (true, false, Test),
        ] {
            let case = format!("{credentials} {use_testnet} {environment:?}");
            let built = VenueFactory::spot_selection(
                spot_config(credentials, use_testnet, environment),
                unconnected(),
            );
            match built {
                Err(DaemonError::Config(reason)) => {
                    assert!(
                        reason.contains("ROBSON_VENUE=binance_spot requires"),
                        "{case}: {reason}"
                    )
                },
                Err(other) => panic!("{case}: {other}"),
                Ok(_) => panic!("{case}: built a Spot daemon"),
            }
        }
        let daemon =
            VenueFactory::spot_selection(spot_config(true, false, Production), unconnected())
                .expect("mainnet production builds the non-trading daemon");
        assert_eq!(
            daemon.order_journal_for_test().gate().read_only(),
            Some(robson_exec::gate::ReadOnlyReason::NonTrading)
        );
    }

    /// Only `ROBSON_VENUE=binance_spot` reaches the sealed constructor.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn the_sealed_constructor_refuses_any_other_selection() {
        for selection in [
            VenueSelection::Unset,
            VenueSelection::BinanceUsdm,
            VenueSelection::Stub,
        ] {
            let mut config = spot_config(true, false, Environment::Production);
            config.venue = selection;
            let refused = VenueFactory::spot_selection(config, unconnected());
            assert!(
                matches!(&refused, Err(DaemonError::Config(r)) if r.contains("needs ROBSON_VENUE=binance_spot")),
                "{selection:?}"
            );
        }
    }

    #[test]
    fn every_factory_stub_has_no_funding_surface() {
        for (selection, credentials) in [
            (VenueSelection::Stub, false),
            (VenueSelection::Stub, true),
            (VenueSelection::Unset, false),
            // Credentials refused by the environment markers: the same stub.
            (VenueSelection::Unset, true),
        ] {
            let venue =
                built(&config(selection, credentials, false, Environment::Development)).venue;
            assert_eq!(venue.id().as_str(), "stub");
            assert!(venue.funding().is_none(), "{selection:?} {credentials}");
            assert!(!venue.capabilities().has_funding, "{selection:?} {credentials}");
            assert!(capability_mismatches(venue.as_ref()).is_empty());
        }
    }

    #[tokio::test]
    async fn the_runtime_forwards_to_the_venue_it_holds() {
        let symbol = Symbol::from_pair("BTCUSDT").unwrap();
        let stub = StubExchange::new(dec!(95000));
        // The port's default says rules are unavailable, so a missing forward
        // would surface here.
        stub.set_trading_rules(
            SymbolTradingRules::new(
                symbol.clone(),
                dec!(0.01),
                dec!(0),
                dec!(0.001),
                dec!(0.001),
                dec!(1000),
                dec!(0),
                2,
                3,
            )
            .unwrap(),
        );
        stub.set_rules_refresh_due(true);
        let runtime = VenueRuntime::Stub(Box::new(stub));
        assert_eq!(runtime.id().as_str(), "stub");
        assert_eq!(runtime.price(&symbol).await.unwrap().as_decimal(), dec!(95000));
        assert!(runtime.trading_rules(&symbol).await.is_ok());
        assert!(runtime.trading_rules_preview(&symbol).await.is_ok());
        // ADR-0056 §5: each default differs from what the stub answers here.
        assert!(runtime.last_validated_rules(&symbol).is_some());
        assert!(runtime.rules_refresh_due(&symbol));
        assert!(runtime.refresh_trading_rules(&symbol).await.is_ok());
        let VenueRuntime::Stub(held) = &runtime else {
            panic!("the runtime holds the stub");
        };
        assert_eq!(held.rules_refresh_call_count(), 1);
        held.set_fresh_rules_unavailable(true);
        assert!(runtime.trading_rules_fresh(&symbol).await.is_err());
        assert!(capability_mismatches(&runtime).is_empty());

        let without_funding =
            VenueRuntime::Stub(Box::new(StubExchange::new(dec!(95000)).without_funding()));
        assert!(without_funding.funding().is_none());
        assert!(!without_funding.capabilities().has_funding);
        assert!(capability_mismatches(&without_funding).is_empty());

        let usdm = built(&config(VenueSelection::BinanceUsdm, true, true, Environment::Test)).venue;
        assert_eq!(usdm.id().as_str(), VenueId::BINANCE_USDM);
        assert!(usdm.funding().is_some());
        assert!(capability_mismatches(usdm.as_ref()).is_empty());
    }

    #[test]
    fn balance_recovery_constructor_refuses_before_usable_surfaces_or_credentials() {
        use crate::capability::worker_venue::WorkerVenue;
        let config = config(VenueSelection::Unset, true, false, Environment::Production);
        for funding in [false, true] {
            let balance = WorkerVenue::new(AccountKind::BalanceAccount, funding);
            assert!(funding_recovery_route(&balance, &config).is_none());
            assert_eq!(balance.funding_accesses(), 0);
            assert_eq!(balance.requests(), 0);
            let position = WorkerVenue::new(AccountKind::PositionAccount, funding);
            let route = funding_recovery_route(&position, &config);
            assert_eq!(route.is_some(), !funding);
            if let Some(route) = route {
                assert_eq!(route.id().as_str(), VenueId::BINANCE_USDM);
            }
            assert_eq!(position.requests(), 0);
        }
    }

    #[test]
    fn funding_recovery_route_is_the_implied_usdm_route_when_credentials_allow() {
        let no_funding = stub_venue();

        // A venue with funding recovers its own sagas.
        let usdm_config = config(VenueSelection::Unset, true, false, Environment::Production);
        let funded = VenueRuntime::Stub(Box::new(StubExchange::new(dec!(95000))));
        assert!(funding_recovery_route(&funded, &usdm_config).is_none());

        for use_testnet in [false, true] {
            let config = config(VenueSelection::Unset, true, use_testnet, Environment::Production);
            let route = funding_recovery_route(&no_funding, &config).expect("route");
            assert_eq!(route.id().as_str(), VenueId::BINANCE_USDM);
            assert!(route.funding().is_some());
        }

        // Original credentials missing or refused: no route, blocked.
        for (credentials, environment) in [
            (false, Environment::Production),
            (true, Environment::Development),
        ] {
            let config = config(VenueSelection::Unset, credentials, false, environment);
            assert!(funding_recovery_route(&no_funding, &config).is_none());
        }
    }
}
