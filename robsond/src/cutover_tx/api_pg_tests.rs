//! The cutover endpoints end to end on PostgreSQL 16 (8m PLAN-r4 §8 row
//! 8m-6, §6.6): the daemon's router with its authentication bridged, the
//! certificate service on a cutover-mode gate, the report's venue part a
//! fixture and O1/O2 the real budgeted read owner on a loopback venue. An
//! anonymous certify writes nothing and reads nothing; the operator's GET
//! shows a green report at basis 0; its POST certifies at that hash through
//! tx1, tx2, O1, O2 and completion (v₁ + 3), asks for the clean stop and
//! leaves the gate refusing every mutation; the venue's mode read then binds
//! pre-activation. No venue mutation is sent.
use std::sync::Arc;

use anyhow::{anyhow, ensure, Context as _, Result};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Extension, Router,
};
use http_body_util::BodyExt;
use robson_exec::{
    gate::{EpochView, MutationRefused, ReadOnlyReason},
    order_journal::OrderJournal,
    venue::{AccountKind, VenueId},
};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::time::Instant;
use tower::ServiceExt;
use uuid::Uuid;

use super::{
    pg_tests::Rig,
    rehearsal_pg_tests::{rehearse_first_boundary, set_rehearsal_quote},
};
use crate::{
    api::{
        create_router,
        tests::{test_google_auth_config, verified_cutover_test_token},
        ApiState, VenueFeedView,
    },
    balance_accounting::{BalanceAccounting, GenerationCell},
    capability::worker_venue::{manager, NoAccessStore, WorkerVenue},
    config::FundingConfig,
    cutover_certificate::{CutoverCertificate, CutoverEvidence, STOP_CAUSE},
    cutover_mode::{self, FreshUid},
    cutover_observation::{observe, Expected},
    cutover_report::VenueFacts,
    event_bus::EventBus,
    event_streams::EventStreams,
    funding::FundingRouteMode,
    process_epoch::{Epoch, EpochStart, Predecessor},
    stop::StopRequest,
    venue_clock_http::TimeError,
    venue_clock_owner::reads::{CutoverWire, ReadReceipt, SpotReads},
};


/// The report's venue part as the rig's fixture; O1 and O2 through the
/// loopback read owner.
struct Loopback {
    venue: VenueFacts,
    reads: SpotReads,
}

#[async_trait::async_trait]
impl CutoverEvidence for Loopback {
    async fn venue(&self) -> VenueFacts {
        self.venue.clone()
    }

    async fn account(&self, deadline: Instant) -> Result<ReadReceipt, TimeError> {
        self.reads.account_observation(deadline).await
    }

    fn still_holds(&self, receipt: &ReadReceipt) -> Result<(), TimeError> {
        self.reads.still_holds(receipt)
    }
}

async fn router(pool: &PgPool, tenant: Uuid, order_journal: Arc<OrderJournal>) -> Router {
    let exchange = Arc::new(WorkerVenue::new(AccountKind::BalanceAccount, false));
    let position_manager = manager(&exchange, Arc::new(NoAccessStore));
    let held = position_manager.read().await;
    let circuit_breaker = held.circuit_breaker();
    drop(held);
    create_router(Arc::new(ApiState {
        exchange,
        position_manager,
        event_bus: Arc::new(EventBus::new(8)),
        circuit_breaker,
        wallet_balance_cache: tokio::sync::Mutex::new(None),
        pg_pool: Some(Arc::new(pool.clone())),
        tenant_id: Some(tenant),
        google_auth: Some(test_google_auth_config()),
        legacy_api_token: None,
        funding: FundingConfig::default(),
        funding_route_mode: FundingRouteMode::Selected,
        venue_feed: VenueFeedView::default(),
        order_journal,
    }))
}

async fn runs(pool: &PgPool, tenant: Uuid) -> Result<i64> {
    let count = "SELECT count(*) FROM public.venue_cutovers WHERE tenant_id = $1";
    Ok(sqlx::query_scalar(count).bind(tenant).fetch_one(pool).await?)
}

