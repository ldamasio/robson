//! tx1 on PostgreSQL 16 (ADR-0056 step 8m-4, tx1 only; 8m PLAN-r4 §6.3): the
//! run inserted pending at the approved report with its generation, v₁ and
//! decision values; one pending run per venue, by the report's run and by the
//! one-pending index for a run tx1's snapshot missed; no run after
//! certification; a report changed in the database or at the venue, a failed
//! check and a model other than net-from-start refused with no run written;
//! the transaction's six statements, no key among them.
use std::time::{Duration, Instant};

use anyhow::{anyhow, ensure, Context as _, Result};
use robson_exec::venue::{AccountKind, VenueId};
use robson_testkit::db_proxy::DbProxy;
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;

use super::*;
use crate::{
    balance_accounting::GenerationCell,
    cutover_report::{
        evaluate, read_database,
        tests::{green, symbol, CLEAN},
    },
};

const SPOT: &str = VenueId::BINANCE_SPOT;
const NET: &str = "net_from_start_non_expanding_v1";
/// Completion's write of its run (8m-5) and an abandonment's, in miniature.
const COMPLETE: &str = "UPDATE venue_cutovers SET state = 'complete', completed_at = now(),
    observations = '{}' WHERE cutover_id = $1";
const ABANDON: &str = "UPDATE venue_cutovers SET state = 'abandoned', abandoned_at = now(),
    abandon_reason = 'operator' WHERE cutover_id = $1";

/// One tenant in one test database whose report passes: its predecessor
/// stopped clean at marker 2, its latest epoch is this process's, and the
/// month's reset landed at 0; the venue evidence is the report tests' green.
/// tx2's tests (`cutover_tx/tx2_pg_tests.rs`) run on it too.
pub(super) struct Rig {
    pub(super) pool: PgPool,
    pub(super) accounting: BalanceAccounting,
    pub(super) epoch: Uuid,
    pub(super) symbol: Symbol,
    pub(super) venue: VenueFacts,
}

impl Rig {
    pub(super) async fn new(pool: PgPool) -> Result<Self> {
        Self::with_reset(pool, rust_decimal::Decimal::ZERO).await
    }

    pub(super) async fn with_reset(
        pool: PgPool,
        capital_base: rust_decimal::Decimal,
    ) -> Result<Self> {
        let (tenant, old, epoch) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        sqlx::query(
            "INSERT INTO process_epochs (epoch_id, tenant_id, binary_version, clean_stop_at, marker_version)
             VALUES ($1, $2, '8m-4-old', now(), 2)",
        )
        .bind(old)
        .bind(tenant)
        .execute(&pool)
        .await?;
        sqlx::query("INSERT INTO process_epochs (epoch_id, tenant_id, binary_version) VALUES ($1, $2, '8m-4')")
            .bind(epoch)
            .bind(tenant)
            .execute(&pool)
            .await?;
        sqlx::query(
            "INSERT INTO event_log (tenant_id, stream_key, seq, event_type, payload, occurred_at, ingested_at,
                 idempotency_key)
             SELECT $1, 'system:month_boundary:' || to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM'), 1,
                 'month_boundary_reset', $2, now(), now(), gen_random_uuid()::TEXT",
        )
        .bind(tenant)
        .bind(json!({
            "type": "month_boundary_reset",
            "capital_base": capital_base.to_string(),
            "carried_positions_risk": "0"
        }))
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO monthly_state (year, month, capital_base, monthly_budget_model, boundary_reset_at)
             SELECT EXTRACT(YEAR FROM d), EXTRACT(MONTH FROM d), $1, $2, now()
             FROM date_trunc('month', now() AT TIME ZONE 'UTC') AS d",
        )
        .bind(capital_base)
        .bind(NET)
        .execute(&pool)
        .await?;
        let accounting = BalanceAccounting::for_daemon(
            AccountKind::BalanceAccount,
            tenant,
            &VenueId::new(SPOT),
            &GenerationCell::default(),
        )
        .context("a balance account builds a context")?;
        let (_, venue) = green();
        Ok(Self {
            pool,
            accounting,
            epoch,
            symbol: symbol(),
            venue,
        })
    }

    pub(super) fn tenant(&self) -> Uuid {
        self.accounting.tenant_id
    }

    /// The operator's report, as 8m-6 will show it: green, and its hash.
    pub(super) async fn approve(&self) -> Result<String> {
        let facts = read_database(&self.pool, self.tenant(), SPOT, self.epoch).await?;
        let report = evaluate(&facts, &self.venue, CLEAN, &self.symbol, Utc::now());
        ensure!(report.passed(), "{report:#?}");
        Ok(report.hash)
    }

    fn input<'a>(&'a self, venue: &'a VenueFacts, hash: &'a str) -> Tx1Input<'a> {
        Tx1Input {
            accounting: &self.accounting,
            epoch: self.epoch,
            symbol: &self.symbol,
            venue,
            runtime: CLEAN,
            approved_hash: hash,
            gate_generation: (1_i64 << 32) | 7,
        }
    }

    pub(super) async fn tx1(&self, hash: &str) -> Result<PendingRun, Tx1Refusal> {
        tx1(&self.pool, self.input(&self.venue, hash)).await
    }

    async fn runs(&self) -> Result<i64> {
        Ok(sqlx::query_scalar("SELECT count(*) FROM venue_cutovers WHERE tenant_id = $1")
            .bind(self.tenant())
            .fetch_one(&self.pool)
            .await?)
    }

    async fn exec(&self, sql: &str, id: Uuid) -> Result<u64> {
        Ok(sqlx::query(sql).bind(id).execute(&self.pool).await?.rows_affected())
    }
}

