//! C-7 (C7-DESIGN-r2): the December → B → January rehearsal through the real
//! `robsond` binary and its `main`, on PG16, against the loopback venue of
//! `robson_testkit::spot_rehearsal_venue`. Every process (P1..P4) runs on one
//! database: P1 certifies the real current month M at basis 0 with C-1b's
//! production evidence (a verified identity through the loopback JWKS, S1);
//! the later processes run at a constant wall offset (S2) and cross B, restart
//! across it, or start late, through C-3a's composed boundary path.
//!
//! Evidence is SQL, the log, `/healthz`, `/metrics` and the loopback's records.
//! Rule C (§1.4): `/status` syncs engine capital, so a process's first
//! `/status` comes only after its poll's own `Applied` line and
//! `robsond_engine_capital_sync_total{result="applied"} = 1`.

#![cfg(all(feature = "postgres", feature = "crash-points"))]

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use chrono::{DateTime, Datelike as _, Months, NaiveDate, TimeDelta, Utc};
use robson_testkit::{
    daemon_process::{database_url_through, DaemonProcess, DaemonSpec},
    spot_rehearsal_venue::{Account, Phase, Route, SpotRehearsalVenue},
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

/// Each process's hard deadline (§3).
const PROCESS_DEADLINE: Duration = Duration::from_secs(300);
/// The waits within a process, bounded below its deadline.
const PROCESS_WAIT: Duration = Duration::from_secs(280);
const READY: Duration = Duration::from_secs(60);
const TEST_LIMIT: Duration = Duration::from_secs(1_500);
const LEGACY: &str = "c7-legacy-token";
const OPERATOR: &str = "c7-operator@robson.test";
const OTHER: &str = "other@robson.test";
const CLIENT: &str = "c7-test-client";
const SUBJECT: &str = "c7-operator-sub";
/// U.
const UID: &str = "354937868";
const NET: &str = "net_from_start_non_expanding_v1";
const VENUE: &str = "binance:spot";
const MONTH_STREAM: &str = "system:month_boundary:";
const JWKS: &str = include_str!("../src/testdata/test_rsa_key_pub.jwk.json");
const SIGNING_KEY: &[u8] = include_bytes!("../src/testdata/test_rsa_key.pem");
/// The report's checks (`cutover_report.rs`).
const CHECKS: [&str; 14] = [
    "c1", "c2", "c3", "c4", "c5", "c6", "c7", "c8", "c9a", "c9b", "c9c", "c9d", "c10", "sd14",
];

/// Q: the loopback account's quote total.
fn q() -> Decimal {
    dec!(1805)
}

fn b_of(month: NaiveDate) -> DateTime<Utc> {
    month.and_hms_opt(0, 0, 0).expect("midnight").and_utc()
}

fn next(month: NaiveDate) -> NaiveDate {
    month.checked_add_months(Months::new(1)).expect("a next month")
}

fn month_of(at: DateTime<Utc>) -> NaiveDate {
    NaiveDate::from_ymd_opt(at.year(), at.month(), 1).expect("a first day")
}

fn ms(at: DateTime<Utc>) -> i64 {
    at.timestamp_millis()
}

fn stream_key(month: NaiveDate) -> String {
    format!("{MONTH_STREAM}{:04}-{:02}", month.year(), month.month())
}

/// `boundary::reset_command_id` on Binance Spot, recomputed: v16's
/// `month_reset:binance_spot:YYYY-MM` as a UUID.
fn reset_command_id(month: NaiveDate) -> Uuid {
    let name = format!("month_reset:binance_spot:{:04}-{:02}", month.year(), month.month());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&Sha256::digest(name.as_bytes())[..16]);
    uuid::Builder::from_bytes(bytes)
        .with_variant(uuid::Variant::RFC4122)
        .into_uuid()
}

/// A decimal from a JSON string or number.
fn decimal(value: &Value) -> Decimal {
    match value {
        Value::String(text) => text.parse().unwrap_or_else(|_| panic!("a decimal: {value}")),
        Value::Number(number) => number.to_string().parse().expect("a decimal"),
        _ => panic!("not a decimal: {value}"),
    }
}

/// An RS256 Google-shaped ID token for `email`, signed with the test key.
fn token(email: &str) -> String {
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("test-key-1".to_string());
    let now = Utc::now().timestamp();
    let claims = json!({
        "sub": SUBJECT,
        "email": email,
        "email_verified": true,
        "iss": "https://accounts.google.com",
        "aud": CLIENT,
        "iat": now,
        "exp": now + 3_600,
    });
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(SIGNING_KEY).expect("the test key");
    jsonwebtoken::encode(&header, &claims, &key).expect("a token")
}

/// The log without its ANSI styling.
fn plain(log: &str) -> String {
    let mut out = String::with_capacity(log.len());
    let mut chars = log.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// One capital-owner sync line (`capital_owner.rs`).
#[derive(Debug, Clone, PartialEq)]
enum Capital {
    Applied { month: NaiveDate, basis: Decimal },
    Unchanged { month: NaiveDate, result: String },
}

impl Capital {
    fn month(&self) -> NaiveDate {
        match self {
            Capital::Applied { month, .. } | Capital::Unchanged { month, .. } => *month,
        }
    }
}

fn field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let at = line.find(&format!(" {name}="))? + name.len() + 2;
    line[at..].split_whitespace().next()
}

