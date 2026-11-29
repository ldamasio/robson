//! The cutover endpoints on the daemon's own router (8m PLAN-r4 §8 row 8m-6),
//! with no database (its pool closed, so any statement fails at once) and a
//! fixture venue that counts every read: identity first, even with the
//! router's authentication unconfigured, before the body; the strict body;
//! the composition seam; the single flight, the latest-report check and the
//! stop, each refused before any read; a run's worker outliving its request
//! and its 90 s await. The full zero-basis run through this router is
//! `cutover_tx/api_pg_tests.rs`.
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{
    body::Body,
    http::{Request, StatusCode},
    Extension, Router,
};
use http_body_util::BodyExt;
use robson_exec::{
    order_journal::OrderJournal,
    venue::{AccountKind, VenueId},
};
use serde_json::{json, Value};
use tokio::{sync::Notify, time::Instant};
use tower::ServiceExt;
use uuid::Uuid;

use super::super::{
    create_router,
    tests::{test_google_auth_config, verified_cutover_test_token},
    ApiState, FundingRouteMode, VenueFeedView,
};
use crate::{
    balance_accounting::{BalanceAccounting, GenerationCell},
    capability::worker_venue::{disconnected_pool, manager, NoAccessStore, WorkerVenue},
    config::FundingConfig,
    cutover_certificate::{CutoverCertificate, CutoverEvidence, CERTIFY_AWAIT},
    cutover_report::{
        tests::{green, symbol},
        VenueFacts,
    },
    event_bus::EventBus,
    event_streams::EventStreams,
    stop::StopRequest,
    venue_clock_http::TimeError,
    venue_clock_owner::reads::ReadReceipt,
};

const TOKEN: &str = "cutover-test-token";
const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A venue that counts its reads; `release`, when set, holds the report's
/// venue read until the test lets it go. It never answers an observation.
#[derive(Default)]
struct Fixture {
    reads: AtomicUsize,
    entered: Notify,
    release: Option<Notify>,
}

