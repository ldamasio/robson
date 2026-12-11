//! ADR-0056 step 8m-6 (C-1): `ROBSON_VENUE=binance_spot` through the real
//! `robsond` binary and its `main`, on PG16, against a loopback venue that
//! records every request and answers none usefully. What is asserted: the
//! selection builds the non-trading Spot daemon, its API answers in every mode
//! (the production probes need it), its route policy refuses by the mode,
//! nothing but reads reaches the venue, and every
//! refused start connects or writes nothing it should not.
//!
//! A `crash-points` build never runs in production, so the Spot client here is
//! the harness's loopback one (`ROBSON_HARNESS_VENUE_URL`, outside
//! production): the production identity rule is the factory's unit tests'.

#![cfg(all(feature = "postgres", feature = "crash-points"))]

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use robson_testkit::daemon_process::{database_url_through, DaemonProcess, DaemonSpec};
use serde_json::Value;
use sqlx::PgPool;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use uuid::Uuid;

const DAEMON_DEADLINE: Duration = Duration::from_secs(90);
const STEP: Duration = Duration::from_secs(60);
const TOKEN: &str = "spot-selection-token";
const TEST_LIMIT: Duration = Duration::from_secs(200);


async fn within<T>(test: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(TEST_LIMIT, test)
        .await
        .expect("the test exceeded its limit")
}

/// A loopback venue: records each request's method and path, answers 503.
/// Paths are not compared here: the connector's inertness fence keeps Spot
/// endpoints named only inside its module. Every mutation Binance Spot has
/// (order, cancel, user-data stream) is a POST, PUT or DELETE.
struct LoopbackVenue {
    url: String,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

impl LoopbackVenue {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind loopback venue");
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let recording = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let recording = Arc::clone(&recording);
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 65_536 {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let line = String::from_utf8_lossy(&head);
                    let mut parts = line.lines().next().unwrap_or_default().split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let target = parts.next().unwrap_or_default();
                    let path = target.split('?').next().unwrap_or_default().to_string();
                    recording.lock().unwrap().push((method, path));
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\
                              connection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });
        Self { url, seen }
    }

    fn requests(&self) -> Vec<(String, String)> {
        self.seen.lock().unwrap().clone()
    }

    /// Only reads reached the venue: no order, cancel or user-data stream.
    fn only_non_trading(&self) -> Result<(), String> {
        let refused: Vec<_> =
            self.requests().into_iter().filter(|(method, _)| method != "GET").collect();
        if refused.is_empty() {
            Ok(())
        } else {
            Err(format!("{refused:?}"))
        }
    }
}

fn work_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("spot-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("work dir");
    dir
}

/// The daemon of `ROBSON_VENUE=binance_spot` on `venue`, with `extra` set and
/// `removed` unset after the harness's defaults.
async fn spot_daemon(
    pool: &PgPool,
    tenant: Uuid,
    venue: &LoopbackVenue,
    extra: &[(&str, &str)],
    removed: &[&str],
) -> DaemonProcess {
    // Applied in order after the harness's defaults: a later value wins.
    let extra_env: Vec<(String, String)> = [
        ("ROBSON_VENUE", "binance_spot"),
        ("ROBSON_MARKET_DATA_SYMBOLS", "BTCUSDT"),
        ("ROBSON_LEGACY_API_TOKEN", TOKEN),
    ]
    .iter()
    .chain(extra)
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let mut removed_env = vec!["ROBSON_BINANCE_USE_TESTNET".to_string()];
    removed_env.extend(removed.iter().map(|name| name.to_string()));
    let spec = DaemonSpec {
        binary: PathBuf::from(env!("CARGO_BIN_EXE_robsond")),
        work_dir: work_dir(),
        database_url: database_url(pool).await,
        tenant_id: tenant,
        venue_url: venue.url.clone(),
        crash_point: None,
        deadline: DAEMON_DEADLINE,
        extra_env,
        removed_env,
        dotenv: String::new(),
    };
    DaemonProcess::spawn(&spec).expect("spawn robsond")
}

/// The test database's URL, as `sqlx::test` named it, on its server's address.
async fn database_url(pool: &PgPool) -> String {
    let base = std::env::var("DATABASE_URL").expect("the environment supplies DATABASE_URL");
    let options = pool.connect_options();
    let database = options.get_database().expect("sqlx::test names its database");
    let server = tokio::net::lookup_host((options.get_host(), options.get_port()))
        .await
        .expect("resolve the test database host")
        .next()
        .expect("the test database host has an address");
    database_url_through(&base, server, database).expect("the test database URL")
}

