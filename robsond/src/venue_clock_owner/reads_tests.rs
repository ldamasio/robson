#![cfg(all(test, feature = "crash-points"))]
//! PS-5b's read owner end to end on loopback (PLAN §8 PS-5): this module's
//! own fake Spot venue answers each read and checks each signature (SD12:
//! robsond's sources name no test venue of robson-testkit); a throttled
//! endless listener feeds the cap. No database: the TIME owner is built
//! offline, its budget past the grant window, and each test publishes its
//! own samples.
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use proptest::prelude::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::{
    balance_reconciliation::ObservationInterval,
    process_epoch::{Epoch, Predecessor},
    venue_budget::state::SharedBudget,
};

const SECOND: u128 = 1_000_000_000;

struct Rig {
    reads: SpotReads,
    handle: ClockHandle,
    budget: SharedBudget,
    _owner: ClockOwner,
}

/// The read owner of a non-trading start whose budget began 61 s ago, on a
/// closed client bound to `url`, with no sample yet.
fn rig(url: String) -> Rig {
    let clock = Arc::new(NativeClock::initialize().unwrap());
    let now = clock.capture().unwrap();
    let start = now.nanoseconds() - 61 * SECOND;
    let (seconds, nanoseconds) = (start / SECOND, start % SECOND);
    let start = TickCapture::new(now.domain(), seconds as i64, nanoseconds as i64).unwrap();
    let budget = SharedBudget::non_trading(start, None, false).unwrap();
    let client = BinanceRestClient::with_harness_base_url(url, API_KEY.into(), API_SECRET.into());
    let client = Arc::new(client);
    client.close_unbudgeted_sends();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://offline@127.0.0.1:1/none")
        .unwrap();
    let start = EpochStart {
        epoch: Epoch {
            epoch_id: Uuid::from_u128(5),
            epoch_seq: 1,
        },
        predecessor_epoch_id: None,
        predecessor: Predecessor::None,
        unclean_generation: None,
        stamped_intents: 0,
        open_incidents: Vec::new(),
    };
    let tenant = Uuid::from_u128(4);
    let owner = ClockOwner::non_trading(clock, Arc::clone(&client), &pool, tenant, &start, &budget)
        .unwrap();
    let handle = owner.handle();
    Rig {
        reads: SpotReads::new(handle.clone(), client, budget.clone()),
        handle,
        budget: budget.time_owner(),
        _owner: owner,
    }
}

impl Rig {
    /// A fresh sample of this epoch, published at the current generation.
    fn publish(&self, id: u128) {
        self.publish_skewed(id, 0);
    }

    /// [`Self::publish`] with the venue's time `skew_ms` off the host's.
    fn publish_skewed(&self, id: u128, skew_ms: i64) {
        let handle = &self.handle;
        let mut state = handle.state.lock().unwrap();
        let send = state.capture_native(&handle.clock, handle.epoch).unwrap();
        let receive = state.capture_native(&handle.clock, handle.epoch).unwrap();
        let received = receive.end_tick().unwrap();
        let server_ms = receive.wall_seconds * 1_000
            + i64::from(receive.wall_nanoseconds / 1_000_000)
            + skew_ms;
        let raw = RawClockSample {
            id: Uuid::from_u128(id),
            tenant: Uuid::from_u128(4),
            venue: VenueId::new("binance:spot"),
            send,
            receive,
            server_ms,
        };
        let sample = Published {
            id: raw.id,
            arithmetic: raw.arithmetic().unwrap(),
            u2: raw.numbers().unwrap().u2,
            receive: raw.receive,
        };
        let generation = state.generation;
        state.publish(generation, sample, received).unwrap();
    }

    /// The rolling minute's weight (charged and reserved) and the handoffs.
    fn used(&self) -> (u64, u64) {
        loop {
            if let Some((weight, _)) = self.budget.usage(|| self.handle.clock.capture().ok()) {
                return (weight, self.budget.handoffs().unwrap());
            }
            std::thread::yield_now();
        }
    }
}

fn soon(ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(ms)
}

/// The test client's key and secret (the secret within one HMAC block).
const API_KEY: &str = "ps5b-loopback-key";
const API_SECRET: &str = "ps5b-loopback-secret";
/// Binance's documented bodies, as the closed set's own decode tests read
/// them (robson-connectors' Spot test data).
const ACCOUNT: &str =
    include_str!("../../../robson-connectors/src/binance/spot/testdata/account.json");
const EXCHANGE_INFO: &str =
    include_str!("../../../robson-connectors/src/binance/spot/testdata/exchange_info_btcusdt.json");

/// One request as the venue read it: its path, its query as it arrived and,
/// for a signed one, whether it carried the test key and a valid signature
/// of that query (`None`: unsigned).
#[derive(Clone)]
struct Seen {
    path: String,
    query: String,
    signature: Option<bool>,
}

#[derive(Default)]
struct Wire {
    seen: Vec<Seen>,
    scripts: Vec<(String, u16, String)>,
    holds: Vec<String>,
    held: usize,
    unserved: u64,
    used_weight: Option<u32>,
    serve_clock: bool,
    /// C-1b: also serve the certificate's reads: a clean account (CUTOVER's,
    /// unless `account` replaces it), the commission and C6's three signed
    /// USD-M reads, each signed one only with the test key.
    certificate: bool,
    account: Option<String>,
    /// The held requests whose connection the client closed, and when.
    dropped: Vec<(String, std::time::Instant)>,
}

/// The fake Spot venue of these tests, one request per connection: the
/// triple and the rules answered 200 with Binance's documented bodies, a
/// signed one only with the test key and a valid signature (else 400,
/// -1022); any other path answered 400 and counted unserved. A scripted
/// answer or a hold (answered 503 at shutdown) takes its path's next
/// request; a usage head goes on every answer once set.
struct Venue {
    url: String,
    wire: Arc<Mutex<Wire>>,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl Venue {
    fn url(&self) -> String {
        self.url.clone()
    }

    fn wire(&self) -> std::sync::MutexGuard<'_, Wire> {
        self.wire.lock().unwrap()
    }

    fn requests(&self) -> Vec<Seen> {
        self.wire().seen.clone()
    }

    fn requests_total(&self) -> u64 {
        self.wire().seen.len() as u64
    }

    fn unserved_total(&self) -> u64 {
        self.wire().unserved
    }

    /// Requests held so far.
    fn held(&self) -> usize {
        self.wire().held
    }

    fn script_next(&self, path: &str, status: u16, body: &str) {
        self.wire().scripts.push((path.to_owned(), status, body.to_owned()));
    }

    fn hold_next(&self, path: &str) {
        self.wire().holds.push(path.to_owned());
    }

    fn report_used_weight(&self, used: Option<u32>) {
        self.wire().used_weight = used;
    }

    /// The held requests the client hung up on, with when.
    fn dropped(&self) -> Vec<(String, std::time::Instant)> {
        self.wire().dropped.clone()
    }

    /// Stop: the held requests are answered and every connection ends,
    /// within 5 s.
    async fn shutdown(self) -> Result<(), tokio::time::error::Elapsed> {
        self.stop.cancel();
        tokio::time::timeout(Duration::from_secs(5), self.task)
            .await
            .map(|joined| joined.unwrap())
    }
}

async fn venue() -> Venue {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (wire, stop) = (Arc::new(Mutex::new(Wire::default())), CancellationToken::new());
    let (shared, stopped) = (Arc::clone(&wire), stop.clone());
    let task = tokio::spawn(async move {
        let mut exchanges = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = stopped.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((socket, _)) = accepted else { break };
                    exchanges.spawn(exchange(socket, Arc::clone(&shared), stopped.clone()));
                },
            }
        }
        while exchanges.join_next().await.is_some() {}
    });
    Venue { url, wire, stop, task }
}

/// A request head up to its blank line; `None` when the peer left first.
async fn read_head(socket: &mut tokio::net::TcpStream) -> Option<String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(socket.read_u8().await.ok()?);
    }
    String::from_utf8(head).ok()
}