async fn send(app: &Router, token: Option<&str>, post: Option<Value>) -> (StatusCode, Value) {
    let request = match &post {
        Some(_) => Request::post("/venue/cutover/certify"),
        None => Request::get("/venue/cutover"),
    };
    let request = match token {
        Some(token) => request.header("authorization", format!("Bearer {token}")),
        None => request,
    };
    let body = post.map_or_else(Body::empty, |body| Body::from(body.to_string()));
    let response = app.clone().oneshot(request.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_api_certifies_a_zero_basis_cutover_and_stops_cleanly(pool: PgPool) -> Result<()> {
    certify_through_api(pool, Decimal::ZERO).await
}

#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_api_certifies_a_positive_basis_without_a_cutover_month_snapshot(
    pool: PgPool,
) -> Result<()> {
    certify_through_api(pool, Decimal::from(2000)).await
}

async fn certify_through_api(pool: PgPool, previous: Decimal) -> Result<()> {
    let mut rig = Rig::with_reset(pool, previous).await?;
    if previous.is_zero() {
        set_rehearsal_quote(&mut rig)?;
    }
    let tenant = rig.tenant();
    let spot = VenueId::new(VenueId::BINANCE_SPOT);
    let epochs: Vec<(Uuid, i64, Option<i16>)> = sqlx::query_as(
        "SELECT epoch_id, epoch_seq, marker_version FROM public.process_epochs
         WHERE tenant_id = $1 ORDER BY epoch_seq DESC LIMIT 2",
    )
    .bind(tenant)
    .fetch_all(&rig.pool)
    .await?;
    let [(live_id, live_seq, None), (previous_id, previous_seq, Some(2))] = epochs.as_slice()
    else {
        return Err(anyhow!("expected one running epoch with a clean v2 predecessor"));
    };
    ensure!(*live_id == rig.epoch);
    let start = EpochStart {
        epoch: Epoch { epoch_id: *live_id, epoch_seq: *live_seq },
        predecessor_epoch_id: Some(*previous_id),
        predecessor: Predecessor::Marked {
            epoch_seq: *previous_seq,
            marker_version: 2,
        },
        unclean_generation: None,
        stamped_intents: 0,
        open_incidents: Vec::new(),
    };
    sqlx::query(
        "INSERT INTO public.stream_state (stream_key, tenant_id, last_seq)
         SELECT 'system:month_boundary:' || to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM'), $1, 1",
    )
    .bind(tenant)
    .execute(&rig.pool)
    .await?;

    // Cutover mode: the gate refuses every mutation from before the epoch.
    let journal = Arc::new(OrderJournal::unpersisted());
    let gate = journal.gate();
    gate.refuse_mutations(ReadOnlyReason::Cutover)
        .map_err(|_| anyhow!("set the closed gate before the epoch"))?;
    gate.begin_epoch(
        EpochView {
            epoch_seq: *live_seq,
            unclean_reason: None,
        },
        None,
        Vec::new(),
    );
    let refused = Err(MutationRefused::ReadOnly(ReadOnlyReason::Cutover));
    ensure!(gate.mutation("cutover-api") == refused);

    let account = rig.venue.account.as_ref().map_err(|e| anyhow!("{e}"))?;
    let quote: Decimal = account
        .holdings
        .iter()
        .filter(|(asset, _)| asset == rig.symbol.quote())
        .map(|(_, held)| held.free + held.locked)
        .sum();
    let expected_basis = quote.min(previous);
    let wire = CutoverWire::start(&rig.pool, tenant, &start, &account.uid, quote).await;
    let evidence = Arc::new(Loopback {
        venue: rig.venue.clone(),
        reads: wire.reads.clone(),
    });
    let accounting = BalanceAccounting::for_daemon(
        AccountKind::BalanceAccount,
        tenant,
        &spot,
        &GenerationCell::default(),
    )
    .context("a balance account builds a context")?;
    let stop = StopRequest::default();
    let certificate = Arc::new(CutoverCertificate::new(
        rig.pool.clone(),
        accounting,
        rig.epoch,
        rig.symbol.clone(),
        Arc::clone(&journal),
        Arc::new(EventStreams::default()),
        evidence,
        stop.clone(),
    ));
    let app = router(&rig.pool, tenant, Arc::clone(&journal))
        .await
        .layer(Extension(Arc::clone(&certificate)));

    // Anonymous: 401 before any read or write.
    let anonymous = json!({ "report_hash": "0".repeat(64) });
    ensure!(send(&app, None, Some(anonymous)).await.0 == StatusCode::UNAUTHORIZED);
    ensure!(send(&app, None, None).await.0 == StatusCode::UNAUTHORIZED);
    ensure!(runs(&rig.pool, tenant).await? == 0);
    let forbidden = Request::post("/positions")
        .header("authorization", format!("Bearer {}", verified_cutover_test_token()))
        .body(Body::from("not json"))?;
    let response = app.clone().oneshot(forbidden).await?;
    ensure!(response.status() == StatusCode::CONFLICT);
    let body = response.into_body().collect().await?.to_bytes();
    ensure!(serde_json::from_slice::<Value>(&body)?["error"] == "cutover_mode");

    // The operator's report: green at basis 0, no certificate yet.
    let (status, shown) = send(&app, Some(verified_cutover_test_token()), None).await;
    ensure!(status == StatusCode::OK, "{status}: {shown}");
    ensure!(shown["state"] == "no_certificate" && shown["passed"] == true, "{shown}");
    let basis: Decimal = serde_json::from_value(shown["report"]["decision"]["basis"].clone())?;
    ensure!(basis == expected_basis, "{shown}");
    let hash = shown["report"]["hash"].as_str().context("the report's hash")?.to_string();

    // Certify at that hash: tx1, tx2, O1, O2 (5 s apart) and completion.
    let (status, done) =
        send(&app, Some(verified_cutover_test_token()), Some(json!({ "report_hash": hash }))).await;
    ensure!(status == StatusCode::OK, "{status}: {done}");
    ensure!(done["outcome"] == "complete" && done["version"] == 3, "{done}");
    let cutover_id: Uuid = serde_json::from_value(done["cutover_id"].clone())?;
    ensure!(stop.is_asked() && stop.cause() == STOP_CAUSE);
    ensure!(gate.mutation("cutover-api") == refused, "the gate stays closed in process");
    let state: (String, Decimal, bool, bool, bool, i64, i64) = sqlx::query_as(
        "SELECT r.state, b.basis, b.as_of = a.as_of, k.cut = a.as_of, k.source = 'cutover',
                s.version, (SELECT count(*) FROM public.event_log WHERE command_id = r.command_id)
         FROM public.venue_cutovers r
         JOIN public.accounting_state s USING (tenant_id, venue_id)
         JOIN public.activation_bases b USING (tenant_id, venue_id, cutover_id)
         JOIN public.cash_anchors a USING (tenant_id, venue_id, cutover_id)
         JOIN public.cash_checkpoints k ON (k.tenant_id, k.venue_id, k.anchor_id) = (a.tenant_id, a.venue_id, a.anchor_id)
         WHERE r.cutover_id = $1 AND b.state = 'certified'",
    )
    .bind(cutover_id)
    .fetch_one(&rig.pool)
    .await?;
    ensure!(
        state == ("complete".into(), expected_basis, true, true, true, 3, 1),
        "{state:?}"
    );

    // Stopping: no new run; the report still shows the complete run.
    let again = json!({ "report_hash": hash });
    let (status, refusal) = send(&app, Some(verified_cutover_test_token()), Some(again)).await;
    ensure!(status == StatusCode::SERVICE_UNAVAILABLE && refusal["error"] == "stopping");
    let (status, shown) = send(&app, Some(verified_cutover_test_token()), None).await;
    ensure!(status == StatusCode::OK && shown["state"] == "complete", "{shown}");
    ensure!(shown["last"]["outcome"] == "complete" && shown["running"] == false, "{shown}");
    ensure!(runs(&rig.pool, tenant).await? == 1);
    ensure!(certificate.join(Instant::now() + std::time::Duration::from_secs(5)).await);

    drop(app);
    drop(certificate);
    wire.verify_and_stop(2).await;

    // Re-create the process epoch after the clean stop. Its bound UID must
    // still qualify on a real budgeted ACCOUNT receipt before the 8p hand-off.
    crate::process_epoch::mark_clean_stop(&rig.pool, start.epoch)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    let restarted =
        crate::process_epoch::start_balance_epoch(&rig.pool, tenant, "8m7-api-restart").await?;
    ensure!(restarted.predecessor_epoch_id == Some(rig.epoch));
    ensure!(restarted.unclean_generation.is_none());
    let selected = cutover_mode::read(
        &rig.pool,
        AccountKind::BalanceAccount,
        tenant,
        spot.as_str(),
        &rig.accounting.account_scope,
        restarted.epoch.epoch_id,
    )
    .await?
    .context("a balance account has a mode")?;
    let wire = CutoverWire::start(&rig.pool, tenant, &restarted, &account.uid, quote).await;
    let observed = observe(&wire.reads, &Expected {
        uid: &account.uid,
        quote_total: quote,
        epoch: restarted.epoch.epoch_id,
        pair: &rig.symbol,
    })
    .await
    .map_err(|e| anyhow!("restart ACCOUNT receipt refused: {e:?}"))?;
    let mode = selected.qualify(FreshUid::new(observed.epoch_id, observed.uid()))?;
    ensure!(mode.gate_reason() == ReadOnlyReason::PreActivation);
    let journal = OrderJournal::unpersisted();
    journal
        .gate()
        .refuse_mutations(mode.gate_reason())
        .map_err(|_| anyhow!("set the read-only gate before restarting"))?;
    journal.gate().begin_epoch(
        EpochView {
            epoch_seq: restarted.epoch.epoch_seq,
            unclean_reason: None,
        },
        None,
        Vec::new(),
    );

    let streams = EventStreams::default();
    if expected_basis.is_zero() {
        rehearse_first_boundary(&rig, &streams, &journal, wire, observed.sample_id, quote).await
    } else {
        use chrono::Datelike as _;

        use crate::{boundary::validity, venue_ledger_store::settlement::CommissionAssets};

        let now = chrono::Utc::now();
        let month = now.date_naive().with_day(1).unwrap();
        let assets = [CommissionAssets {
            symbol: "BTCUSDT",
            base: "BTC",
            quote: "USDT",
        }];
        let valid = validity::read(&rig.pool, &rig.accounting, &streams, month, now, &assets)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        ensure!(valid.invalid.is_none(), "{valid:?}");
        ensure!(
            valid.effective_basis == Some(expected_basis)
                && valid.halt_basis == Some(expected_basis)
        );
        let snapshots: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM public.boundary_snapshots WHERE (tenant_id, venue_id, month) = ($1, $2, $3)",
        )
        .bind(tenant)
        .bind(spot.as_str())
        .bind(month)
        .fetch_one(&rig.pool)
        .await?;
        ensure!(snapshots == 0);
        ensure!(
            journal.gate().mutation("rehearsal")
                == Err(MutationRefused::ReadOnly(ReadOnlyReason::PreActivation))
        );
        crate::venue_ledger_store::cash::reanchor::withdraw_after_certified_cutover(
            &rig.pool,
            &rig.accounting,
            journal.gate(),
            restarted.epoch.epoch_id,
            observed.sample_id,
            observed.uid(),
        )
        .await?;
        wire.verify_and_stop(1).await;
        Ok(())
    }
}
