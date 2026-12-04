//! C-7 (ADR-0056 step 8m-7's rehearsal, C7-DESIGN-r2 §1.3): the loopback venue
//! of the December → B → January rehearsal through the real `robsond` binary.
//!
//! One request per connection. Before each daemon process the test opens a
//! **process window** with [`SpotRehearsalVenue::begin`] (its tag, its phase
//! and its wall offset) and closes it with [`SpotRehearsalVenue::end`] after
//! the exit; every request is recorded with the window it arrived in. A
//! request answers 200 only when it is a GET, inside an open window, on a
//! route of that window's phase and, when signed, with the fixture key and a
//! valid HMAC-SHA256 signature; a kline only for its own `startTime`, a
//! multiple of 60 000. Everything else is rejected: 400, counted.
//!
//! - [`Phase::Certificate`]: TIME, the clean ACCOUNT, both open-order reads,
//!   the rules, the commission and C6's three USD-M reads (C-1b's read set);
//! - [`Phase::Ordinary`]: TIME and klines only (C-3a T4).
//!
//! TIME answers `serverTime` = the real wall plus the window's offset. A second
//! listener serves the JWKS fixture it is given at `/jwks` only.

use std::{
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

/// The daemon harness's Binance key and secret (`daemon_process.rs`).
pub const API_KEY: &str = "fixture-key";
pub const API_SECRET: &str = "fixture-secret";

const TIME: &str = "/api/v3/time";
const KLINES: &str = "/api/v3/klines";
const COMMISSION: &str = "/api/v3/account/commission";

/// Binance's documented rules of the one operated pair (robson-connectors'
/// decode test data).
const EXCHANGE_INFO: &str =
    include_str!("../../robson-connectors/src/binance/spot/testdata/exchange_info_btcusdt.json");
/// C-1b's clean ACCOUNT body (`reads_tests.rs`), its UID and quote replaced.
const ACCOUNT: &str = r#"{"makerCommission":15,"takerCommission":15,"buyerCommission":0,"sellerCommission":0,"commissionRates":{"maker":"0.00150000","taker":"0.00150000","buyer":"0.00000000","seller":"0.00000000"},"canTrade":true,"canWithdraw":false,"canDeposit":true,"brokered":false,"requireSelfTradePrevention":false,"preventSor":false,"updateTime":123456789,"accountType":"SPOT","balances":[{"asset":"BTC","free":"0.00000000","locked":"0.00000000"},{"asset":"USDT","free":"1800.00000000","locked":"5.12000000"}],"permissions":["SPOT"],"uid":354937868}"#;
/// C-1b's commission body (`reads_tests.rs`).
const COMMISSION_BODY: &str = r#"{"symbol":"BTCUSDT","standardCommission":{"maker":"0.001","taker":"0.001","buyer":"0","seller":"0"},"specialCommission":{"maker":"0","taker":"0","buyer":"0","seller":"0"},"taxCommission":{"maker":"0","taker":"0","buyer":"0","seller":"0"},"discount":{"enabledForAccount":false,"enabledForSymbol":false,"discountAsset":"BNB","discount":"0.25"}}"#;
/// The boundary mark's close.
pub const MARK_CLOSE: &str = "97000.5";

/// What a process may read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The cutover-mode process that certifies (P1): the certificate's reads.
    Certificate,
    /// Every process after certification: TIME and klines only.
    Ordinary,
}

/// The routes the venue knows; `Other` is every other path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Time,
    Account,
    OpenOrders,
    OpenOrderLists,
    ExchangeInfo,
    Commission,
    UsdmPositions,
    UsdmOpenOrders,
    UsdmOpenAlgoOrders,
    Klines,
    Other,
}

impl Route {
    const KNOWN: [Route; 10] = [
        Route::Time,
        Route::Account,
        Route::OpenOrders,
        Route::OpenOrderLists,
        Route::ExchangeInfo,
        Route::Commission,
        Route::UsdmPositions,
        Route::UsdmOpenOrders,
        Route::UsdmOpenAlgoOrders,
        Route::Klines,
    ];