async fn exchange(
    mut socket: tokio::net::TcpStream,
    wire: Arc<Mutex<Wire>>,
    stop: CancellationToken,
) {
    let head = tokio::select! {
        _ = stop.cancelled() => None,
        head = read_head(&mut socket) => head,
    };
    let Some(head) = head else { return };
    let mut lines = head.lines();
    let target = lines.next().and_then(|line| line.split(' ').nth(1)).unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let key = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("x-mbx-apikey").then_some(value.trim())
    });
    let signature = query.rsplit_once("&signature=").map(|(payload, signature)| {
        key == Some(API_KEY) && signature.eq_ignore_ascii_case(&hmac_hex(API_SECRET, payload))
    });
    let (answer, used) = {
        let mut wire = wire.lock().unwrap();
        let (on, asked) = (path.to_owned(), query.to_owned());
        wire.seen.push(Seen { path: on, query: asked, signature });
        let certificate = wire.certificate;
        let account = wire.account.clone().unwrap_or_else(|| CUTOVER_ACCOUNT.to_owned());
        let served = match path {
            "/api/v3/time" if wire.serve_clock => Some((false, String::new())),
            "/api/v3/account" if certificate => Some((true, account)),
            "/api/v3/account" => Some((true, ACCOUNT.to_owned())),
            "/api/v3/openOrders" | "/api/v3/openOrderList" => Some((true, "[]".to_owned())),
            "/api/v3/exchangeInfo" => Some((false, EXCHANGE_INFO.to_owned())),
            "/api/v3/klines" => Some((false, "[]".to_owned())),
            "/api/v3/account/commission" if certificate => Some((true, COMMISSION.to_owned())),
            "/fapi/v2/positionRisk" | "/fapi/v1/openOrders" | "/fapi/v1/openAlgoOrders"
                if certificate =>
            {
                Some((true, "[]".to_owned()))
            },
            _ => None,
        };
        let held = wire.holds.iter().position(|on| on == path);
        let scripted = wire.scripts.iter().position(|(on, ..)| on == path);
        let answer = match (served, held, scripted) {
            (None, ..) => {
                wire.unserved += 1;
                Some((400, r#"{"code":-1100,"msg":"unserved"}"#.to_owned()))
            },
            (Some((true, _)), ..) if signature != Some(true) => {
                Some((400, r#"{"code":-1022,"msg":"Signature is not valid."}"#.to_owned()))
            },
            (Some(_), Some(at), _) => {
                wire.holds.remove(at);
                wire.held += 1;
                None
            },
            (Some(_), None, Some(at)) => {
                let (_, status, body) = wire.scripts.remove(at);
                Some((status, body))
            },
            (Some(_), None, None) if path == "/api/v3/time" => Some((
                200,
                format!(r#"{{"serverTime":{}}}"#, chrono::Utc::now().timestamp_millis()),
            )),
            (Some((_, body)), None, None) => Some((200, body)),
        };
        (answer, wire.used_weight)
    };
    let (status, body) = match answer {
        Some(answer) => answer,
        // Held: answered at shutdown, unless the client hangs up first.
        None => {
            let mut rest = [0_u8; 64];
            tokio::select! {
                _ = stop.cancelled() => {
                    (503, r#"{"code":-1007,"msg":"held until shutdown"}"#.to_owned())
                },
                _ = socket.read(&mut rest) => {
                    let closed = std::time::Instant::now();
                    wire.lock().unwrap().dropped.push((path.to_owned(), closed));
                    return;
                },
            }
        },
    };
    let usage = used.map_or_else(String::new, |used| format!("x-mbx-used-weight-1m: {used}\r\n"));
    let answer = format!(
        "HTTP/1.1 {status} Fake\r\ncontent-type: application/json\r\n{usage}content-length: \
         {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(answer.as_bytes()).await;
    let _ = socket.shutdown().await;
}

/// A listener answering every request with a 1 GiB head, then 64 KiB every
/// 10 ms until the reader hangs up.
async fn endless() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = socket.read(&mut [0; 4096]).await;
                let mut out = b"HTTP/1.1 200 OK\r\ncontent-length: 1073741824\r\n\r\n".to_vec();
                while socket.write_all(&out).await.is_ok() {
                    out = vec![b' '; 64 << 10];
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
        }
    });
    url
}

async fn until(mut done: impl FnMut() -> bool) {
    let wait = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait).await.expect("within 10 s");
}

/// Each read end to end, charged at its handoff and only then: the triple
/// (32), the rules (20), a kline (2; the fake's 400 is the caller's) and the
/// commission (20; the fake's 400 fails it). Every signed request carries a
/// valid signature; the ACCOUNT receipt feeds the observation interval.
#[tokio::test(flavor = "multi_thread")]
async fn every_spot_read_is_charged_before_its_handoff() {
    let venue = venue().await;
    let owner = rig(venue.url());
    owner.publish(1);
    let triple = owner.reads.inventory(soon(15_000)).await.unwrap();
    assert_eq!(owner.used(), (32, 3));
    let triple_reads = [
        SpotPreparedRead::Account,
        SpotPreparedRead::OperatedOpenOrders,
        SpotPreparedRead::OpenOrderLists,
    ];
    assert!(triple.iter().map(|receipt| receipt.read).eq(triple_reads.map(Read::Closed)));
    let account = &triple[0];
    assert!(matches!(account.body, ReadBody::Closed(SpotReadBody::Account(_))));
    let (_, u2) = account.sample.unwrap();
    assert!(ObservationInterval::from_account(&account.send, &account.receive, u2).is_some());
    let rules = owner.reads.rules(soon(10_000)).await.unwrap();
    assert!(matches!(rules.body, ReadBody::Closed(SpotReadBody::Rules(_))));
    assert_eq!(owner.used(), (52, 4));
    let kline = owner.reads.kline_at(1_800_000_000_000, soon(10_000)).await.unwrap();
    assert!(kline.status == 400 && matches!(kline.body, ReadBody::Closed(SpotReadBody::Kline(_))));
    assert_eq!(owner.used(), (54, 5));
    assert_eq!(owner.reads.commission(soon(10_000)).await.err(), Some(TimeError::Venue));
    assert_eq!(owner.used(), (74, 6));
    // The fake serves neither the kline nor the commission: it answers them
    // 400, the commission's signature checked all the same.
    let requests = venue.requests();
    let seen: Vec<_> = requests.iter().map(|r| (r.path.clone(), r.signature)).collect();
    let (signed, unsigned) = (Some(true), None);
    assert_eq!(seen, [
        ("/api/v3/account".to_owned(), signed),
        ("/api/v3/openOrders".to_owned(), signed),
        ("/api/v3/openOrderList".to_owned(), signed),
        ("/api/v3/exchangeInfo".to_owned(), unsigned),
        ("/api/v3/klines".to_owned(), unsigned),
        ("/api/v3/account/commission".to_owned(), signed),
    ]);
    let commission = &requests[5].query;
    assert!(commission.contains("timestamp=") && commission.contains("&signature="));
    assert_eq!(venue.unserved_total(), 2);
    venue.shutdown().await.unwrap();
}

/// One signing time for the triple: one timestamp on the wire, one sample
/// and generation in its receipts, which hold again after the triple. A
/// sample rotated after a triple's signing time refuses its next first poll
/// (unsent, its reservation refunded): here the next triple has signed and
/// reserved its ACCOUNT and waits for a worker permit when the sample rotates.
/// The earlier receipt then no longer holds.
#[tokio::test(flavor = "multi_thread")]
async fn an_inventory_triple_uses_one_sample() {
    let venue = venue().await;
    let owner = rig(venue.url());
    owner.publish(1);
    let triple = owner.reads.inventory(soon(15_000)).await.unwrap();
    let marks: Vec<_> = triple.iter().map(|r| (r.generation, r.sample)).collect();
    assert_eq!(marks, vec![marks[0]; 3]);
    let stamp =
        |query: &str| query.split('&').find(|p| p.starts_with("timestamp=")).map(str::to_owned);
    let stamps: Vec<_> = venue.requests().iter().map(|r| stamp(&r.query).unwrap()).collect();
    assert_eq!(stamps, vec![stamps[0].clone(); 3]);
    assert_eq!(owner.reads.still_holds(&triple[2]), Ok(()));
    let workers = Arc::clone(&owner.reads.workers).try_acquire_many_owned(2).unwrap();
    let reads = owner.reads.clone();
    let next = tokio::spawn(async move { reads.inventory(soon(15_000)).await.map(drop) });
    until(|| owner.used() == (52, 3)).await;
    owner.publish(2);
    drop(workers);
    assert_eq!(next.await.unwrap(), Err(TimeError::Budget(BudgetError::Deferred)));
    assert_eq!(owner.used(), (32, 3));
    assert_eq!(venue.requests().len(), 3);
    assert_eq!(owner.reads.still_holds(&triple[2]), Err(TimeError::Native));
    venue.shutdown().await.unwrap();
}

/// A body is refused once it would pass its cap, never read on: an endless
/// rules body fails `Payload` long before its deadline (charged), and an
/// open-orders body one byte over its cap ends the triple there.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_over_its_cap_is_refused_before_decode() {
    let flood = rig(endless().await);
    // `Payload`, not `Expired`: refused at its cap, before its deadline; a
    // read that went on would end only at that deadline, the body endless.
    // The deadline is a read's own bound, so nothing shorter than what a
    // read may take races the transport's preparation.
    let read = flood.reads.rules(Instant::now() + REQUEST_BOUND).await;
    assert_eq!(read.err(), Some(TimeError::Payload));
    assert_eq!(flood.used(), (20, 1));
    let venue = venue().await;
    let owner = rig(venue.url());
    owner.publish(1);
    let over = " ".repeat((256 << 10) + 1);
    venue.script_next("/api/v3/openOrders", 200, &over);
    assert_eq!(owner.reads.inventory(soon(15_000)).await.err(), Some(TimeError::Payload));
    assert_eq!(owner.used(), (26, 2));
    assert_eq!(venue.requests().len(), 2);
    venue.shutdown().await.unwrap();
}

/// A deadline before the handoff is a proven no-send; one passed after it
/// leaves the weight charged and fails the read. The triple's subreads share
/// its one deadline: a held third read ends with it, never 10 s later; and a
/// deadline that passes before the third read is reserved sends no third.
#[tokio::test(flavor = "multi_thread")]
async fn a_composite_never_resets_its_deadline() {
    let venue = venue().await;
    let owner = rig(venue.url());
    owner.publish(1);
    let late = owner.reads.rules(Instant::now()).await.err();
    assert!(matches!(
        late,
        Some(TimeError::Expired | TimeError::Budget(BudgetError::Expired))
    ));
    assert_eq!(owner.used(), (0, 0));
    venue.hold_next("/api/v3/openOrderList");
    let began = Instant::now();
    let deadline = began + Duration::from_millis(1_500);
    let held = owner.reads.inventory(deadline).await;
    let ended = Instant::now();
    // Which subread the deadline found (the held third, or an earlier one
    // when the first two took longer) depends on the host, not on the code;
    // either way the triple ends at its one deadline. A deadline reset for a
    // later subread would let it run REQUEST_BOUND from its own start, which
    // comes after `began`, and a third read is always sent then.
    assert!(matches!(
        held.err(),
        Some(TimeError::Expired | TimeError::Budget(BudgetError::Expired))
    ));
    assert!(ended >= deadline && ended < began + REQUEST_BOUND, "{:?}", ended - began);
    // Each subread handed off is charged at its weight, in order, and none
    // reaches the venue without its handoff.
    let (weight, handoffs) = owner.used();
    assert!(handoffs <= 3, "{handoffs} handoffs");
    assert_eq!((weight, handoffs), [(0, 0), (20, 1), (26, 2), (32, 3)][handoffs as usize]);
    assert!(venue.requests().len() as u64 <= handoffs);
    venue.shutdown().await.unwrap();
}

/// A 429 during the triple sets the pause from its head: the triple fails
/// there, its remaining reads unsent, and no read is handed off after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_429_during_the_triple_pauses_the_rest() {
    let venue = venue().await;
    let owner = rig(venue.url());
    owner.publish(1);
    venue.script_next("/api/v3/account", 429, "{}");
    assert_eq!(owner.reads.inventory(soon(15_000)).await.err(), Some(TimeError::Venue));
    assert!(owner.budget.pending_pause());
    let paused = owner.reads.rules(soon(10_000)).await.err();
    assert_eq!(paused, Some(TimeError::Budget(BudgetError::Deferred)));
    assert_eq!(owner.used(), (20, 1));
    assert_eq!(venue.requests().len(), 1);
    venue.shutdown().await.unwrap();
}