/// A predecessor that stopped clean, as between deploys: the start is unfenced.
async fn clean_predecessor(pool: &PgPool, tenant: Uuid) {
    sqlx::query(
        "INSERT INTO process_epochs (epoch_id, tenant_id, binary_version, clean_stop_at, \
         marker_version) VALUES ($1, $2, 'spot-seed', NOW(), 2)",
    )
    .bind(Uuid::now_v7())
    .bind(tenant)
    .execute(pool)
    .await
    .expect("seed a clean predecessor");
}

async fn epochs(pool: &PgPool, tenant: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM process_epochs WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A complete cutover run bound to its account (as 8m-5 leaves it).
async fn certified(pool: &PgPool, tenant: Uuid) {
    let run = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounting_state (tenant_id,venue_id,budget_model) \
         VALUES ($1,'binance:spot','net_from_start_non_expanding_v1')",
    )
    .bind(tenant)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO venue_cutovers (cutover_id,tenant_id,venue_id,account_scope,state,month,\
         uid,report,report_hash,generation,generation_hash,v1,budget_model,previous_basis,\
         quote_total,basis,command_id,epoch_id,created_at) VALUES ($1,$2,'binance:spot','operated',\
         'pending',DATE '2026-12-01','4242','{}',repeat('0',64),'{\"schema_version\": 1}',\
         repeat('0',64),0,'net_from_start_non_expanding_v1',0,0,0,gen_random_uuid(),\
         gen_random_uuid(),TIMESTAMPTZ '2026-12-10T11:00:00Z')",
    )
    .bind(run)
    .bind(tenant)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE venue_cutovers SET state='complete',completed_at=now(),observations='{}' \
         WHERE cutover_id=$1",
    )
    .bind(run)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO venue_accounts (venue_id,account_scope,tenant_id,uid,bound_at,cutover_id) \
         VALUES ('binance:spot','operated',$1,'4242',now(),$2)",
    )
    .bind(tenant)
    .bind(run)
    .execute(pool)
    .await
    .unwrap();
}

async fn status(daemon: &DaemonProcess, method: reqwest::Method, path: &str) -> (u16, Value) {
    let response = reqwest::Client::new()
        .request(method, format!("{}{path}", daemon.api_url()))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({ "reason": "C-1 selection test" }))
        .timeout(STEP)
        .send()
        .await
        .unwrap_or_else(|error| panic!("{path}: {error}\n{}", daemon.log_tail()));
    let code = response.status().as_u16();
    (code, response.json().await.unwrap_or(Value::Null))
}

async fn stop_clean(daemon: &DaemonProcess) {
    daemon.send_signal("TERM").expect("signal");
    let exit = daemon.wait_exit(Duration::from_secs(40)).await.expect("it stops by itself");
    assert!(exit.success(), "{exit}\n{}", daemon.log_tail());
    assert!(daemon.log().contains("Stop: clean, epoch marked"), "{}", daemon.log_tail());
}

/// `ROBSON_VENUE=binance_spot` with no cutover run: the non-trading daemon in
/// cutover mode, its health and GETs answering, its mutating routes refused
/// by the mode, the certificate absent until C-1b (503), only budgeted reads
/// on the venue, and a clean stop.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn main_selects_a_non_trading_spot_daemon(pool: PgPool) {
    within(async move {
        let tenant = Uuid::now_v7();
        clean_predecessor(&pool, tenant).await;
        let venue = LoopbackVenue::start().await;
        let daemon = spot_daemon(&pool, tenant, &venue, &[], &[]).await;
        daemon.wait_ready(STEP).await.expect("the Spot daemon serves its health");
        assert!(daemon.log().contains("Binance Spot selected"), "{}", daemon.log_tail());
        assert_eq!(status(&daemon, reqwest::Method::GET, "/readyz").await.0, 200);
        // Admitted by the mode's route policy; the certificate wants a
        // verified identity, which the legacy token is not.
        let (code, body) = status(&daemon, reqwest::Method::GET, "/venue/cutover").await;
        assert_eq!(code, 401, "{body}");
        assert_eq!(body["error"], "a verified identity is required", "{body}");
        let (code, body) = status(&daemon, reqwest::Method::POST, "/positions").await;
        assert_eq!(code, 409, "{body}");
        assert_eq!(body["error"], "cutover_mode", "{body}");
        assert_eq!(epochs(&pool, tenant).await, 2, "the seed and this start's epoch");
        stop_clean(&daemon).await;
        venue.only_non_trading().expect("only budgeted reads reached the venue");
    })
    .await;
}