    /// The route's path (`Other` has none).
    pub fn path(self) -> &'static str {
        match self {
            Route::Time => TIME,
            Route::Account => "/api/v3/account",
            Route::OpenOrders => "/api/v3/openOrders",
            Route::OpenOrderLists => "/api/v3/openOrderList",
            Route::ExchangeInfo => "/api/v3/exchangeInfo",
            Route::Commission => COMMISSION,
            Route::UsdmPositions => "/fapi/v2/positionRisk",
            Route::UsdmOpenOrders => "/fapi/v1/openOrders",
            Route::UsdmOpenAlgoOrders => "/fapi/v1/openAlgoOrders",
            Route::Klines => KLINES,
            Route::Other => "",
        }
    }

    /// The route of `path`.
    pub fn of(path: &str) -> Route {
        Route::KNOWN
            .into_iter()
            .find(|route| route.path() == path)
            .unwrap_or(Route::Other)
    }

    /// Whether the route is signed (key and HMAC-SHA256).
    pub fn signed(self) -> bool {
        !matches!(self, Route::Time | Route::ExchangeInfo | Route::Klines | Route::Other)
    }

    /// C6's three USD-M reads.
    pub fn usdm(self) -> bool {
        matches!(self, Route::UsdmPositions | Route::UsdmOpenOrders | Route::UsdmOpenAlgoOrders)
    }
}

impl Phase {
    /// Whether the phase answers `route`.
    pub fn serves(self, route: Route) -> bool {
        match self {
            Phase::Certificate => !matches!(route, Route::Klines | Route::Other),
            Phase::Ordinary => matches!(route, Route::Time | Route::Klines),
        }
    }
}

/// One request as the venue read it and answered it.
#[derive(Debug, Clone)]
pub struct Record {
    /// The process window it arrived in; `None` outside every window.
    pub tag: Option<String>,
    pub method: String,
    pub path: String,
    pub route: Route,
    pub query: String,
    /// For a signed route: whether it carried the key and a valid signature.
    pub signature: Option<bool>,
    pub status: u16,
    /// When it was read (real time).
    pub at: Instant,
}

impl Record {
    /// The query's `startTime`, if any.
    pub fn start_time(&self) -> Option<i64> {
        self.query
            .split('&')
            .find_map(|field| field.strip_prefix("startTime=")?.parse().ok())
    }
}

/// The ACCOUNT the venue holds: its UID and its quote (USDT) free total, BTC 0.
#[derive(Debug, Clone)]
pub struct Account {
    pub uid: String,
    pub quote: String,
}

struct Window {
    tag: String,
    phase: Phase,
    offset_ms: i64,
}

#[derive(Default)]
struct State {
    window: Option<Window>,
    records: Vec<Record>,
    /// Requests read whose answer could not be written, by window.
    unserved: Vec<Option<String>>,
    /// The JWKS listener's requests: path and status.
    jwks: Vec<(String, u16)>,
}

/// The rehearsal's loopback venue and JWKS listener.
pub struct SpotRehearsalVenue {
    url: String,
    jwks_url: String,
    state: Arc<Mutex<State>>,
    tasks: Vec<JoinHandle<()>>,
}