/// A signed read needs a published sample that fits: without one it fails
/// before any reservation, nothing sent. An unsigned read needs none, and
/// names one only when it fits. A closing owner refuses every read.
#[tokio::test(flavor = "multi_thread")]
async fn no_signed_read_without_valid_clock_evidence() {
    let venue = venue().await;
    let owner = rig(venue.url());
    assert_eq!(owner.reads.inventory(soon(15_000)).await.err(), Some(TimeError::Native));
    assert_eq!(owner.reads.commission(soon(10_000)).await.err(), Some(TimeError::Native));
    assert_eq!(owner.used(), (0, 0));
    assert!(venue.requests().is_empty() && venue.unserved_total() == 0);
    assert_eq!(owner.reads.rules(soon(10_000)).await.unwrap().sample, None);
    owner.publish(1);
    assert!(owner.reads.rules(soon(10_000)).await.unwrap().sample.is_some());
    owner.handle.cancel.cancel();
    assert_eq!(owner.reads.inventory(soon(15_000)).await.err(), Some(TimeError::Closing));
    assert_eq!(owner.reads.rules(soon(10_000)).await.err(), Some(TimeError::Closing));
    assert_eq!(owner.used(), (40, 2));
    venue.shutdown().await.unwrap();
}

/// With four reads in flight a fifth is refused at once, `Busy`: nothing
/// reserved, prepared or sent, no queue.
#[tokio::test(flavor = "multi_thread")]
async fn a_fifth_reader_is_refused_not_queued() {
    let venue = venue().await;
    let owner = rig(venue.url());
    owner.publish(1);
    let rules = |reads: SpotReads| async move { reads.rules(soon(10_000)).await };
    let mut held = Vec::new();
    for reader in 1..=4 {
        venue.hold_next("/api/v3/exchangeInfo");
        held.push(tokio::spawn(rules(owner.reads.clone())));
        until(|| venue.held() == reader).await;
    }
    // At once means on its first poll, before any await: no clock decides it.
    let fifth = owner.reads.inventory(soon(15_000));
    let mut fifth = std::pin::pin!(fifth);
    let polled = std::future::poll_fn(|cx| Poll::Ready(fifth.as_mut().poll(cx))).await;
    let Poll::Ready(fifth) = polled else {
        panic!("a fifth reader was queued, not refused")
    };
    assert_eq!(fifth.err(), Some(TimeError::Busy));
    assert_eq!(owner.used(), (80, 4));
    venue.shutdown().await.unwrap();
    for read in held {
        assert_eq!(read.await.unwrap().err(), Some(TimeError::Venue));
    }
    assert_eq!(owner.reads.slots.available_permits(), 4);
}

/// A reader dropped while it waits for a worker permit returns its slot and
/// its refunded reservation; dropped after its handoff, its weight stays
/// charged and its slot and permits still return.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_reader_releases_its_slot_and_charge() {
    let venue = venue().await;
    let owner = rig(venue.url());
    let workers = Arc::clone(&owner.reads.workers).try_acquire_many_owned(2).unwrap();
    let reads = owner.reads.clone();
    let waiting = tokio::spawn(async move { reads.rules(soon(10_000)).await });
    until(|| owner.reads.slots.available_permits() == 3 && owner.used() == (20, 0)).await;
    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());
    assert_eq!(owner.reads.slots.available_permits(), 4);
    assert_eq!(owner.used(), (0, 0));
    drop(workers);
    venue.hold_next("/api/v3/exchangeInfo");
    let reads = owner.reads.clone();
    let sent = tokio::spawn(async move { reads.rules(soon(10_000)).await });
    until(|| venue.held() == 1).await;
    sent.abort();
    assert!(sent.await.unwrap_err().is_cancelled());
    assert_eq!(owner.used(), (20, 1));
    assert_eq!(owner.reads.slots.available_permits(), 4);
    assert_eq!(owner.reads.workers.available_permits(), 2);
    venue.shutdown().await.unwrap();
}

/// PS-6 (PLAN §6.10): the stop's one clock closing joins the reads. While a
/// read slot or a read's blocking permit is still held its join cannot
/// succeed; once each is back it does, and a read after it is refused as
/// closing with nothing sent. The sampler's first cycle is out of reach and
/// the owner keeps no pause keeper: the owner's own tasks end at the cancel.
#[tokio::test(flavor = "multi_thread")]
async fn the_stop_joins_the_reads_before_the_marker() {
    let venue = venue().await;
    let Rig { reads, _owner: mut owner, .. } = rig(venue.url());
    owner.first = Duration::from_secs(3_600);
    owner.keeper = None;
    let slot = Arc::clone(&reads.slots).try_acquire_owned().unwrap();
    let job = Arc::clone(&reads.workers).try_acquire_owned().unwrap();
    let closing = owner.spawn();
    closing.begin_closing();
    assert!(!closing.join(soon(100)).await, "joined with a read slot held");
    drop(slot);
    assert!(!closing.join(soon(100)).await, "joined with a read's job running");
    drop(job);
    assert!(closing.join(soon(5_000)).await, "every slot and permit back");
    assert_eq!(reads.rules(soon(1_000)).await.err(), Some(TimeError::Closing));
    assert_eq!(venue.requests_total(), 0);
    venue.shutdown().await.unwrap();
}