#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn tx1_inserts_one_pending_run_at_the_approved_report(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM accounting_state")
        .fetch_one(&rig.pool)
        .await?;
    ensure!(rows == 0);
    let hash = rig.approve().await?;
    let run = tx1(&rig.pool, rig.input(&rig.venue, &hash)).await?;
    let command = run_command_id(run.cutover_id);
    ensure!(run.report.hash == hash && run.v1 == 0 && run.command_id == command);
    let (id, state, report_hash, recorded, uid, scope, model): (
        Uuid,
        String,
        String,
        Option<String>,
        String,
        String,
        String,
    ) = sqlx::query_as(
        "SELECT cutover_id, state, report_hash, report ->> 'hash', uid, account_scope, budget_model
         FROM venue_cutovers WHERE tenant_id = $1 AND venue_id = $2",
    )
    .bind(rig.tenant())
    .bind(SPOT)
    .fetch_one(&rig.pool)
    .await?;
    ensure!(id == run.cutover_id && state == "pending");
    ensure!(report_hash == hash && recorded.as_deref() == Some(hash.as_str()));
    ensure!(uid == "1234567" && scope == rig.accounting.account_scope && model == NET);
    // C10-Z: previous 0, the quote at the ledger's precision, basis 0.
    let amounts: (String, String, String) = sqlx::query_as(
        "SELECT previous_basis::TEXT, quote_total::TEXT, basis::TEXT FROM venue_cutovers WHERE cutover_id = $1",
    )
    .bind(id)
    .fetch_one(&rig.pool)
    .await?;
    ensure!(amounts == ("0".into(), "2100.1234567891".into(), "0".into()), "{amounts:?}");
    let (v1, command_id, epoch_id, this_month, hashed, generation): (
        i64,
        Uuid,
        Uuid,
        bool,
        bool,
        Value,
    ) = sqlx::query_as(
        "SELECT v1, command_id, epoch_id, month = date_trunc('month', now() AT TIME ZONE 'UTC')::DATE,
                generation_hash = encode(sha256(convert_to(generation::TEXT, 'UTF8')), 'hex')
                    AND generation_hash = $2,
                generation
         FROM venue_cutovers WHERE cutover_id = $1",
    )
    .bind(id)
    .bind(&run.generation_hash)
    .fetch_one(&rig.pool)
    .await?;
    ensure!(v1 == 0 && command_id == command && epoch_id == rig.epoch && this_month && hashed);
    let monthly: Value = sqlx::query_scalar(
        "SELECT to_jsonb(s) FROM monthly_state s
         WHERE year = EXTRACT(YEAR FROM (now() AT TIME ZONE 'UTC'))
           AND month = EXTRACT(MONTH FROM (now() AT TIME ZONE 'UTC'))",
    )
    .fetch_one(&rig.pool)
    .await?;
    for (key, value) in [
        ("schema_version", json!(1)),
        ("g1", json!({"version": 0, "budget_model": NET})),
        ("g2", monthly),
        ("g3", json!({"position_events": 0, "month_rows": 0})),
        // G4: the month's reset is the tenant's one system event.
        ("g4", json!(1)),
        ("g5", json!({"row_count": 0, "latest_row_time": null})),
        (
            "g6",
            json!({"row_count": 0, "max_last_generation": null, "unreleased": 0, "gate_counter": 7}),
        ),
        ("g7", json!(0)),
    ] {
        ensure!(generation[key] == value, "{key}: {generation}");
    }
    // Step 1 created the row at net-from-start; tx1 bumped no version.
    let (version, budget): (i64, String) = sqlx::query_as(
        "SELECT version, budget_model FROM accounting_state WHERE tenant_id = $1 AND venue_id = $2",
    )
    .bind(rig.tenant())
    .bind(SPOT)
    .fetch_one(&rig.pool)
    .await?;
    ensure!(version == 0 && budget == NET);
    ensure!(rig.runs().await? == 1);
    Ok(())
}