impl SpotRehearsalVenue {
    /// Bind both listeners on 127.0.0.1: the venue holding `account`, and
    /// the JWKS listener serving `jwks` at `/jwks`.
    pub async fn start(account: &Account, jwks: String) -> Result<Self> {
        let mut body: serde_json::Value = serde_json::from_str(ACCOUNT)?;
        body["uid"] = serde_json::Value::from(account.uid.parse::<u64>().context("a numeric UID")?);
        body["balances"][1]["free"] = account.quote.clone().into();
        body["balances"][1]["locked"] = "0.00000000".into();
        let account = Arc::new(body.to_string());
        let venue = TcpListener::bind(("127.0.0.1", 0)).await.context("bind the venue")?;
        let keys = TcpListener::bind(("127.0.0.1", 0)).await.context("bind the JWKS listener")?;
        let url = format!("http://{}", venue.local_addr()?);
        let jwks_url = format!("http://{}/jwks", keys.local_addr()?);
        let state: Arc<Mutex<State>> = Arc::default();
        let (shared, held) = (Arc::clone(&state), Arc::clone(&state));
        let jwks = Arc::new(jwks);
        let serving = tokio::spawn(async move {
            while let Ok((socket, _)) = venue.accept().await {
                tokio::spawn(exchange(socket, Arc::clone(&shared), Arc::clone(&account)));
            }
        });
        let keyring = tokio::spawn(async move {
            while let Ok((socket, _)) = keys.accept().await {
                tokio::spawn(jwks_exchange(socket, Arc::clone(&held), Arc::clone(&jwks)));
            }
        });
        Ok(Self {
            url,
            jwks_url,
            state,
            tasks: vec![serving, keyring],
        })
    }

    /// The venue's base URL (`ROBSON_HARNESS_VENUE_URL`).
    pub fn url(&self) -> String {
        self.url.clone()
    }