/// O1/O2's observation: the read owner asks for an on-demand sample, which
/// the sampler (here the test) takes, publishes and answers; ACCOUNT is then
/// signed on that sample, and its receipt names it.
#[tokio::test(flavor = "multi_thread")]
async fn an_account_observation_reads_on_its_own_sample() {
    let venue = venue().await;
    let owner = rig(venue.url());
    owner.publish(1);
    let sampler = async {
        let request = owner.handle.requests.next().await;
        owner.publish(2);
        request.answer(Ok(Uuid::from_u128(2)));
    };
    let (observed, ()) = tokio::join!(owner.reads.account_observation(soon(12_000)), sampler);
    let observed = observed.unwrap();
    assert_eq!(observed.sample.map(|(id, _)| id), Some(Uuid::from_u128(2)));
    assert!(matches!(observed.body, ReadBody::Closed(SpotReadBody::Account(_))));
    assert_eq!(owner.used(), (20, 1));
    assert_eq!(venue.requests()[0].signature, Some(true));
    venue.shutdown().await.unwrap();
}

/// An ACCOUNT body of the run's UID with the base at zero and 1805.12 of the
/// quote asset.
const CUTOVER_ACCOUNT: &str = r#"{"makerCommission":15,"takerCommission":15,"buyerCommission":0,"sellerCommission":0,"commissionRates":{"maker":"0.00150000","taker":"0.00150000","buyer":"0.00000000","seller":"0.00000000"},"canTrade":true,"canWithdraw":false,"canDeposit":true,"brokered":false,"requireSelfTradePrevention":false,"preventSor":false,"updateTime":123456789,"accountType":"SPOT","balances":[{"asset":"BTC","free":"0.00000000","locked":"0.00000000"},{"asset":"USDT","free":"1800.00000000","locked":"5.12000000"}],"permissions":["SPOT"],"uid":354937868}"#;

/// 8m-5a on the owner's own receipts: an observation on its on-demand
/// sample qualifies against the run's UID and quote total and holds again
/// at once; the next observation's sample replaces it (so completion judges
/// only O2 again), and a receipt is never of another process's epoch.
#[tokio::test(flavor = "multi_thread")]
async fn a_completion_observation_qualifies_on_the_owners_receipt() {
    use crate::cutover_observation::{observe, Expected, ObservationRefusal};
    let venue = venue().await;
    let owner = rig(venue.url());
    owner.publish(1);
    let pair = robson_domain::Symbol::from_pair(SPOT_OPERATED_SYMBOL).unwrap();
    let expected = Expected {
        uid: "354937868",
        quote_total: rust_decimal_macros::dec!(1805.12),
        epoch: owner.handle.epoch,
        pair: &pair,
    };
    // The sampler's part, as the test above plays it: sample `id` published
    // and answered.
    let sampler = &owner;
    let sampled = |id: u128| async move {
        let request = sampler.handle.requests.next().await;
        sampler.publish(id);
        request.answer(Ok(Uuid::from_u128(id)));
    };
    venue.script_next("/api/v3/account", 200, CUTOVER_ACCOUNT);
    let (o1, ()) = tokio::join!(observe(&owner.reads, &expected), sampled(2));
    let o1 = o1.unwrap();
    assert_eq!((o1.sample_id, o1.epoch_id), (Uuid::from_u128(2), owner.handle.epoch));
    assert_eq!(o1.quote_total, rust_decimal_macros::dec!(1805.12));
    assert!((0..=1_000_000_000).contains(&o1.u_ns));
    assert!(o1.observed.cut <= o1.observed.send_at && o1.observed.receive_at <= o1.observed.end);
    o1.still_holds(&owner.reads).unwrap();
    // Another process's epoch refuses the owner's next receipt.
    venue.script_next("/api/v3/account", 200, CUTOVER_ACCOUNT);
    let elsewhere = Expected { epoch: Uuid::from_u128(6), ..expected };
    let (refused, ()) = tokio::join!(observe(&owner.reads, &elsewhere), sampled(3));
    assert_eq!(refused.unwrap_err(), ObservationRefusal::Clock);
    assert_eq!(o1.still_holds(&owner.reads), Err(ObservationRefusal::Stale));
    assert_eq!(owner.used(), (40, 2));
    venue.shutdown().await.unwrap();
}

const COMMISSION: &str = r#"{"symbol":"BTCUSDT","standardCommission":{"maker":"0.001","taker":"0.001","buyer":"0","seller":"0"},"specialCommission":{"maker":"0","taker":"0","buyer":"0","seller":"0"},"taxCommission":{"maker":"0","taker":"0","buyer":"0","seller":"0"},"discount":{"enabledForAccount":false,"enabledForSymbol":false,"discountAsset":"BNB","discount":"0.25"}}"#;


/// The same loopback venue on the daemon's actual clock and budget owner.
#[cfg(feature = "postgres")]
pub(crate) struct CutoverRuntimeVenue(Venue);

#[cfg(feature = "postgres")]
impl CutoverRuntimeVenue {
    pub(crate) async fn start(uid: u64, quote: rust_decimal::Decimal) -> Self {
        let venue = venue().await;
        venue.wire().serve_clock = true;
        let mut response: serde_json::Value = serde_json::from_str(CUTOVER_ACCOUNT).unwrap();
        response["uid"] = serde_json::json!(uid);
        response["balances"][1]["free"] = serde_json::json!(quote.to_string());
        response["balances"][1]["locked"] = serde_json::json!("0");
        for _ in 0..2 {
            venue.script_next("/api/v3/account", 200, &response.to_string());
        }
        Self(venue)
    }

    pub(crate) fn client(&self) -> Arc<BinanceRestClient> {
        Arc::new(BinanceRestClient::with_harness_base_url(
            self.0.url(),
            API_KEY.into(),
            API_SECRET.into(),
        ))
    }

    pub(crate) fn observed_time(&self) -> bool {
        self.0.requests().iter().any(|request| request.path == "/api/v3/time")
    }

    pub(crate) async fn verify_and_stop(self) {
        let requests = self.0.requests();
        assert_eq!(requests.iter().filter(|request| request.path == "/api/v3/account").count(), 2);
        assert!(requests.iter().all(|request| match request.path.as_str() {
            "/api/v3/time" => request.signature.is_none(),
            "/api/v3/account" => request.signature == Some(true),
            _ => false,
        }));
        assert_eq!(self.0.unserved_total(), 0);
        self.0.shutdown().await.unwrap();
    }
}

/// A budgeted clock and ACCOUNT reader on a fake venue for the certificate
/// rehearsal. The expired startup grant is fixture time; the owner, clock,
/// PostgreSQL clock store, signatures and receipt validation are real.
#[cfg(feature = "postgres")]
pub(crate) struct CutoverWire {
    venue: Venue,
    clock: Arc<NativeClock>,
    budget: SharedBudget,
    closing: Arc<ClockClosing>,
    pub(crate) reads: SpotReads,
}

#[cfg(feature = "postgres")]
impl CutoverWire {
    pub(crate) async fn start(
        pool: &sqlx::PgPool,
        tenant: Uuid,
        epoch: &EpochStart,
        uid: &str,
        quote: rust_decimal::Decimal,
    ) -> Self {
        let venue = venue().await;
        venue.wire().serve_clock = true;
        let mut response: serde_json::Value = serde_json::from_str(CUTOVER_ACCOUNT).unwrap();
        response["uid"] = serde_json::json!(uid.parse::<u64>().unwrap());
        response["balances"][1]["free"] = serde_json::json!(quote.to_string());
        response["balances"][1]["locked"] = serde_json::json!("0");
        for _ in 0..2 {
            venue.script_next("/api/v3/account", 200, &response.to_string());
        }
        let clock = Arc::new(NativeClock::initialize().unwrap());
        let now = clock.capture().unwrap();
        let start = now.nanoseconds() - 61 * SECOND;
        let grant_start =
            TickCapture::new(now.domain(), (start / SECOND) as i64, (start % SECOND) as i64)
                .unwrap();
        let budget = SharedBudget::non_trading(grant_start, None, false).unwrap();
        let client = Arc::new(BinanceRestClient::with_harness_base_url(
            venue.url(),
            API_KEY.into(),
            API_SECRET.into(),
        ));
        client.close_unbudgeted_sends();
        let mut owner = ClockOwner::non_trading(
            Arc::clone(&clock),
            Arc::clone(&client),
            pool,
            tenant,
            epoch,
            &budget,
        )
        .unwrap();
        // Only on-demand samples may contribute to the exact four requests.
        owner.first = Duration::from_secs(3_600);
        let reads = SpotReads::new(owner.handle(), client, budget.clone());
        let closing = owner.spawn();
        Self {
            venue,
            clock,
            budget: budget.time_owner(),
            closing,
            reads,
        }
    }