impl Fixture {
    fn holding() -> Self {
        Self {
            release: Some(Notify::new()),
            ..Self::default()
        }
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl CutoverEvidence for Fixture {
    async fn venue(&self) -> VenueFacts {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        if let Some(release) = &self.release {
            release.notified().await;
        }
        green().1
    }

    async fn account(&self, _: Instant) -> Result<ReadReceipt, TimeError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Err(TimeError::Resource)
    }

    fn still_holds(&self, _: &ReadReceipt) -> Result<(), TimeError> {
        Err(TimeError::Resource)
    }
}

/// The daemon's router on a balance account, its authentication
/// unconfigured or bridged by `token`, its pool unreachable.
async fn router(token: Option<&str>) -> Router {
    let exchange = Arc::new(WorkerVenue::new(AccountKind::BalanceAccount, false));
    let position_manager = manager(&exchange, Arc::new(NoAccessStore));
    let held = position_manager.read().await;
    let (circuit_breaker, order_journal) = (held.circuit_breaker(), held.order_journal());
    drop(held);
    create_router(Arc::new(ApiState {
        exchange,
        position_manager,
        event_bus: Arc::new(EventBus::new(8)),
        circuit_breaker,
        wallet_balance_cache: tokio::sync::Mutex::new(None),
        pg_pool: Some(Arc::new(disconnected_pool())),
        tenant_id: Some(Uuid::now_v7()),
        google_auth: token.map(|_| test_google_auth_config()),
        legacy_api_token: token.map(str::to_string),
        funding: FundingConfig::default(),
        funding_route_mode: FundingRouteMode::Selected,
        venue_feed: VenueFeedView::default(),
        order_journal,
    }))
}

/// The service on a closed pool: every statement fails before any I/O.
async fn service(evidence: Arc<Fixture>) -> Arc<CutoverCertificate> {
    let spot = VenueId::new(VenueId::BINANCE_SPOT);
    let accounting = BalanceAccounting::for_daemon(
        AccountKind::BalanceAccount,
        Uuid::now_v7(),
        &spot,
        &GenerationCell::default(),
    )
    .expect("a balance account");
    let pool = disconnected_pool();
    pool.close().await;
    Arc::new(CutoverCertificate::new(
        pool,
        accounting,
        Uuid::now_v7(),
        symbol(),
        Arc::new(OrderJournal::unpersisted()),
        Arc::new(EventStreams::default()),
        evidence,
        StopRequest::default(),
    ))
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn post(token: Option<&str>, body: &str) -> Request<Body> {
    let mut request =
        Request::post("/venue/cutover/certify").header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    request.body(Body::from(body.to_string())).unwrap()
}

fn get(token: Option<&str>) -> Request<Body> {
    let mut request = Request::get("/venue/cutover");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    request.body(Body::empty()).unwrap()
}

/// The status and the reply's `error`, else its `outcome`.
async fn said(app: &Router, request: Request<Body>) -> (StatusCode, String) {
    let (status, reply) = send(app, request).await;
    let word = reply.get("error").or_else(|| reply.get("outcome")).and_then(Value::as_str);
    (status, word.unwrap_or_default().to_string())
}

fn resume(run: Uuid) -> String {
    json!({ "resume": run }).to_string()
}

fn certify(hash: &str) -> String {
    json!({ "report_hash": hash }).to_string()
}

fn pair(status: StatusCode, word: &str) -> (StatusCode, String) {
    (status, word.to_string())
}

/// Nothing ran: no read, no worker, no outcome, the flight free, no stop.
fn untouched(service: &CutoverCertificate, venue: &Fixture) {
    assert_eq!(venue.reads(), 0);
    assert!(service.last.lock().unwrap().is_none());
    assert!(service.worker.lock().unwrap().is_none());
    assert!(service.flight.try_lock().is_ok());
    assert!(service.latest.lock().unwrap().is_none());
    assert!(!service.stop.is_asked());
}

/// v16 §C8: with the router's authentication unconfigured every request
/// reaches the handlers, which still answer 401 without an identity, before
/// the body or the service, and run nothing.
#[tokio::test]
async fn certify_requires_identity_without_router_auth() {
    let venue = Arc::new(Fixture::default());
    let certificate = service(Arc::clone(&venue)).await;
    let app = router(None).await.layer(Extension(Arc::clone(&certificate)));
    let run = Uuid::now_v7();
    let bodies = [
        certify(HASH),
        resume(run),
        json!({ "abandon": run }).to_string(),
        "not json".to_string(),
    ];
    let refused = pair(StatusCode::UNAUTHORIZED, "a verified identity is required");
    for body in &bodies {
        assert_eq!(said(&app, post(None, body)).await, refused, "{body}");
    }
    assert_eq!(said(&app, get(None)).await, refused);
    // A wrong bearer stops at the router's own layer.
    let bridged = router(Some(TOKEN)).await.layer(Extension(Arc::clone(&certificate)));
    assert_eq!(
        send(&bridged, post(Some("wrong"), &bodies[1])).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(send(&bridged, get(Some("wrong"))).await.0, StatusCode::UNAUTHORIZED);
    // Possession of the legacy token supplies an asserted identity only.
    for body in &bodies {
        assert_eq!(said(&bridged, post(Some(TOKEN), body)).await, refused);
    }
    assert_eq!(said(&bridged, get(Some(TOKEN))).await, refused);
    untouched(&certificate, &venue);
}

/// The identity comes before any of the body is read, so an anonymous
/// request whose body never ends is still answered 401 at once.
#[tokio::test]
async fn certify_answers_401_before_reading_the_body() {
    let venue = Arc::new(Fixture::default());
    let certificate = service(Arc::clone(&venue)).await;
    let app = router(None).await.layer(Extension(Arc::clone(&certificate)));
    let stalled = Body::from_stream(async_stream::stream! {
        yield Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"{\"resume\":"));
        std::future::pending::<()>().await;
    });
    let request = Request::post("/venue/cutover/certify")
        .header("content-type", "application/json")
        .body(stalled)
        .unwrap();
    let answered = tokio::time::timeout(Duration::from_secs(5), app.oneshot(request)).await;
    let response = answered.expect("answered without the body").unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    untouched(&certificate, &venue);
}

/// PLAN-r4 §6.3: exactly one of the three shapes, else 400; a valid one on
/// a daemon without the composed service is a 503, as is the report.
#[tokio::test]
async fn certify_takes_exactly_one_of_three_shapes() {
    let app = router(Some(TOKEN)).await;
    let run = Uuid::now_v7();
    let invalid = [
        "{}".to_string(),
        "[]".to_string(),
        "\"report_hash\"".to_string(),
        "not json".to_string(),
        json!({ "report_hash": &HASH[1..] }).to_string(),
        json!({ "report_hash": HASH.to_uppercase() }).to_string(),
        json!({ "report_hash": format!("{}g", &HASH[1..]) }).to_string(),
        json!({ "report_hash": 7 }).to_string(),
        json!({ "resume": "not-a-uuid" }).to_string(),
        json!({ "resume": Uuid::nil() }).to_string(),
        json!({ "abandon": Uuid::nil() }).to_string(),
        json!({ "certify": HASH }).to_string(),
        format!(r#"{{"report_hash":"{HASH}","resume":"{run}"}}"#),
        format!(r#"{{"abandon":"{run}","reason":"x"}}"#),
        json!({ "resume": "x".repeat(2048) }).to_string(),
    ];
    for body in &invalid {
        let (status, reply) = send(&app, post(Some(verified_cutover_test_token()), body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {reply}");
    }
    let unavailable = pair(StatusCode::SERVICE_UNAVAILABLE, "cutover certificate is not available");
    for body in [
        certify(HASH),
        resume(run),
        json!({ "abandon": run }).to_string(),
    ] {
        assert_eq!(
            said(&app, post(Some(verified_cutover_test_token()), &body)).await,
            unavailable,
            "{body}"
        );
    }
    assert_eq!(said(&app, get(Some(verified_cutover_test_token()))).await, unavailable);
}

/// One flight at a time (409 `busy`), a hash that is not the latest green
/// report shown (409 `report_changed`) and a stopping daemon (503
/// `stopping`): each before any read, worker or statement.
#[tokio::test]
async fn certify_refuses_before_any_work() {
    let venue = Arc::new(Fixture::default());
    let certificate = service(Arc::clone(&venue)).await;
    let app = router(Some(TOKEN)).await.layer(Extension(Arc::clone(&certificate)));
    let held = certificate.flight.lock().await;
    let (status, reply) =
        send(&app, post(Some(verified_cutover_test_token()), &resume(Uuid::now_v7()))).await;
    assert_eq!(
        (status, &reply["outcome"], &reply["error"]),
        (StatusCode::CONFLICT, &json!("refused"), &json!("busy"))
    );
    drop(held);
    let changed = pair(StatusCode::CONFLICT, "report_changed");
    assert_eq!(
        said(&app, post(Some(verified_cutover_test_token()), &certify(HASH))).await,
        changed
    );
    // A hash other than the latest green one shown is the same refusal.
    *certificate.latest.lock().unwrap() = Some("f".repeat(64));
    assert_eq!(
        said(&app, post(Some(verified_cutover_test_token()), &certify(HASH))).await,
        changed
    );
    *certificate.latest.lock().unwrap() = None;
    certificate.stop.ask();
    let stopping = pair(StatusCode::SERVICE_UNAVAILABLE, "stopping");
    for body in [
        json!({ "abandon": Uuid::now_v7() }).to_string(),
        resume(Uuid::now_v7()),
    ] {
        assert_eq!(
            said(&app, post(Some(verified_cutover_test_token()), &body)).await,
            stopping,
            "{body}"
        );
    }
    assert_eq!(venue.reads(), 0);
    assert!(certificate.last.lock().unwrap().is_none());
    assert!(certificate.worker.lock().unwrap().is_none());
}

/// The report reads its database part first: an unreadable database is a
/// 503 that costs no venue read and records no hash.
#[tokio::test]
async fn the_report_reads_the_database_before_the_venue() {
    let venue = Arc::new(Fixture::default());
    let certificate = service(Arc::clone(&venue)).await;
    let app = router(Some(TOKEN)).await.layer(Extension(Arc::clone(&certificate)));
    let unavailable = pair(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    assert_eq!(said(&app, get(Some(verified_cutover_test_token()))).await, unavailable);
    untouched(&certificate, &venue);
}

/// PLAN-r4 §6.11.9: a client that disconnects drops its request, not the
/// run, which keeps the flight until it ends and records its outcome; the
/// stop can join it.
#[tokio::test]
async fn a_dropped_request_never_cancels_its_run() {
    let venue = Arc::new(Fixture::holding());
    let certificate = service(Arc::clone(&venue)).await;
    let app = router(Some(TOKEN)).await.layer(Extension(Arc::clone(&certificate)));
    let run = Uuid::now_v7();
    let request = {
        let app = app.clone();
        tokio::spawn(async move {
            send(&app, post(Some(verified_cutover_test_token()), &resume(run))).await
        })
    };
    venue.entered.notified().await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert!(certificate.flight.try_lock().is_err(), "the run holds the flight");
    let busy = pair(StatusCode::CONFLICT, "busy");
    assert_eq!(said(&app, post(Some(verified_cutover_test_token()), &resume(run))).await, busy);
    venue.release.as_ref().unwrap().notify_one();
    assert!(certificate.join(Instant::now() + Duration::from_secs(10)).await);
    // The resume read the venue once, then found the database closed.
    let last = certificate.last.lock().unwrap().clone().expect("the run's outcome");
    assert_eq!(last.error(), Some("unavailable"), "{last:?}");
    assert_eq!(serde_json::to_value(&last).unwrap()["cutover_id"], json!(run));
    assert_eq!(venue.reads(), 1);
    assert!(certificate.flight.try_lock().is_ok());
    assert!(!certificate.stop.is_asked());
}

/// PLAN-r4 §6.3: the request awaits its run for 90 s, then answers 202
/// `running`; the run goes on holding the flight and ends on its own.
#[tokio::test(start_paused = true)]
async fn certify_answers_running_after_its_await_bound() {
    assert_eq!(CERTIFY_AWAIT, Duration::from_secs(90));
    let venue = Arc::new(Fixture::holding());
    let certificate = service(Arc::clone(&venue)).await;
    let app = router(Some(TOKEN)).await.layer(Extension(Arc::clone(&certificate)));
    let started = Instant::now();
    let running = pair(StatusCode::ACCEPTED, "running");
    assert_eq!(
        said(&app, post(Some(verified_cutover_test_token()), &resume(Uuid::now_v7()))).await,
        running
    );
    assert!(started.elapsed() >= CERTIFY_AWAIT);
    assert!(certificate.last.lock().unwrap().is_none());
    let busy = pair(StatusCode::CONFLICT, "busy");
    assert_eq!(
        said(&app, post(Some(verified_cutover_test_token()), &resume(Uuid::now_v7()))).await,
        busy
    );
    venue.release.as_ref().unwrap().notify_one();
    assert!(certificate.join(Instant::now() + Duration::from_secs(10)).await);
    let last = certificate.last.lock().unwrap().clone().expect("the run's outcome");
    assert_eq!(last.error(), Some("unavailable"), "{last:?}");
    assert_eq!(venue.reads(), 1);
}