    /// The JWKS URL (`ROBSON_HARNESS_JWKS_URL`).
    pub fn jwks_url(&self) -> String {
        self.jwks_url.clone()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Open `tag`'s window. Panics when another is open.
    pub fn begin(&self, tag: &str, phase: Phase, offset_ms: i64) {
        let mut state = self.state();
        if let Some(open) = &state.window {
            panic!("window {} still open when {tag} begins", open.tag);
        }
        state.window = Some(Window { tag: tag.to_string(), phase, offset_ms });
    }

    /// Close `tag`'s window. Panics when it is not the open one.
    pub fn end(&self, tag: &str) {
        let mut state = self.state();
        match state.window.take() {
            Some(open) if open.tag == tag => {},
            other => panic!("ending {tag}, open: {:?}", other.map(|w| w.tag)),
        }
    }

    /// Every request recorded in `tag`'s window, in order.
    pub fn records(&self, tag: &str) -> Vec<Record> {
        let state = self.state();
        state
            .records
            .iter()
            .filter(|r| r.tag.as_deref() == Some(tag))
            .cloned()
            .collect()
    }

    /// Every request recorded, in order.
    pub fn all_records(&self) -> Vec<Record> {
        self.state().records.clone()
    }

    /// How many requests `tag`'s window recorded.
    pub fn count(&self, tag: &str) -> usize {
        self.records(tag).len()
    }

    /// `tag`'s rejected requests.
    pub fn rejected(&self, tag: &str) -> usize {
        self.records(tag).iter().filter(|r| r.status != 200).count()
    }

    /// `tag`'s requests whose answer could not be written.
    pub fn unserved(&self, tag: &str) -> usize {
        self.state().unserved.iter().filter(|t| t.as_deref() == Some(tag)).count()
    }

    /// Requests outside every window (all rejected) and unanswered ones there.
    pub fn outside(&self) -> usize {
        let state = self.state();
        state.records.iter().filter(|r| r.tag.is_none()).count()
            + state.unserved.iter().filter(|t| t.is_none()).count()
    }

    /// The JWKS listener's requests: served and rejected.
    pub fn jwks(&self) -> (usize, usize) {
        let state = self.state();
        let served = state.jwks.iter().filter(|(_, status)| *status == 200).count();
        (served, state.jwks.len() - served)
    }

    /// Stop both listeners.
    pub fn shutdown(mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

impl Drop for SpotRehearsalVenue {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// A request head up to its blank line; `None` when the peer left first or
/// it grows past 64 KiB.
async fn read_head(socket: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut buffer = [0_u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let read = socket.read(&mut buffer).await.ok()?;
        if read == 0 || head.len() > 65_536 {
            return None;
        }
        head.extend_from_slice(&buffer[..read]);
    }
    String::from_utf8(head).ok()
}

fn hmac_hex(payload: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(API_SECRET.as_bytes()).expect("any key length");
    mac.update(payload.as_bytes());
    mac.finalize().into_bytes().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn real_ms() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).expect("after the epoch");
    i64::try_from(since.as_millis()).expect("in range")
}

/// The answer for one request, recorded in the open window, if any.
fn answer(state: &Mutex<State>, account: &str, head: &str) -> (u16, String, Option<String>) {
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or_default().split(' ');
    let method = first.next().unwrap_or_default().to_string();
    let target = first.next().unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let key = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("x-mbx-apikey").then_some(value.trim().to_string())
    });
    let route = Route::of(path);
    let signature = route.signed().then(|| {
        query.rsplit_once("&signature=").is_some_and(|(payload, signature)| {
            key.as_deref() == Some(API_KEY) && signature.eq_ignore_ascii_case(&hmac_hex(payload))
        })
    });
    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
    let window = state.window.as_ref().map(|w| (w.tag.clone(), w.phase, w.offset_ms));
    let mut record = Record {
        tag: window.as_ref().map(|(tag, ..)| tag.clone()),
        method: method.clone(),
        path: path.to_string(),
        route,
        query: query.to_string(),
        signature,
        status: 400,
        at: Instant::now(),
    };
    let served = window.and_then(|(_, phase, offset_ms)| {
        if method != "GET" || !phase.serves(route) || signature == Some(false) {
            return None;
        }
        Some(match route {
            Route::Time => format!(r#"{{"serverTime":{}}}"#, real_ms() + offset_ms),
            Route::Account => account.to_string(),
            Route::ExchangeInfo => EXCHANGE_INFO.to_string(),
            Route::Commission => COMMISSION_BODY.to_string(),
            Route::Klines => {
                let start = record.start_time().filter(|start| start % 60_000 == 0)?;
                serde_json::json!([[start, "0", "0", "0", MARK_CLOSE, "0", start + 59_999]])
                    .to_string()
            },
            _ => "[]".to_string(),
        })
    });
    let (status, body) = match served {
        Some(body) => (200, body),
        None => (400, r#"{"code":-1100,"msg":"rejected by the rehearsal venue"}"#.to_string()),
    };
    record.status = status;
    let tag = record.tag.clone();
    state.records.push(record);
    (status, body, tag)
}

async fn respond(socket: &mut TcpStream, status: u16, body: &str) -> std::io::Result<()> {
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let answer = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: \
         {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(answer.as_bytes()).await?;
    socket.shutdown().await
}

async fn exchange(mut socket: TcpStream, state: Arc<Mutex<State>>, account: Arc<String>) {
    let Some(head) = read_head(&mut socket).await else {
        return;
    };
    let (status, body, tag) = answer(&state, &account, &head);
    if respond(&mut socket, status, &body).await.is_err() {
        state.lock().unwrap_or_else(|e| e.into_inner()).unserved.push(tag);
    }
}

async fn jwks_exchange(mut socket: TcpStream, state: Arc<Mutex<State>>, jwks: Arc<String>) {
    let Some(head) = read_head(&mut socket).await else {
        return;
    };
    let mut first = head.lines().next().unwrap_or_default().split(' ');
    let (method, path) = (first.next().unwrap_or_default(), first.next().unwrap_or_default());
    let served = method == "GET" && path == "/jwks";
    let status = if served { 200 } else { 400 };
    state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .jwks
        .push((path.to_string(), status));
    let body = if served {
        jwks.as_str()
    } else {
        r#"{"error":"rejected"}"#
    };
    let _ = respond(&mut socket, status, body).await;
}

#[cfg(test)]
#[path = "spot_rehearsal_venue_tests.rs"]
mod tests;