/// Single flight by the report's run: a pending run refuses with its id
/// (which is the caller's own when an unanswered COMMIT landed it), an
/// abandoned one lets the next run start, and a complete one refuses for good.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn one_pending_run_per_venue_and_none_after_certification(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let hash = rig.approve().await?;
    let first = rig.tx1(&hash).await?;
    let again = rig.tx1(&hash).await;
    ensure!(
        matches!(again, Err(Tx1Refusal::Pending(Some(id))) if id == first.cutover_id),
        "{again:?}"
    );
    ensure!(rig.runs().await? == 1);
    ensure!(rig.exec(ABANDON, first.cutover_id).await? == 1);
    let second = rig.tx1(&hash).await?;
    ensure!(second.cutover_id != first.cutover_id);
    ensure!(rig.exec(COMPLETE, second.cutover_id).await? == 1);
    let after = rig.tx1(&hash).await;
    ensure!(
        matches!(after, Err(Tx1Refusal::Certified(Some(id))) if id == second.cutover_id),
        "{after:?}"
    );
    ensure!(rig.runs().await? == 2);
    Ok(())
}

/// Single flight by the index (migration 56): another session's pending run,
/// uncommitted when tx1's snapshot began, is invisible to tx1's report read;
/// its insert waits on that run's index entry and, once it commits, is
/// refused by `idx_venue_cutovers_pending` with nothing written.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_one_pending_index_refuses_a_run_the_snapshot_missed(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let hash = rig.approve().await?;
    PgVenueLedger::new(&rig.pool, rig.tenant())
        .ensure_accounting_row(&VenueId::new(SPOT), NET_FROM_START)
        .await?;
    let mut other = rig.pool.acquire().await?;
    sqlx::query("BEGIN").execute(&mut *other).await?;
    let theirs = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO venue_cutovers (cutover_id, tenant_id, venue_id, account_scope, state, month, uid, report,
             report_hash, generation, generation_hash, v1, budget_model, previous_basis, quote_total, basis,
             command_id, epoch_id, created_at)
         VALUES ($1, $2, $3, 'operated', 'pending', date_trunc('month', now() AT TIME ZONE 'UTC')::DATE, 'u',
             '{}', repeat('a', 64), '{\"schema_version\": 1}', repeat('b', 64), 0, $4, 0, 0, 0,
             gen_random_uuid(), gen_random_uuid(), now())",
    )
    .bind(theirs)
    .bind(rig.tenant())
    .bind(SPOT)
    .bind(NET)
    .execute(&mut *other)
    .await?;
    let ours = {
        let (pool, accounting, epoch, venue, hash) = (
            rig.pool.clone(),
            rig.accounting.clone(),
            rig.epoch,
            rig.venue.clone(),
            hash.clone(),
        );
        tokio::spawn(async move {
            let symbol = symbol();
            let input = Tx1Input {
                accounting: &accounting,
                epoch,
                symbol: &symbol,
                venue: &venue,
                runtime: CLEAN,
                approved_hash: &hash,
                gate_generation: 0,
            };
            tx1(&pool, input).await
        })
    };
    // tx1's insert waits for the other session's transaction (within its
    // 300 ms lock bound); then that session commits.
    until_waiting(&rig.pool).await?;
    sqlx::query("COMMIT").execute(&mut *other).await?;
    let refused = ours.await?;
    ensure!(matches!(refused, Err(Tx1Refusal::Pending(None))), "{refused:?}");
    let ids: Vec<Uuid> = sqlx::query_scalar("SELECT cutover_id FROM venue_cutovers")
        .fetch_all(&rig.pool)
        .await?;
    ensure!(ids == [theirs], "{ids:?}");
    Ok(())
}