    pub(crate) fn script_boundary_mark(&self, start_ms: i64, close: &str) {
        let rows = serde_json::json!([[start_ms, "0", "0", "0", close, "0", start_ms + 59_999]]);
        self.venue.script_next("/api/v3/klines", 200, &rows.to_string());
    }

    pub(crate) async fn verify_boundary_and_stop(self, start_ms: i64) {
        self.closing.begin_closing();
        assert!(self.closing.join(soon(5_000)).await);
        assert_eq!(self.budget.usage(|| self.clock.capture().ok()).unwrap().0, 23);
        assert_eq!(self.budget.handoffs().unwrap(), 3);
        let requests = self.venue.requests();
        assert_eq!(requests.len(), 3);
        for (request, (path, signature)) in requests.iter().zip([
            ("/api/v3/time", None),
            ("/api/v3/account", Some(true)),
            ("/api/v3/klines", None),
        ]) {
            assert_eq!((request.path.as_str(), request.signature), (path, signature));
        }
        assert!(requests[2]
            .query
            .split('&')
            .any(|field| field == format!("startTime={start_ms}")));
        assert_eq!(self.venue.unserved_total(), 0);
        self.venue.shutdown().await.unwrap();
    }

    pub(crate) async fn verify_and_stop(self, observations: u64) {
        self.closing.begin_closing();
        assert!(self.closing.join(soon(5_000)).await);
        assert_eq!(self.budget.usage(|| self.clock.capture().ok()).unwrap().0, 21 * observations);
        assert_eq!(self.budget.handoffs().unwrap(), 2 * observations);
        let requests = self.venue.requests();
        let observed: Vec<_> = requests.iter().map(|r| (r.path.as_str(), r.signature)).collect();
        assert_eq!(observed.len() as u64, 2 * observations);
        for pair in observed.chunks_exact(2) {
            assert_eq!(pair, [("/api/v3/time", None), ("/api/v3/account", Some(true))]);
        }
        assert_eq!(self.venue.unserved_total(), 0);
        self.venue.shutdown().await.unwrap();
    }
}

#[cfg(feature = "postgres")]
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn cutover_observation_pair_uses_four_loopback_reads_and_weight_42(pool: sqlx::PgPool) {
    use crate::cutover_observation::{observe_both, Expected};

    let tenant = Uuid::now_v7();
    let start = crate::process_epoch::start_epoch(&pool, tenant, "cutover-rehearsal")
        .await
        .unwrap();
    let pair = robson_domain::Symbol::from_pair(SPOT_OPERATED_SYMBOL).unwrap();
    let expected = Expected {
        uid: "354937868",
        quote_total: rust_decimal_macros::dec!(1805.12),
        epoch: start.epoch.epoch_id,
        pair: &pair,
    };
    let wire = CutoverWire::start(&pool, tenant, &start, expected.uid, expected.quote_total).await;
    let observed = observe_both(&wire.reads, &expected).await.unwrap();
    assert_ne!(observed.o1.sample_id, observed.o2.sample_id);
    assert_eq!(observed.o1.epoch_id, expected.epoch);
    assert_eq!(observed.o2.epoch_id, expected.epoch);
    assert_eq!(observed.o2.quote_total, expected.quote_total);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.clock_samples WHERE tenant_id = $1 AND process_epoch = $2
         AND sample_id IN ($3, $4)",
    )
    .bind(tenant)
    .bind(expected.epoch)
    .bind(observed.o1.sample_id)
    .bind(observed.o2.sample_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 2);
    wire.verify_and_stop(2).await;
}

/// HMAC-SHA256 in hex, independent of the client's signer (the fixed test
/// secret fits one block).
fn hmac_hex(secret: &str, payload: &str) -> String {
    use sha2::{Digest, Sha256};
    let (mut inner, mut outer) = ([0x36_u8; 64], [0x5c_u8; 64]);
    for (index, byte) in secret.bytes().enumerate() {
        inner[index] ^= byte;
        outer[index] ^= byte;
    }
    let inner = Sha256::new().chain_update(inner).chain_update(payload).finalize();
    let outer = Sha256::new().chain_update(outer).chain_update(inner).finalize();
    outer.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The commission end to end: signed with the owner's timestamp (a listener
/// checks the HMAC of the exact wire parameters with the fixed test secret),
/// answered 200, decoded for the operated pair, charged 20 at its handoff.
#[tokio::test(flavor = "multi_thread")]
async fn the_commission_is_signed_and_decoded() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let owner = rig(format!("http://{}", listener.local_addr().unwrap()));
    owner.publish(1);
    let served = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut chunk = [0; 1024];
            let read = socket.read(&mut chunk).await.unwrap();
            assert!(read > 0, "the request head ended early");
            head.extend_from_slice(&chunk[..read]);
        }
        let line = String::from_utf8_lossy(&head).lines().next().unwrap().to_owned();
        let answer = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{COMMISSION}",
            COMMISSION.len()
        );
        socket.write_all(answer.as_bytes()).await.unwrap();
        line
    });
    let receipt = owner.reads.commission(soon(10_000)).await.unwrap();
    let line = served.await.unwrap();
    let query = line.strip_prefix("GET /api/v3/account/commission?").unwrap();
    let (payload, signature) =
        query.strip_suffix(" HTTP/1.1").unwrap().split_once("&signature=").unwrap();
    assert!(payload.starts_with("symbol=BTCUSDT&timestamp="), "{payload}");
    assert_eq!(signature, hmac_hex(API_SECRET, payload));
    assert!(matches!(&receipt.body, ReadBody::Commission(c) if c.symbol == "BTCUSDT"));
    assert!(receipt.status == 200 && receipt.sample.is_some());
    assert_eq!(owner.used(), (20, 1));
}