/// A complete run bound to its account: pre-activation, the API still
/// serving, the re-anchor absent until C-1c (503), arm refused by the mode.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_certified_spot_daemon_still_serves_health(pool: PgPool) {
    within(async move {
        let tenant = Uuid::now_v7();
        clean_predecessor(&pool, tenant).await;
        certified(&pool, tenant).await;
        let venue = LoopbackVenue::start().await;
        let daemon = spot_daemon(&pool, tenant, &venue, &[], &[]).await;
        daemon
            .wait_ready(STEP)
            .await
            .expect("a certified Spot daemon serves its health");
        let (code, body) = status(&daemon, reqwest::Method::POST, "/venue/cash-reanchor").await;
        assert_eq!(code, 503, "{body}");
        let (code, body) = status(&daemon, reqwest::Method::POST, "/positions").await;
        assert_eq!(code, 409, "{body}");
        assert_eq!(body["error"], "pre_activation", "{body}");
        stop_clean(&daemon).await;
        venue.only_non_trading().expect("only budgeted reads reached the venue");
    })
    .await;
}

/// Without the tenant the start connects to nothing and sends nothing.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn binance_spot_without_a_tenant_or_database_starts_nothing(pool: PgPool) {
    within(async move {
        let tenant = Uuid::now_v7();
        for removed in ["PROJECTION_TENANT_ID", "DATABASE_URL"] {
            let venue = LoopbackVenue::start().await;
            let daemon = spot_daemon(&pool, tenant, &venue, &[], &[removed]).await;
            let exit = daemon.wait_exit(STEP).await.expect("it refuses to start");
            assert!(!exit.success(), "{removed}: {exit}");
            let log = daemon.log_tail();
            assert!(
                log.contains("requires DATABASE_URL and the tenant")
                    || log.contains("PROJECTION_TENANT_ID required"),
                "{removed}: {log}"
            );
            assert!(venue.requests().is_empty(), "{removed}: {:?}", venue.requests());
        }
        assert_eq!(epochs(&pool, tenant).await, 0);
    })
    .await;
}

/// An identity that is not the harness's loopback and not production
/// mainnet: refused after the connection, before an epoch, a write or a
/// venue request.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_wrong_spot_identity_writes_nothing(pool: PgPool) {
    within(async move {
        let tenant = Uuid::now_v7();
        clean_predecessor(&pool, tenant).await;
        let venue = LoopbackVenue::start().await;
        let daemon = spot_daemon(&pool, tenant, &venue, &[], &["ROBSON_HARNESS_VENUE_URL"]).await;
        let exit = daemon.wait_exit(STEP).await.expect("it refuses to start");
        assert!(!exit.success(), "{exit}");
        assert!(
            daemon
                .log_tail()
                .contains("ROBSON_VENUE=binance_spot requires ROBSON_ENV=production"),
            "{}",
            daemon.log_tail()
        );
        assert_eq!(epochs(&pool, tenant).await, 1, "the seed only");
        assert!(venue.requests().is_empty(), "{:?}", venue.requests());
    })
    .await;
}

/// The API's port taken: the start asks its own stop, marks its epoch clean
/// and exits; nothing but budgeted reads reached the venue.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_spot_api_that_cannot_bind_stops_cleanly(pool: PgPool) {
    within(async move {
        let tenant = Uuid::now_v7();
        clean_predecessor(&pool, tenant).await;
        let taken = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("hold a port");
        let port = taken.local_addr().unwrap().port().to_string();
        let venue = LoopbackVenue::start().await;
        let daemon = spot_daemon(&pool, tenant, &venue, &[("ROBSON_API_PORT", &port)], &[]).await;
        let exit = daemon.wait_exit(STEP).await.expect("it stops by itself");
        assert!(exit.success(), "{exit}\n{}", daemon.log_tail());
        let log = daemon.log();
        assert!(log.contains("Non-trading API not served"), "{}", daemon.log_tail());
        assert!(log.contains("Stop: clean, epoch marked"), "{}", daemon.log_tail());
        drop(taken);
        venue.only_non_trading().expect("only budgeted reads reached the venue");
    })
    .await;
}