/// A session waiting on another transaction's id: the insert on an index
/// entry not yet committed.
async fn until_waiting(pool: &PgPool) -> Result<()> {
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(250) {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'transactionid' AND NOT granted",
        )
        .fetch_one(pool)
        .await?;
        if waiting > 0 {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    Err(anyhow!("tx1 never waited on the other run's index entry"))
}

/// The report is re-read in tx1's own snapshot: a database change after the
/// approval that keeps every check green (a recalibration to 5 moves the
/// previous basis and so the basis), changed venue evidence and a failed check
/// each refuse with no run written; the accounting row stays (existence is
/// not certification).
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_changed_report_or_a_failed_check_writes_no_run(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let hash = rig.approve().await?;
    let mut richer = rig.venue.clone();
    richer.account.as_mut().map_err(|e| anyhow!("{e}"))?.holdings[0].1.free +=
        rust_decimal::Decimal::ONE;
    let changed = tx1(&rig.pool, rig.input(&richer, &hash)).await;
    ensure!(matches!(changed, Err(Tx1Refusal::ReportChanged)), "{changed:?}");
    sqlx::query(
        "INSERT INTO event_log (tenant_id, stream_key, seq, event_type, payload, occurred_at, ingested_at,
             idempotency_key)
         SELECT $1, 'system:month_boundary:' || to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM'), 2,
             'capital_base_recalibrated', $2, now(), now(), gen_random_uuid()::TEXT",
    )
    .bind(rig.tenant())
    .bind(json!({"type": "capital_base_recalibrated", "previous_capital_base": "0",
        "new_capital_base": "5", "wallet_balance": "5", "carried_risk": "0"}))
    .execute(&rig.pool)
    .await?;
    sqlx::raw_sql("UPDATE monthly_state SET capital_base = 5")
        .execute(&rig.pool)
        .await?;
    ensure!(rig.approve().await? != hash, "the recalibration keeps the report green");
    let moved = rig.tx1(&hash).await;
    ensure!(matches!(moved, Err(Tx1Refusal::ReportChanged)), "{moved:?}");
    let hash = rig.approve().await?;
    sqlx::query(
        "INSERT INTO funding_sagas (tenant_id, saga_id, state, quote) VALUES ($1, gen_random_uuid(), 'TRANSFERRED', '{}')",
    )
    .bind(rig.tenant())
    .execute(&rig.pool)
    .await?;
    let failed = rig.tx1(&hash).await;
    ensure!(
        matches!(&failed, Err(Tx1Refusal::CheckFailed(ids)) if ids == &["c8"]),
        "{failed:?}"
    );
    ensure!(rig.runs().await? == 0);
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM accounting_state WHERE tenant_id = $1")
            .bind(rig.tenant())
            .fetch_one(&rig.pool)
            .await?;
    ensure!(rows == 1);
    Ok(())
}

/// Step 1 keeps a stored model: a venue row at hwm_v1 is refused before
/// tx1's transaction, with no run written.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn an_accounting_row_not_at_net_from_start_is_refused(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let hash = rig.approve().await?;
    sqlx::query("INSERT INTO accounting_state (tenant_id, venue_id, budget_model) VALUES ($1, $2, 'hwm_v1')")
        .bind(rig.tenant())
        .bind(SPOT)
        .execute(&rig.pool)
        .await?;
    let refused = rig.tx1(&hash).await;
    ensure!(
        matches!(&refused, Err(Tx1Refusal::BudgetModel(m)) if m == "hwm_v1"),
        "{refused:?}"
    );
    ensure!(rig.runs().await? == 0);
    Ok(())
}

/// After step 1's keyed transaction, tx1 is BEGIN (REPEATABLE READ), the
/// ledger's bounds, the report's read, the generation's, the insert and
/// COMMIT: six statements, no certificate key among them.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn tx1_is_six_statements_without_the_key(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let hash = rig.approve().await?;
    let options = rig.pool.connect_options();
    let upstream = tokio::net::lookup_host((options.get_host(), options.get_port()))
        .await?
        .next()
        .ok_or_else(|| anyhow!("no local address"))?;
    let proxy = DbProxy::start(upstream).await?;
    let url = robson_testkit::daemon_process::database_url_through(
        &std::env::var("DATABASE_URL")?,
        proxy.addr(),
        options.get_database().unwrap(),
    )?;
    let proxied = PgPoolOptions::new()
        .max_connections(1)
        .test_before_acquire(false)
        .connect(&url)
        .await?;
    drop(proxied.acquire().await?);
    proxy.enable_query_trace(32);
    tx1(&proxied, rig.input(&rig.venue, &hash)).await?;
    let trace: Vec<String> = proxy.query_trace().iter().map(|sql| sql.trim().to_owned()).collect();
    let key = robson_eventlog::certificate::PARTICIPATE;
    ensure!(
        trace.iter().filter(|sql| *sql == key).count() == 1,
        "only step 1 keys: {trace:#?}"
    );
    ensure!(trace.len() >= 6, "{trace:#?}");
    let tail = &trace[trace.len() - 6..];
    ensure!(tail[0] == BEGIN && tail[1] == BOUNDS && tail[5] == "COMMIT", "{tail:#?}");
    ensure!(tail[2].starts_with("-- The cutover report's database part"), "{tail:#?}");
    ensure!(tail[3].starts_with("-- The cutover certificate's generation"), "{tail:#?}");
    ensure!(tail[4].starts_with("INSERT INTO public.venue_cutovers"), "{tail:#?}");
    Ok(())
}