/// The capital owner's sync lines of `log`, in order.
fn capital_lines(log: &str) -> Vec<Capital> {
    plain(log)
        .lines()
        .filter_map(|line| {
            if line.contains("engine capital set from the balance snapshot") {
                let basis = field(line, "basis")?.strip_prefix("Some(")?.strip_suffix(')')?;
                Some(Capital::Applied {
                    month: field(line, "month")?.parse().ok()?,
                    basis: basis.parse().ok()?,
                })
            } else if line.contains("engine capital unchanged by the balance snapshot") {
                Some(Capital::Unchanged {
                    month: field(line, "month")?.parse().ok()?,
                    result: field(line, "result")?.trim_matches('"').to_string(),
                })
            } else {
                None
            }
        })
        .collect()
}

/// §6: which wall reader missed the offset, from the newest capital line's
/// month and the newest pending row's month, once the wall passed B_K.
fn seam_diagnostic(
    lines: &[Capital],
    pending: Option<NaiveDate>,
    k: NaiveDate,
) -> Option<&'static str> {
    let synced = lines.last().map(Capital::month);
    if synced == Some(k) && pending.is_none_or(|p| p < k) {
        Some("wall seam not applied at the poll tick")
    } else if pending == Some(k) && synced.is_none_or(|s| s < k) {
        Some("wall seam not applied at balance_now")
    } else {
        None
    }
}