/// One random interleaving: callers with random reads, deadlines, repeats
/// and cancellations; an optional 429 on ACCOUNT, an optional usage level
/// on every answer, samples rotating on demand and on a random schedule (the
/// test is the sampler); an optional closing.
async fn interleave(
    callers: Vec<(u8, u16, Option<u16>, u8)>,
    throttled: bool,
    usage: Option<u32>,
    rotate: Option<u16>,
    closing: Option<u16>,
) -> Result<(), TestCaseError> {
    let venue = venue().await;
    let owner = rig(venue.url());
    owner.publish(1);
    if throttled {
        venue.script_next("/api/v3/account", 429, "{}");
    }
    venue.report_used_weight(usage);
    let quiet = callers.iter().all(|caller| caller.2.is_none()) && closing.is_none();
    // A read that expired or failed in transport may or may not have reached
    // the venue after its handoff.
    let ambiguous = Arc::new(AtomicBool::new(false));
    let tasks: Vec<_> = callers
        .into_iter()
        .map(|(read, ms, cancel, repeat)| {
            let (reads, ambiguous) = (owner.reads.clone(), Arc::clone(&ambiguous));
            tokio::spawn(async move {
                for _ in 0..repeat {
                    let deadline = soon(u64::from(ms));
                    let call = async {
                        match read {
                            0 => reads.inventory(deadline).await.map(drop),
                            1 => reads.rules(deadline).await.map(drop),
                            2 => reads.kline_at(0, deadline).await.map(drop),
                            3 => reads.commission(deadline).await.map(drop),
                            _ => reads.account_observation(deadline).await.map(drop),
                        }
                    };
                    let outcome = match cancel {
                        Some(ms) => {
                            tokio::time::timeout(Duration::from_millis(ms.into()), call).await.ok()
                        },
                        None => Some(call.await),
                    };
                    if matches!(outcome, Some(Err(TimeError::Expired | TimeError::Transport))) {
                        ambiguous.store(true, SeqCst);
                    }
                }
            })
        })
        .collect();
    let (mut closed, mut paused, mut sample) = (None, None, 1);
    let began = Instant::now();
    let mut rotated = began;
    while tasks.iter().any(|task| !task.is_finished()) {
        if closed.is_none() && closing.is_some_and(|ms| began.elapsed().as_millis() >= ms.into()) {
            owner.budget.begin_closing();
            owner.handle.cancel.cancel();
            closed = Some(owner.used().1);
        }
        if paused.is_none() && owner.budget.pending_pause() {
            paused = Some(owner.used().1);
        }
        let due = rotate.is_some_and(|ms| rotated.elapsed().as_millis() >= ms.into());
        let request = owner.handle.requests.try_take();
        if closed.is_none() && (due || request.is_some()) {
            sample += 1;
            owner.publish(sample);
            rotated = Instant::now();
        }
        if let Some(request) = request {
            request.answer(match closed {
                None => Ok(Uuid::from_u128(sample)),
                Some(_) => Err(TimeError::Closing),
            });
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    for task in tasks {
        task.await.unwrap();
    }
    let (weight, handoffs) = owner.used();
    prop_assert!(weight <= 400, "{weight} weight in one minute");
    for mark in [closed, paused].into_iter().flatten() {
        prop_assert_eq!(handoffs, mark, "a handoff after closing or during a pause");
    }
    prop_assert_eq!(owner.reads.slots.available_permits(), 4);
    // A dropped caller's preparation or decode job keeps its worker permit
    // until the job itself ends: a bounded drain, then every permit is back.
    let drain = async {
        while owner.reads.workers.available_permits() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let drained = tokio::time::timeout(Duration::from_secs(10), drain).await.is_ok();
    prop_assert!(drained, "a worker permit never came back");
    // Every request the fake received (unserved ones included) was handed
    // off and charged its read's weight; with no caller dropped and no
    // ambiguous failure, every handoff reached it and the charge is theirs.
    let weight_of = |path: &str| match path {
        "/api/v3/openOrders" | "/api/v3/openOrderList" => 6,
        "/api/v3/klines" => 2,
        _ => 20,
    };
    let sent = venue.requests_total();
    let sent_weight: u64 = venue.requests().iter().map(|r| weight_of(&r.path)).sum();
    prop_assert!(sent <= handoffs && sent_weight <= weight);
    if quiet && !ambiguous.load(SeqCst) {
        prop_assert_eq!((sent, sent_weight), (handoffs, weight), "a handoff not at the venue");
    }
    venue.shutdown().await.unwrap();
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 12,
        max_shrink_iters: 8,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// PLAN §8 PS-5: random interleavings of up to eight callers, a 429,
    /// usage-level heads, rotating samples and a closing never pass 400
    /// weight in a minute, hand nothing off after closing or during a pause,
    /// return every slot and permit, and charge exactly the handed-off reads
    /// (every one reaching the venue when no caller was dropped). The test
    /// runs within one minute: the rolling window's own advance is the
    /// budget's (PS-2a) and its model's.
    #[test]
    fn property_reads_never_exceed_the_budget_or_outlive_closing(
        callers in prop::collection::vec(
            (0u8..5, 50u16..2_000, prop::option::of(0u16..400), 1u8..4),
            1..=8,
        ),
        throttled in any::<bool>(),
        usage in prop::option::of(prop::sample::select(vec![3_000u32, 4_800, 5_700])),
        rotate in prop::option::of(20u16..400),
        closing in prop::option::of(0u16..600),
    ) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(interleave(callers, throttled, usage, rotate, closing))?;
    }
}

/// 8p-4's mark of November 2026's boundary, asked on a valid clock long
/// after B + 60 s, and the kline open time it asks for (B − 60 s).
fn mark_month() -> (chrono::NaiveDate, robson_exec::boundary_carry::RobsonTime, u64) {
    let month = chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
    let b = month.and_hms_opt(0, 0, 0).unwrap().and_utc();
    let verdict = Some(robson_exec::venue_ledger::ClockVerdict::Valid);
    let now = robson_exec::boundary_carry::RobsonTime { at: chrono::Utc::now(), verdict };
    (month, now, u64::try_from(b.timestamp_millis() - 60_000).unwrap())
}

/// 5a: the read owner as 8p-4's `MarkVenue` reserves only the kline's
/// weight (2), before anything is prepared; a dropped reservation is
/// refunded, and nothing is sent.
#[tokio::test(flavor = "multi_thread")]
async fn the_mark_venue_reserves_only_the_klines_weight() {
    use crate::boundary::mark::{MarkVenue as _, KLINE_WEIGHT};
    let venue = venue().await;
    let owner = rig(venue.url());
    for weight in [0, 1, 3, 6, 20] {
        assert!(owner.reads.try_reserve(weight).is_err(), "weight {weight}");
    }
    assert_eq!(owner.used(), (0, 0));
    let reserved = owner.reads.try_reserve(KLINE_WEIGHT).unwrap();
    assert_eq!(owner.used(), (2, 0), "reserved, not handed off");
    drop(reserved);
    assert_eq!(owner.used(), (0, 0), "refunded unsent");
    assert_eq!(venue.requests_total(), 0);
    venue.shutdown().await.unwrap();
}

/// 5a: one boundary mark is one charge of the kline's weight, then one
/// unsigned send on that reservation through the single read path (no second
/// reservation); the venue's status and body come back as they came. This
/// venue answers every kline 400 with an error object, which the mark refuses
/// (K stays pending).
#[tokio::test(flavor = "multi_thread")]
async fn one_mark_kline_is_one_charge_and_one_unsigned_send() {
    use crate::boundary::mark::{kline_at, MarkVenue as _, KLINE_WEIGHT};
    let venue = venue().await;
    let owner = rig(venue.url());
    let reserved = owner.reads.try_reserve(KLINE_WEIGHT).unwrap();
    let (status, body) = owner.reads.read_kline(reserved, 1_800_000_000_000).await.unwrap();
    assert_eq!((status, body.as_str()), (400, r#"{"code":-1100,"msg":"unserved"}"#));
    assert_eq!(owner.used(), (2, 1));
    let (month, now, open) = mark_month();
    assert!(kline_at(&owner.reads, month, now).await.is_err());
    assert_eq!(owner.used(), (4, 2));
    let requests = venue.requests();
    assert_eq!(requests.len(), 2);
    for (seen, start) in requests.iter().zip([1_800_000_000_000, open]) {
        assert_eq!((seen.path.as_str(), seen.signature), ("/api/v3/klines", None));
        assert!(seen.query.contains(&format!("&startTime={start}&")), "{}", seen.query);
    }
    venue.shutdown().await.unwrap();
}

/// 5a: a paused budget defers the mark's reservation at once: `kline_at`
/// fails with nothing charged and nothing sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_deferred_budget_sends_no_mark_kline() {
    use crate::boundary::mark::{kline_at, MarkVenue as _, KLINE_WEIGHT};
    let venue = venue().await;
    let owner = rig(venue.url());
    owner.publish(1);
    venue.script_next("/api/v3/account", 429, "{}");
    assert_eq!(owner.reads.inventory(soon(15_000)).await.err(), Some(TimeError::Venue));
    assert!(owner.budget.pending_pause());
    let deferred = owner.reads.try_reserve(KLINE_WEIGHT).err().unwrap();
    assert!(deferred.to_string().contains("Deferred"), "{deferred}");
    let (month, now, _) = mark_month();
    assert!(kline_at(&owner.reads, month, now).await.is_err());
    assert_eq!(owner.used(), (20, 1));
    assert_eq!(venue.requests().len(), 1);
    venue.shutdown().await.unwrap();
}

/// The loopback venue of the certificate's daemon tests (C-1b T4-T6): every
/// read of the production evidence served on a clean account, TIME included;
/// a held request is answered at shutdown unless the client hangs up first,
/// which is recorded.
#[cfg(feature = "postgres")]
pub(crate) struct CertificateVenue(Venue);

#[cfg(feature = "postgres")]
impl CertificateVenue {
    pub(crate) const KEY: &'static str = API_KEY;
    pub(crate) const SECRET: &'static str = API_SECRET;
    /// The clean account's UID.
    pub(crate) const UID: &'static str = "354937868";

    pub(crate) async fn start() -> Self {
        let venue = venue().await;
        venue.wire().serve_clock = true;
        venue.wire().certificate = true;
        Self(venue)
    }

    pub(crate) fn url(&self) -> String {
        self.0.url()
    }

    pub(crate) fn observed_time(&self) -> bool {
        self.0.requests().iter().any(|request| request.path == "/api/v3/time")
    }

    /// Each request's path and signature check, in order.
    pub(crate) fn requests(&self) -> Vec<(String, Option<bool>)> {
        self.0.requests().into_iter().map(|seen| (seen.path, seen.signature)).collect()
    }

    pub(crate) fn hold_next(&self, path: &str) {
        self.0.hold_next(path);
    }

    /// C-3a: the next kline answered with B's minute at `start_ms`, closing
    /// at `close`.
    pub(crate) fn script_boundary_mark(&self, start_ms: i64, close: &str) {
        let rows = serde_json::json!([[start_ms, "0", "0", "0", close, "0", start_ms + 59_999]]);
        self.0.script_next("/api/v3/klines", 200, &rows.to_string());
    }

    /// Each request's path and query, in order.
    pub(crate) fn queries(&self) -> Vec<(String, String)> {
        self.0.requests().into_iter().map(|seen| (seen.path, seen.query)).collect()
    }

    pub(crate) fn held(&self) -> usize {
        self.0.held()
    }

    pub(crate) fn dropped(&self) -> Vec<(String, std::time::Instant)> {
        self.0.dropped()
    }

    pub(crate) fn unserved(&self) -> u64 {
        self.0.unserved_total()
    }

    pub(crate) async fn shutdown(self) {
        self.0.shutdown().await.unwrap();
    }
}

/// C-1b: the certificate's production evidence on this owner and venue
/// (C1b-DESIGN-r5 §1, §4 T1-T3): each fact read fresh from its own receipt,
/// every read failure its field's `Err`, C2 bound to the call's own receipts.
#[cfg(feature = "postgres")]
mod certificate {
    use std::collections::BTreeSet;

    use chrono::Utc;
    use robson_exec::venue::{AccountKind, FeeAssetPolicy, Holding};
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        balance_accounting::{BalanceAccounting, GenerationCell},
        cutover_certificate::CutoverEvidence as _,
        cutover_evidence::{SpotCutoverEvidence, UsdmReadObserver},
        cutover_report::{
            evaluate,
            tests::{green, symbol, CLEAN},
            VenueFacts,
        },
    };

    const FAPI: [&str; 3] = [
        "/fapi/v2/positionRisk",
        "/fapi/v1/openOrders",
        "/fapi/v1/openAlgoOrders",
    ];

    fn accounting() -> BalanceAccounting {
        let venue = VenueId::new(VenueId::BINANCE_SPOT);
        let cell = GenerationCell::default();
        BalanceAccounting::for_daemon(
            AccountKind::BalanceAccount,
            Uuid::from_u128(4),
            &venue,
            &cell,
        )
        .unwrap()
    }

    /// An open USD-M client on the configured key, bound to `url`.
    fn observer(url: String, key: &str) -> Arc<dyn UsdmReadObserver> {
        Arc::new(BinanceRestClient::with_harness_base_url(url, key.into(), API_SECRET.into()))
    }

    struct Certificate {
        venue: Venue,
        owner: Rig,
        evidence: SpotCutoverEvidence,
    }

    /// The evidence on a fresh owner with a published sample, its observer
    /// on the configured key, against a venue serving a clean account.
    async fn certificate() -> Certificate {
        let venue = venue().await;
        venue.wire().certificate = true;
        let owner = rig(venue.url());
        owner.publish(1);
        let usdm = Some(observer(venue.url(), API_KEY));
        let evidence =
            SpotCutoverEvidence::new(owner.reads.clone(), &accounting(), &symbol(), usdm);
        Certificate { venue, owner, evidence }
    }

    /// The checks the facts fail, on green database evidence.
    fn failing(facts: &VenueFacts) -> BTreeSet<&'static str> {
        let (db, _) = green();
        let report = evaluate(&db, facts, CLEAN, &symbol(), Utc::now());
        report.checks.iter().filter(|(_, v)| !v.pass).map(|(id, _)| *id).collect()
    }

    fn paths(venue: &Venue) -> Vec<String> {
        venue.requests().into_iter().map(|seen| seen.path).collect()
    }

    fn account_with(edit: impl FnOnce(&mut serde_json::Value)) -> String {
        let mut account: serde_json::Value = serde_json::from_str(CUTOVER_ACCOUNT).unwrap();
        edit(&mut account);
        account.to_string()
    }

    /// T1: one `venue()` reads each fact from its own receipt (C1-C6 green
    /// on a clean account), on 72 of the Spot budget (32 + 20 + 20; C5 is
    /// the published sample, no request) and C6's three signed `/fapi` reads
    /// on the configured key. A second call reads everything again: a
    /// changed venue is seen in every fact. Another key is refused by the
    /// venue, and the closed Spot client as the observer sends nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_production_evidence_reads_each_check_fresh() {
        let t = certificate().await;
        let first = t.evidence.venue().await;
        assert_eq!(t.owner.used(), (72, 5), "the Spot weight of one report read");
        let account = first.account.as_ref().unwrap();
        assert_eq!(account.uid, "354937868");
        assert_eq!(account.holdings, vec![("USDT".to_string(), Holding {
            free: dec!(1800),
            locked: dec!(5.12),
        })]);
        assert!(account.open_orders.is_empty() && account.open_order_lists == 0);
        assert!(account.can_trade && account.account_type == "SPOT");
        let types = first.order_types.as_ref().unwrap();
        assert!(types.iter().any(|t| t == "STOP_LOSS") && types.iter().any(|t| t == "MARKET"));
        assert_eq!(first.rules, Ok(()));
        let costs = first.costs.as_ref().unwrap();
        assert_eq!(
            (costs.maker_bps, costs.taker_bps, costs.gap_bps),
            (dec!(10), dec!(10), dec!(0))
        );
        assert_eq!((costs.fee_asset_policy, costs.funding.is_none()), (FeeAssetPolicy::Base, true));
        assert!(
            first.clock.as_ref().is_ok_and(|u| *u <= Duration::from_secs(1)),
            "{:?}",
            first.clock
        );
        assert_eq!(first.usdm, Ok([0, 0, 0]));
        assert!(failing(&first).is_empty(), "{:?}", failing(&first));
        let requests = t.venue.requests();
        let seen: Vec<_> = requests.iter().map(|r| (r.path.as_str(), r.signature)).collect();
        let signed = Some(true);
        assert_eq!(seen, [
            ("/api/v3/account", signed),
            ("/api/v3/openOrders", signed),
            ("/api/v3/openOrderList", signed),
            ("/api/v3/exchangeInfo", None),
            ("/api/v3/account/commission", signed),
            (FAPI[0], signed),
            (FAPI[1], signed),
            (FAPI[2], signed),
        ]);
        assert_eq!(t.venue.unserved_total(), 0);

        // Fresh again: a changed account, commission, rules and USD-M book.
        t.venue.wire().account = Some(account_with(|a| {
            a["uid"] = serde_json::json!(777);
            a["balances"][1]["free"] = serde_json::json!("900.00000000");
        }));
        let doubled = COMMISSION.replace(r#""maker":"0.001""#, r#""maker":"0.002""#);
        t.venue.script_next("/api/v3/account/commission", 200, &doubled);
        let without = EXCHANGE_INFO.replace(r#""STOP_LOSS","#, "");
        t.venue.script_next("/api/v3/exchangeInfo", 200, &without);
        t.venue.script_next(FAPI[2], 200, "[{}]");
        let second = t.evidence.venue().await;
        assert_eq!(t.owner.used(), (144, 10));
        assert_eq!(second.account.as_ref().unwrap().uid, "777");
        assert!(!second.order_types.as_ref().unwrap().iter().any(|t| t == "STOP_LOSS"));
        let again = second.costs.as_ref().unwrap();
        assert_eq!(again.maker_bps, dec!(20));
        assert!(again.as_of > costs.as_of);
        assert_eq!(second.usdm, Ok([0, 0, 1]));
        assert_eq!(failing(&second), BTreeSet::from(["c1", "c6"]));

        // The observer on another key: the venue refuses its signature.
        let other = SpotCutoverEvidence::new(
            t.owner.reads.clone(),
            &accounting(),
            &symbol(),
            Some(observer(t.venue.url(), "another-key")),
        );
        let refused = other.venue().await.usdm;
        assert!(
            refused.as_ref().is_err_and(|e| e.starts_with("usdm_read_failed")),
            "{refused:?}"
        );
        let fapi = t.venue.requests().into_iter().filter(|r| r.path.starts_with("/fapi/"));
        assert_eq!(fapi.map(|r| r.signature).collect::<Vec<_>>()[6..], [Some(false)]);
        // The closed Spot client as the observer: refused before any send.
        let sent = t.venue.requests_total();
        let closed: Arc<dyn UsdmReadObserver> = t.owner.reads.client.clone();
        let spot =
            SpotCutoverEvidence::new(t.owner.reads.clone(), &accounting(), &symbol(), Some(closed));
        let refused = spot.venue().await.usdm;
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(t.venue.requests_total(), sent + 5, "only the Spot reads were sent");
        // No observer at all fails C6 by name.
        let none = SpotCutoverEvidence::new(t.owner.reads.clone(), &accounting(), &symbol(), None);
        assert_eq!(none.venue().await.usdm, Err("usdm_observer_missing".into()));
        t.venue.shutdown().await.unwrap();
    }

    /// T2a: successful reads whose values fail exactly their check.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_failing_value_fails_exactly_its_check() {
        let order =
            include_str!("../../../robson-connectors/src/binance/spot/testdata/open_orders.json")
                .replace("LTCBTC", "BTCUSDT");
        let list = include_str!(
            "../../../robson-connectors/src/binance/spot/testdata/open_order_list.json"
        );
        let margin = account_with(|a| a["accountType"] = serde_json::json!("MARGIN"));
        let locked = account_with(|a| a["balances"][0]["locked"] = serde_json::json!("0.10000000"));
        let without = EXCHANGE_INFO.replace(r#""STOP_LOSS","#, "");
        let cases: [(&str, &str, String, &str); 6] = [
            ("wrong account type", "/api/v3/account", margin, "c1"),
            ("STOP_LOSS unlisted", "/api/v3/exchangeInfo", without, "c1"),
            ("a BTC lock", "/api/v3/account", locked, "c4"),
            ("an open BTCUSDT order", "/api/v3/openOrders", order, "c4"),
            ("an open order list", "/api/v3/openOrderList", list.to_owned(), "c4"),
            ("an open USD-M algo order", FAPI[2], "[{}]".to_owned(), "c6"),
        ];
        for (case, path, body, check) in cases {
            let t = certificate().await;
            t.venue.script_next(path, 200, &body);
            let facts = t.evidence.venue().await;
            assert_eq!(failing(&facts), BTreeSet::from([check]), "{case}");
            assert_eq!(t.owner.used(), (72, 5), "{case}");
            t.venue.shutdown().await.unwrap();
        }
    }

    /// T2b: each read failure is its field's `Err`, never a value, and the
    /// other fields are still read: the commission refused; a commission
    /// whose two discount flags are both set (refused by the candidate's
    /// validation, so no envelope); C2 after a failed ACCOUNT (no second
    /// ACCOUNT, no commission); the triple failing after its ACCOUNT; the
    /// rules unparsable; the clock sample invalid; the USD-M permission
    /// missing.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_read_failure_is_its_fields_error() {
        let flags =
            include_str!("../../../robson-connectors/src/binance/spot/testdata/commission.json");
        // The commission refused, and a commission whose flags conflict.
        for (body, status, prefix) in [
            (COMMISSION, 400, "commission_read: Venue"),
            (flags, 200, "commission_refused"),
        ] {
            let t = certificate().await;
            t.venue.script_next("/api/v3/account/commission", status, body);
            let facts = t.evidence.venue().await;
            err_is(&facts.costs, prefix);
            assert!(facts.account.is_ok() && facts.rules.is_ok() && facts.clock.is_ok());
            assert_eq!(facts.usdm, Ok([0, 0, 0]));
            assert_eq!(failing(&facts), BTreeSet::from(["c2"]));
            t.venue.shutdown().await.unwrap();
        }
        // ACCOUNT refused: C2 depends on it and sends nothing more for it.
        let t = certificate().await;
        t.venue.script_next("/api/v3/account", 400, "{}");
        let facts = t.evidence.venue().await;
        err_is(&facts.account, "inventory: Venue");
        err_is(&facts.costs, "c2_needs_the_account");
        assert!(facts.rules.is_ok() && facts.clock.is_ok() && facts.usdm.is_ok());
        assert_eq!(paths(&t.venue)[..2], ["/api/v3/account", "/api/v3/exchangeInfo"]);
        assert_eq!(paths(&t.venue).len(), 5, "one ACCOUNT, the rules and C6 only");
        assert_eq!(t.owner.used(), (40, 2));
        t.venue.shutdown().await.unwrap();
        // The triple failing after its ACCOUNT: no partial inventory.
        let t = certificate().await;
        t.venue.script_next("/api/v3/openOrders", 400, "{}");
        let facts = t.evidence.venue().await;
        err_is(&facts.account, "inventory: Venue");
        err_is(&facts.costs, "c2_needs_the_account");
        assert!(facts.rules.is_ok() && facts.usdm.is_ok());
        let sent = paths(&t.venue);
        assert_eq!(sent[..3], [
            "/api/v3/account",
            "/api/v3/openOrders",
            "/api/v3/exchangeInfo"
        ]);
        assert!(!sent
            .iter()
            .any(|p| p == "/api/v3/account/commission" || p == "/api/v3/openOrderList"));
        t.venue.shutdown().await.unwrap();
        // The rules unparsable: C1's types and C3 fail, nothing else.
        let t = certificate().await;
        t.venue.script_next("/api/v3/exchangeInfo", 200, "{}");
        let facts = t.evidence.venue().await;
        err_is(&facts.order_types, "rules: Payload");
        err_is(&facts.rules, "rules: Payload");
        assert!(facts.account.is_ok() && facts.costs.is_ok() && facts.usdm.is_ok());
        assert_eq!(failing(&facts), BTreeSet::from(["c1", "c3"]));
        t.venue.shutdown().await.unwrap();
        // The clock sample no longer fits: C5 fails, and every signed read
        // with it; the unsigned rules and C6 are still read.
        let t = certificate().await;
        t.owner.publish_skewed(2, 30_000);
        let facts = t.evidence.venue().await;
        err_is(&facts.clock, "clock_sample_invalid");
        assert!(facts.account.is_err() && facts.costs.is_err());
        assert!(facts.rules.is_ok() && facts.usdm.is_ok());
        t.venue.shutdown().await.unwrap();
        // The USD-M key without its read permission names it.
        let t = certificate().await;
        let denied = r#"{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action."}"#;
        t.venue.script_next(FAPI[0], 401, denied);
        let facts = t.evidence.venue().await;
        err_is(&facts.usdm, "usdm_permission_missing");
        assert!(facts.account.is_ok() && facts.costs.is_ok() && facts.clock.is_ok());
        assert_eq!(failing(&facts), BTreeSet::from(["c6"]));
        t.venue.shutdown().await.unwrap();
    }

    /// T2b: one 20 s deadline for the whole call. The rules are held to
    /// their own 10 s bound; the held commission then ends at the call's
    /// deadline, never 10 s after its own start, and C6 sends nothing past
    /// it.
    #[tokio::test(flavor = "multi_thread")]
    async fn one_deadline_bounds_the_whole_report_read() {
        let t = certificate().await;
        t.venue.hold_next("/api/v3/exchangeInfo");
        t.venue.hold_next("/api/v3/account/commission");
        let began = Instant::now();
        let facts = t.evidence.venue().await;
        let took = began.elapsed();
        assert!(
            (Duration::from_millis(19_900)..Duration::from_millis(20_400)).contains(&took),
            "{took:?}"
        );
        assert!(facts.account.is_ok() && facts.clock.is_ok());
        err_is(&facts.rules, "rules: Expired");
        err_is(&facts.costs, "commission_read: Expired");
        err_is(&facts.usdm, "usdm_read_expired");
        assert!(!paths(&t.venue).iter().any(|p| p.starts_with("/fapi/")), "C6 sent past it");
        assert_eq!(t.venue.held(), 2);
        t.venue.shutdown().await.unwrap();
    }

    fn err_is<T: std::fmt::Debug>(field: &Result<T, String>, prefix: &str) {
        assert!(field.as_ref().is_err_and(|e| e.starts_with(prefix)), "{prefix}: {field:?}");
    }

    /// T3: C2's evidence identity is the call's own: its UID the ACCOUNT
    /// receipt's (not a configured one), its `as_of` the commission
    /// receipt's own receive wall capture, and the envelope carries it.
    #[tokio::test(flavor = "multi_thread")]
    async fn certificate_costs_bind_the_calls_own_receipts() {
        const CONFIGURED_UID: u64 = 4242;
        let t = certificate().await;
        let triple = t.owner.reads.inventory(soon(15_000)).await.unwrap();
        let observed = super::super::inventory_observation(&triple).unwrap();
        let uid: u64 = observed.uid.parse().unwrap();
        assert_ne!(uid, CONFIGURED_UID);
        let context = super::super::CostContext::of(&accounting(), &symbol());
        let (envelope, evidence, receive) =
            t.owner.reads.certified_costs(&context, uid, soon(10_000)).await.unwrap();
        assert_eq!(evidence.account().uid(), uid);
        assert_eq!(evidence.account().tenant(), Uuid::from_u128(4));
        assert_eq!(evidence.account().symbol(), &symbol());
        let wall = chrono::DateTime::from_timestamp(receive.wall_seconds, receive.wall_nanoseconds);
        assert_eq!(Some(evidence.as_of()), wall);
        assert_eq!(envelope.as_of, evidence.as_of());
        assert_eq!(envelope.fee_asset_policy, FeeAssetPolicy::Base);
        assert_eq!(t.owner.used(), (52, 4));
        t.venue.shutdown().await.unwrap();
    }

    /// C5's u = ⌈u2 / 2⌉ is the detector's account bound, computed here.
    #[test]
    fn the_clock_bound_is_the_detectors_account_bound() {
        let values = (0..=2_000_002_i128).step_by(997).chain([0, 1, 2, 3, 999_999_999, i128::MAX]);
        for u2 in values {
            assert_eq!(
                super::super::half_up(u2),
                crate::balance_reconciliation::account_u(u2),
                "{u2}"
            );
        }
    }
}