fn work_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("c7-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("work dir");
    dir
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

/// §3: P1 never starts within [real B − 10 min, real B + 2 min].
async fn away_from_a_real_boundary() {
    loop {
        let now = Utc::now();
        let (this, coming) = (b_of(month_of(now)), b_of(next(month_of(now))));
        let wake = if now < this + TimeDelta::minutes(2) {
            this + TimeDelta::minutes(2)
        } else if now > coming - TimeDelta::minutes(10) {
            coming + TimeDelta::minutes(2)
        } else {
            return;
        };
        eprintln!("C7 waits for {wake}, away from a real boundary");
        tokio::time::sleep((wake - now).to_std().unwrap_or_default()).await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seed {
    /// No reset of M: P1's first tick writes M's zero reset.
    Z,
    /// The legacy reset of M already landed.
    L,
}

/// One running (or stopped) daemon process.
struct Proc {
    tag: &'static str,
    phase: Phase,
    daemon: DaemonProcess,
    offset_ms: i64,
    epoch: Uuid,
    started: Instant,
}

impl Proc {
    /// The daemon's wall: real time plus its offset.
    fn wall(&self) -> DateTime<Utc> {
        Utc::now() + TimeDelta::milliseconds(self.offset_ms)
    }

    fn log(&self) -> String {
        plain(&self.daemon.log())
    }

    fn deadline(&self) -> Instant {
        self.started + PROCESS_WAIT
    }
}

type Snapshot = (
    String,
    i32,
    Option<Decimal>,
    Option<i32>,
    Option<Decimal>,
    Option<i32>,
    Option<Decimal>,
    DateTime<Utc>,
    DateTime<Utc>,
);
type Revision = (
    Decimal,
    Decimal,
    Decimal,
    DateTime<Utc>,
    i32,
    String,
    DateTime<Utc>,
    String,
    i64,
    Uuid,
    i64,
    i32,
);
type MonthRow = (Decimal, Decimal, String, Option<DateTime<Utc>>);
type StreamRow = (i64, String, Option<Uuid>, String, Value);
/// `venue_cutovers (state, month, uid, previous_basis, quote_total, basis,
/// command_id, cutover_id)`.
type RunRow = (String, NaiveDate, String, Decimal, Decimal, Decimal, Uuid, Uuid);

/// The rehearsal's database, venue and identities.
struct Rehearsal {
    pool: PgPool,
    tenant: Uuid,
    seed: Seed,
    venue: SpotRehearsalVenue,
    url: String,
    valid: String,
    other: String,
    http: reqwest::Client,
    /// M, from `activation_bases` once certified (the real month before).
    month: NaiveDate,
    /// The run and its command id `c`.
    run: Uuid,
    command: Uuid,
    /// Seed L's legacy reset key.
    legacy_key: Option<String>,
    processes: usize,
}

impl Rehearsal {
    async fn new(pool: PgPool, seed: Seed) -> Self {
        let account = Account {
            uid: UID.to_string(),
            quote: q().to_string(),
        };
        let venue = SpotRehearsalVenue::start(&account, JWKS.to_string()).await.expect("venue");
        let url = database_url(&pool).await;
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(120))
            .build()
            .expect("a client");
        Self {
            pool,
            tenant: Uuid::now_v7(),
            seed,
            venue,
            url,
            valid: token(OPERATOR),
            other: token(OTHER),
            http,
            month: month_of(Utc::now()),
            run: Uuid::nil(),
            command: Uuid::nil(),
            legacy_key: None,
            processes: 0,
        }
    }

    /// Seed Z: a clean predecessor and M−1's stamped NET row; Seed L adds
    /// the legacy M reset as `cutover_tx_pg_tests.rs` writes it.
    async fn seed(&mut self) {
        let month = self.month;
        sqlx::query(
            "INSERT INTO process_epochs (epoch_id, tenant_id, binary_version, clean_stop_at, \
             marker_version) VALUES ($1, $2, 'c7-seed', NOW(), 2)",
        )
        .bind(Uuid::now_v7())
        .bind(self.tenant)
        .execute(&self.pool)
        .await
        .expect("a clean predecessor");
        let before = month.checked_sub_months(Months::new(1)).expect("M-1");
        let stamped = "INSERT INTO monthly_state (year, month, capital_base, \
                       monthly_budget_model, boundary_reset_at) VALUES ($1, $2, 0, $3, $4)";
        sqlx::query(stamped)
            .bind(before.year() as i16)
            .bind(before.month() as i16)
            .bind(NET)
            .bind(b_of(before))
            .execute(&self.pool)
            .await
            .expect("M-1's row");
        if self.seed == Seed::Z {
            return;
        }
        let key: String = sqlx::query_scalar(
            "INSERT INTO event_log (tenant_id, stream_key, seq, event_type, payload, occurred_at, \
             ingested_at, idempotency_key) VALUES ($1, $2, 1, 'month_boundary_reset', $3, now(), \
             now(), gen_random_uuid()::TEXT) RETURNING idempotency_key",
        )
        .bind(self.tenant)
        .bind(stream_key(month))
        .bind(json!({
            "type": "month_boundary_reset",
            "capital_base": "0",
            "carried_positions_risk": "0"
        }))
        .fetch_one(&self.pool)
        .await
        .expect("the legacy reset");
        sqlx::query(stamped)
            .bind(month.year() as i16)
            .bind(month.month() as i16)
            .bind(NET)
            .bind(Utc::now())
            .execute(&self.pool)
            .await
            .expect("M's row");
        sqlx::query(
            "INSERT INTO stream_state (stream_key, tenant_id, last_seq) VALUES ($1, $2, 1)",
        )
        .bind(stream_key(month))
        .bind(self.tenant)
        .execute(&self.pool)
        .await
        .expect("M's stream");
        self.legacy_key = Some(key);
    }

    /// Open `tag`'s window and spawn it at wall `at` (P1: the real wall,
    /// no offset), then wait for its health.
    async fn spawn(&mut self, tag: &'static str, phase: Phase, at: Option<DateTime<Utc>>) -> Proc {
        let mut extra: Vec<(String, String)> = [
            ("ROBSON_VENUE", "binance_spot".to_string()),
            ("ROBSON_MARKET_DATA_SYMBOLS", "BTCUSDT".to_string()),
            ("ROBSON_ALLOWED_EMAIL", OPERATOR.to_string()),
            ("ROBSON_GOOGLE_CLI_CLIENT_ID", CLIENT.to_string()),
            ("ROBSON_HARNESS_JWKS_URL", self.venue.jwks_url()),
            ("ROBSON_LEGACY_API_TOKEN", LEGACY.to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let offset_ms = at.map_or(0, |at| ms(at) - ms(Utc::now()));
        if at.is_some() {
            extra.push(("ROBSON_HARNESS_WALL_OFFSET_MS".into(), offset_ms.to_string()));
        }
        let spec = DaemonSpec {
            binary: PathBuf::from(env!("CARGO_BIN_EXE_robsond")),
            work_dir: work_dir(),
            database_url: self.url.clone(),
            tenant_id: self.tenant,
            venue_url: self.venue.url(),
            crash_point: None,
            deadline: PROCESS_DEADLINE,
            extra_env: extra,
            removed_env: vec!["ROBSON_BINANCE_USE_TESTNET".to_string()],
            dotenv: String::new(),
        };
        self.venue.begin(tag, phase, offset_ms);
        let started = Instant::now();
        let daemon = DaemonProcess::spawn(&spec).expect("spawn robsond");
        daemon
            .wait_ready(READY)
            .await
            .unwrap_or_else(|e| panic!("{tag} not ready: {e}"));
        let epochs: Vec<Uuid> = sqlx::query_scalar(
            "SELECT epoch_id FROM process_epochs WHERE tenant_id = $1 ORDER BY epoch_seq",
        )
        .bind(self.tenant)
        .fetch_all(&self.pool)
        .await
        .expect("epochs");
        self.processes += 1;
        assert_eq!(epochs.len(), self.processes + 1, "{tag}: the seed and one epoch per process");
        let epoch = *epochs.last().expect("this process's epoch");
        Proc {
            tag,
            phase,
            daemon,
            offset_ms,
            epoch,
            started,
        }
    }

    async fn call(
        &self,
        proc: &Proc,
        method: reqwest::Method,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut request = self.http.request(method, format!("{}{path}", proc.daemon.api_url()));
        if let Some(bearer) = bearer {
            request = request.bearer_auth(bearer);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .unwrap_or_else(|e| panic!("{} {path}: {e}\n{}", proc.tag, proc.daemon.log_tail()));
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    /// `robsond_engine_capital_sync_total{result}` from `/metrics`: `None`
    /// when unanswered.
    async fn try_syncs(&self, proc: &Proc, result: &str) -> Option<u64> {
        let url = format!("{}/metrics", proc.daemon.api_url());
        let text = self.http.get(url).send().await.ok()?.text().await.ok()?;
        let sample = format!("robsond_engine_capital_sync_total{{result=\"{result}\"}} ");
        let value = text.lines().find_map(|line| line.strip_prefix(&sample));
        let value = value.map(|value| value.trim().parse::<Decimal>().expect("a count"));
        Some(value.map_or(0, |value| u64::try_from(value).expect("a whole count")))
    }

    async fn syncs(&self, proc: &Proc, result: &str) -> u64 {
        self.try_syncs(proc, result)
            .await
            .unwrap_or_else(|| panic!("{}: /metrics", proc.tag))
    }

    async fn marker(&self, epoch: Uuid) -> Option<i16> {
        sqlx::query_scalar("SELECT marker_version FROM process_epochs WHERE epoch_id = $1")
            .bind(epoch)
            .fetch_one(&self.pool)
            .await
            .expect("the epoch")
    }

    async fn snapshot(&self, month: NaiveDate) -> Option<Snapshot> {
        sqlx::query_as(
            "SELECT state, revision, effective_basis, reset_revision, reset_basis, \
             published_revision, published_basis, as_of, pending_since FROM boundary_snapshots \
             WHERE tenant_id = $1 AND venue_id = $2 AND month = $3",
        )
        .bind(self.tenant)
        .bind(VENUE)
        .bind(month)
        .fetch_optional(&self.pool)
        .await
        .expect("snapshot")
    }

    async fn snapshot_months(&self) -> Vec<(NaiveDate, DateTime<Utc>, String, i32)> {
        sqlx::query_as(
            "SELECT month, as_of, state, revision FROM boundary_snapshots WHERE tenant_id = $1 \
             ORDER BY month",
        )
        .bind(self.tenant)
        .fetch_all(&self.pool)
        .await
        .expect("snapshots")
    }

    async fn revisions(&self, month: NaiveDate) -> Vec<Revision> {
        sqlx::query_as(
            "SELECT r.basis, r.quote_b, r.mark_price, r.mark_kline_open_time, r.carried_count, \
             r.budget_model, r.computed_at, r.computed_clock_verdict, \
             r.computed_clock_wall_delta_ms, c.process_epoch, c.receive_wall_seconds, \
             c.receive_wall_nanoseconds FROM boundary_snapshot_revisions r JOIN clock_samples c \
             ON c.sample_id = r.computed_clock_sample_id \
             WHERE r.tenant_id = $1 AND r.venue_id = $2 AND r.month = $3 ORDER BY r.revision",
        )
        .bind(self.tenant)
        .bind(VENUE)
        .bind(month)
        .fetch_all(&self.pool)
        .await
        .expect("revisions")
    }

    async fn month_row(&self, month: NaiveDate) -> Option<MonthRow> {
        sqlx::query_as(
            "SELECT capital_base, month_peak_net, monthly_budget_model, boundary_reset_at \
             FROM monthly_state WHERE year = $1 AND month = $2",
        )
        .bind(month.year() as i16)
        .bind(month.month() as i16)
        .fetch_optional(&self.pool)
        .await
        .expect("monthly_state")
    }

    async fn stream(&self, month: NaiveDate) -> Vec<StreamRow> {
        sqlx::query_as(
            "SELECT seq, event_type, command_id, idempotency_key, payload FROM event_log \
             WHERE tenant_id = $1 AND stream_key = $2 ORDER BY seq",
        )
        .bind(self.tenant)
        .bind(stream_key(month))
        .fetch_all(&self.pool)
        .await
        .expect("stream")
    }

    async fn activation(&self) -> Vec<(NaiveDate, Decimal, Decimal, Decimal, String)> {
        sqlx::query_as(
            "SELECT month, previous_basis, quote_total, basis, state FROM activation_bases \
             WHERE tenant_id = $1",
        )
        .bind(self.tenant)
        .fetch_all(&self.pool)
        .await
        .expect("activation_bases")
    }

    /// §6: the stage, the wall, the log tail, the records, the counters and
    /// the rows, with the seam diagnostic once the wall passed B_K.
    async fn diagnose(&self, proc: &Proc, stage: &str, k: Option<NaiveDate>) -> String {
        let log = proc.log();
        let lines = capital_lines(&log);
        let rows = self.snapshot_months().await;
        let newest = rows.last().map(|row| row.0);
        let seam = k
            .filter(|k| proc.wall() >= b_of(*k))
            .and_then(|k| seam_diagnostic(&lines, newest, k))
            .unwrap_or("no seam diagnostic");
        let records: Vec<_> = self
            .venue
            .records(proc.tag)
            .into_iter()
            .map(|r| (r.start_time(), r.method, r.route, r.status))
            .collect();
        let mut syncs = Vec::new();
        for result in [
            "applied",
            "stale",
            "invalid",
            "other_month",
            "refused",
            "failure",
        ] {
            syncs.push((result, self.try_syncs(proc, result).await));
        }
        let mut tail: Vec<&str> = log.lines().rev().take(80).collect();
        tail.reverse();
        format!(
            "{} {stage} at wall {}: {seam}\ncapital lines: {lines:?}\nsnapshots: {rows:?}\n\
             records: {records:?}\nsyncs: {syncs:?}\nlog:\n{}",
            proc.tag,
            proc.wall(),
            tail.join("\n")
        )
    }

    /// Rule C (§1.4): the poll's own `Applied` line for (K, Q) and the
    /// counter at 1, waited for on the log and `/metrics` only; then
    /// `/status` (capital Q, basis valid), whose sync is `Stale`: the counter
    /// stays 1 and K's line is the process's only `Applied` one.
    async fn rule_c(&self, proc: &Proc, k: NaiveDate) {
        let applied = Capital::Applied { month: k, basis: q() };
        loop {
            let lines = capital_lines(&proc.daemon.log());
            if lines.contains(&applied) && self.syncs(proc, "applied").await == 1 {
                break;
            }
            if Instant::now() > proc.deadline() {
                panic!("{}", self.diagnose(proc, &format!("rule C for {k}"), Some(k)).await);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let (code, status) = self.call(proc, reqwest::Method::GET, "/status", None, None).await;
        assert_eq!(code, 200, "{}: {status}", proc.tag);
        assert_eq!(decimal(&status["capital_base"]), q(), "{}: {status}", proc.tag);
        assert_eq!(status["monthly_budget_basis_invalid"], false, "{}: {status}", proc.tag);
        assert_eq!(self.syncs(proc, "applied").await, 1, "{}: /status synced Stale", proc.tag);
        let applied_lines: Vec<_> = capital_lines(&proc.daemon.log())
            .into_iter()
            .filter(|line| matches!(line, Capital::Applied { .. }))
            .collect();
        assert_eq!(applied_lines, [applied], "{}: one Applied line", proc.tag);
    }

    /// §3.3: a mutation with the verified token answers 409
    /// `pre_activation` and reaches the venue with nothing but TIME.
    async fn assert_gate_closed(&self, proc: &Proc) {
        let before = self.venue.count(proc.tag);
        let arm = json!({ "symbol": "BTCUSDT", "side": "LONG" });
        let (code, body) = self
            .call(proc, reqwest::Method::POST, "/positions", Some(&self.valid), Some(arm))
            .await;
        assert_eq!((code, &body["error"]), (409, &json!("pre_activation")), "{}: {body}", proc.tag);
        let after = self.venue.records(proc.tag);
        assert!(
            after[before..].iter().all(|r| r.route == Route::Time),
            "{}: {after:?}",
            proc.tag
        );
    }

    /// SIGTERM; exit 0, the clean stop's line and marker 2; the window closed.
    async fn stop(&self, proc: Proc) -> Proc {
        proc.daemon.send_signal("TERM").expect("signal");
        self.exited(proc).await
    }

    /// The process's own exit: 0, clean, marker 2; its window closed.
    async fn exited(&self, proc: Proc) -> Proc {
        let exit = proc.daemon.wait_exit(Duration::from_secs(60)).await.unwrap_or_else(|e| {
            panic!("{} did not stop: {e}", proc.tag);
        });
        assert!(exit.success(), "{}: {exit}\n{}", proc.tag, proc.daemon.log_tail());
        assert!(proc.log().contains("Stop: clean, epoch marked"), "{}", proc.daemon.log_tail());
        assert_eq!(self.marker(proc.epoch).await, Some(2), "{}: the clean marker", proc.tag);
        self.venue.end(proc.tag);
        proc
    }

    /// §3.2: every request of `tag` a GET of its phase answered 200, signed
    /// ones validly, none rejected or unserved, and the klines' `startTime`
    /// values exactly `klines`.
    fn assert_process_requests(&self, proc: &Proc, klines: &[i64]) {
        let records = self.venue.records(proc.tag);
        for record in &records {
            assert_eq!(record.method, "GET", "{}: {record:?}", proc.tag);
            assert!(proc.phase.serves(record.route), "{}: {record:?}", proc.tag);
            assert_eq!(record.status, 200, "{}: {record:?}", proc.tag);
            assert_eq!(
                record.signature,
                record.route.signed().then_some(true),
                "{}: {record:?}",
                proc.tag
            );
        }
        assert_eq!(self.venue.rejected(proc.tag), 0, "{}", proc.tag);
        assert_eq!(self.venue.unserved(proc.tag), 0, "{}", proc.tag);
        let starts: Vec<i64> = records
            .iter()
            .filter(|r| r.route == Route::Klines)
            .map(|r| r.start_time().expect("a startTime"))
            .collect();
        assert_eq!(starts, klines, "{}: the klines", proc.tag);
    }

    /// At the test's end: nothing outside a window, nothing rejected on the
    /// JWKS listener, which served each process.
    fn assert_quiet_outside(&self) {
        assert_eq!(self.venue.outside(), 0, "{:?}", self.venue.all_records());
        let (served, rejected) = self.venue.jwks();
        assert_eq!(rejected, 0, "the JWKS listener rejected a request");
        assert!(served >= self.processes, "{served} JWKS reads for {} processes", self.processes);
    }

    /// §1.4 `stream_m(seed)`: M's stream holds exactly the reset, then the
    /// run's recalibration under `c` (0 → 0, wallet Q).
    async fn assert_stream_m(&self) {
        let events = self.stream(self.month).await;
        assert_eq!(events.len(), 2, "{events:?}");
        let (seq, kind, command, key, payload) = &events[0];
        assert_eq!(kind, "month_boundary_reset", "{events:?}");
        assert_eq!(decimal(&payload["capital_base"]), Decimal::ZERO, "{events:?}");
        match self.seed {
            Seed::L => {
                assert_eq!((*seq, *command), (1, None), "{events:?}");
                assert_eq!(Some(key), self.legacy_key.as_ref(), "{events:?}");
            },
            Seed::Z => assert_eq!(*command, Some(reset_command_id(self.month)), "{events:?}"),
        }
        let (_, kind, command, _, payload) = &events[1];
        assert_eq!(kind, "capital_base_recalibrated", "{events:?}");
        assert_eq!(*command, Some(self.command), "{events:?}");
        assert_eq!(decimal(&payload["previous_capital_base"]), Decimal::ZERO);
        assert_eq!(decimal(&payload["new_capital_base"]), Decimal::ZERO);
        assert_eq!(decimal(&payload["wallet_balance"]), q());
    }

    /// §1.4 `stream(K)`, K > M: exactly K's reset at Q under its command id.
    async fn assert_stream_k(&self, k: NaiveDate) {
        let events = self.stream(k).await;
        assert_eq!(events.len(), 1, "{k}: {events:?}");
        let (_, kind, command, _, payload) = &events[0];
        assert_eq!(kind, "month_boundary_reset", "{events:?}");
        assert_eq!(decimal(&payload["capital_base"]), q(), "{events:?}");
        assert_eq!(*command, Some(reset_command_id(k)), "{events:?}");
    }

    async fn assert_activation(&self) {
        let zero = Decimal::ZERO;
        let certified = (self.month, zero, q(), zero, "certified".to_string());
        assert_eq!(self.activation().await, [certified]);
    }

    /// C7-2's post-B assertions for K, published by `proc`.
    async fn assert_published(&self, proc: &Proc, k: NaiveDate) {
        let b = b_of(k);
        let (
            state,
            revision,
            effective,
            reset_rev,
            reset,
            published_rev,
            published,
            as_of,
            pending,
        ) = self.snapshot(k).await.expect("K's snapshot");
        assert_eq!((state.as_str(), revision), ("complete", 1), "{k}");
        let basis_q = Some(q());
        assert_eq!(
            (effective, reset_rev, reset, published_rev, published),
            (basis_q, Some(1), basis_q, Some(1), basis_q),
            "{k}"
        );
        assert_eq!(as_of, b, "{k}");
        let revisions = self.revisions(k).await;
        let [(basis, quote_b, mark, open, carried, model, computed_at, verdict, delta, epoch, s, n)] =
            revisions.as_slice()
        else {
            panic!("{k}: one revision: {revisions:?}");
        };
        assert!(b <= pending && pending <= *computed_at, "{k}: {pending} {computed_at}");
        assert_eq!((*basis, *quote_b), (q(), q()), "{k}");
        assert_eq!(*mark, dec!(97000.5), "{k}");
        assert_eq!(*open, b - TimeDelta::seconds(60), "{k}");
        assert_eq!((*carried, model.as_str(), verdict.as_str()), (0, NET, "valid"), "{k}");
        assert_eq!(*epoch, proc.epoch, "{k}: the sample of {}", proc.tag);
        assert_eq!(*delta, ms(*computed_at) - (s * 1_000 + i64::from(*n) / 1_000_000), "{k}");
        // Read as the database invariant only (boundary_revisions.sql).
        assert!(*computed_at >= b + TimeDelta::seconds(60), "{k}");
        let (capital, peak, model, reset_at) = self.month_row(k).await.expect("K's month row");
        assert_eq!((capital, peak, model.as_str()), (q(), Decimal::ZERO, NET), "{k}");
        assert!(reset_at.is_some(), "{k}: stamped");
        self.assert_stream_k(k).await;
        self.assert_activation().await;
    }

    /// Wait for `proc`'s first December line: unchanged, month M, invalid.
    async fn december_invalid(&self, proc: &Proc) {
        let december = Capital::Unchanged {
            month: self.month,
            result: "invalid".into(),
        };
        loop {
            if capital_lines(&proc.daemon.log()).contains(&december) {
                return;
            }
            if Instant::now() > proc.deadline() {
                panic!("{}", self.diagnose(proc, "December's invalid line", None).await);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

/// §3.1 `certify_december(seed)`: P1 certifies M at basis 0 through the real
/// `main` and exits by itself; the rows, M's stream and P1's requests.
async fn certify_december(pool: PgPool, seed: Seed) -> Rehearsal {
    away_from_a_real_boundary().await;
    let mut r = Rehearsal::new(pool, seed).await;
    r.seed().await;
    let p1 = r.spawn("P1", Phase::Certificate, None).await;
    assert!(p1.log().contains("Binance Spot selected"), "{}", p1.daemon.log_tail());
    // Negative identity checks.
    let get = reqwest::Method::GET;
    let (code, body) = r.call(&p1, get.clone(), "/venue/cutover", Some(LEGACY), None).await;
    assert_eq!(
        (code, &body["error"]),
        (401, &json!("a verified identity is required")),
        "{body}"
    );
    let (code, body) = r.call(&p1, get.clone(), "/venue/cutover", Some(&r.other), None).await;
    assert_eq!((code, &body["error"]), (401, &json!("Unauthorized")), "{body}");
    let arm = json!({ "symbol": "BTCUSDT", "side": "LONG" });
    let post = reqwest::Method::POST;
    let (code, body) = r.call(&p1, post.clone(), "/positions", Some(&r.valid), Some(arm)).await;
    assert_eq!((code, &body["error"]), (409, &json!("cutover_mode")), "{body}");
    // The owner's first TIME, then the first green report.
    while !r.venue.records("P1").iter().any(|record| record.route == Route::Time) {
        if Instant::now() > p1.started + Duration::from_secs(90) {
            panic!("{}", r.diagnose(&p1, "P1's first TIME", None).await);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let mut shown = Value::Null;
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (code, body) = r.call(&p1, get.clone(), "/venue/cutover", Some(&r.valid), None).await;
        assert_eq!(code, 200, "{body}");
        shown = body;
        if shown["passed"] == true {
            break;
        }
    }
    assert_eq!(shown["passed"], true, "no green report: {shown:#}");
    assert_eq!(shown["state"], "no_certificate", "{shown:#}");
    let checks = shown["report"]["checks"].as_object().expect("the checks");
    let ids: Vec<&str> = checks.keys().map(String::as_str).collect();
    let mut wanted = CHECKS.to_vec();
    wanted.sort_unstable();
    assert_eq!(ids, wanted, "{shown:#}");
    assert!(checks.values().all(|check| check["pass"] == true), "{shown:#}");
    let decision = &shown["report"]["decision"];
    assert_eq!(decision["uid"], UID, "{decision}");
    assert_eq!(decimal(&decision["quote_total"]), q(), "{decision}");
    assert_eq!(decimal(&decision["previous"]), Decimal::ZERO, "{decision}");
    assert_eq!(decimal(&decision["basis"]), Decimal::ZERO, "{decision}");
    let hash = json!({ "report_hash": shown["report"]["hash"] });
    let (code, done) =
        r.call(&p1, post, "/venue/cutover/certify", Some(&r.valid), Some(hash)).await;
    assert_eq!((code, &done["outcome"]), (200, &json!("complete")), "{done}");
    let p1 = r.exited(p1).await;
    let started = p1
        .log()
        .lines()
        .find(|line| line.contains("cutover run started"))
        .map(String::from)
        .expect("the run's line");
    assert!(started.contains(&format!("subject={OPERATOR}")), "{started}");
    // The database.
    let zero = Decimal::ZERO;
    let runs: Vec<RunRow> = sqlx::query_as(
        "SELECT state, month, uid, previous_basis, quote_total, basis, command_id, cutover_id \
             FROM venue_cutovers WHERE tenant_id = $1",
    )
    .bind(r.tenant)
    .fetch_all(&r.pool)
    .await
    .expect("runs");
    let [(state, month, uid, previous, quote, basis, command, run)] = runs.as_slice() else {
        panic!("one run: {runs:?}");
    };
    assert_eq!((state.as_str(), uid.as_str()), ("complete", UID));
    assert_eq!((*previous, *quote, *basis), (zero, q(), zero));
    assert_eq!(*month, r.month, "M is the real month P1 certified");
    (r.run, r.command) = (*run, *command);
    r.assert_activation().await;
    let bound: Vec<(String, Uuid)> =
        sqlx::query_as("SELECT uid, cutover_id FROM venue_accounts WHERE tenant_id = $1")
            .bind(r.tenant)
            .fetch_all(&r.pool)
            .await
            .expect("venue_accounts");
    assert_eq!(bound, [(UID.to_string(), r.run)]);
    let (capital, peak, model, reset_at) = r.month_row(r.month).await.expect("M's row");
    assert_eq!((capital, peak, model.as_str()), (zero, zero, NET));
    assert!(reset_at.is_some(), "M stamped");
    r.assert_stream_m().await;
    assert!(r.snapshot_months().await.is_empty(), "no boundary snapshot in December");
    assert!(
        capital_lines(&p1.daemon.log()).is_empty(),
        "no capital observation in cutover mode"
    );
    r.assert_process_requests(&p1, &[]);
    for route in [
        Route::UsdmPositions,
        Route::UsdmOpenOrders,
        Route::UsdmOpenAlgoOrders,
    ] {
        assert!(r.venue.records("P1").iter().any(|record| record.route == route), "C6 {route:?}");
    }
    r
}

async fn within<T>(name: &str, test: impl std::future::Future<Output = T>) -> T {
    let started = Instant::now();
    let out = tokio::time::timeout(TEST_LIMIT, test)
        .await
        .expect("the test exceeded its limit");
    eprintln!("C7_RUNTIME {name} {} s", started.elapsed().as_secs());
    out
}

/// C7-1: a December whose legacy reset landed certifies at basis 0; M's
/// stream keeps that reset and gains only the run's recalibration.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn december_certifies_at_zero_over_a_landed_legacy_reset(pool: PgPool) {
    within("december_certifies_at_zero_over_a_landed_legacy_reset", async move {
        let r = certify_december(pool, Seed::L).await;
        r.assert_quiet_outside();
    })
    .await;
}

/// C7-2: P2 crosses B1 alive: December invalid before B1, then January
/// published at Q through the composed path, engine capital Q, the gate
/// closed, a clean stop, TIME and B1's kline only.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn main_crosses_b_into_a_positive_january(pool: PgPool) {
    within("main_crosses_b_into_a_positive_january", async move {
        let mut r = certify_december(pool, Seed::Z).await;
        let january = next(r.month);
        let b1 = b_of(january);
        let p2 = r.spawn("P2", Phase::Ordinary, Some(b1 - TimeDelta::seconds(75))).await;
        r.december_invalid(&p2).await;
        assert_eq!(r.syncs(&p2, "applied").await, 0, "capital moved in December");
        assert!(r.syncs(&p2, "invalid").await >= 1);
        assert!(r.snapshot_months().await.is_empty(), "a boundary row before B1");
        r.assert_stream_m().await;
        assert!(p2.wall() < b1, "the December checks ran before B1");
        r.rule_c(&p2, january).await;
        r.assert_published(&p2, january).await;
        r.assert_gate_closed(&p2).await;
        let p2 = r.stop(p2).await;
        r.assert_process_requests(&p2, &[ms(b1) - 60_000]);
        r.assert_quiet_outside();
    })
    .await;
}

/// C7-3: a restart across B1: P2 stopped in December, P3 publishes January
/// once, P4 after it changes nothing and syncs its own capital.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_restart_across_b_publishes_january_once(pool: PgPool) {
    within("a_restart_across_b_publishes_january_once", async move {
        let mut r = certify_december(pool, Seed::Z).await;
        let january = next(r.month);
        let b1 = b_of(january);
        let p2 = r.spawn("P2", Phase::Ordinary, Some(b1 - TimeDelta::seconds(150))).await;
        r.december_invalid(&p2).await;
        assert_eq!(r.syncs(&p2, "applied").await, 0, "capital moved in December");
        assert!(r.snapshot(january).await.is_none(), "a January row in December");
        assert!(p2.wall() < b1 - TimeDelta::seconds(20), "P2 stops before B1 - 20 s");
        let p2 = r.stop(p2).await;
        r.assert_process_requests(&p2, &[]);
        // P3: January's row pending before its first venue request.
        let p3 = r.spawn("P3", Phase::Ordinary, Some(b1 + TimeDelta::seconds(30))).await;
        let pending = r.snapshot(january).await.expect("January pending at P3's start");
        assert_eq!((pending.0.as_str(), pending.1), ("pending", 0));
        assert_eq!(r.venue.count("P3"), 0, "the row precedes P3's first venue request");
        r.rule_c(&p3, january).await;
        r.assert_published(&p3, january).await;
        r.assert_gate_closed(&p3).await;
        let p3 = r.stop(p3).await;
        r.assert_process_requests(&p3, &[ms(b1) - 60_000]);
        let published = (
            r.snapshot(january).await,
            r.revisions(january).await,
            r.month_row(january).await,
            r.stream(january).await,
        );
        // P4, well after: its own Applied line, nothing republished.
        let p4 = r.spawn("P4", Phase::Ordinary, Some(b1 + TimeDelta::minutes(10))).await;
        r.rule_c(&p4, january).await;
        r.assert_gate_closed(&p4).await;
        tokio::time::sleep(Duration::from_secs(65)).await;
        assert_eq!(r.syncs(&p4, "applied").await, 1, "P4 applied once");
        let p4 = r.stop(p4).await;
        let after = (
            r.snapshot(january).await,
            r.revisions(january).await,
            r.month_row(january).await,
            r.stream(january).await,
        );
        assert_eq!(after, published, "P4 changed January");
        r.assert_process_requests(&p4, &[]);
        r.assert_quiet_outside();
    })
    .await;
}

/// C7-4: a start two days after B2 pends both crossed boundaries before its
/// first venue request, publishes February only, and leaves January pending.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_late_start_pends_every_crossed_boundary_and_publishes_the_current_month(pool: PgPool) {
    within(
        "a_late_start_pends_every_crossed_boundary_and_publishes_the_current_month",
        async move {
            let mut r = certify_december(pool, Seed::Z).await;
            let (january, february) = (next(r.month), next(next(r.month)));
            let (b1, b2) = (b_of(january), b_of(february));
            let p2 = r.spawn("P2", Phase::Ordinary, Some(b2 + TimeDelta::days(2))).await;
            let rows = r.snapshot_months().await;
            let pending = |month, as_of| (month, as_of, "pending".to_string(), 0);
            assert_eq!(rows, [pending(january, b1), pending(february, b2)]);
            assert_eq!(r.venue.count("P2"), 0, "both rows precede P2's first venue request");
            r.rule_c(&p2, february).await;
            r.assert_published(&p2, february).await;
            // January untouched (ruling 3).
            let january_row = r.snapshot(january).await.expect("January's row");
            assert_eq!(
                (january_row.0.as_str(), january_row.1, january_row.2),
                ("pending", 0, None)
            );
            assert!(r.revisions(january).await.is_empty(), "a January revision");
            assert!(r.month_row(january).await.is_none(), "a January monthly_state row");
            assert!(r.stream(january).await.is_empty(), "a January event");
            r.assert_gate_closed(&p2).await;
            let p2 = r.stop(p2).await;
            r.assert_process_requests(&p2, &[ms(b2) - 60_000]);
            r.assert_quiet_outside();
        },
    )
    .await;
}
